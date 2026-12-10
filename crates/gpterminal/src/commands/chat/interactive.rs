//! An interactive conversation of chat or code, also when `resume` takes
//! one up: which front end runs it, what conversation it
//! starts with, and running it to its end.
//!
//! Chat and code share one conversation UI and one inline REPL; they
//! differ in their kind (system prompt, project context, session kind,
//! input history) and in that an unnamed chat is kept and continued
//! where an unnamed code session is not.

use std::io::BufReader;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use gpterminal_agent::engine::{Engine, Mode, ResumeError, Setup};
use gpterminal_ai::Message;
use gpterminal_core::session::{Session, SessionData, SessionKind, TranscriptMessage};
use gpterminal_core::settings::TuiMode;
use gpterminal_core::{Failure, SessionStore, Settings};
use gpterminal_tui::conversation::{Explainer, KeepUnnamed, Launch, Link};
use gpterminal_ui::components::Status;

use super::kept::{self, Kept};
use crate::context::Ctx;
use crate::conversation::{Options, Services};
use crate::inline::{Approvals, Inline, Unattended};
use crate::repl::{Piped, Repl, Terminal};

/// What an interactive conversation is asked to be.
pub(in crate::commands) struct Opening {
    /// [`Mode::Chat`] or [`Mode::Code`].
    pub mode: Mode,
    /// The invocation's settings with the command's own flags applied.
    pub settings: Settings,
    pub start: Start,
    /// `--inline`: the REPL even where the full-screen UI could run.
    pub inline: bool,
}

/// The conversation it starts with.
pub(in crate::commands) enum Start {
    /// `--session <name>`: the saved session of that name, or a new one
    /// saved under it. Without a name, a new conversation; for chat the
    /// last unnamed one, continued.
    Named(Option<String>),
    /// A session `resume` has read.
    Saved(Box<Session<Message>>),
}

/// Where the engine's conversation comes from, settled before anything
/// is started.
enum Source {
    New {
        name: Option<String>,
    },
    Saved(Box<Session<Message>>),
    /// The last unnamed chat, of which only what was shown is kept.
    Continued(Vec<TranscriptMessage>),
}

impl Source {
    fn engine(self, mode: Mode, setup: Setup) -> Result<Engine, ResumeError> {
        match self {
            Source::New { name } => {
                let mut engine = Engine::new(mode, setup);
                if let Some(name) = name {
                    engine.name_session(&name);
                }
                Ok(engine)
            }
            Source::Saved(session) => Engine::resume(*session, setup),
            Source::Continued(transcript) => Ok(Engine::with_transcript(mode, transcript, setup)),
        }
    }
}

/// Which front end serves the conversation: the full-screen
/// UI unless `--inline` or `tui: off` asks for the REPL, or the terminals
/// cannot hold it. Both standard input and output have to be terminals:
/// piped input is read by the REPL, one message a line, where 3.x's
/// full-screen UI under `tui: on` left it unread. `auto` also wants a
/// terminal that can redraw on standard error, which `on` leaves to the
/// UI.
fn full_screen(ctx: &Ctx, inline: bool) -> bool {
    let terminals = ctx.term.out().caps().tty && ctx.term.stdin_is_terminal();
    match ctx.settings.tui() {
        _ if inline => false,
        TuiMode::Off => false,
        TuiMode::On => terminals,
        TuiMode::Auto => terminals && ctx.term.is_interactive(),
    }
}

/// Whether the REPL reads its lines with the line editor. It draws on
/// standard error; where that cannot redraw, the terminal's own line mode
/// reads them.
fn line_editor(ctx: &Ctx) -> bool {
    ctx.term.stdin_is_terminal() && ctx.term.is_interactive()
}

/// Runs the conversation until the user leaves it.
pub(in crate::commands) async fn converse(ctx: &Ctx, opening: Opening) -> anyhow::Result<ExitCode> {
    let Opening {
        mode,
        settings,
        start,
        inline,
    } = opening;
    let (kind, input_history) = match mode {
        Mode::Chat => (SessionKind::Chat, ctx.paths.chat_input_history_file()),
        _ => (SessionKind::Code, ctx.paths.code_input_history_file()),
    };
    // A chat reads its messages from the keyboard; `chat` sends piped
    // input as one question, and only `resume` gets here without one.
    if kind == SessionKind::Chat && !ctx.term.stdin_is_terminal() {
        let hint = match &start {
            Start::Saved(session) => format!(
                "`gpterminal chat --session {} \"message\"` sends it one message",
                session.name
            ),
            Start::Named(_) => "`gpterminal chat \"question\"` asks one question".to_owned(),
        };
        return Err(
            Failure::new("continuing a chat needs a terminal to type in")
                .with_hint(hint)
                .into(),
        );
    }
    let full_screen = full_screen(ctx, inline);
    let sessions = SessionStore::new(&ctx.paths, ctx.clock.clone());
    let (source, opening_notice) = match start {
        Start::Saved(session) => {
            let notice = continuing(&session);
            (Source::Saved(session), Some(notice))
        }
        Start::Named(Some(name)) => match sessions.open::<Message>(&name, kind)? {
            Some(session) => {
                let notice = continuing(&session);
                (Source::Saved(Box::new(session)), Some(notice))
            }
            None => (Source::New { name: Some(name) }, None),
        },
        Start::Named(None) if kind == SessionKind::Chat => {
            match kept::read(&ctx.paths.chat_transcript_file()) {
                Kept::Conversation(transcript) => {
                    // The terminal's line mode has no keys of its own.
                    let new_one = if full_screen || line_editor(ctx) {
                        "ctrl+n for a new one"
                    } else {
                        "/clear for a new one"
                    };
                    let notice = format!("continuing last chat {} {new_one}", dot(ctx));
                    (Source::Continued(transcript), Some(notice))
                }
                Kept::Nothing => (Source::New { name: None }, None),
                Kept::Unreadable(reason) => {
                    ctx.term.err().show(&Status::caution(format!(
                        "the last chat cannot be read ({reason}); a new one takes its place in {}",
                        ctx.paths.chat_transcript_file().display()
                    )))?;
                    (Source::New { name: None }, None)
                }
            }
        }
        Start::Named(None) => (Source::New { name: None }, None),
    };
    let work_dir = std::env::current_dir().map_err(|error| {
        Failure::new("cannot tell which directory the program was started in").with_source(error)
    })?;
    let mut options = Options::new(mode.clone(), &settings);
    options.work_dir = Some(work_dir.clone());
    let keep_unnamed =
        (kind == SessionKind::Chat).then(|| kept::keeper(ctx.paths.chat_transcript_file()));
    let conversation = Conversation {
        mode,
        options,
        source,
        opening_notice,
        work_dir,
        input_history,
        sessions,
        keep_unnamed,
    };
    if full_screen {
        conversation.full_screen(ctx).await
    } else {
        conversation.inline(ctx).await
    }
}

/// What both front ends are given.
struct Conversation {
    mode: Mode,
    options: Options,
    source: Source,
    opening_notice: Option<String>,
    work_dir: PathBuf,
    input_history: PathBuf,
    sessions: SessionStore,
    keep_unnamed: Option<KeepUnnamed>,
}

impl Conversation {
    async fn full_screen(self, ctx: &Ctx) -> anyhow::Result<ExitCode> {
        let link = Link::new();
        let services = Arc::new(Services::new(ctx, link.notices()));
        let ended = async {
            let setup = services.setup(ctx, self.options, link.approver()).await?;
            let explainer = Explainer {
                client: setup.client.clone(),
                system: setup.system.clone(),
                interpreter: setup.interpreter.name().to_owned(),
            };
            let engine = self.source.engine(self.mode, setup)?;
            let listed = Arc::clone(&services);
            let launch = Launch {
                engine,
                link,
                term: ctx.term.clone(),
                sessions: self.sessions,
                input_history: self.input_history,
                mcp_servers: Box::new(move || listed.mcp_servers()),
                opening_notice: self.opening_notice,
                first_message: None,
                work_dir: self.work_dir,
                clock: ctx.clock.clone(),
                stop: ctx.interrupts.token(),
                explainer: Some(explainer),
                keep_unnamed: self.keep_unnamed,
            };
            Ok::<_, anyhow::Error>(gpterminal_tui::conversation::run(launch).await?)
        }
        .await;
        services.shutdown().await;
        let ending = ended?;
        if let Some(failure) = ending.unsaved {
            return Err(failure.into());
        }
        // The process then ends with the status of the signal itself.
        if ending.stopped_by_signal {
            return Err(Failure::interrupted().into());
        }
        Ok(ExitCode::SUCCESS)
    }

    async fn inline(self, ctx: &Ctx) -> anyhow::Result<ExitCode> {
        let inline = Inline::new(
            ctx,
            Approvals {
                yes: false,
                unattended: Unattended::Decline,
            },
        )
        .listening();
        let services = Services::new(ctx, notices(ctx));
        let ended = async {
            let setup = services.setup(ctx, self.options, inline.approver()).await?;
            inline.explain_with(&setup);
            let models = setup.client.clone();
            let engine = self.source.engine(self.mode.clone(), setup)?;
            let repl = Repl::new(
                ctx,
                &inline,
                &services,
                engine,
                models,
                self.work_dir.clone(),
                self.keep_unnamed,
            );
            let stop = ctx.interrupts.token();
            let mode = self.mode.as_str();
            if line_editor(ctx) {
                let mut lines =
                    Terminal::open(&ctx.term, mode, &self.input_history, &self.work_dir, stop)
                        .map_err(|error| {
                            Failure::new("cannot start the line editor").with_source(error)
                        })?;
                return repl.run(&mut lines, self.opening_notice, true).await;
            }
            let mut lines = Piped::new(BufReader::new(std::io::stdin()), stop);
            if ctx.term.stdin_is_terminal() {
                let prompt = format!("{mode} {} ", ctx.term.err().glyphs().prompt);
                lines = lines.prompting(&ctx.term, prompt, &ctx.interrupts, &self.input_history);
            }
            repl.run(&mut lines, self.opening_notice, false).await
        }
        .await;
        services.shutdown().await;
        ended
    }
}

/// What the conversation says about a saved session it takes up. A session
/// that kept no transcript (3.x's serve wrote none) is not counted as
/// empty: its history goes on all the same.
fn continuing(session: &Session<Message>) -> String {
    let shown = match &session.data {
        SessionData::Chat(conversation) | SessionData::Code(conversation) => {
            conversation.transcript.len()
        }
        SessionData::GptDo(_) | SessionData::Agent(_) => 0,
    };
    match shown {
        0 => format!("continuing session {}", session.name),
        1 => format!("continuing session {} (1 message)", session.name),
        _ => format!("continuing session {} ({shown} messages)", session.name),
    }
}

/// The separator of a status line's parts, in the terminal's glyphs.
fn dot(ctx: &Ctx) -> &'static str {
    ctx.term.err().glyphs().info
}

/// Shows what the conversation's services have to say (an MCP server that
/// did not start, a memory file that cannot be read) as a caution line
/// beside the conversation.
pub(in crate::commands) fn notices(ctx: &Ctx) -> impl Fn(&str) + Send + Sync + 'static {
    let term = ctx.term.clone();
    move |line: &str| {
        let _ = term.err().show(&Status::caution(line));
    }
}
