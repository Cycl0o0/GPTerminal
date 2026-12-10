//! Builtins the shell adds to the engine's own.

use crate::engine::{BuiltinCall, HostBuiltin, INTERRUPTED};
use crate::interactive::interrupt::Interrupt;
use crate::interactive::terminal::WindowSize;

/// The interruption point of an interactive session. The engine runs it
/// before every simple command (it is the DEBUG trap). When the line must
/// stop it wakes the loop and never returns, which parks the run at a point
/// where the loop can drop it.
///
/// A DEBUG trap of the user's own arrives as its one argument and is run
/// from here.
pub(crate) struct Tick;

#[derive(Clone)]
pub(crate) struct TickState {
    pub interrupt: Interrupt,
    pub window: WindowSize,
    /// Which shell the tick finds itself in. Unlike the rest of the state
    /// this is not shared: every copy of the shell has its own.
    pub place: Place,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Place {
    /// The shell itself, or a copy the tick has not run in yet.
    #[default]
    Session,
    /// A copy that runs part of the line: a pipeline stage, `( )`, `$( )`.
    Part,
    /// A copy that runs a `&` job. Ctrl-C is not meant for it.
    Job,
}

impl HostBuiltin for Tick {
    const NAME: &'static str = "__gptsh_tick";
    const SYNOPSIS: &'static str = "[command]";
    const SUMMARY: &'static str =
        "Lets Ctrl-C stop the line that is running. Run by the shell itself.";
    type State = TickState;

    async fn run(mut state: TickState, mut call: BuiltinCall<'_>) -> u8 {
        if state.place == Place::Session && call.in_subshell() {
            // The engine stops the copy that runs a job from taking the
            // terminal back; that is how the copy is known.
            state.place = if call.reclaims_terminal() {
                Place::Part
            } else {
                Place::Job
            };
            call.set_state::<Tick>(state.clone());
        }
        // The engine runs the tick as a command, and after a command it
        // makes the shell the terminal's foreground group again. In a
        // pipeline that takes the terminal from the stages already running.
        // A copy of the shell that reads a pipe starts nothing that takes
        // the terminal, so it has nothing to take back.
        if state.place == Place::Part && call.reclaims_terminal() && !call.stdin_is_terminal() {
            call.stop_reclaiming_terminal();
        }

        if state.place != Place::Job {
            // SIGWINCH goes to the terminal's foreground process group, so
            // while a command has the terminal the shell is not told about
            // a resize. Asking here keeps COLUMNS and LINES right for the
            // next command.
            state
                .window
                .refresh(|name, value| call.set_var(name, value));

            // The command before this one died of SIGINT: the user pressed
            // Ctrl-C while it had the terminal, and means the whole line.
            // `PIPESTATUS` tells that 130 from one this tick has seen
            // before: the tick itself leaves a 0 there (see
            // `Engine::begin_line`).
            if call.last_status() == INTERRUPTED && call.pipeline_statuses().contains(&INTERRUPTED)
            {
                state.interrupt.request();
            }
            if state.interrupt.is_requested() {
                state.interrupt.request();
                std::future::pending::<()>().await;
            }
        }

        if let [handler] = call.args() {
            let handler = handler.clone();
            call.run(&handler).await;
        }
        // Success, whatever `$?` is: a failing status would fire the ERR
        // trap for a command the user never ran. The engine puts `$?` back
        // after a trap handler.
        0
    }
}
