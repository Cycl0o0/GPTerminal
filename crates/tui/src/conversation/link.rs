//! The channels between a conversation's services and the UI that shows
//! them.
//!
//! The tool layer is built before the UI exists and outlives no turn of it,
//! so the two meet through a [`Link`]: the approver the tools ask sends each
//! request with a reply channel of its own, and the UI answers on that
//! channel. A reply cannot be lost or reach another request, and a request
//! the tool stopped waiting for is withdrawn, so its card comes down.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use gpterminal_agent::approval::{Approval, ApprovalRequest, Approver};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// What ties a conversation's services to the UI that will show them.
pub struct Link {
    asks: mpsc::UnboundedSender<Ask>,
    notices: mpsc::UnboundedSender<String>,
    inbox: Mutex<Option<Inbox>>,
    next_id: Arc<AtomicU64>,
}

/// The UI's end of a [`Link`].
pub(crate) struct Inbox {
    pub(crate) asks: mpsc::UnboundedReceiver<Ask>,
    pub(crate) notices: mpsc::UnboundedReceiver<String>,
}

/// What the approver tells the UI.
pub(crate) enum Ask {
    /// A tool waits for an answer on `reply`.
    Request {
        id: u64,
        request: ApprovalRequest,
        reply: oneshot::Sender<Approval>,
    },
    /// The tool no longer waits for the answer to this request: its turn was
    /// cancelled.
    Withdrawn { id: u64 },
}

impl Default for Link {
    fn default() -> Link {
        Link::new()
    }
}

impl Link {
    pub fn new() -> Link {
        let (asks, asks_inbox) = mpsc::unbounded_channel();
        let (notices, notices_inbox) = mpsc::unbounded_channel();
        Link {
            asks,
            notices,
            inbox: Mutex::new(Some(Inbox {
                asks: asks_inbox,
                notices: notices_inbox,
            })),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    /// The approver to build the conversation's tool layer with. Its
    /// requests appear as cards in the transcript. While no UI is running
    /// every request is declined.
    pub fn approver(&self) -> Arc<dyn Approver> {
        Arc::new(CardApprover {
            asks: self.asks.clone(),
            next_id: Arc::clone(&self.next_id),
        })
    }

    /// The sink for notices from the conversation's services, such as an MCP
    /// server that had to be restarted. It may be called from any task; what
    /// arrives before the UI is up is shown when it starts.
    pub fn notices(&self) -> impl Fn(&str) + Send + Sync + 'static {
        let notices = self.notices.clone();
        move |line: &str| {
            // Nobody is listening once the UI has ended, and nothing is owed
            // to a notice then.
            let _ = notices.send(line.to_owned());
        }
    }

    /// The receiving ends, for the one UI this link serves.
    pub(crate) fn inbox(&self) -> Option<Inbox> {
        self.inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

struct CardApprover {
    asks: mpsc::UnboundedSender<Ask>,
    next_id: Arc<AtomicU64>,
}

#[async_trait]
impl Approver for CardApprover {
    async fn approve(&self, request: &ApprovalRequest, cancel: &CancellationToken) -> Approval {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        let asked = self.asks.send(Ask::Request {
            id,
            request: request.clone(),
            reply,
        });
        if asked.is_err() {
            return Approval::No;
        }
        let mut withdrawal = Withdrawal {
            id,
            asks: &self.asks,
            answered: false,
        };
        tokio::select! {
            answer = answer => {
                withdrawal.answered = true;
                // A UI that went away without answering did not say yes.
                answer.unwrap_or(Approval::No)
            }
            () = cancel.cancelled() => Approval::No,
        }
    }
}

/// Takes the card down when the wait for its answer ends any other way than
/// by the answer: the turn was cancelled, or the tool's future was dropped.
struct Withdrawal<'a> {
    id: u64,
    asks: &'a mpsc::UnboundedSender<Ask>,
    answered: bool,
}

impl Drop for Withdrawal<'_> {
    fn drop(&mut self) {
        if !self.answered {
            let _ = self.asks.send(Ask::Withdrawn { id: self.id });
        }
    }
}

#[cfg(test)]
mod tests {
    use gpterminal_agent::approval::FetchRequest;

    use super::*;

    fn request() -> ApprovalRequest {
        ApprovalRequest::PrivateFetch(FetchRequest {
            url: "http://localhost:3000/".into(),
            host: "localhost".into(),
        })
    }

    #[tokio::test]
    async fn the_answer_given_on_a_request_is_the_approvers_answer() {
        let link = Link::new();
        let mut inbox = link.inbox().unwrap();
        let approver = link.approver();
        let asking = tokio::spawn(async move {
            approver
                .approve(&request(), &CancellationToken::new())
                .await
        });

        let Some(Ask::Request {
            request: shown,
            reply,
            ..
        }) = inbox.asks.recv().await
        else {
            panic!("the request did not arrive");
        };
        assert_eq!(shown, request());
        reply.send(Approval::Always).unwrap();

        assert_eq!(asking.await.unwrap(), Approval::Always);
        assert!(
            inbox.asks.try_recv().is_err(),
            "an answered request is not withdrawn"
        );
    }

    #[tokio::test]
    async fn a_cancelled_wait_declines_and_withdraws_its_request() {
        let link = Link::new();
        let mut inbox = link.inbox().unwrap();
        let approver = link.approver();
        let cancel = CancellationToken::new();
        let waiting = cancel.clone();
        let asking = tokio::spawn(async move { approver.approve(&request(), &waiting).await });

        let Some(Ask::Request { id, reply, .. }) = inbox.asks.recv().await else {
            panic!("the request did not arrive");
        };
        cancel.cancel();

        assert_eq!(asking.await.unwrap(), Approval::No);
        assert!(matches!(
            inbox.asks.recv().await,
            Some(Ask::Withdrawn { id: withdrawn }) if withdrawn == id
        ));
        // The card is gone; an answer given too late goes nowhere.
        assert!(reply.send(Approval::Yes).is_err());
    }

    #[tokio::test]
    async fn without_a_ui_every_request_is_declined() {
        let link = Link::new();
        let approver = link.approver();
        drop(link.inbox());

        let answer = approver
            .approve(&request(), &CancellationToken::new())
            .await;

        assert_eq!(answer, Approval::No);
    }

    #[tokio::test]
    async fn a_ui_that_drops_the_reply_did_not_approve() {
        let link = Link::new();
        let mut inbox = link.inbox().unwrap();
        let approver = link.approver();
        let asking = tokio::spawn(async move {
            approver
                .approve(&request(), &CancellationToken::new())
                .await
        });

        let Some(Ask::Request { reply, .. }) = inbox.asks.recv().await else {
            panic!("the request did not arrive");
        };
        drop(reply);

        assert_eq!(asking.await.unwrap(), Approval::No);
    }

    #[tokio::test]
    async fn notices_sent_before_the_ui_is_up_wait_for_it() {
        let link = Link::new();
        let notify = link.notices();
        notify("mcp server tracker did not start");

        let mut inbox = link.inbox().unwrap();

        assert_eq!(
            inbox.notices.recv().await.as_deref(),
            Some("mcp server tracker did not start")
        );
        assert!(link.inbox().is_none(), "a link serves one UI");
    }
}
