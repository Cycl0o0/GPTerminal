//! `gpterminal resume`: takes up a saved session as what it is (a chat, a
//! code session, an agent run, a gptdo run), or prints it with `--export`.
//! Without a name, on a terminal, the sessions are offered in a list.

use std::process::ExitCode;

use gpterminal_agent::engine::Mode;
use gpterminal_ai::Message;
use gpterminal_core::session::{Session, SessionEntry, SessionKind, SessionSummary, preview};
use gpterminal_core::system::one_line;
use gpterminal_core::{Clock, Failure, SessionStore};
use gpterminal_ui::components::{Select, Status};

use super::chat::interactive::{Opening, Start, converse};
use crate::cli::resume::ResumeArgs;
use crate::context::Ctx;

/// The width of what the list shows of a session's last words.
const DETAIL_WIDTH: usize = 60;

pub async fn run(ctx: &Ctx, args: &ResumeArgs) -> anyhow::Result<ExitCode> {
    let sessions = SessionStore::new(&ctx.paths, ctx.clock.clone());
    let name = match &args.session {
        Some(name) => name.clone(),
        None => match pick(ctx, &sessions).await? {
            Some(name) => name,
            None => return Ok(ExitCode::SUCCESS),
        },
    };
    if args.export {
        return export(ctx, &sessions, &name);
    }
    let session: Session<Message> = sessions.load(&name)?;
    match session.kind() {
        SessionKind::Chat | SessionKind::Code => {
            let (mode, usage_name) = match session.kind() {
                SessionKind::Chat => (Mode::Chat, "chat"),
                _ => (Mode::Code, "code"),
            };
            // Attributed to what is continued, as when it was started.
            ctx.usage.set_command(usage_name);
            converse(
                ctx,
                Opening {
                    mode,
                    settings: ctx.settings.clone(),
                    start: Start::Saved(Box::new(session)),
                    inline: false,
                },
            )
            .await
        }
        SessionKind::Agent => super::agent::resume(ctx, session).await,
        SessionKind::GptDo => super::gptdo::resume(ctx, session).await,
    }
}

/// Prints the session file as `sessions show --json` does.
fn export(ctx: &Ctx, sessions: &SessionStore, name: &str) -> anyhow::Result<ExitCode> {
    let masked = super::sessions::masked_file(ctx, sessions, name)?;
    crate::json::print_document(&ctx.term.out(), &masked)?;
    Ok(ExitCode::SUCCESS)
}

/// Offers the saved sessions, newest first, and returns the one picked.
/// `None` when there was nothing to pick from and that has been said.
async fn pick(ctx: &Ctx, sessions: &SessionStore) -> anyhow::Result<Option<String>> {
    if !ctx.term.is_interactive() {
        return Err(Failure::usage("name the session to continue")
            .with_hint("`gpterminal sessions` lists them")
            .into());
    }
    let listing = sessions.list()?;
    let err = ctx.term.err();
    for file in &listing.unreadable {
        err.show(&Status::caution(format!(
            "skipping {}: {}",
            file.file_name, file.reason
        )))?;
    }
    if listing.entries.is_empty() {
        err.show(&Status::info(
            "there are no saved sessions; `--session <name>` on chat, code, agent or gptdo \
             saves one",
        ))?;
        return Ok(None);
    }
    let mut list = Select::new("Continue which session?");
    for entry in &listing.entries {
        list = list.item(entry.name.clone(), detail(entry, &ctx.clock));
    }
    let term = ctx.term.clone();
    let picked = tokio::task::spawn_blocking(move || list.pick(&term)).await??;
    Ok(listing.entries.get(picked).map(|entry| entry.name.clone()))
}

/// What the list says of a session beside its name.
fn detail(entry: &SessionEntry, clock: &Clock) -> String {
    let when = entry
        .updated_at
        .map(|at| clock.local(at).date_and_clock())
        .unwrap_or_else(|| "unknown date".to_owned());
    let state = |completed: bool| if completed { "done" } else { "in progress" };
    let what = match &entry.summary {
        SessionSummary::Conversation { messages, last } => {
            let counted = if *messages == 1 {
                "1 message".to_owned()
            } else {
                format!("{messages} messages")
            };
            match last {
                Some(last) => format!("{counted} · {}", preview(&last.content, DETAIL_WIDTH)),
                None => counted,
            }
        }
        SessionSummary::GptDo {
            request, completed, ..
        } => format!(
            "{} · {}",
            state(*completed),
            preview(&one_line(request), DETAIL_WIDTH)
        ),
        SessionSummary::Agent {
            objective,
            completed,
            step_count,
            ..
        } => format!(
            "{}, {} · {}",
            state(*completed),
            super::agent::steps(*step_count),
            preview(&one_line(objective), DETAIL_WIDTH)
        ),
    };
    format!("{} · {when} · {what}", entry.kind)
}

#[cfg(test)]
mod tests {
    use gpterminal_core::Paths;
    use gpterminal_core::system::Timestamp;

    use super::*;

    #[test]
    fn the_list_says_what_each_kind_of_session_is_doing() {
        let home = tempfile::tempdir().expect("tempdir");
        let dir = home.path().join("sessions");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.join("talk.json"),
            r#"{"kind":"chat","name":"talk","updated_at":"2026-12-01T10:00:00Z",
                "chat":{"transcript":[{"role":"user","content":"hi","timestamp":"10:00"},
                                      {"role":"assistant","content":"Hello\nthere.","timestamp":"10:00"}],
                        "history":[]}}"#,
        )
        .expect("write");
        std::fs::write(
            dir.join("fix.json"),
            r#"{"kind":"agent","name":"fix","updated_at":"2026-12-02T10:00:00Z",
                "agent":{"objective":"fix the\nbuild","messages":[],"cwd":"/w","auto_approve":false,
                         "completed":false,"summary":"","step_count":3}}"#,
        )
        .expect("write");
        std::fs::write(
            dir.join("quick.json"),
            r#"{"kind":"agent","name":"quick","updated_at":"2026-11-30T10:00:00Z",
                "agent":{"objective":"say hi","messages":[],"cwd":"/w","auto_approve":false,
                         "completed":true,"summary":"Hi.","step_count":1}}"#,
        )
        .expect("write");
        let clock = Clock::fixed(Timestamp::parse("2026-12-09T08:00:00Z").expect("timestamp"));
        let store = SessionStore::new(&Paths::at(home.path()), clock.clone());
        let listing = store.list().expect("list");

        let shown: Vec<String> = listing
            .entries
            .iter()
            .map(|entry| detail(entry, &clock))
            .collect();
        assert_eq!(listing.entries[0].name, "fix", "newest first");
        assert!(
            shown[0].starts_with("agent · ")
                && shown[0].ends_with(" · in progress, 3 steps · fix the build"),
            "{}",
            shown[0]
        );
        assert!(
            shown[1].starts_with("chat · ") && shown[1].ends_with(" · 2 messages · Hello there."),
            "{}",
            shown[1]
        );
        assert!(
            shown[2].ends_with(" · done, 1 step · say hi"),
            "{}",
            shown[2]
        );
    }
}
