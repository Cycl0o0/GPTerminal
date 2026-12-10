//! Stopping the line that is running.
//!
//! The engine has no interruption point of its own. When Ctrl-C kills the
//! foreground child of a loop or a `;` list, the interpreter records status
//! 130 and carries on with the next command; a loop of builtins never yields
//! to the runtime at all. What the engine does support is being dropped: a
//! run that is cancelled by dropping its future leaves the shell consistent.
//!
//! So the loop runs every line under [`Interrupt::guard`], and two things
//! trip it: SIGINT reaching the shell itself (shell code, not a child, has
//! the terminal), and the tick builtin, which the engine runs before every
//! simple command and which parks the run where dropping it is safe.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Notify;

#[derive(Clone, Default)]
pub(crate) struct Interrupt {
    state: Arc<State>,
}

#[derive(Default)]
struct State {
    requested: AtomicBool,
    wake: Notify,
}

impl Interrupt {
    /// Asks for the running line to stop.
    pub(crate) fn request(&self) {
        self.state.requested.store(true, Ordering::SeqCst);
        self.state.wake.notify_one();
    }

    pub(crate) fn is_requested(&self) -> bool {
        self.state.requested.load(Ordering::SeqCst)
    }

    /// Forgets an earlier request: a new line starts.
    pub(crate) fn begin(&self) {
        self.state.requested.store(false, Ordering::SeqCst);
    }

    /// Resolves when a stop has been asked for since [`Interrupt::begin`].
    pub(crate) async fn requested(&self) {
        // A wake-up may be left over from an earlier line: only the flag
        // counts.
        while !self.is_requested() {
            self.state.wake.notified().await;
        }
    }

    /// Runs `work` until it finishes or a stop is asked for; `None` means it
    /// was dropped unfinished.
    pub(crate) async fn guard<F: Future>(&self, work: F) -> Option<F::Output> {
        tokio::select! {
            output = work => Some(output),
            () = self.requested() => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn work_that_finishes_is_not_disturbed() {
        let interrupt = Interrupt::default();
        interrupt.begin();
        assert_eq!(interrupt.guard(async { 7 }).await, Some(7));
    }

    #[tokio::test]
    async fn a_request_drops_work_that_is_parked() {
        let interrupt = Interrupt::default();
        interrupt.begin();
        let parked = {
            let interrupt = interrupt.clone();
            async move {
                interrupt.request();
                std::future::pending::<()>().await;
            }
        };
        assert_eq!(interrupt.guard(parked).await, None);
    }

    #[tokio::test]
    async fn a_request_from_an_earlier_line_does_not_stop_the_next() {
        let interrupt = Interrupt::default();
        interrupt.begin();
        interrupt.request();
        assert_eq!(interrupt.guard(std::future::pending::<()>()).await, None);

        interrupt.begin();
        assert!(!interrupt.is_requested());
        let yields_once = async {
            tokio::task::yield_now().await;
            1
        };
        assert_eq!(interrupt.guard(yields_once).await, Some(1));
    }
}
