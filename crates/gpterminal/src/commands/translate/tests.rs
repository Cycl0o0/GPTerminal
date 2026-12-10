use std::fs;

use crossterm::event::KeyCode;
use gpterminal_core::redact::Redactor;

use super::*;
use crate::commands::read::testing::Rig;

fn translation(content: &str, filename: &str) -> String {
    serde_json::json!({
        "source_lang": "Python",
        "target_lang": "Go",
        "summary": "Translate the greeter",
        "content": content,
        "filename": filename,
    })
    .to_string()
}

fn args(file: &str, output: Option<&str>, yes: bool) -> TranslateArgs {
    TranslateArgs {
        file: PathBuf::from(file),
        target_language: vec!["go".to_owned()],
        output: output.map(PathBuf::from),
        yes,
    }
}

async fn translate_in(rig: &Rig, args: &TranslateArgs) -> anyhow::Result<ExitCode> {
    translate(&rig.ctx, &rig.client(), rig.dir.path(), args).await
}

fn failure(result: anyhow::Result<ExitCode>) -> Failure {
    crate::report::failure_of(result.expect_err("the translation is refused"))
}

const GO: &str = "package main\n\nfunc main() {\n\tprintln(\"hi\")\n}";

#[tokio::test]
async fn into_a_pipe_goes_the_code_and_no_file_is_written() {
    let rig = Rig::piped();
    rig.write("main.py", "print('hi')\n");
    rig.answers(&translation(GO, "main.go"));

    let code = translate_in(&rig, &args("main.py", None, false))
        .await
        .unwrap();

    assert_eq!(code, ExitCode::SUCCESS);
    // The code, tabs included, and one line end.
    assert_eq!(rig.out(), format!("{GO}\n"));
    assert_eq!(rig.err(), "Translate the greeter\nPython to Go\n");
    assert!(!rig.path("main.go").exists());

    let (system, user, request) = rig.sent();
    assert!(system.starts_with("You are a code translation expert."));
    assert!(system.contains("[System Context]"));
    assert_eq!(
        user,
        "Source file: main.py\nTarget language: go\n\nSource code:\n```\nprint('hi')\n```"
    );
    assert!(request.json);
}

#[tokio::test]
async fn with_yes_the_file_is_written_beside_the_source() {
    let rig = Rig::piped();
    fs::create_dir(rig.path("src")).unwrap();
    rig.write("src/main.py", "print('hi')\n");
    rig.answers(&translation(GO, "main.go"));

    let code = translate_in(&rig, &args("src/main.py", None, true))
        .await
        .unwrap();

    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(rig.read("src/main.go"), format!("{GO}\n"));
    let beside_the_source = Path::new("src").join("main.go");
    assert!(
        rig.err()
            .ends_with(&format!("✓ wrote {}\n", beside_the_source.display())),
        "{}",
        rig.err()
    );
}

#[tokio::test]
async fn a_path_from_the_model_counts_for_its_file_name_only() {
    // 3.x wrote this where it said: outside the working directory.
    let rig = Rig::at_terminal(&[KeyCode::Char('y')]);
    fs::create_dir(rig.path("src")).unwrap();
    rig.write("src/main.py", "print('hi')\n");
    rig.answers(&translation(GO, "../../escape/greeter.go"));

    let code = translate_in(&rig, &args("src/main.py", None, false))
        .await
        .unwrap();

    assert_eq!(code, ExitCode::SUCCESS);
    let named = Path::new("src").join("greeter.go");
    assert!(
        rig.err()
            .contains(&format!("Write the translation to {}?", named.display())),
        "{}",
        rig.err()
    );
    assert!(rig.path("src/greeter.go").is_file());
    assert!(!rig.dir.path().parent().unwrap().join("escape").exists());
    assert!(!rig.path("escape").exists());
}

#[tokio::test]
async fn with_yes_the_name_the_model_suggests_is_not_used() {
    // pytest runs a `conftest.py` it finds; nobody would see the name.
    let rig = Rig::piped();
    fs::create_dir(rig.path("src")).unwrap();
    rig.write("src/main.py", "print('hi')\n");
    rig.answers(&translation(GO, "conftest.py"));
    let code = translate_in(&rig, &args("src/main.py", None, true))
        .await
        .unwrap();
    assert_eq!(code, ExitCode::SUCCESS);
    assert!(!rig.path("src/conftest.py").exists());
    assert_eq!(rig.read("src/main.go"), format!("{GO}\n"));
}

#[tokio::test]
async fn into_a_pipe_go_the_bytes_the_file_would_hold() {
    let content = "package main\r\n// a\u{1b}[31mred\u{7}\r\nfunc main() {}";
    let piped = Rig::piped();
    piped.write("main.py", "print('hi')\n");
    piped.answers(&translation(content, "main.go"));
    let code = translate_in(&piped, &args("main.py", None, false))
        .await
        .unwrap();
    assert_eq!(code, ExitCode::SUCCESS);

    let written = Rig::piped();
    written.write("main.py", "print('hi')\n");
    written.answers(&translation(content, "main.go"));
    let code = translate_in(&written, &args("main.py", None, true))
        .await
        .unwrap();
    assert_eq!(code, ExitCode::SUCCESS);

    assert_eq!(piped.out_exact(), format!("{content}\n"));
    assert_eq!(piped.out_exact(), written.read("main.go"));
}

#[tokio::test]
async fn a_source_too_long_to_come_back_is_refused_before_the_call() {
    let rig = Rig::piped();
    rig.write("big.py", "x = 1\n".repeat(40_000));
    let refused = failure(translate_in(&rig, &args("big.py", None, false)).await);
    assert_eq!(
        refused.message(),
        "big.py is 240000 characters long, more than a translation takes (200000)"
    );
    assert_eq!(
        refused.hint(),
        Some("split the file and translate the parts one at a time")
    );
    assert!(rig.fake.requests().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_where_the_translation_goes_is_named_and_replaced() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().unwrap();
    let rc = outside.path().join("rc");
    fs::write(&rc, "export A=1\n").unwrap();
    let rig = Rig::at_terminal(&[KeyCode::Char('y')]);
    rig.write("main.py", "print('hi')\n");
    symlink(&rc, rig.path("main.go")).unwrap();
    rig.answers(&translation(GO, "main.go"));

    let code = translate_in(&rig, &args("main.py", None, false))
        .await
        .unwrap();

    assert_eq!(code, ExitCode::SUCCESS);
    let err = rig.err();
    // The record of the question, wrapped at the terminal's width.
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        words(&err).contains(&format!(
            "main.go is a link to {}. Replace the link with the translation? yes",
            rc.display()
        )),
        "{err}"
    );
    assert_eq!(fs::read_to_string(&rc).unwrap(), "export A=1\n");
    assert_eq!(rig.read("main.go"), format!("{GO}\n"));
    assert!(
        !fs::symlink_metadata(rig.path("main.go"))
            .unwrap()
            .is_symlink()
    );
}

#[test]
fn the_destination_is_named_by_the_user_the_model_or_the_language() {
    let source = Path::new("lib/utils.go");
    let to = |output: Option<&str>, suggested: &str, language: &str| {
        destination(source, output.map(Path::new), suggested, language)
            .map(|path| path.to_string_lossy().replace('\\', "/"))
    };
    assert_eq!(to(Some("out/u.rs"), "x.rs", "rust").unwrap(), "out/u.rs");
    assert_eq!(to(None, "helpers.rs", "rust").unwrap(), "lib/helpers.rs");
    assert_eq!(to(None, "/etc/cron.d/job", "rust").unwrap(), "lib/job");
    assert_eq!(to(None, "C:\\Users\\x\\u.rs", "rust").unwrap(), "lib/u.rs");
    // No usable suggestion: the source's name with the language's extension.
    for unusable in [
        "",
        "  ",
        "..",
        "dir/",
        ".bashrc",
        ".env",
        "a\u{7}.rs",
        "what?.rs",
    ] {
        assert_eq!(
            to(None, unusable, "Rust").unwrap(),
            "lib/utils.rs",
            "{unusable:?}"
        );
    }
    assert_eq!(to(None, "", " C++ ").unwrap(), "lib/utils.cpp");
    assert_eq!(to(None, "", "c#").unwrap(), "lib/utils.cs");
    // A language the table does not know. 3.x made `utils.objective c` and
    // the directory `utils.c++/` of these.
    assert_eq!(to(None, "", "Objective C").unwrap(), "lib/utils.objectivec");
    assert_eq!(to(None, "", "C++/CLI").unwrap(), "lib/utils.ccli");
    let unnamed = to(None, "", "???").unwrap_err();
    assert_eq!(unnamed.message(), "cannot tell what to call a ??? file");
    assert_eq!(unnamed.hint(), Some("name the file with `--output <path>`"));

    assert_eq!(
        destination(Path::new("main.py"), None, "", "go").unwrap(),
        Path::new("main.go")
    );
}

#[tokio::test]
async fn an_existing_file_is_overwritten_only_when_it_was_named_or_asked_about() {
    let rig = Rig::piped();
    rig.write("main.py", "print('hi')\n");
    rig.write("main.go", "// written by hand\n");
    rig.answers(&translation(GO, "main.go"));
    let unnamed = failure(translate_in(&rig, &args("main.py", None, true)).await);
    assert_eq!(
        unnamed.message(),
        "main.go exists, and `--yes` does not overwrite a file that was not named"
    );
    assert_eq!(
        unnamed.hint(),
        Some("pass `--output main.go` to overwrite it")
    );
    assert_eq!(rig.read("main.go"), "// written by hand\n");

    rig.answers(&translation(GO, "main.go"));
    let named = translate_in(&rig, &args("main.py", Some("main.go"), true))
        .await
        .unwrap();
    assert_eq!(named, ExitCode::SUCCESS);
    assert_eq!(rig.read("main.go"), format!("{GO}\n"));

    let asked = Rig::at_terminal(&[KeyCode::Char('y')]);
    asked.write("main.py", "print('hi')\n");
    asked.write("main.go", "// written by hand\n");
    asked.answers(&translation(GO, "main.go"));
    let answered = translate_in(&asked, &args("main.py", None, false))
        .await
        .unwrap();
    assert_eq!(answered, ExitCode::SUCCESS);
    assert!(
        asked
            .err()
            .contains("Overwrite main.go with the translation?  yes"),
        "{}",
        asked.err()
    );
    assert_eq!(asked.read("main.go"), format!("{GO}\n"));
}

#[tokio::test]
async fn at_a_terminal_the_file_is_written_after_a_yes_and_not_after_anything_else() {
    for key in [KeyCode::Enter, KeyCode::Char('n')] {
        let declined = Rig::at_terminal(&[key]);
        declined.write("main.py", "print('hi')\n");
        declined.answers(&translation(GO, "main.go"));
        let code = translate_in(&declined, &args("main.py", None, false))
            .await
            .unwrap();
        assert_eq!(code, ExitCode::FAILURE);
        assert!(!declined.path("main.go").exists());
        let err = declined.err();
        assert!(
            err.contains("Write the translation to main.go?  no"),
            "{err}"
        );
        assert!(err.ends_with("- main.go was not written\n"), "{err}");
        assert!(declined.out().contains("func main() {"));
    }

    let written = Rig::at_terminal(&[KeyCode::Char('y')]);
    written.write("main.py", "print('hi')\n");
    written.answers(&translation(GO, "main.go"));
    let code = translate_in(&written, &args("main.py", None, false))
        .await
        .unwrap();
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(written.read("main.go"), format!("{GO}\n"));
}

#[tokio::test]
async fn a_named_output_without_a_terminal_needs_yes() {
    // 3.x read the end of input as yes and wrote the file.
    let rig = Rig::piped();
    rig.write("main.py", "print('hi')\n");
    rig.answers(&translation(GO, "main.go"));
    let unasked = failure(translate_in(&rig, &args("main.py", Some("out.go"), false)).await);
    assert_eq!(unasked.message(), "out.go was not written");
    assert_eq!(
        unasked.hint(),
        Some("pass `--yes` to write without being asked")
    );
    assert!(!rig.path("out.go").exists());
    assert_eq!(rig.out(), format!("{GO}\n"), "the code was still printed");
}

#[tokio::test]
async fn a_translation_never_replaces_its_own_source() {
    // Named by the model, before anything is asked.
    let rig = Rig::at_terminal(&[KeyCode::Char('y')]);
    rig.write("main.py", "print('hi')\n");
    rig.answers(&translation("print('hi')", "main.py"));
    let refused = failure(translate_in(&rig, &args("main.py", None, false)).await);
    assert_eq!(
        refused.message(),
        "the translation would replace its own source, main.py"
    );
    assert!(!rig.err().contains("Overwrite"), "{}", rig.err());

    // Named by the user.
    rig.answers(&translation("print('hi')", "main.py"));
    let refused = failure(translate_in(&rig, &args("main.py", Some("main.py"), true)).await);
    assert_eq!(
        refused.message(),
        "the translation would replace its own source, main.py"
    );
    assert_eq!(rig.read("main.py"), "print('hi')\n");
}

#[tokio::test]
async fn an_empty_translation_is_asked_for_again_and_then_an_error() {
    let rig = Rig::piped();
    rig.write("main.py", "print('hi')\n");
    rig.answers(&translation("  \n", "main.go"));
    rig.answers(&translation("", "main.go"));
    let empty = failure(translate_in(&rig, &args("main.py", None, true)).await);
    assert_eq!(
        empty.message(),
        "the model's answer cannot be used: its `content` is empty"
    );
    assert_eq!(rig.fake.requests().len(), 2);
    assert_eq!(rig.out(), "");
    assert!(!rig.path("main.go").exists());
}

#[tokio::test]
async fn a_source_with_a_credential_is_not_sent_and_a_masked_translation_not_shown() {
    let key = "sk-proj-abcdefghijklmnopqrstuvwxyz0123456789ABCD";
    let rig = Rig::piped();
    rig.write("main.py", format!("import os\nKEY = \"{key}\"\n"));
    let client = rig.client().with_redactor(Redactor::new());
    let hidden = crate::report::failure_of(
        translate(
            &rig.ctx,
            &client,
            rig.dir.path(),
            &args("main.py", None, true),
        )
        .await
        .unwrap_err(),
    );
    assert_eq!(
        hidden.message(),
        "main.py holds what looks like a credential on line 2, which is hidden from the model"
    );
    assert_eq!(rig.fake.requests().len(), 0);

    rig.write("clean.py", "print('hi')\n");
    rig.answers(&translation(&format!("const key = \"{MASK}\""), "clean.go"));
    let masked = failure(translate_in(&rig, &args("clean.py", None, true)).await);
    assert!(
        masked
            .message()
            .starts_with("the translation of clean.py holds «REDACTED»"),
        "{}",
        masked.message()
    );
    assert_eq!(rig.out(), "");
    assert!(!rig.path("clean.go").exists());
}

#[tokio::test]
async fn a_source_that_is_not_text_is_refused() {
    let rig = Rig::piped();
    rig.write("a.out", b"\x7fELF\0\0");
    let binary = failure(translate_in(&rig, &args("a.out", None, false)).await);
    assert_eq!(binary.message(), "a.out appears to be a binary file");
    let missing = failure(translate_in(&rig, &args("missing.py", None, false)).await);
    assert_eq!(missing.message(), "missing.py does not exist");
    assert_eq!(rig.fake.requests().len(), 0);
}
