//! The change to one file as unified diff text: for tool results, approval
//! requests and `edit`, and for the interfaces to draw once they have read
//! it back.
//!
//! The diff is computed here. 3.x ran `git diff --no-index` on two temporary
//! files, which printed their paths (`aa/...`, `bb/...`) and fell back to a
//! two-line summary without git. The text is what git writes by default, so
//! `git apply` takes it and every diff viewer colours it.

use std::fmt::Write;
use std::path::{Component, Path};
use std::time::{Duration, Instant};

use similar::{Algorithm, DiffOp};

/// Unchanged lines kept on each side of a change.
const CONTEXT: usize = 3;

/// Past this the line diff settles for a coarser but still correct result,
/// so an approval is never held up by two huge unrelated versions.
const DIFF_BUDGET: Duration = Duration::from_secs(1);

/// The diff that turns `before` into `after`, with `a/<path>` and
/// `b/<path>` headers. `path` is the file's path from the workspace root;
/// `before` is `None` for a file that does not exist yet, `after` for one
/// that is deleted. Two equal versions give the empty string.
pub fn unified(path: &Path, before: Option<&str>, after: Option<&str>) -> String {
    let name = slashed(path);
    let old: Vec<&str> = before.unwrap_or_default().split_inclusive('\n').collect();
    let new: Vec<&str> = after.unwrap_or_default().split_inclusive('\n').collect();
    let deadline = Instant::now().checked_add(DIFF_BUDGET);
    let ops = similar::capture_diff_slices_deadline(Algorithm::Myers, &old, &new, deadline);
    let hunks = similar::group_diff_ops(ops, CONTEXT);
    if hunks.is_empty() && before.is_some() == after.is_some() {
        return String::new();
    }

    let mut out = format!(
        "diff --git {} {}\n",
        git_name("a/", &name),
        git_name("b/", &name)
    );
    // All that is known here about a file that does not exist on one side
    // is that it is an ordinary one on the other.
    if before.is_none() {
        out.push_str("new file mode 100644\n");
    } else if after.is_none() {
        out.push_str("deleted file mode 100644\n");
    }
    if !hunks.is_empty() {
        let side = |prefix, content: Option<&str>| match content {
            Some(_) => header_path(prefix, &name),
            None => "/dev/null".to_owned(),
        };
        let _ = writeln!(out, "--- {}\n+++ {}", side("a/", before), side("b/", after));
    }
    for hunk in &hunks {
        write_hunk(&mut out, hunk, &old, &new);
    }
    out
}

fn write_hunk(out: &mut String, ops: &[DiffOp], old: &[&str], new: &[&str]) {
    let (Some(first), Some(last)) = (ops.first(), ops.last()) else {
        return;
    };
    let old_range = first.old_range().start..last.old_range().end;
    let new_range = first.new_range().start..last.new_range().end;
    // An empty range is addressed by the line before it.
    let side = |range: &std::ops::Range<usize>| match range.len() {
        0 => format!("{},0", range.start),
        1 => (range.start + 1).to_string(),
        len => format!("{},{len}", range.start + 1),
    };
    let _ = writeln!(out, "@@ -{} +{} @@", side(&old_range), side(&new_range));
    for op in ops {
        if let DiffOp::Equal { .. } = op {
            write_lines(out, ' ', &old[op.old_range()]);
        } else {
            write_lines(out, '-', &old[op.old_range()]);
            write_lines(out, '+', &new[op.new_range()]);
        }
    }
}

fn write_lines(out: &mut String, sign: char, lines: &[&str]) {
    for line in lines {
        out.push(sign);
        out.push_str(line);
        if !line.ends_with('\n') {
            out.push_str("\n\\ No newline at end of file\n");
        }
    }
}

/// Header paths use `/` on every platform.
fn slashed(path: &Path) -> String {
    let parts: Vec<_> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy()),
            _ => None,
        })
        .collect();
    parts.join("/")
}

/// A name as git writes it: in quotes, with escapes, when it holds a
/// character that would break the line it stands on.
fn git_name(prefix: &str, path: &str) -> String {
    if !path.contains(|c: char| c.is_control() || c == '"' || c == '\\') {
        return format!("{prefix}{path}");
    }
    let mut quoted = format!("\"{prefix}");
    for c in path.chars() {
        match c {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\t' => quoted.push_str("\\t"),
            '\n' => quoted.push_str("\\n"),
            c if c.is_control() => {
                let mut utf8 = [0; 4];
                for byte in c.encode_utf8(&mut utf8).bytes() {
                    let _ = write!(quoted, "\\{byte:03o}");
                }
            }
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// A path on a `---` or `+++` line. Like git, a name with a space is
/// followed by a tab so that its end is unambiguous.
fn header_path(prefix: &str, path: &str) -> String {
    let name = git_name(prefix, path);
    if path.contains(' ') && !name.starts_with('"') {
        format!("{name}\t")
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_line_with_its_context_under_git_headers() {
        let before = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n";
        let after = "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\n";
        assert_eq!(
            unified(Path::new("pkg/file.go"), Some(before), Some(after)),
            "diff --git a/pkg/file.go b/pkg/file.go\n\
             --- a/pkg/file.go\n\
             +++ b/pkg/file.go\n\
             @@ -2,7 +2,7 @@\n \
             two\n three\n four\n-five\n+FIVE\n six\n seven\n eight\n"
        );
    }

    #[test]
    fn a_new_file_comes_from_dev_null() {
        assert_eq!(
            unified(Path::new("a.txt"), None, Some("hello\n")),
            "diff --git a/a.txt b/a.txt\n\
             new file mode 100644\n\
             --- /dev/null\n\
             +++ b/a.txt\n\
             @@ -0,0 +1 @@\n\
             +hello\n"
        );
    }

    #[test]
    fn creating_an_empty_file_is_a_change() {
        assert_eq!(
            unified(Path::new("empty"), None, Some("")),
            "diff --git a/empty b/empty\nnew file mode 100644\n"
        );
    }

    #[test]
    fn writing_into_an_existing_empty_file_keeps_both_names() {
        assert_eq!(
            unified(Path::new("log.txt"), Some(""), Some("first\n")),
            "diff --git a/log.txt b/log.txt\n--- a/log.txt\n+++ b/log.txt\n@@ -0,0 +1 @@\n\
             +first\n"
        );
        assert_eq!(
            unified(Path::new("empty.txt"), Some(""), None),
            "diff --git a/empty.txt b/empty.txt\ndeleted file mode 100644\n"
        );
    }

    #[test]
    fn a_deleted_file_goes_to_dev_null() {
        assert_eq!(
            unified(Path::new("old.txt"), Some("bye\n"), None),
            "diff --git a/old.txt b/old.txt\ndeleted file mode 100644\n--- a/old.txt\n\
             +++ /dev/null\n@@ -1 +0,0 @@\n-bye\n"
        );
    }

    #[test]
    fn equal_versions_have_no_diff() {
        assert_eq!(unified(Path::new("a"), Some("same\n"), Some("same\n")), "");
        assert_eq!(unified(Path::new("a"), Some(""), Some("")), "");
    }

    #[test]
    fn a_missing_final_newline_is_said() {
        assert_eq!(
            unified(Path::new("a"), Some("x\ny"), Some("x\ny\n")),
            "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1,2 +1,2 @@\n x\n-y\n\\ No newline at end of file\n+y\n"
        );
    }

    #[test]
    fn distant_changes_are_separate_hunks_with_their_own_ranges() {
        let before: String = (1..=20).map(|n| format!("{n}\n")).collect();
        let after = before
            .replace("2\n3\n", "2\n")
            .replace("\n18\n", "\n18\n18.5\n");
        let diff = unified(Path::new("n"), Some(&before), Some(&after));
        let headers: Vec<&str> = diff.lines().filter(|line| line.starts_with("@@")).collect();
        assert_eq!(headers, ["@@ -1,6 +1,5 @@", "@@ -16,5 +15,6 @@"]);
    }

    #[test]
    fn emptying_a_file_addresses_the_new_side_by_line_zero() {
        let diff = unified(Path::new("a"), Some("gone\n"), Some(""));
        assert!(diff.ends_with("@@ -1 +0,0 @@\n-gone\n"), "{diff}");
    }

    #[test]
    fn names_that_would_break_a_header_are_written_as_git_writes_them() {
        let spaced = unified(Path::new("my notes.txt"), Some("a\n"), Some("b\n"));
        assert!(
            spaced.starts_with(
                "diff --git a/my notes.txt b/my notes.txt\n--- a/my notes.txt\t\n+++ b/my notes.txt\t\n"
            ),
            "{spaced}"
        );
        let quoted = unified(Path::new("say \"hi\"\t.txt"), Some("a\n"), Some("b\n"));
        assert!(
            quoted.contains("--- \"a/say \\\"hi\\\"\\t.txt\"\n"),
            "{quoted}"
        );
    }

    #[test]
    fn carriage_returns_stay_in_the_lines_they_end() {
        let diff = unified(Path::new("a"), Some("x\r\ny\r\n"), Some("x\r\nz\r\n"));
        assert!(diff.contains(" x\r\n-y\r\n+z\r\n"), "{diff:?}");
    }
}
