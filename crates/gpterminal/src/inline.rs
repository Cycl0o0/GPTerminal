//! The inline front end: a conversation in the terminal's own scrollback.
//!
//! Chat, code, the agent and a template with tools all drive an engine of
//! `gpterminal-agent`, and outside the full-screen UI they show it the same
//! way. What that takes is here and nowhere else: the approver that asks on
//! the terminal, and the drawing of one turn.
//!
//! ```text
//! let inline = Inline::new(ctx, Approvals { yes: args.yes, unattended: Unattended::Decline })
//!     .listening();
//! let setup = services.setup(ctx, options, inline.approver()).await?;
//! inline.explain_with(&setup);
//! let mut engine = Engine::new(Mode::Chat, setup);
//! let report = inline.send(&mut engine, "hello", &scope.token()).await;
//! let start_of_the_next_message = inline.take_typed();
//! ```
//!
//! A turn is drawn as it happens: a spinner while the model is awaited, its
//! reasoning as one dim line, the answer as markdown, each tool call as one
//! dim line with what came of it, the notices of the engine, and a dim line
//! of what the turn cost. The answer goes to stdout and everything else to
//! stderr; a stdout that is not a terminal gets the answer's text and
//! nothing more.
//!
//! How a turn ended is the caller's to act on, from the report it gets
//! back. A turn that failed is marked as cut off here, and its error is
//! [`TurnEnd::Failed`] in the report: the caller returns it, or prints it
//! through `report` and carries on. A turn that came back cancelled was
//! ended through the caller's token or from this side of it, and then
//! [`Inline::stopped_by`] says how: `q` at an approval prompt is a no
//! (status 1), Ctrl-C there an interruption (status 130).
//!
//! [`TurnEnd::Failed`]: gpterminal_agent::events::TurnEnd::Failed

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gpterminal_agent::approval::Approver;
use gpterminal_agent::engine::{Agent, Engine, Setup};
use gpterminal_agent::events::TurnReport;
use gpterminal_ai::Client;
use gpterminal_ai::types::Content;
use gpterminal_core::redact::Redactor;
use gpterminal_core::system::SystemInfo;
use gpterminal_ui::Term;
use tokio_util::sync::CancellationToken;

use crate::context::Ctx;
use crate::interrupt::Interrupts;

mod approver;
mod keys;
mod request;
mod stage;
mod summary;
mod tool_line;
mod turn;

#[cfg(test)]
mod tests;

use approver::TerminalApprover;
use keys::Keyboard;
use stage::Stage;
use turn::Drive;

/// How long the model may take over the explanation `?` asks for: the
/// limit of the `risk` command, whose question it is.
const EXPLANATION_DEADLINE: Duration = Duration::from_secs(90);

/// How the approver answers when it is not the user who does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Approvals {
    /// The command's `--yes`: what a tool asks about is approved without a
    /// prompt. A command the policy denies is never asked about and never
    /// approved, with or without it.
    pub yes: bool,
    /// What a request comes to when there is no terminal to ask on and
    /// `yes` was not given. It is declined either way.
    pub unattended: Unattended,
}

/// What follows a request nobody could be asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unattended {
    /// The model is told and goes on without it.
    Decline,
    /// The turn ends there. For a run that would otherwise spend its steps
    /// on being refused; [`Inline::stopped_by`] tells the caller why the
    /// turn came back cancelled.
    EndTurn,
}

/// How the front end itself ended a turn. The exit status of a command
/// that ends with its turn depends on which it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// Esc, or its alias Ctrl-X, while the turn ran: the turn is over and
    /// nothing else is.
    Escape,
    /// `q` at an approval prompt: no to the request and to the rest of the
    /// run, which is a declined confirmation (status 1).
    Quit,
    /// Ctrl-C where it arrives as a key and no signal handler hears of it,
    /// as at every approval prompt: an interruption like any other (status
    /// 130).
    Interrupt,
    /// A request there was nobody to ask about, under
    /// [`Unattended::EndTurn`].
    NobodyToAsk,
}

/// One per front end: its approver and the drawing of its turns share the
/// terminal, the spinner and the keyboard. It shows one turn at a time.
pub struct Inline {
    shared: Arc<Shared>,
}

struct Shared {
    term: Term,
    /// For the text of an error shown here and not through `report`.
    redactor: Redactor,
    approvals: Approvals,
    stage: Mutex<Stage>,
    keyboard: Keyboard,
    keys: Mutex<keys::Source>,
    /// The turn in progress, for an answer that ends it.
    turn: Mutex<Option<Running>>,
    /// What ended the turn in progress or, between turns, the last one.
    stopped: Mutex<Option<Stop>>,
    explainer: Mutex<Option<Arc<Explainer>>>,
    unanswered: AtomicUsize,
    /// For the terminal's modes, to be put back if the process is ended
    /// while a turn listens.
    interrupts: Interrupts,
}

struct Running {
    cancel: CancellationToken,
    /// How long the turn has stood still at approval prompts. That is the
    /// user's time, and the closing line gives the turn's.
    answering: Duration,
}

/// What it takes to have a model explain a command.
struct Explainer {
    client: Client,
    model: String,
    system: SystemInfo,
    interpreter: String,
}

// Nothing is left half-changed under these locks, so a panic elsewhere while
// one was held does not make what it guards unusable.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// Ends the turn in progress and keeps the reason. A turn that is
    /// already ending keeps the reason it has: what ended it came first.
    fn stop_turn(&self, why: Stop) {
        if let Some(running) = lock(&self.turn).as_ref()
            && !running.cancel.is_cancelled()
        {
            *lock(&self.stopped) = Some(why);
            running.cancel.cancel();
        }
    }
}

impl Inline {
    pub fn new(ctx: &Ctx, approvals: Approvals) -> Inline {
        Inline {
            shared: Arc::new(Shared {
                term: ctx.term.clone(),
                redactor: ctx.redactor.clone(),
                approvals,
                stage: Mutex::new(Stage::new(&ctx.term)),
                keyboard: Keyboard::default(),
                keys: Mutex::new(keys::Source::Off),
                turn: Mutex::new(None),
                stopped: Mutex::new(None),
                explainer: Mutex::new(None),
                unanswered: AtomicUsize::new(0),
                interrupts: ctx.interrupts.clone(),
            }),
        }
    }

    /// Also lets Esc cancel a running turn, by reading the keys of the
    /// process's terminal while one runs. Without it a turn is cancelled
    /// through its token alone, which is what Ctrl-C does.
    ///
    /// For the terminal the process was started on, never for a captured
    /// one: a `Term` gives no keys outside its prompts, so the keys are
    /// read from the terminal itself. What is typed while a turn runs is
    /// not shown; it is kept for [`take_typed`](Self::take_typed).
    ///
    /// Nothing is listened for unless the answer is drawn on a terminal.
    /// With stdout a pipe or a file the keys may be another program's, a
    /// pager's at the end of the pipeline; and a terminal that cannot
    /// redraw is asked its questions in its own line mode, which listening
    /// would take away.
    pub fn listening(self) -> Inline {
        if self.shared.term.out().caps().tty {
            *lock(&self.shared.keys) = keys::Source::Terminal;
        }
        self
    }

    /// The approver to build the conversation's `Setup` with.
    pub fn approver(&self) -> Arc<dyn Approver> {
        Arc::new(TerminalApprover::new(Arc::clone(&self.shared)))
    }

    /// Lets `?` at a command's prompt ask the model of this conversation
    /// what the command does. Nothing is sent to a model before that key is
    /// pressed; without this call the key is not offered.
    pub fn explain_with(&self, setup: &Setup) {
        *lock(&self.shared.explainer) = Some(Arc::new(Explainer {
            client: setup.client.clone().with_deadline(EXPLANATION_DEADLINE),
            model: setup.settings.model().to_owned(),
            system: setup.system.clone(),
            interpreter: setup.interpreter.name().to_owned(),
        }));
    }

    /// Sends `message` and shows the turn. Esc, where the front end is
    /// [`listening`](Self::listening), `q` or Ctrl-C at an approval prompt,
    /// and `cancel` end it as cancelled; what the model had said by then
    /// stays on screen, and [`stopped_by`](Self::stopped_by) says which of
    /// the keys it was.
    pub async fn send(
        &self,
        engine: &mut Engine,
        message: impl Into<Content>,
        cancel: &CancellationToken,
    ) -> TurnReport {
        let model = engine.settings().model().to_owned();
        let drive = Drive::Send(engine, message.into());
        turn::run(&self.shared, &model, drive, cancel).await
    }

    /// Has the agent write its plan, shown as it is written.
    pub async fn plan(&self, agent: &mut Agent, cancel: &CancellationToken) -> TurnReport {
        let model = agent.engine().settings().model().to_owned();
        turn::run(&self.shared, &model, Drive::Plan(agent), cancel).await
    }

    /// Runs the agent until it stops, shown as one turn.
    pub async fn run(&self, agent: &mut Agent, cancel: &CancellationToken) -> TurnReport {
        let model = agent.engine().settings().model().to_owned();
        turn::run(&self.shared, &model, Drive::Run(agent), cancel).await
    }

    /// How many requests were declined because there was no terminal to
    /// ask on, for a caller to say which of its options would have
    /// answered them.
    pub fn unanswered(&self) -> usize {
        self.shared.unanswered.load(Ordering::SeqCst)
    }

    /// How the front end ended the last turn. `None` for a turn that was
    /// not cancelled, and for one cancelled through the caller's own token.
    pub fn stopped_by(&self) -> Option<Stop> {
        *lock(&self.shared.stopped)
    }

    /// What the user typed while the last turn ran, to be put into the
    /// editor the next message is written in: a front end that is
    /// [`listening`](Self::listening) has read those keys, so the terminal
    /// no longer holds them. Line ends are kept inside the text and left
    /// off its end. What was typed before an approval prompt opened is not
    /// part of it: it would answer a question nobody had seen.
    pub fn take_typed(&self) -> String {
        self.shared.keyboard.take_typed()
    }
}
