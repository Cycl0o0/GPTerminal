//! One session: its facts, the file itself, or the conversation as markdown.

use std::process::ExitCode;

use gpterminal_core::session::{Session, SessionData, preview};
use gpterminal_core::system::one_line;
use gpterminal_core::{Clock, SessionStore};
use gpterminal_ui::Printer;
use gpterminal_ui::components::KeyValues;
use serde::de::IgnoredAny;

use gpterminal_ui::units::counted;

use super::list::state;
use crate::cli::sessions::ShowArgs;
use crate::context::Ctx;

/// The width the last message is cut to: the 120 of 3.x, in terminal
/// columns instead of bytes.
const LAST_MESSAGE_WIDTH: usize = 120;

/// `json` is `--json` given to `show` or before it, to `sessions` itself.
pub(super) fn run(
    ctx: &Ctx,
    store: &SessionStore,
    args: &ShowArgs,
    json: bool,
) -> anyhow::Result<ExitCode> {
    let out = ctx.term.out();
    if json {
        // The file itself, where 3.x printed what it had understood of it.
        let file = super::masked_file(ctx, store, &args.session)?;
        crate::json::print_document(&out, &file)?;
    } else if args.markdown {
        document(&out, &store.export_markdown(&args.session)?)?;
    } else {
        let session = store.load::<IgnoredAny>(&args.session)?;
        out.show(&facts(&session, &ctx.clock))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Prints a whole document, ending in one line break. It goes out as it is,
/// tabs included, because it is meant to be saved.
fn document(out: &Printer<'_>, text: &str) -> std::io::Result<()> {
    out.fragment(text.trim_end_matches(['\r', '\n']))?;
    out.fragment("\n")
}

/// What 3.x showed, plus everything it left out for an agent session.
fn facts(session: &Session<IgnoredAny>, clock: &Clock) -> KeyValues {
    let mut rows = KeyValues::new();
    rows.entry("name", session.name.clone())
        .entry("kind", session.kind().to_string())
        .entry(
            "updated",
            session
                .updated_at
                .map_or_else(|| "unknown".to_string(), |at| clock.local(at).rfc1123()),
        );
    match &session.data {
        SessionData::Chat(conversation) | SessionData::Code(conversation) => {
            rows.entry("messages", conversation.transcript.len().to_string());
            if let Some(last) = conversation.transcript.last() {
                rows.entry(
                    "last message",
                    format!(
                        "{}: {}",
                        last.role,
                        preview(&last.content, LAST_MESSAGE_WIDTH)
                    ),
                );
            }
        }
        SessionData::GptDo(run) => {
            rows.entry("status", state(run.completed))
                .entry("request", one_line(&run.request));
            run_facts(
                &mut rows,
                &run.cwd,
                run.auto_approve,
                run.messages.len(),
                &run.summary,
            );
        }
        SessionData::Agent(run) => {
            let steps = usize::try_from(run.step_count).unwrap_or(usize::MAX);
            rows.entry(
                "status",
                format!(
                    "{}, {}",
                    state(run.completed),
                    counted(steps, "step", "steps")
                ),
            )
            .entry("objective", one_line(&run.objective));
            run_facts(
                &mut rows,
                &run.cwd,
                run.auto_approve,
                run.messages.len(),
                &run.summary,
            );
        }
    }
    rows
}

/// The rows a gptdo and an agent run have in common.
fn run_facts(rows: &mut KeyValues, cwd: &str, auto_approve: bool, messages: usize, summary: &str) {
    rows.entry("working directory", cwd.to_string())
        .entry("auto-approve", if auto_approve { "yes" } else { "no" })
        .entry("messages", messages.to_string());
    let summary = one_line(summary);
    if !summary.is_empty() {
        rows.entry("summary", summary);
    }
}

#[cfg(test)]
mod tests {
    use gpterminal_core::Paths;
    use gpterminal_core::system::Timestamp;
    use gpterminal_ui::Capture;

    use super::*;

    fn shown(json: &str) -> String {
        let home = tempfile::tempdir().expect("tempdir");
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions directory");
        std::fs::write(sessions.join("one.json"), json).expect("write session");
        let clock = Clock::fixed(Timestamp::parse("2026-12-09T08:30:16Z").expect("timestamp"));
        let store = SessionStore::new(&Paths::at(home.path()), clock.clone());
        let session = store.load::<IgnoredAny>("one").expect("the session loads");
        let capture = Capture::plain();
        capture
            .term()
            .out()
            .show(&facts(&session, &clock))
            .expect("print");
        capture.out()
    }

    #[test]
    fn an_agent_session_shows_what_it_is_doing_and_how_far_it_got() {
        let shown = shown(
            r#"{"kind":"agent","name":"elsewhere","updated_at":"2026-12-01T10:00:00Z",
                "agent":{"objective":"audit the\ndependency tree","messages":[{"role":"user"},{"role":"assistant"}],
                         "cwd":"/work/app","auto_approve":true,"completed":false,"summary":"","step_count":3}}"#,
        );
        assert_eq!(
            shown,
            "name               one\n\
             kind               agent\n\
             updated            Tue, 01 Dec 2026 10:00:00 UTC\n\
             status             in progress, 3 steps\n\
             objective          audit the dependency tree\n\
             working directory  /work/app\n\
             auto-approve       yes\n\
             messages           2\n"
        );
    }

    #[test]
    fn a_conversation_shows_its_last_message_cut_between_characters() {
        let long = "é".repeat(200);
        let shown = shown(&format!(
            r#"{{"kind":"chat","name":"one","chat":{{"transcript":[
                 {{"role":"user","content":"hi","timestamp":"08:00"}},
                 {{"role":"assistant","content":"{long}","timestamp":"08:01"}}],"history":null}}}}"#
        ));
        let expected_last = format!("last message  assistant: {}...\n", "é".repeat(120));
        assert!(shown.contains("updated       unknown\n"), "{shown}");
        assert!(shown.contains("messages      2\n"), "{shown}");
        assert!(shown.ends_with(&expected_last), "{shown}");
    }

    #[test]
    fn a_finished_gptdo_run_shows_its_summary() {
        let shown = shown(
            r#"{"kind":"gptdo","name":"one","updated_at":"2026-12-01T10:00:00Z",
                "gptdo":{"request":"deploy staging","messages":null,"cwd":"/srv","auto_approve":false,
                         "completed":true,"summary":"deployed"}}"#,
        );
        assert!(shown.contains("status             completed\n"), "{shown}");
        assert!(
            shown.contains("request            deploy staging\n"),
            "{shown}"
        );
        assert!(shown.contains("auto-approve       no\n"), "{shown}");
        assert!(shown.ends_with("summary            deployed\n"), "{shown}");
    }
}
