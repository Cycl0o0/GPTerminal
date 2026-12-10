//! `gpterminal chat`: one question answered, or a conversation.
//!
//! With a prompt, or with standard input that is not a terminal, the
//! question is answered once: the answer on standard output, what happened
//! on the way on standard error, and approvals asked on the controlling
//! terminal. Otherwise the conversation opens, in the
//! full-screen UI or the inline REPL, and goes on with the last unnamed
//! chat when no session is named, as 3.3 did.

use std::process::ExitCode;

use gpterminal_agent::engine::{Engine, Mode};
use gpterminal_ai::Message;
use gpterminal_core::session::SessionKind;
use gpterminal_core::{Failure, SessionStore, Settings};
use gpterminal_tui::slash::REMOTE_AGENT;
use gpterminal_ui::components::Status;

use crate::cli::chat::ChatArgs;
use crate::context::Ctx;
use crate::conversation::{Options, Services};
use crate::inline::{Approvals, Inline, Unattended};
use crate::report;

pub(in crate::commands) mod interactive;
mod kept;
pub(in crate::commands) mod one_shot;

use interactive::{Opening, Start, converse};

pub async fn run(ctx: &Ctx, args: &ChatArgs) -> anyhow::Result<ExitCode> {
    let settings = match args.approval {
        Some(mode) => ctx.settings.with_approval_mode(mode),
        None => ctx.settings.clone(),
    };
    let prompt = args.prompt();
    if !prompt.trim().is_empty() || !ctx.term.stdin_is_terminal() {
        return ask_once(ctx, settings, args, &prompt).await;
    }
    if args.yes {
        ctx.term.err().show(&Status::caution(
            "`--yes` answers for a question asked once (`gpterminal chat --yes \"...\"`); \
             this conversation asks you",
        ))?;
    }
    converse(
        ctx,
        Opening {
            mode: Mode::Chat,
            settings,
            start: Start::Named(args.session.clone()),
            inline: args.inline,
        },
    )
    .await
}

/// Answers one question: the prompt, with what was piped in as material.
async fn ask_once(
    ctx: &Ctx,
    settings: Settings,
    args: &ChatArgs,
    prompt: &str,
) -> anyhow::Result<ExitCode> {
    let piped = super::read::input::piped(ctx).await?;
    let Some(message) = one_shot::message(prompt, piped.as_deref()) else {
        return Err(Failure::usage(
            "nothing to ask: no prompt was given and standard input held nothing",
        )
        .with_hint(
            "`gpterminal chat \"question\"` asks once; `gpterminal chat` on a terminal opens \
             the conversation",
        )
        .into());
    };
    // Settled before anything is started: a name that belongs to a session
    // of another kind is refused, never replaced.
    let sessions = SessionStore::new(&ctx.paths, ctx.clock.clone());
    let saved = match &args.session {
        Some(name) => sessions.open::<Message>(name, SessionKind::Chat)?,
        None => None,
    };
    let inline = Inline::new(
        ctx,
        Approvals {
            yes: args.yes,
            unattended: Unattended::Decline,
        },
    )
    .listening();
    let services = Services::new(ctx, interactive::notices(ctx));
    let asked = async {
        let setup = services
            .setup(ctx, Options::new(Mode::Chat, &settings), inline.approver())
            .await?;
        inline.explain_with(&setup);
        let mut engine = match saved {
            Some(session) => Engine::resume(session, setup)?,
            None => {
                let mut engine = Engine::new(Mode::Chat, setup);
                if let Some(name) = &args.session {
                    engine.name_session(name);
                }
                engine
            }
        };
        if engine.runs_own_tools() {
            ctx.term.err().show(&Status::caution(REMOTE_AGENT))?;
        }
        let report = inline
            .send(&mut engine, message, &ctx.interrupts.token())
            .await;
        // A turn that stored nothing left the conversation as it was.
        let saved = match engine.session_name() {
            Some(_) if report.stored => engine.save(&sessions).map_err(Failure::from),
            _ => Ok(()),
        };
        Ok::<_, anyhow::Error>((report, saved))
    }
    .await;
    services.shutdown().await;
    let (report, saved) = asked?;
    one_shot::report_unanswered(
        ctx,
        &inline,
        "`--yes` approves what the safety policy does not block",
    )?;
    let status = one_shot::status(&inline, report);
    match (status, saved) {
        (status, Ok(())) => status,
        (Ok(_), Err(unsaved)) => Err(unsaved.into()),
        // The turn's own failure is the error; that the session could not
        // be saved either is said on the way.
        (status, Err(unsaved)) => {
            report::print(&ctx.term, &ctx.redactor, &unsaved);
            status
        }
    }
}
