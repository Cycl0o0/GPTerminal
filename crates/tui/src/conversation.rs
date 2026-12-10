//! The full-screen conversation UI for chat and code.
//!
//! A command builds the conversation and hands it over in three steps:
//!
//! 1. [`Link::new`] gives what the conversation's services need from the UI
//!    before it exists: an approver and a sink for notices.
//! 2. The command builds the engine with them.
//! 3. [`run`] takes the screen until the user leaves, and gives the engine
//!    back.
//!
//! The UI holds no conversation logic. It sends what the user types to the
//! engine, draws the events of the turn, shows the tools' questions as
//! cards and carries out the slash commands of the agent crate's catalog.
//! What the screen shows is one value, `state::State`, changed by one
//! function; `view` draws it and `runtime` does what it asks for.

use std::io::{self, Write as _};
use std::path::PathBuf;
use std::time::Duration;

use crossterm::event::{Event as TerminalEvent, EventStream, MouseEventKind};
use futures_util::StreamExt as _;
use gpterminal_agent::engine::Engine;
use gpterminal_agent::mcp::ServerStatus;
use gpterminal_ai::Client;
use gpterminal_core::system::Clock;
use gpterminal_core::{Failure, SessionStore, SystemInfo};
use gpterminal_ui::Term;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::screen::{self, Screen, Stream};

mod card;
mod commands;
mod editor;
mod link;
mod menu;
mod runtime;
mod state;
#[cfg(test)]
mod tests;
mod transcript;
mod view;

pub use link::Link;

use runtime::App;
use state::{Msg, SPINNER_FRAME, WHEEL_ROWS};

/// How many things from the conversation's side are applied before the
/// screen is drawn again and the keyboard read. A command that prints fast
/// sends its output in bursts, and drawing each piece would fall behind
/// them.
const BURST: usize = 256;

/// How long a turn is given to stop after the user asked to leave. Past
/// that the UI leaves without the conversation.
const QUIT_PATIENCE: Duration = Duration::from_secs(10);

/// How long a turn is given to stop after a signal. The process is ended
/// from outside a little later, so this is all the time there is to save.
const STOP_PATIENCE: Duration = Duration::from_secs(3);

/// What the UI asks the provider with beside the conversation. `?` on a
/// command card asks what the command does and how risky it is; the answer
/// is advice, and the policy's verdict on the card is what decides.
/// `/model <id>` asks for the provider's models, to refuse an id that is
/// not one of them.
pub struct Explainer {
    pub client: Client,
    pub system: SystemInfo,
    /// The name of the interpreter that runs the model's commands.
    pub interpreter: String,
}

/// Everything the UI is started with.
pub struct Launch {
    pub engine: Engine,
    pub link: Link,
    pub term: Term,
    pub sessions: SessionStore,
    /// The file that holds the input history of this kind of conversation.
    pub input_history: PathBuf,
    /// Answers `/mcp`.
    pub mcp_servers: Box<dyn Fn() -> Vec<ServerStatus> + Send + Sync>,
    /// A line to show above the first prompt, such as the note that the
    /// last unnamed chat is being continued.
    pub opening_notice: Option<String>,
    /// A message to send as soon as the UI is up.
    pub first_message: Option<String>,
    /// The conversation's directory: where `/diff`, `/status` and `/add`
    /// look, and what `@` completes paths of.
    pub work_dir: PathBuf,
    /// Dates the name of a session saved without one.
    pub clock: Clock,
    /// Cancelled when the process is told to stop (SIGTERM) or its terminal
    /// went away (SIGHUP). The UI then gives the terminal back, saves a
    /// named session and returns.
    pub stop: CancellationToken,
    /// `None` leaves `?` off the command cards and `/model <id>` unchecked.
    pub explainer: Option<Explainer>,
    /// Keeps a conversation that has no session name, as 3.x kept the last
    /// unnamed chat: called after every turn that changed it, when it is
    /// started afresh and when the UI ends, also on failure. `None` for a
    /// conversation that is only ever kept under a name.
    pub keep_unnamed: Option<KeepUnnamed>,
}

/// Writes an unnamed conversation where its command keeps it.
pub type KeepUnnamed = Box<dyn FnMut(&Engine) -> Result<(), Failure> + Send>;

/// How the UI was left.
pub struct Ending {
    /// The conversation, for whatever the command still has to save.
    pub engine: Engine,
    /// The name the conversation was last saved under.
    pub saved_as: Option<String>,
    /// The terminal went away (SIGHUP) or the process was told to stop
    /// (SIGTERM) while the UI was up.
    pub stopped_by_signal: bool,
    /// Why the conversation in `engine` is not on disk although it is one
    /// that is kept, under its session name or by `Launch::keep_unnamed`:
    /// the last attempt to write it failed.
    pub unsaved: Option<Failure>,
}

/// Runs the UI until the user leaves it. The terminal is restored before
/// this returns, also on failure.
pub async fn run(launch: Launch) -> Result<Ending, Failure> {
    if !launch.term.out().caps().tty {
        return Err(
            Failure::new("the full-screen interface needs a terminal on standard output")
                .with_hint("`--inline` runs the conversation without it"),
        );
    }
    let stop = launch.stop.clone();
    let mouse = launch.engine.settings().mouse();
    let size = crossterm::terminal::size().map_err(terminal_failure)?;
    let mut app = App::new(launch, size, Box::new(write_to_terminal))?;
    // Nothing runs before the screen is there: a turn started for a UI
    // that then fails to come up would go on with nobody to stop it.
    let mut screen = Screen::enter(Stream::Stdout, mouse).map_err(terminal_failure)?;
    app.begin();
    let outcome = event_loop(&mut app, &mut screen, &stop).await;
    drop(screen);
    let stopped_by_signal = match outcome {
        Ok(stopped_by_signal) => stopped_by_signal,
        Err(failure) => {
            // The screen is gone; what can still be done is to stop the
            // turn and write the conversation where it is kept.
            wind_down(&mut app, STOP_PATIENCE).await;
            let _ = app.finish(false).await;
            return Err(failure);
        }
    };
    if stopped_by_signal {
        wind_down(&mut app, STOP_PATIENCE).await;
    }
    app.finish(stopped_by_signal).await
}

/// Draws and reacts until the user leaves. Returns whether a signal ended
/// it.
async fn event_loop(
    app: &mut App,
    screen: &mut Screen,
    stop: &CancellationToken,
) -> Result<bool, Failure> {
    let mut terminal_events = EventStream::new();
    let mut ticker = tokio::time::interval(SPINNER_FRAME);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut give_up_at = None;
    let mut input_ended = false;
    loop {
        if app.has_left() {
            return Ok(false);
        }
        // A panic anywhere in the program gives the terminal back at once,
        // so that its message can be read. There is no screen to go on
        // with then.
        if !screen::is_taken() {
            return Err(Failure::new(
                "the interface stopped because a part of the program failed",
            ));
        }
        screen
            .draw(|frame| view::draw(frame, &app.state))
            .map_err(terminal_failure)?;
        if app.is_leaving() && give_up_at.is_none() {
            give_up_at = Some(Instant::now() + QUIT_PATIENCE);
        }
        let patience = async {
            match give_up_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        // Keys come before the conversation's side: a command that prints
        // without pause must not keep Esc from being read.
        tokio::select! {
            biased;
            () = stop.cancelled() => return Ok(true),
            () = patience => {
                app.abandon_job();
                return Ok(false);
            }
            event = terminal_events.next(), if !input_ended => match event {
                Some(Ok(event)) => on_terminal_event(app, event),
                Some(Err(error)) => return Err(terminal_failure(error)),
                // Nobody is there any more.
                None => {
                    input_ended = true;
                    app.leave();
                }
            },
            incoming = app.incoming() => app.handle_burst(incoming, BURST),
            _ = ticker.tick(), if app.state.is_animating() => app.dispatch(Msg::Tick),
        }
    }
}

fn on_terminal_event(app: &mut App, event: TerminalEvent) {
    match event {
        TerminalEvent::Key(key) => app.dispatch(Msg::Key(key)),
        TerminalEvent::Paste(text) => app.dispatch(Msg::Paste(text)),
        TerminalEvent::Resize(width, height) => app.dispatch(Msg::Resize(width, height)),
        TerminalEvent::Mouse(mouse) => match mouse.kind {
            MouseEventKind::ScrollUp => app.dispatch(Msg::Wheel(-WHEEL_ROWS)),
            MouseEventKind::ScrollDown => app.dispatch(Msg::Wheel(WHEEL_ROWS)),
            _ => {}
        },
        TerminalEvent::FocusGained | TerminalEvent::FocusLost => {}
    }
}

/// Stops the running job and takes what it still sends, for at most
/// `patience`.
async fn wind_down(app: &mut App, patience: Duration) {
    app.leave();
    let deadline = tokio::time::sleep(patience);
    tokio::pin!(deadline);
    while !app.has_left() {
        tokio::select! {
            incoming = app.incoming() => app.handle(incoming),
            () = &mut deadline => {
                app.abandon_job();
                return;
            }
        }
    }
}

fn write_to_terminal(bytes: &[u8]) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(bytes)?;
    out.flush()
}

fn terminal_failure(error: io::Error) -> Failure {
    Failure::new(format!("the terminal could not be used: {error}"))
}
