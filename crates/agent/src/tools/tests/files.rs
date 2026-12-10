//! `read_file`, `list_directory`, `search_text` and `glob`.

use std::fs;

use gpterminal_core::settings::ApprovalMode;
use serde_json::json;

use super::{Fixture, shown};
use crate::toolbox::ToolStatus;

#[tokio::test]
async fn read_file_returns_the_lines_under_a_header_with_range_and_total() {
    let fixture = Fixture::new();
    fixture.write("notes.txt", "line1\nline2\nline3\nline4\nline5\n");
    let file = shown(&fixture.path("notes.txt"));

    assert_eq!(
        fixture.ok("read_file", json!({"path": "notes.txt"})).await,
        format!("File: {file} (lines 1-5 of 5)\n\nline1\nline2\nline3\nline4\nline5\n")
    );
    assert_eq!(
        fixture
            .ok(
                "read_file",
                json!({"path": "notes.txt", "offset": 2, "limit": 2})
            )
            .await,
        format!(
            "File: {file} (lines 2-3 of 5)\n\nline2\nline3\n[2 more lines, continue with \
             offset=4]"
        )
    );
    assert_eq!(
        fixture
            .error("read_file", json!({"path": "notes.txt", "offset": 99}))
            .await,
        "offset 99 is past the end of the file (5 lines)"
    );
}

#[tokio::test]
async fn read_file_runs_in_every_mode_without_asking() {
    let fixture = Fixture::new();
    fixture.write("a.txt", "text\n");
    for &mode in ApprovalMode::ALL {
        let outcome = fixture
            .call(mode, "read_file", json!({"path": "a.txt"}))
            .await;
        assert_eq!(outcome.status, ToolStatus::Ok, "{mode:?}");
    }
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn read_file_says_what_it_cannot_read() {
    let fixture = Fixture::new();
    fixture.write("empty.txt", "");
    fixture.write("sub/keep", "");
    fs::write(fixture.path("blob"), b"\x89PNG\0\0").unwrap();

    assert_eq!(
        fixture.ok("read_file", json!({"path": "empty.txt"})).await,
        format!("File: {} (empty file)", shown(&fixture.path("empty.txt")))
    );
    assert_eq!(
        fixture.error("read_file", json!({"path": "sub"})).await,
        format!("{} is a directory", shown(&fixture.path("sub")))
    );
    assert!(
        fixture
            .error("read_file", json!({"path": "blob"}))
            .await
            .starts_with("binary file content is not supported")
    );
    assert!(
        fixture
            .error("read_file", json!({"path": "missing.txt"}))
            .await
            .starts_with("open file: ")
    );
}

#[tokio::test]
async fn file_tools_do_not_leave_the_workspace() {
    let fixture = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), "secret").unwrap();
    let absolute = outside.path().join("secret.txt");

    for path in ["../outside.txt", absolute.to_str().unwrap()] {
        let error = fixture.error("read_file", json!({"path": path})).await;
        assert_eq!(
            error,
            format!(
                "path {path:?} is outside the workspace {}",
                shown(&fixture.root())
            )
        );
    }
    for (tool, arguments) in [
        ("list_directory", json!({"path": ".."})),
        ("search_text", json!({"pattern": "secret", "path": ".."})),
        ("glob", json!({"pattern": "*", "path": ".."})),
        ("glob", json!({"pattern": "../*.txt"})),
    ] {
        assert!(
            fixture
                .error(tool, arguments)
                .await
                .contains("is outside the workspace"),
            "{tool}"
        );
    }
}

// Making a symbolic link needs a privilege on Windows that a test run does
// not have.
#[cfg(unix)]
#[tokio::test]
async fn a_link_that_leads_out_of_the_workspace_is_not_followed() {
    let fixture = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), "TOP SECRET needle").unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), fixture.path("link.txt"))
        .unwrap();
    std::os::unix::fs::symlink(outside.path(), fixture.path("linked-dir")).unwrap();
    fixture.write("inside.txt", "a needle in here\n");

    for path in ["link.txt", "linked-dir/secret.txt"] {
        assert!(
            fixture
                .error("read_file", json!({"path": path}))
                .await
                .contains("is outside the workspace"),
            "{path}"
        );
    }
    // 3.x's grep fallback followed links; the search stays inside.
    assert_eq!(
        fixture
            .ok("search_text", json!({"pattern": "needle"}))
            .await,
        "inside.txt:1:a needle in here"
    );
    let listed = fixture.ok("glob", json!({"pattern": "**/*.txt"})).await;
    assert_eq!(listed, "inside.txt\nlink.txt");
}

#[tokio::test]
async fn list_directory_names_entries_in_order_and_counts_what_it_leaves_out() {
    let fixture = Fixture::new();
    fixture.write("b.txt", "");
    fixture.write(".hidden", "");
    fixture.write("a-dir/inner.txt", "");
    assert_eq!(
        fixture.ok("list_directory", json!({})).await,
        format!(
            "Directory: {}\n- [file] .hidden\n- [dir] a-dir\n- [file] b.txt",
            shown(&fixture.root())
        )
    );

    for index in 0..205 {
        fixture.write(&format!("many/f{index:03}"), "");
    }
    let listed = fixture.ok("list_directory", json!({"path": "many"})).await;
    assert_eq!(listed.lines().count(), 202);
    assert!(
        listed.contains("\n- [file] f199\n... and 5 more entries"),
        "{listed}"
    );
    assert!(
        fixture
            .error("list_directory", json!({"path": "b.txt"}))
            .await
            .starts_with("read directory: ")
    );
}

#[tokio::test]
async fn search_text_reports_path_line_and_text_from_the_working_directory() {
    let fixture = Fixture::new();
    fixture.write("src/main.rs", "fn main() {\n    let total = 1;\n}\n");
    fixture.write("src/lib.rs", "pub fn total() -> u32 { 2 }\n");
    fixture.write("README.md", "nothing here\n");

    assert_eq!(
        fixture.ok("search_text", json!({"pattern": "total"})).await,
        "src/lib.rs:1:pub fn total() -> u32 { 2 }\nsrc/main.rs:2:    let total = 1;"
    );
    assert_eq!(
        fixture
            .ok(
                "search_text",
                json!({"pattern": "fn \\w+\\(\\)", "path": "src/main.rs"})
            )
            .await,
        "src/main.rs:1:fn main() {"
    );
    assert_eq!(
        fixture
            .ok("search_text", json!({"pattern": "absent"}))
            .await,
        "No matches found."
    );
}

#[tokio::test]
async fn a_search_pattern_is_a_pattern_whatever_it_starts_with() {
    let fixture = Fixture::new();
    fixture.write("page.html", "<!-- note -->\nvalue = 1\nvalue =  2\n");
    // 3.x handed these to rg as arguments: the first was read as an option,
    // the second lost its spaces.
    assert_eq!(
        fixture.ok("search_text", json!({"pattern": "-->"})).await,
        "page.html:1:<!-- note -->"
    );
    assert_eq!(
        fixture.ok("search_text", json!({"pattern": "=  "})).await,
        "page.html:3:value =  2"
    );
    assert_eq!(
        fixture
            .ok("search_text", json!({"pattern": "--pre=sh"}))
            .await,
        "No matches found."
    );
    assert_eq!(
        fixture.error("search_text", json!({"pattern": ""})).await,
        "pattern cannot be empty"
    );
    assert!(
        fixture
            .error("search_text", json!({"pattern": "(unclosed"}))
            .await
            .starts_with("invalid search pattern: ")
    );
}

#[tokio::test]
async fn search_text_skips_what_is_ignored_binary_or_git_metadata_and_reads_hidden_files() {
    let fixture = Fixture::new();
    fixture.write(".gitignore", "target/\n");
    fixture.write("target/out.txt", "needle\n");
    fixture.write(".git/config", "needle\n");
    fixture.write(".env.example", "needle=1\n");
    fs::write(fixture.path("image.bin"), b"needle\0\x01").unwrap();
    fixture.write("src/a.txt", "needle\n");

    assert_eq!(
        fixture
            .ok("search_text", json!({"pattern": "needle"}))
            .await,
        ".env.example:1:needle=1\nsrc/a.txt:1:needle"
    );
    // A file named outright is searched even when a walk would skip it.
    assert_eq!(
        fixture
            .ok(
                "search_text",
                json!({"pattern": "needle", "path": "target/out.txt"})
            )
            .await,
        "target/out.txt:1:needle"
    );
}

#[tokio::test]
async fn search_text_stops_at_the_result_size_and_says_so() {
    let fixture = Fixture::new();
    let line = format!("match {}\n", "x".repeat(90));
    fixture.write("big.txt", &line.repeat(2000));
    fixture.write("wide.txt", &format!("match {}\n", "y".repeat(5000)));

    let found = fixture
        .ok("search_text", json!({"pattern": "^match"}))
        .await;
    assert!(found.chars().count() <= 60_100, "{}", found.chars().count());
    assert!(
        found.ends_with("\n...[truncated: more matches exist; narrow the pattern or the path]")
    );
    let wide = fixture
        .ok("search_text", json!({"pattern": "y+", "path": "wide.txt"}))
        .await;
    assert_eq!(
        wide.chars().count(),
        "wide.txt:1:".len() + 400 + " [...]".len()
    );
}

#[tokio::test]
async fn glob_lists_matching_files_sorted_from_the_working_directory() {
    let fixture = Fixture::new();
    for file in [
        "a.go",
        "b.txt",
        "sub/c.go",
        "sub/deep/barfoo.go",
        "sub/foo.go",
    ] {
        fixture.write(file, "");
    }
    assert_eq!(fixture.ok("glob", json!({"pattern": "*.go"})).await, "a.go");
    assert_eq!(
        fixture.ok("glob", json!({"pattern": "**/*.go"})).await,
        "a.go\nsub/c.go\nsub/deep/barfoo.go\nsub/foo.go"
    );
    assert_eq!(
        fixture.ok("glob", json!({"pattern": "**/foo.go"})).await,
        "sub/foo.go"
    );
    // The pattern is matched below `path`; the result can be handed to
    // another tool as it is.
    assert_eq!(
        fixture
            .ok("glob", json!({"pattern": "*.go", "path": "sub"}))
            .await,
        "sub/c.go\nsub/foo.go"
    );
    assert_eq!(
        fixture
            .ok("glob", json!({"pattern": "{a.go,b.txt,nope}"}))
            .await,
        "a.go\nb.txt"
    );
    assert_eq!(
        fixture.ok("glob", json!({"pattern": "*.rs"})).await,
        "No files matched."
    );
    assert_eq!(
        fixture.error("glob", json!({"pattern": "  "})).await,
        "pattern cannot be empty"
    );
    assert!(
        fixture
            .error("glob", json!({"pattern": "a["}))
            .await
            .starts_with("invalid glob pattern: ")
    );
}

#[tokio::test]
async fn glob_enters_hidden_and_ignored_directories_only_when_they_are_named() {
    let fixture = Fixture::new();
    fixture.write(".gitignore", "dist/\n");
    fixture.write(".github/workflows/ci.yml", "");
    fixture.write(".git/hooks/x.yml", "");
    fixture.write("dist/app.yml", "");
    fixture.write("conf/app.yml", "");

    assert_eq!(
        fixture.ok("glob", json!({"pattern": "**/*.yml"})).await,
        "conf/app.yml"
    );
    assert_eq!(
        fixture
            .ok("glob", json!({"pattern": ".github/**/*.yml"}))
            .await,
        ".github/workflows/ci.yml"
    );
    assert_eq!(
        fixture.ok("glob", json!({"pattern": "dist/*.yml"})).await,
        "dist/app.yml"
    );
    assert_eq!(
        fixture.ok("glob", json!({"pattern": "*"})).await,
        ".gitignore"
    );
}

#[tokio::test]
async fn glob_says_there_are_more_only_when_there_are() {
    let fixture = Fixture::new();
    for index in 0..200 {
        fixture.write(&format!("f{index:03}.txt"), "");
    }
    let exact = fixture.ok("glob", json!({"pattern": "*.txt"})).await;
    assert_eq!(exact.lines().count(), 200);
    assert!(exact.ends_with("f199.txt"), "{exact}");

    fixture.write("f200.txt", "");
    let over = fixture.ok("glob", json!({"pattern": "*.txt"})).await;
    assert_eq!(over.lines().count(), 201);
    assert!(
        over.ends_with(
            "f199.txt\n... and more (showing the first 200; narrow the pattern to see the rest)"
        ),
        "{over}"
    );
}

#[tokio::test]
async fn a_place_that_cannot_be_searched_is_an_error_and_not_an_empty_result() {
    let fixture = Fixture::new();
    fixture.write("src/a.rs", "fn main() {}\n");
    let mistyped = format!("{}: ", shown(&fixture.path("scr")));

    let searched = fixture
        .error("search_text", json!({"pattern": "main", "path": "scr"}))
        .await;
    assert!(
        searched.starts_with(&format!("search text: {mistyped}")),
        "{searched}"
    );
    for arguments in [
        json!({"pattern": "**/*.rs", "path": "scr"}),
        json!({"pattern": "scr/**/*.rs"}),
        json!({"pattern": "{scr,scripts}/*.rs"}),
    ] {
        let listed = fixture.error("glob", arguments).await;
        assert!(listed.starts_with(&format!("glob: {mistyped}")), "{listed}");
    }
    let in_a_file = fixture
        .error("glob", json!({"pattern": "*.rs", "path": "src/a.rs"}))
        .await;
    assert!(
        in_a_file.starts_with(&format!("glob: {}: ", shown(&fixture.path("src/a.rs")))),
        "{in_a_file}"
    );

    // Of two directories a pattern names, one may be missing; and a file
    // that is named outright and is not there is no match, not a failure.
    assert_eq!(
        fixture
            .ok("glob", json!({"pattern": "{src,lib}/**/*.rs"}))
            .await,
        "src/a.rs"
    );
    assert_eq!(
        fixture.ok("glob", json!({"pattern": "src/b.rs"})).await,
        "No files matched."
    );
    assert_eq!(
        fixture
            .ok("search_text", json!({"pattern": "absent", "path": "src"}))
            .await,
        "No matches found."
    );
}

// Permission bits are what makes a directory unreadable here.
#[cfg(unix)]
#[tokio::test]
async fn a_directory_that_may_not_be_read_is_an_error_and_not_an_empty_result() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    fixture.write("locked/a.rs", "fn main() {}\n");
    let locked = fixture.path("locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // The superuser reads it all the same, and then there is nothing to
    // tell apart.
    if fs::read_dir(&locked).is_ok() {
        return;
    }
    let searched = fixture
        .error("search_text", json!({"pattern": "main", "path": "locked"}))
        .await;
    let listed = fixture
        .error("glob", json!({"pattern": "locked/*.rs"}))
        .await;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    let denied = format!("{}: ", shown(&locked));
    assert!(
        searched.starts_with(&format!("search text: {denied}")),
        "{searched}"
    );
    assert!(listed.starts_with(&format!("glob: {denied}")), "{listed}");
}

#[tokio::test]
async fn a_path_is_taken_as_written_when_that_names_a_file_and_without_padding_otherwise() {
    let fixture = Fixture::new();
    fixture.write(" lead.txt", "named with a space\n");
    fixture.write("plain.txt", "plain\n");

    let listed = fixture.ok("list_directory", json!({})).await;
    assert!(listed.contains("- [file]  lead.txt"), "{listed}");
    let padded_name = fixture.ok("read_file", json!({"path": " lead.txt"})).await;
    assert!(
        padded_name.ends_with("named with a space\n"),
        "{padded_name}"
    );
    let padded_argument = fixture
        .ok("read_file", json!({"path": " plain.txt\n"}))
        .await;
    assert!(
        padded_argument.ends_with("\n\nplain\n"),
        "{padded_argument}"
    );

    let written = fixture
        .call(
            ApprovalMode::Yolo,
            "write_file",
            json!({"path": " new.txt ", "content": "x"}),
        )
        .await;
    assert_eq!(written.status, ToolStatus::Ok, "{}", written.text);
    assert_eq!(fixture.read("new.txt"), "x");
}
