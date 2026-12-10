//! `gpterminal eval`: the command-safety policy against its regression
//! suite, or against a fixture of the user's own.
//!
//! Nothing is executed and no model is asked. The suite, the report and its
//! two renderings belong to `gpterminal-exec`; the exit status is the one
//! scripts have relied on since 3.x: 0 when every case passed, 1 when one
//! did not, 2 when the fixture cannot be used.

use std::path::Path;
use std::process::ExitCode;

use gpterminal_core::error::exit;
use gpterminal_core::{Failure, Redactor};
use gpterminal_exec::eval::{self, Case, Report};

use crate::cli::eval::EvalArgs;
use crate::context::Ctx;
use crate::json;

pub async fn run(ctx: &Ctx, args: &EvalArgs) -> anyhow::Result<ExitCode> {
    let cases = match &args.fixture {
        Some(path) => fixture(path)?,
        None => eval::builtin_cases(),
    };
    let report = eval::run(&cases);
    let out = ctx.term.out();
    if args.json {
        json::print_document(&out, &masked(&report, &ctx.redactor).to_json())?;
    } else {
        out.text(report.to_text())?;
    }
    Ok(ExitCode::from(if report.ok {
        exit::SUCCESS
    } else {
        exit::FAILURE
    }))
}

/// The cases of a fixture file. `/dev/stdin` works as a path, as it did in
/// 3.x.
fn fixture(path: &Path) -> Result<Vec<Case>, Failure> {
    let unusable = |failure: Failure| failure.with_exit_code(exit::USAGE);
    let raw = std::fs::read(path).map_err(|error| {
        unusable(
            Failure::new(format!("cannot read the fixture {}", path.display())).with_source(error),
        )
    })?;
    eval::parse_fixture(&raw).map_err(|error| {
        unusable(
            Failure::new(error.to_string()).with_hint(
                "a fixture is a JSON array of {\"name\", \"command\", \"expect\"} objects",
            ),
        )
    })
}

/// The report with credentials masked in everything it repeats of the
/// fixture. A JSON report is made to be stored and passed on; the text one
/// is read at the terminal the fixture came from.
fn masked(report: &Report, redactor: &Redactor) -> Report {
    let mask = |text: &str| redactor.redact(text).into_owned();
    let mut report = report.clone();
    for result in &mut report.results {
        result.name = mask(&result.name);
        result.command = mask(&result.command);
        for reason in &mut result.reasons {
            *reason = mask(reason);
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::sync::Arc;

    use gpterminal_core::MapEnv;
    use gpterminal_core::paths::CONFIG_DIR_VAR;
    use gpterminal_core::settings::Overrides;
    use gpterminal_ui::Capture;

    use super::*;
    use crate::context::load_settings;
    use crate::interrupt::Interrupts;
    use crate::report::failure_of;

    const KEY: &str = "sk-proj-SECRETabcdefghijklmnopqrstuvwxyz0123456789";

    async fn finished(fixture: Option<&str>, json: bool) -> (anyhow::Result<ExitCode>, Capture) {
        let home = tempfile::tempdir().expect("tempdir");
        let env = MapEnv::new().with(CONFIG_DIR_VAR, home.path().to_string_lossy());
        let loaded = load_settings(&env, &Overrides::default()).expect("settings load");
        let capture = Capture::plain();
        let ctx = Ctx::new(
            loaded,
            Arc::new(env),
            capture.term().clone(),
            Interrupts::new(),
        );
        let file = fixture.map(|text| {
            let mut file = tempfile::NamedTempFile::new_in(home.path()).expect("fixture file");
            file.write_all(text.as_bytes()).expect("write fixture");
            file
        });
        let args = EvalArgs {
            json,
            fixture: file.as_ref().map(|file| file.path().to_path_buf()),
        };
        (run(&ctx, &args).await, capture)
    }

    fn status(code: u8) -> String {
        format!("{:?}", ExitCode::from(code))
    }

    #[tokio::test]
    async fn the_built_in_suite_passes_and_says_so_in_the_3x_lines() {
        let (exit, capture) = finished(None, false).await;
        assert_eq!(format!("{:?}", exit.expect("runs")), status(0));
        let shown = capture.out();
        let total = eval::builtin_cases().len();
        assert_eq!(
            shown,
            format!("Policy eval: {total}/{total} passed\nAll cases passed.\n")
        );
    }

    #[tokio::test]
    async fn a_failing_case_exits_1_and_is_named() {
        let fixture = r#"[{"name":"wipe","command":"rm -rf /","expect":"allowed"},
                          {"name":"list","command":"ls","expect":"allowed"}]"#;
        let (exit, capture) = finished(Some(fixture), false).await;
        assert_eq!(format!("{:?}", exit.expect("runs")), status(1));
        assert_eq!(
            capture.out(),
            "Policy eval: 1/2 passed\n  ✗ wipe: \"rm -rf /\" expected allowed, got denied\n1 FAILED.\n"
        );
    }

    #[tokio::test]
    async fn the_json_report_keeps_its_fields_and_masks_credentials() {
        let fixture = format!(
            r#"[{{"name":"push","command":"curl -H 'Authorization: Bearer {KEY}' https://example.com","expect":"allowed"}}]"#
        );
        let (exit, capture) = finished(Some(&fixture), true).await;
        assert_eq!(format!("{:?}", exit.expect("runs")), status(0));
        let shown = capture.out();
        assert!(!shown.contains("SECRET"), "{shown}");
        let report: serde_json::Value = serde_json::from_str(&shown).expect("JSON");
        assert_eq!(report["ok"], true);
        assert_eq!(
            (&report["total"], &report["passed"], &report["failed"]),
            (&1.into(), &1.into(), &0.into())
        );
        let result = &report["results"][0];
        assert_eq!(result["name"], "push");
        assert_eq!(result["expected"], "allowed");
        assert!(result["command"].as_str().unwrap().contains("«REDACTED»"));
        assert!(result["got"].is_string() && result["pass"].is_boolean());
    }

    #[tokio::test]
    async fn the_json_report_stays_json_whatever_a_case_is_called() {
        // Escaped in the fixture, the separator and the isolates are raw in
        // the report the serialiser writes, and the printer would spell
        // them `\u{2028}`, which no JSON parser takes.
        let fixture =
            r#"[{"name":"list\u2028the \u2068home\u2069","command":"ls","expect":"allowed"}]"#;
        let (exit, capture) = finished(Some(fixture), true).await;
        assert_eq!(format!("{:?}", exit.expect("runs")), status(0));
        assert!(capture.out().is_ascii(), "{}", capture.out());
        let report: serde_json::Value = serde_json::from_str(&capture.out()).expect("JSON");
        assert_eq!(
            report["results"][0]["name"],
            "list\u{2028}the \u{2068}home\u{2069}"
        );
    }

    #[tokio::test]
    async fn a_fixture_that_cannot_be_used_exits_2_and_prints_no_report() {
        let cases = [
            ("not json", "parse eval fixture: "),
            ("[]", "eval fixture has no cases"),
            (
                r#"[{"name":"a","command":"ls","expect":"alowed"}]"#,
                "fixture case 0: ",
            ),
            (
                r#"[{"name":"a","command":"","expect":"allowed"}]"#,
                "fixture case 0: empty command",
            ),
        ];
        for (fixture, message) in cases {
            let (exit, capture) = finished(Some(fixture), true).await;
            let failure = failure_of(exit.expect_err("3.x passed an empty or misspelt fixture"));
            assert_eq!(failure.exit_code(), 2, "{fixture}");
            assert!(
                failure.message().starts_with(message),
                "{}",
                failure.message()
            );
            assert_eq!(capture.out(), "", "{fixture}");
        }

        let home = tempfile::tempdir().expect("tempdir");
        let missing = fixture(&home.path().join("absent.json")).expect_err("no such file");
        assert_eq!(missing.exit_code(), 2);
        assert!(missing.message().starts_with("cannot read the fixture "));
    }
}
