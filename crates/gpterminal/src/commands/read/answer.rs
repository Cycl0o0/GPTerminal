//! One question to the model and its answer on the terminal.
//!
//! While the model is asked a spinner says so on stderr. The answer goes to
//! stdout: on a terminal as markdown, drawn while it is written; into a pipe
//! as the model's own text and one line end, once it is whole, so that a
//! script never reads half an answer as the answer.

use std::io;
use std::sync::Arc;

use gpterminal_ai::{AiError, ChatRequest, Client};
use gpterminal_ui::components::{Spinner, Status};
use gpterminal_ui::term::Live;
use gpterminal_ui::{MarkdownStream, Term};

use crate::context::Ctx;

/// `client`, saying on stderr when a request failed and is sent again:
/// without that line the wait for the second attempt looks like a hang.
/// The failure is in the provider's words, which can repeat what it was
/// sent, so the line is masked like every other error that is shown.
pub(in crate::commands) fn announcing_retries(client: Client, ctx: &Ctx) -> Client {
    let (term, redactor) = (ctx.term.clone(), ctx.redactor.clone());
    client.with_retry_observer(Arc::new(move |notice| {
        let failure = notice.error.to_string();
        // A notice that cannot be shown changes nothing about the retry.
        let _ = term.err().show(&Status::caution(format!(
            "{}; trying again ({} of {})",
            redactor.redact(&failure),
            notice.attempt + 1,
            notice.max_attempts
        )));
    }))
}

/// The spinner of a call whose answer is shown only once it is whole.
pub(in crate::commands) fn waiting(term: &Term, model: &str) -> Spinner {
    Spinner::start(term, format!("asking {model}"))
}

/// Sends `request` and shows the answer.
pub(in crate::commands) async fn show(
    ctx: &Ctx,
    client: &Client,
    request: ChatRequest,
) -> anyhow::Result<()> {
    let mut shown = Shown::start(&ctx.term, &request.model);
    let answer = client
        .complete_streaming(request, &ctx.interrupts.token(), |piece| shown.push(piece))
        .await;
    shown.finish(answer)
}

/// An answer on its way to the terminal.
pub(in crate::commands) struct Shown<'t> {
    term: &'t Term,
    waiting: Option<Spinner>,
    /// Set when stdout is a terminal: the answer is drawn as it arrives.
    drawing: Option<(MarkdownStream, Live<'t>)>,
    /// The first failure to write. Pieces arrive in a callback that cannot
    /// fail, so it is kept until the answer has ended.
    failed: Option<io::Error>,
}

impl<'t> Shown<'t> {
    pub(in crate::commands) fn start(term: &'t Term, model: &str) -> Shown<'t> {
        let out = term.out();
        let caps = out.caps();
        Shown {
            term,
            waiting: Some(waiting(term, model)),
            drawing: caps
                .tty
                .then(|| (MarkdownStream::new(&caps, term.theme_mode()), out.live())),
            failed: None,
        }
    }

    /// The next piece of the answer.
    pub(in crate::commands) fn push(&mut self, piece: &str) {
        let Some((markdown, live)) = &mut self.drawing else {
            return;
        };
        self.waiting = None;
        let settled = markdown.push(piece);
        if self.failed.is_none()
            && let Err(error) = self.term.out().text(settled)
        {
            self.failed = Some(error);
        }
        live.update(&markdown.tail().to_vec().into());
    }

    /// Ends the display with how the call ended. Whatever was drawn of an
    /// answer that failed stays on screen, and the error says why it is not
    /// the whole answer.
    pub(in crate::commands) fn finish(
        mut self,
        answer: Result<String, AiError>,
    ) -> anyhow::Result<()> {
        self.waiting = None;
        let out = self.term.out();
        match self.drawing.take() {
            Some((mut markdown, mut live)) => {
                live.clear();
                out.text(markdown.finish())?;
                if let Some(error) = self.failed.take() {
                    return Err(error.into());
                }
                answer?;
            }
            None => {
                let answer = answer?;
                out.fragment(answer.trim_end_matches(['\n', '\r']))?;
                out.fragment("\n")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use gpterminal_ai::fake::Reply;
    use gpterminal_ai::{ApiError, Message, ProviderKind, StopReason};
    use gpterminal_ui::{Caps, Capture, ColorLevel};

    use super::*;
    use crate::commands::read::testing::{Rig, visible};

    fn terminal() -> Capture {
        let caps = Caps::new(ColorLevel::None, false, Some(60), true);
        Capture::new(caps, caps)
    }

    #[tokio::test]
    async fn a_request_that_is_sent_again_is_announced_on_standard_error() {
        let rig = Rig::piped();
        let echoed = "overloaded while handling Authorization: Bearer sk-proj-abcdefghijklmnopqrstuvwxyz0123456789ABCD";
        let overloaded = ApiError::new(ProviderKind::OpenAi, 503, echoed);
        rig.fake.reply(Reply::failure(overloaded.into()));
        rig.answers("Fine.");
        let client = announcing_retries(rig.client(), &rig.ctx);

        let request = client.request(vec![Message::user("is it fine")]);
        show(&rig.ctx, &client, request).await.unwrap();

        assert_eq!(rig.out(), "Fine.\n");
        let announced = rig.err();
        assert!(announced.starts_with("! "), "{announced}");
        assert!(announced.contains("503"), "{announced}");
        assert!(!announced.contains("sk-proj-"), "{announced}");
        assert!(
            announced.ends_with("; trying again (2 of 3)\n"),
            "{announced}"
        );
        assert_eq!(rig.fake.requests().len(), 2);
    }

    #[test]
    fn into_a_pipe_goes_the_models_own_text_and_one_line_end() {
        let capture = Capture::plain();
        let mut shown = Shown::start(capture.term(), "test-model");
        shown.push("# Find");
        shown.push("ings\n\n- `a` is unused\n\n");
        assert_eq!(capture.out(), "", "nothing before the answer is whole");
        shown
            .finish(Ok("# Findings\n\n- `a` is unused\n\n".into()))
            .unwrap();
        assert_eq!(capture.out(), "# Findings\n\n- `a` is unused\n");
        assert_eq!(capture.err(), "");
    }

    #[test]
    fn a_failed_answer_puts_nothing_into_a_pipe() {
        let capture = Capture::plain();
        let mut shown = Shown::start(capture.term(), "test-model");
        shown.push("The diff adds");
        let failed = shown
            .finish(Err(AiError::Incomplete {
                reason: StopReason::MaxTokens,
                detail: None,
            }))
            .unwrap_err();
        assert!(failed.downcast_ref::<AiError>().is_some());
        assert_eq!(capture.out(), "");
    }

    #[test]
    fn on_a_terminal_the_answer_is_drawn_as_markdown() {
        let capture = terminal();
        let mut shown = Shown::start(capture.term(), "test-model");
        shown.push("# Findings\n\nThe *parse* function ");
        shown.push("drops its error.\n");
        shown.finish(Ok(String::new())).unwrap();
        // The text includes what each redraw replaced; the last line drawn
        // is the last line of the answer.
        let drawn = visible(&capture.out());
        assert!(drawn.contains("Findings"), "{drawn:?}");
        assert!(
            drawn.ends_with("\nThe parse function drops its error.\n"),
            "{drawn:?}"
        );
        assert!(!drawn.contains('#') && !drawn.contains('*'), "{drawn}");
    }

    #[test]
    fn what_was_drawn_of_a_failed_answer_stays() {
        let capture = terminal();
        let mut shown = Shown::start(capture.term(), "test-model");
        shown.push("The first finding is");
        let failed = shown.finish(Err(AiError::network("the connection closed")));
        assert!(failed.is_err());
        assert!(visible(&capture.out()).ends_with("The first finding is\n"));
    }
}
