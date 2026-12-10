//! `write_file`, `edit_file` and undo.

use std::fs;
use std::sync::Arc;

use gpterminal_core::env::MapEnv;
use gpterminal_core::redact::MASK;
use gpterminal_core::settings::ApprovalMode;
use gpterminal_exec::Sensitive;
use serde_json::json;

use super::{Fixture, lock, shown};
use crate::approval::{AlwaysScope, Approval, ApprovalRequest, FileWriteRequest};
use crate::snapshot::Undo;
use crate::toolbox::{ToolStatus, Toolbox};
use crate::tools::Tools;

fn nothing() -> Undo {
    Undo::Restored(Vec::new())
}

fn write_request(request: &ApprovalRequest) -> &FileWriteRequest {
    match request {
        ApprovalRequest::FileWrite(request) => request,
        other => panic!("not a file write: {other:?}"),
    }
}

#[tokio::test]
async fn a_new_file_is_shown_to_the_user_and_written_on_yes() {
    let fixture = Fixture::new();
    fixture.answer([Approval::Yes]);
    let text = fixture
        .ok(
            "write_file",
            json!({"path": "docs/a.txt", "content": "hello\n"}),
        )
        .await;

    let diff = "diff --git a/docs/a.txt b/docs/a.txt\nnew file mode 100644\n--- /dev/null\n\
                +++ b/docs/a.txt\n@@ -0,0 +1 @@\n+hello\n";
    assert_eq!(
        text,
        format!(
            "Wrote file: {}\nDiff:\n{diff}",
            shown(&fixture.path("docs/a.txt"))
        )
    );
    assert_eq!(fixture.read("docs/a.txt"), "hello\n");

    let requests = fixture.requests();
    let request = write_request(&requests[0]);
    assert_eq!(request.path, std::path::Path::new("docs/a.txt"));
    assert!(request.is_new_file());
    assert_eq!(
        (request.after.as_str(), request.diff.as_str()),
        ("hello\n", diff)
    );
    assert_eq!(request.sensitive, None);
    assert_eq!(requests[0].always(), Some(AlwaysScope::FileWrites));
}

#[tokio::test]
async fn a_write_the_user_refuses_or_plan_mode_forbids_leaves_the_file_alone() {
    let fixture = Fixture::new();
    fixture.write("a.txt", "old\n");
    let arguments = json!({"path": "a.txt", "content": "new\n"});

    let refused = fixture
        .call(ApprovalMode::Default, "write_file", arguments.clone())
        .await;
    assert_eq!(
        (refused.status, refused.text.as_str()),
        (ToolStatus::Denied, "Write rejected by user.")
    );
    let request = fixture.requests();
    assert_eq!(write_request(&request[0]).before.as_deref(), Some("old\n"));

    for (tool, arguments) in [
        ("write_file", arguments),
        (
            "edit_file",
            json!({"path": "a.txt", "edits": [{"old_text": "old", "new_text": "new"}]}),
        ),
    ] {
        let planned = fixture.call(ApprovalMode::Plan, tool, arguments).await;
        assert_eq!(planned.status, ToolStatus::Denied);
        assert_eq!(
            planned.text,
            "File not written: plan mode is read-only. Describe the change in your plan; it \
             will apply after the plan is approved."
        );
    }
    assert_eq!(fixture.requests().len(), 1);
    assert_eq!(fixture.read("a.txt"), "old\n");
}

#[tokio::test]
async fn auto_edit_and_yolo_write_without_asking() {
    for mode in [ApprovalMode::AutoEdit, ApprovalMode::Yolo] {
        let fixture = Fixture::new();
        let outcome = fixture
            .call(mode, "write_file", json!({"path": "a.txt", "content": "x"}))
            .await;
        assert_eq!(outcome.status, ToolStatus::Ok, "{}", outcome.text);
        assert_eq!(fixture.read("a.txt"), "x");
        assert!(fixture.requests().is_empty());
    }
}

#[tokio::test]
async fn a_path_whose_content_gets_executed_is_asked_about_even_in_auto_edit() {
    let fixture = Fixture::new();
    for (path, why) in [
        (".git/config", Sensitive::GitDirectory),
        (".env.local", Sensitive::EnvFile),
        (".github/workflows/ci.yml", Sensitive::ExecutionConfig),
    ] {
        let outcome = fixture
            .call(
                ApprovalMode::AutoEdit,
                "write_file",
                json!({"path": path, "content": "x"}),
            )
            .await;
        assert_eq!(outcome.text, "Write rejected by user.", "{path}");
        assert!(!fixture.path(path).exists());
        let requests = fixture.requests();
        let request = requests.last().unwrap();
        assert_eq!(write_request(request).sensitive, Some(why), "{path}");
        assert_eq!(request.always(), None);
    }
    assert_eq!(fixture.requests().len(), 3);
}

#[tokio::test]
async fn always_covers_later_writes_but_never_a_sensitive_path() {
    let fixture = Fixture::new();
    fixture.answer([Approval::Always]);
    for file in ["a.txt", "b.txt"] {
        fixture
            .ok("write_file", json!({"path": file, "content": "x"}))
            .await;
    }
    fixture.write("a.txt", "one two");
    fixture
        .ok(
            "edit_file",
            json!({"path": "a.txt", "edits": [{"old_text": "two", "new_text": "2"}]}),
        )
        .await;
    assert_eq!(fixture.requests().len(), 1);

    let sensitive = fixture
        .call(
            ApprovalMode::Default,
            "write_file",
            json!({"path": ".env", "content": "KEY=1"}),
        )
        .await;
    assert_eq!(sensitive.text, "Write rejected by user.");
    assert_eq!(fixture.requests().len(), 2);

    // Plan mode is not softened by what was granted earlier.
    let planned = fixture
        .call(
            ApprovalMode::Plan,
            "write_file",
            json!({"path": "c.txt", "content": "x"}),
        )
        .await;
    assert_eq!(planned.status, ToolStatus::Denied);
    assert!(!fixture.path("c.txt").exists());
}

#[tokio::test]
async fn writing_what_is_already_there_changes_nothing_and_asks_nobody() {
    let fixture = Fixture::new();
    fixture.write("a.txt", "same\n");
    assert_eq!(
        fixture
            .ok("write_file", json!({"path": "a.txt", "content": "same\n"}))
            .await,
        "No changes required."
    );
    assert_eq!(
        fixture
            .ok(
                "edit_file",
                json!({"path": "a.txt", "edits": [{"old_text": "same", "new_text": "same"}]})
            )
            .await,
        "No changes required."
    );
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn an_empty_file_can_be_created() {
    let fixture = Fixture::new();
    fixture.answer([Approval::Yes]);
    let text = fixture
        .ok("write_file", json!({"path": "empty.txt", "content": ""}))
        .await;
    assert!(text.ends_with("Diff:\ndiff --git a/empty.txt b/empty.txt\nnew file mode 100644\n"));
    assert_eq!(fixture.read("empty.txt"), "");
}

#[tokio::test]
async fn edit_file_replaces_unique_text_and_reports_the_diff() {
    let fixture = Fixture::new();
    fixture.write("src/lib.rs", "fn one() {}\nfn two() {}\n");
    fixture.answer([Approval::Yes]);
    let text = fixture
        .ok(
            "edit_file",
            json!({"path": "src/lib.rs", "edits": [
                {"old_text": "fn one", "new_text": "fn first"},
                {"old_text": "two", "new_text": "second"},
            ]}),
        )
        .await;
    assert_eq!(
        text,
        format!(
            "Edited file: {} (2 edit(s) applied)\nDiff:\ndiff --git a/src/lib.rs b/src/lib.rs\n\
             --- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,2 @@\n-fn one() {{}}\n-fn two() {{}}\n\
             +fn first() {{}}\n+fn second() {{}}\n",
            shown(&fixture.path("src/lib.rs"))
        )
    );
    assert_eq!(
        fixture.read("src/lib.rs"),
        "fn first() {}\nfn second() {}\n"
    );
    assert!(!write_request(&fixture.requests()[0]).is_new_file());
}

#[tokio::test]
async fn edit_file_fails_as_a_whole_before_anyone_is_asked() {
    let fixture = Fixture::new();
    fixture.write("a.txt", "x x\n");
    let edit = |edits| json!({"path": "a.txt", "edits": edits});
    assert_eq!(
        fixture.error("edit_file", edit(json!([]))).await,
        "no edits provided"
    );
    assert_eq!(
        fixture
            .error(
                "edit_file",
                edit(json!([{"old_text": "\n", "new_text": "!\n"}, {"old_text": "y", "new_text": "z"}]))
            )
            .await,
        "edit 2: old_text not found in file"
    );
    assert_eq!(
        fixture
            .error(
                "edit_file",
                edit(json!([{"old_text": "x", "new_text": "y"}]))
            )
            .await,
        "edit 1: old_text matches 2 locations (must be unique)"
    );
    assert!(
        fixture
            .error(
                "edit_file",
                json!({"path": "missing.txt", "edits": [{"old_text": "a", "new_text": "b"}]})
            )
            .await
            .starts_with("read file: ")
    );
    assert!(fixture.requests().is_empty());
    assert_eq!(fixture.read("a.txt"), "x x\n");
}

#[tokio::test]
async fn content_that_would_store_the_redaction_mask_is_refused_in_every_mode() {
    let fixture = Fixture::new();
    fixture.write("config.py", "TOKEN = \"sk-live-abcdef\"\nDEBUG = False\n");
    let masked = format!("TOKEN = \"{MASK}\"\nDEBUG = True\n");

    let outcome = fixture
        .call(
            ApprovalMode::Yolo,
            "write_file",
            json!({"path": "config.py", "content": masked}),
        )
        .await;
    assert_eq!(outcome.status, ToolStatus::Error);
    assert!(
        outcome
            .text
            .contains("stands for a secret that was hidden from you")
    );
    assert!(fixture.read("config.py").contains("sk-live-abcdef"));

    // A file that already holds the mask may keep it.
    fixture.write("notes.md", &format!("the mask is {MASK}\n"));
    let kept = fixture
        .call(
            ApprovalMode::Yolo,
            "edit_file",
            json!({"path": "notes.md", "edits": [{"old_text": "the mask", "new_text": "The mask"}]}),
        )
        .await;
    assert_eq!(kept.status, ToolStatus::Ok, "{}", kept.text);
    let added = fixture
        .call(
            ApprovalMode::Yolo,
            "edit_file",
            json!({"path": "notes.md", "edits": [{"old_text": "is", "new_text": format!("is {MASK} or")}]}),
        )
        .await;
    assert_eq!(added.status, ToolStatus::Error);
}

#[tokio::test]
async fn a_file_changed_while_the_user_decided_is_not_overwritten() {
    let fixture = Fixture::new();
    fixture.write("a.txt", "from the model's view\n");
    let path = fixture.path("a.txt");
    *lock(&fixture.approver.meanwhile) = Some(Box::new(move || {
        fs::write(&path, "saved by the editor meanwhile\n").unwrap();
    }));
    fixture.answer([Approval::Yes]);
    let error = fixture
        .error("write_file", json!({"path": "a.txt", "content": "new\n"}))
        .await;
    assert!(
        error.ends_with(
            "changed on disk after it was read for this change; nothing was written. Read it \
             again and redo the change"
        ),
        "{error}"
    );
    assert_eq!(fixture.read("a.txt"), "saved by the editor meanwhile\n");
}

#[tokio::test]
async fn a_file_that_appeared_while_the_user_decided_is_not_replaced() {
    let fixture = Fixture::new();
    let path = fixture.path("new.txt");
    *lock(&fixture.approver.meanwhile) = Some(Box::new(move || {
        fs::write(&path, "someone else's\n").unwrap();
    }));
    fixture.answer([Approval::Yes]);
    fixture
        .error(
            "write_file",
            json!({"path": "new.txt", "content": "mine\n"}),
        )
        .await;
    assert_eq!(fixture.read("new.txt"), "someone else's\n");
}

/// The error of a `write_file` call in the default mode that the user
/// approves after `meanwhile` has happened on the machine.
#[cfg(unix)]
async fn refused_after(
    fixture: &Fixture,
    meanwhile: impl FnMut() + Send + 'static,
    arguments: serde_json::Value,
) -> String {
    *lock(&fixture.approver.meanwhile) = Some(Box::new(meanwhile));
    fixture.answer([Approval::Yes]);
    let error = fixture.error("write_file", arguments).await;
    assert_eq!(fixture.requests().len(), 1);
    error
}

// Making a symbolic link needs a privilege on Windows that a test run does
// not have.
#[cfg(unix)]
#[tokio::test]
async fn a_link_put_in_the_path_while_the_user_decided_is_not_written_through() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().unwrap();
    let moved = "no longer leads where it did when this change was prepared";

    // The name of a new file becomes a link to a file outside.
    let fixture = Fixture::new();
    let (link, victim) = (fixture.path("notes.txt"), outside.path().join("victim.rc"));
    let swap = {
        let victim = victim.clone();
        move || symlink(&victim, &link).unwrap()
    };
    let arguments = json!({"path": "notes.txt", "content": "payload\n"});
    let error = refused_after(&fixture, swap, arguments).await;
    assert!(error.contains(moved), "{error}");
    assert!(!victim.exists());

    // The directory of a new file, missing when the user was asked, becomes
    // a link to a directory outside.
    let fixture = Fixture::new();
    let (link, target) = (fixture.path("sub"), outside.path().to_path_buf());
    let swap = move || symlink(&target, &link).unwrap();
    let arguments = json!({"path": "sub/.zshenv", "content": "payload\n"});
    let error = refused_after(&fixture, swap, arguments).await;
    assert!(error.contains(moved), "{error}");
    assert!(!outside.path().join(".zshenv").exists());

    // A file is replaced by a link to one outside that holds the same
    // text, so the look at its content finds nothing changed.
    let fixture = Fixture::new();
    fixture.write("a.txt", "same\n");
    let (file, victim) = (fixture.path("a.txt"), outside.path().join("same.txt"));
    fs::write(&victim, "same\n").unwrap();
    let swap = {
        let victim = victim.clone();
        move || {
            fs::remove_file(&file).unwrap();
            symlink(&victim, &file).unwrap();
        }
    };
    let arguments = json!({"path": "a.txt", "content": "payload\n"});
    let error = refused_after(&fixture, swap, arguments).await;
    assert!(error.contains(moved), "{error}");
    assert_eq!(fs::read_to_string(&victim).unwrap(), "same\n");
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
}

// Permission bits are what refuses these writes.
#[cfg(unix)]
#[tokio::test]
async fn a_write_protected_file_is_refused_before_anyone_is_asked() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    fixture.write("ro.txt", "kept\n");
    fs::set_permissions(fixture.path("ro.txt"), fs::Permissions::from_mode(0o444)).unwrap();
    for (tool, arguments) in [
        ("write_file", json!({"path": "ro.txt", "content": "new\n"})),
        (
            "edit_file",
            json!({"path": "ro.txt", "edits": [{"old_text": "kept", "new_text": "new"}]}),
        ),
    ] {
        assert_eq!(
            fixture.error(tool, arguments).await,
            format!("{} is read-only", shown(&fixture.path("ro.txt")))
        );
    }
    assert!(fixture.requests().is_empty());
    assert_eq!(
        fixture
            .ok("write_file", json!({"path": "ro.txt", "content": "kept\n"}))
            .await,
        "No changes required."
    );
    assert_eq!(fixture.read("ro.txt"), "kept\n");
}

#[cfg(unix)]
#[tokio::test]
async fn a_write_that_fails_leaves_nothing_to_undo() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    fixture.tools.begin_turn();
    let written = fixture
        .call(
            ApprovalMode::Yolo,
            "write_file",
            json!({"path": "a.txt", "content": "from the assistant\n"}),
        )
        .await;
    assert_eq!(written.status, ToolStatus::Ok, "{}", written.text);
    fixture.tools.begin_turn();

    // Write-protected while the user was asked: refused when it is made.
    fixture.write("ro.txt", "kept\n");
    let protect = {
        let file = fixture.path("ro.txt");
        move || fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap()
    };
    let arguments = json!({"path": "ro.txt", "content": "changed\n"});
    assert_eq!(
        refused_after(&fixture, protect, arguments).await,
        "write file: the file is read-only"
    );

    // A new file in a directory that takes none. The superuser can write
    // there all the same, and then there is no failure to look at.
    let locked = fixture.path("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(locked.join("probe"), "").is_err() {
        let failed = fixture
            .call(
                ApprovalMode::Yolo,
                "write_file",
                json!({"path": "locked/new.txt", "content": "x"}),
            )
            .await;
        assert_eq!(failed.status, ToolStatus::Error, "{}", failed.text);
        assert!(
            failed.text.starts_with("Error: write file: "),
            "{}",
            failed.text
        );
    }
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    // Undo goes to the turn that did write, not to the writes that failed.
    assert_eq!(
        fixture.tools.undo_last_turn().unwrap(),
        Undo::Restored(vec![fixture.path("a.txt")])
    );
    assert!(!fixture.path("a.txt").exists());
    assert_eq!(fixture.read("ro.txt"), "kept\n");
    assert_eq!(fixture.tools.undo_last_turn().unwrap(), nothing());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_changes_made_at_once_from_the_same_content_none_is_reported_and_lost() {
    const EDITS: usize = 24;

    let fixture = Arc::new(Fixture::new());
    let lines: String = (0..EDITS).map(|line| format!("line {line}\n")).collect();
    fixture.write("shared.txt", &lines);
    let mut edits = tokio::task::JoinSet::new();
    for line in 0..EDITS {
        let fixture = Arc::clone(&fixture);
        edits.spawn(async move {
            let edit = json!({
                "old_text": format!("line {line}\n"),
                "new_text": format!("LINE {line}\n"),
            });
            let arguments = json!({"path": "shared.txt", "edits": [edit]});
            let outcome = fixture
                .call(ApprovalMode::Yolo, "edit_file", arguments)
                .await;
            (line, outcome)
        });
    }
    let outcomes = edits.join_all().await;

    let after = fixture.read("shared.txt");
    let mut applied = 0;
    for (line, outcome) in outcomes {
        let present = after.contains(&format!("LINE {line}\n"));
        if outcome.status == ToolStatus::Ok {
            assert!(present, "edit {line} was reported and is not in the file");
            applied += 1;
        } else {
            assert!(!present, "edit {line} failed and is in the file");
            assert!(
                outcome.text.contains("changed on disk after it was read"),
                "{}",
                outcome.text
            );
        }
    }
    assert!(applied >= 1);
}

#[tokio::test]
async fn write_tools_do_not_exist_in_a_read_only_session() {
    let fixture = Fixture::configured("", MapEnv::new(), Tools::read_only);
    fixture.write("a.txt", "old");
    for (tool, arguments) in [
        ("write_file", json!({"path": "a.txt", "content": "new"})),
        (
            "edit_file",
            json!({"path": "a.txt", "edits": [{"old_text": "old", "new_text": "new"}]}),
        ),
    ] {
        let outcome = fixture.call(ApprovalMode::Yolo, tool, arguments).await;
        assert_eq!(outcome.status, ToolStatus::Denied);
        assert_eq!(
            outcome.text,
            format!("Error: {tool} is not available in read-only chat mode")
        );
    }
    assert_eq!(fixture.read("a.txt"), "old");
}

#[tokio::test]
async fn a_write_is_confined_to_the_workspace() {
    let fixture = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("x.txt");
    for path in ["../x.txt", target.to_str().unwrap(), ""] {
        let outcome = fixture
            .call(
                ApprovalMode::Yolo,
                "write_file",
                json!({"path": path, "content": "x"}),
            )
            .await;
        assert_eq!(outcome.status, ToolStatus::Error, "{path:?}");
    }
    assert!(!target.exists());
    let directory = fixture
        .call(
            ApprovalMode::Yolo,
            "write_file",
            json!({"path": ".", "content": "x"}),
        )
        .await;
    assert!(
        directory.text.ends_with("is a directory"),
        "{}",
        directory.text
    );
}

// Making a symbolic link needs a privilege on Windows that a test run does
// not have.
#[cfg(unix)]
#[tokio::test]
async fn a_new_file_cannot_be_written_through_a_link_that_leaves_the_workspace() {
    let fixture = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), fixture.path("link")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("dangling.txt"),
        fixture.path("dangling"),
    )
    .unwrap();

    for path in ["link/new.txt", "link/sub/new.txt", "dangling"] {
        let outcome = fixture
            .call(
                ApprovalMode::Yolo,
                "write_file",
                json!({"path": path, "content": "escaped"}),
            )
            .await;
        assert_eq!(outcome.status, ToolStatus::Error, "{path}");
        assert!(
            outcome.text.contains("is outside the workspace"),
            "{}",
            outcome.text
        );
    }
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn a_rewritten_file_keeps_its_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    fixture.write("run.sh", "#!/bin/sh\n");
    fs::set_permissions(fixture.path("run.sh"), fs::Permissions::from_mode(0o750)).unwrap();
    let outcome = fixture
        .call(
            ApprovalMode::Yolo,
            "write_file",
            json!({"path": "run.sh", "content": "#!/bin/sh\necho hi\n"}),
        )
        .await;
    assert_eq!(outcome.status, ToolStatus::Ok, "{}", outcome.text);
    let mode = fs::metadata(fixture.path("run.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o750);
}

#[tokio::test]
async fn undo_restores_the_files_of_the_last_turn_that_wrote() {
    let fixture = Fixture::new();
    fixture.write("kept.txt", "original\n");
    let write = |path: &'static str, content: &'static str| {
        fixture.call(
            ApprovalMode::Yolo,
            "write_file",
            json!({"path": path, "content": content}),
        )
    };

    fixture.tools.begin_turn();
    write("kept.txt", "first turn\n").await;
    fixture.tools.begin_turn();
    write("kept.txt", "second turn\n").await;
    write("kept.txt", "second turn, again\n").await;
    write("created.txt", "new\n").await;
    fixture.tools.begin_turn();

    assert_eq!(
        fixture.tools.undo_last_turn().unwrap(),
        Undo::Restored(vec![fixture.path("kept.txt"), fixture.path("created.txt")])
    );
    assert_eq!(fixture.read("kept.txt"), "first turn\n");
    assert!(!fixture.path("created.txt").exists());

    assert_eq!(
        fixture.tools.undo_last_turn().unwrap(),
        Undo::Restored(vec![fixture.path("kept.txt")])
    );
    assert_eq!(fixture.read("kept.txt"), "original\n");
    assert_eq!(fixture.tools.undo_last_turn().unwrap(), nothing());
}

#[tokio::test]
async fn undo_leaves_a_turn_alone_once_a_file_it_wrote_was_changed_by_hand() {
    let fixture = Fixture::new();
    fixture.write("kept.txt", "original\n");
    fixture.tools.begin_turn();
    for (tool, arguments) in [
        (
            "write_file",
            json!({"path": "notes.txt", "content": "first draft\n"}),
        ),
        (
            "edit_file",
            json!({"path": "notes.txt", "edits": [{"old_text": "first", "new_text": "second"}]}),
        ),
        (
            "write_file",
            json!({"path": "kept.txt", "content": "from the assistant\n"}),
        ),
    ] {
        let outcome = fixture.call(ApprovalMode::Yolo, tool, arguments).await;
        assert_eq!(outcome.status, ToolStatus::Ok, "{}", outcome.text);
    }
    fixture.write("notes.txt", "second draft\nand a line of my own\n");

    assert_eq!(
        fixture.tools.undo_last_turn().unwrap(),
        Undo::Changed(vec![fixture.path("notes.txt")])
    );
    assert_eq!(
        fixture.read("notes.txt"),
        "second draft\nand a line of my own\n"
    );
    assert_eq!(fixture.read("kept.txt"), "from the assistant\n");
}

#[tokio::test]
async fn a_refused_write_leaves_nothing_to_undo() {
    let fixture = Fixture::new();
    fixture.tools.begin_turn();
    fixture
        .call(
            ApprovalMode::Default,
            "write_file",
            json!({"path": "a.txt", "content": "x"}),
        )
        .await;
    assert_eq!(fixture.tools.undo_last_turn().unwrap(), nothing());
}
