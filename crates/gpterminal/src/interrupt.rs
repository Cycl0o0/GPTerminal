//! Ctrl-C, SIGTERM, SIGHUP and SIGQUIT as cancellation.
//!
//! A command takes [`Interrupts::token`] and passes it to everything that can
//! take long; when the token is cancelled the command winds down (saves its
//! session, restores what it changed) and returns, and the process exits with
//! the status of the signal. A command that keeps the user in a loop (a
//! REPL, a lesson) opens a [`Scope`] around each operation instead: the
//! first Ctrl-C then cancels that operation only and the loop goes on.
//!
//! A command that does not stop in time is not waited for: the process
//! ends from here, after putting back what [`Interrupts::on_leave`] names.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gpterminal_exec::Termination;
use gpterminal_ui::Term;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// What a delivered signal cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The operation of the open [`Scope`]; the command carries on.
    Operation,
    /// The command.
    Command,
    /// Nothing new: the command had already been told to stop.
    AlreadyStopping,
}

/// Puts back a mode of the terminal that a command set.
type Restore = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct State {
    /// The open scope and the number that tells it from its successors.
    scope: Option<(u64, CancellationToken)>,
    scopes_opened: u64,
    stopped_by: Option<Termination>,
    /// What the process puts back when it ends without waiting for the
    /// command, oldest first, each with the number of its [`OnLeave`].
    restores: Vec<(u64, Restore)>,
    restores_added: u64,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("scope", &self.scope)
            .field("stopped_by", &self.stopped_by)
            .field("restores", &self.restores.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Interrupts {
    command: CancellationToken,
    state: Arc<Mutex<State>>,
}

impl Interrupts {
    pub fn new() -> Interrupts {
        Interrupts::default()
    }

    /// Cancelled when the command must stop.
    pub fn token(&self) -> CancellationToken {
        self.command.clone()
    }

    /// Starts an operation that Ctrl-C cancels by itself. While the scope
    /// lives, the first Ctrl-C cancels [`Scope::token`] and leaves the
    /// command running; a second one, SIGTERM and SIGHUP stop the command.
    /// Opening a scope replaces the one that was open.
    pub fn scope(&self) -> Scope {
        let token = self.command.child_token();
        let mut state = lock(&self.state);
        state.scopes_opened += 1;
        let id = state.scopes_opened;
        state.scope = Some((id, token.clone()));
        Scope {
            id,
            token,
            state: Arc::clone(&self.state),
        }
    }

    /// The signal that stopped the command, once one has.
    pub fn stopped_by(&self) -> Option<Termination> {
        lock(&self.state).stopped_by
    }

    /// Has `restore` run if the process is ended without waiting for the
    /// command, for as long as the returned value lives: for a mode of the
    /// terminal that only the command knows about, such as the inline front
    /// end's. The prompts of the ui crate and the full-screen interfaces are
    /// put back without being named here.
    pub fn on_leave(&self, restore: impl Fn() + Send + Sync + 'static) -> OnLeave {
        let mut state = lock(&self.state);
        state.restores_added += 1;
        let id = state.restores_added;
        state.restores.push((id, Arc::new(restore)));
        OnLeave {
            id,
            state: Arc::clone(&self.state),
        }
    }

    /// Runs what [`Interrupts::on_leave`] was given, newest first: a mode
    /// set inside another is undone before it.
    pub(crate) fn restore(&self) {
        let restores: Vec<Restore> = lock(&self.state)
            .restores
            .iter()
            .rev()
            .map(|(_, restore)| Arc::clone(restore))
            .collect();
        for restore in restores {
            restore();
        }
    }

    /// Records a signal and cancels what it is meant for.
    pub fn deliver(&self, signal: Termination) -> Delivery {
        let mut state = lock(&self.state);
        if signal == Termination::Interrupt
            && let Some((_, operation)) = &state.scope
            && !operation.is_cancelled()
        {
            operation.cancel();
            return Delivery::Operation;
        }
        if self.command.is_cancelled() {
            return Delivery::AlreadyStopping;
        }
        state.stopped_by = Some(signal);
        self.command.cancel();
        Delivery::Command
    }
}

// Nothing is left half-updated under this lock, so a panic elsewhere while
// it was held does not make the state unusable.
fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One operation inside a command that outlives it. Dropping the scope hands
/// Ctrl-C back to the command.
#[derive(Debug)]
pub struct Scope {
    id: u64,
    token: CancellationToken,
    state: Arc<Mutex<State>>,
}

impl Scope {
    /// Cancelled by the first Ctrl-C, and whenever the command is.
    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        let mut state = lock(&self.state);
        // A newer scope may have replaced this one; that one stays.
        if state.scope.as_ref().is_some_and(|(id, _)| *id == self.id) {
            state.scope = None;
        }
    }
}

/// See [`Interrupts::on_leave`]. Dropping it takes the restore back.
#[must_use = "the restore is taken back when this is dropped"]
pub struct OnLeave {
    id: u64,
    state: Arc<Mutex<State>>,
}

impl Drop for OnLeave {
    fn drop(&mut self) {
        lock(&self.state).restores.retain(|(id, _)| *id != self.id);
    }
}

/// How long a command that was told to stop is given to wind down before
/// the process exits anyway. Nobody presses Ctrl-C a second time after a
/// SIGTERM or a closed terminal.
const GRACE: Duration = Duration::from_secs(5);

/// Turns the signals of the process into deliveries on `interrupts` until
/// it is dropped. Awaited beside the command; it returns only if the
/// signals cannot be listened for, and ends the process itself when a
/// command does not stop: on a repeated signal, or once the grace period is
/// over.
pub async fn watch(interrupts: Interrupts, term: Term) {
    let Ok(mut signals) = Signals::listen() else {
        return;
    };
    let mut deadline = None;
    loop {
        let signal = match deadline {
            None => signals.next().await,
            Some((at, pending)) => tokio::select! {
                signal = signals.next() => signal,
                () = tokio::time::sleep_until(at) => leave(&interrupts, pending),
            },
        };
        // A prompt that is open reads its keys itself and never sees a
        // signal sent from outside.
        term.interrupt();
        match interrupts.deliver(signal) {
            Delivery::Operation => {}
            Delivery::Command => deadline = Some((Instant::now() + GRACE, signal)),
            Delivery::AlreadyStopping => leave(&interrupts, signal),
        }
    }
}

/// Ends the process without waiting for the command: no child may outlive
/// it, and the terminal must not stay in a prompt's raw mode, a full-screen
/// interface or a mode the command set. A prompt puts back the mode it
/// found, which may be the command's, so it goes first.
fn leave(interrupts: &Interrupts, signal: Termination) -> ! {
    gpterminal_exec::kill_all();
    gpterminal_ui::term::restore();
    gpterminal_tui::screen::restore();
    interrupts.restore();
    std::process::exit(signal.shell_code())
}

#[cfg(unix)]
struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
    quit: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Signals {
    fn listen() -> std::io::Result<Signals> {
        use tokio::signal::unix::{SignalKind, signal};

        Ok(Signals {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
            quit: signal(SignalKind::quit())?,
        })
    }

    async fn next(&mut self) -> Termination {
        tokio::select! {
            _ = self.interrupt.recv() => Termination::Interrupt,
            _ = self.terminate.recv() => Termination::Terminate,
            _ = self.hangup.recv() => Termination::Hangup,
            _ = self.quit.recv() => Termination::Quit,
        }
    }
}

#[cfg(windows)]
struct Signals {
    interrupt: tokio::signal::windows::CtrlC,
    terminate: tokio::signal::windows::CtrlBreak,
    hangup: tokio::signal::windows::CtrlClose,
}

#[cfg(windows)]
impl Signals {
    fn listen() -> std::io::Result<Signals> {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};

        Ok(Signals {
            interrupt: ctrl_c()?,
            terminate: ctrl_break()?,
            hangup: ctrl_close()?,
        })
    }

    async fn next(&mut self) -> Termination {
        tokio::select! {
            _ = self.interrupt.recv() => Termination::Interrupt,
            _ = self.terminate.recv() => Termination::Terminate,
            _ = self.hangup.recv() => Termination::Hangup,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_c_stops_the_command_and_is_remembered() {
        let interrupts = Interrupts::new();
        let token = interrupts.token();
        assert_eq!(interrupts.stopped_by(), None);

        assert_eq!(
            interrupts.deliver(Termination::Interrupt),
            Delivery::Command
        );
        assert!(token.is_cancelled());
        assert_eq!(interrupts.stopped_by(), Some(Termination::Interrupt));
        assert_eq!(
            interrupts.deliver(Termination::Interrupt),
            Delivery::AlreadyStopping
        );
    }

    #[test]
    fn inside_a_scope_the_first_ctrl_c_cancels_only_the_operation() {
        let interrupts = Interrupts::new();
        let scope = interrupts.scope();

        assert_eq!(
            interrupts.deliver(Termination::Interrupt),
            Delivery::Operation
        );
        assert!(scope.token().is_cancelled());
        assert!(!interrupts.token().is_cancelled());
        assert_eq!(interrupts.stopped_by(), None);

        // The operation is already winding down: this one means "quit".
        assert_eq!(
            interrupts.deliver(Termination::Interrupt),
            Delivery::Command
        );
        assert!(interrupts.token().is_cancelled());
    }

    #[test]
    fn a_new_scope_gets_its_own_first_ctrl_c() {
        let interrupts = Interrupts::new();
        let first = interrupts.scope();
        assert_eq!(
            interrupts.deliver(Termination::Interrupt),
            Delivery::Operation
        );
        drop(first);

        let second = interrupts.scope();
        assert_eq!(
            interrupts.deliver(Termination::Interrupt),
            Delivery::Operation
        );
        assert!(second.token().is_cancelled());
        assert!(!interrupts.token().is_cancelled());
    }

    #[test]
    fn dropping_a_scope_hands_ctrl_c_back_to_the_command() {
        let interrupts = Interrupts::new();
        drop(interrupts.scope());
        assert_eq!(
            interrupts.deliver(Termination::Interrupt),
            Delivery::Command
        );
    }

    #[test]
    fn dropping_a_replaced_scope_leaves_its_successor_open() {
        let interrupts = Interrupts::new();
        let old = interrupts.scope();
        let current = interrupts.scope();
        drop(old);

        assert_eq!(
            interrupts.deliver(Termination::Interrupt),
            Delivery::Operation
        );
        assert!(current.token().is_cancelled());
    }

    #[test]
    fn termination_hangup_and_quit_stop_the_command_through_any_scope() {
        for signal in [
            Termination::Terminate,
            Termination::Hangup,
            Termination::Quit,
        ] {
            let interrupts = Interrupts::new();
            let scope = interrupts.scope();
            assert_eq!(interrupts.deliver(signal), Delivery::Command);
            assert!(interrupts.token().is_cancelled());
            assert!(scope.token().is_cancelled());
            assert_eq!(interrupts.stopped_by(), Some(signal));
        }
    }

    #[test]
    fn what_is_put_back_on_leaving_runs_newest_first_while_it_is_held() {
        let interrupts = Interrupts::new();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let restore = |name: &'static str| {
            let ran = Arc::clone(&ran);
            move || ran.lock().unwrap().push(name)
        };
        let outer = interrupts.on_leave(restore("outer"));
        let inner = interrupts.on_leave(restore("inner"));
        let dropped = interrupts.on_leave(restore("dropped"));
        drop(dropped);

        interrupts.restore();
        assert_eq!(*ran.lock().unwrap(), ["inner", "outer"]);

        drop((inner, outer));
        interrupts.restore();
        assert_eq!(ran.lock().unwrap().len(), 2, "nothing is held any more");
    }
}
