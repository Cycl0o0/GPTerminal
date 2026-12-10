use gpterminal_ui::Capture;

use super::*;
use crate::commands::learn::lesson::{Check, Example, Exercise};

fn console(capture: &Capture) -> TerminalConsole<'_> {
    TerminalConsole::open(capture.term(), CancellationToken::new(), true, &[]).expect("a console")
}

fn step() -> Step {
    Step {
        title: "Create an archive".to_owned(),
        explain: "Use `-c` to **create**.".to_owned(),
        example: Some(Example {
            command: "tar -czf notes.tar.gz notes/".to_owned(),
            explain: "-c create, -z gzip".to_owned(),
        }),
        exercise: Some(Exercise {
            task: "Create the archive.".to_owned(),
            setup: Vec::new(),
            check: Check::Judge,
            hints: Vec::new(),
            solution: "tar -czf a.tar.gz a".to_owned(),
            interactive: false,
        }),
    }
}

fn lines(text: &str) -> Vec<&str> {
    text.lines().collect()
}

#[test]
fn a_step_shows_its_explanation_its_example_and_what_can_be_typed() {
    let capture = Capture::plain();
    let step = step();
    let mut console = console(&capture);
    console.show(Show::Opening {
        title: "Archives",
        summary: "Pack and unpack.",
    });
    console.show(Show::Step {
        number: 2,
        total: 6,
        step: &step,
    });
    console.show(Show::Offer(Offer::Exercise(
        step.exercise.as_ref().unwrap(),
    )));
    assert_eq!(
        lines(&capture.out()),
        [
            "",
            "Archives",
            "  Pack and unpack.",
            "",
            "Step 2 of 6 · Create an archive",
            "",
            "  Use `-c` to create.",
            "",
            "  $ tar -czf notes.tar.gz notes/",
            "  -c create, -z gzip",
            "",
            "Try it  Create the archive.",
            "        hint · skip · solution · ? ask a question · quit",
            "",
        ]
    );
    assert_eq!(capture.err(), "");
}

#[test]
fn a_step_without_practice_says_so_and_offers_to_move_on() {
    let capture = Capture::plain();
    let mut step = step();
    step.example = None;
    let mut console = console(&capture);
    console.show(Show::Step {
        number: 1,
        total: 2,
        step: &step,
    });
    console.show(Show::Offer(Offer::LeftOut("its setup failed")));
    console.show(Show::Step {
        number: 2,
        total: 2,
        step: &step,
    });
    console.show(Show::Offer(Offer::Concept));
    assert_eq!(
        lines(&capture.out()),
        [
            "",
            "Step 1 of 2 · Create an archive",
            "",
            "  Use `-c` to create.",
            "",
            "· this step's exercise is left out: its setup failed",
            "enter next · solution · ? ask a question · back · quit",
            "",
            "",
            "Step 2 of 2 · Create an archive",
            "",
            "  Use `-c` to create.",
            "",
            "enter next · ? ask a question · back · quit",
            "",
        ]
    );
}

#[test]
fn verdicts_hints_and_the_solution_go_to_the_lesson_and_notes_beside_it() {
    let capture = Capture::plain();
    let mut console = console(&capture);
    // A command that did not end its last line does not share it.
    console.show(Show::Output(b"backup.tar.gz"));
    console.show(Show::Correct {
        remark: Some("Exactly the archive."),
    });
    console.show(Show::Output(b"docs\n"));
    console.show(Show::NotYet {
        remark: "Nothing was archived.",
    });
    console.show(Show::Correct { remark: None });
    console.show(Show::Hint {
        number: 1,
        total: 2,
        text: "Which flag creates?",
    });
    console.show(Show::Solution("tar -czf a.tar.gz a"));
    console.show(Show::Note("press enter for the next step"));
    console.show(Show::Caution("not run"));
    console.show(Show::Waiting("asking the tutor"));
    assert_eq!(
        capture.out(),
        "backup.tar.gz\n\
         ✓ correct\n  Exactly the archive.\n\
         docs\n\
         ✗ not yet\n  Nothing was archived.\n\
         ✓ correct\n\
         \x20 hint 1 of 2  Which flag creates?\n\
         \x20 $ tar -czf a.tar.gz a\n"
    );
    assert_eq!(
        capture.err(),
        "· press enter for the next step\n! not run\n"
    );
}

#[test]
fn the_tutor_s_answer_is_drawn_as_markdown_as_it_arrives() {
    let capture = Capture::plain();
    let mut console = console(&capture);
    for piece in ["The flag `-z` runs ", "**gzip**.\n\n- one\n", "- two\n"] {
        console.show(Show::AnswerText(piece));
    }
    console.show(Show::AnswerEnd);
    console.show(Show::Correct { remark: None });
    assert_eq!(
        lines(&capture.out()),
        [
            "",
            "  The flag `-z` runs gzip.",
            "",
            "  • one",
            "  • two",
            "",
            "✓ correct",
        ]
    );
}

#[test]
fn a_cancelled_note_starts_after_the_line_the_terminal_echoed_ctrl_c_on() {
    let capture = Capture::plain();
    let mut console = console(&capture);
    // A command was running: the echo follows its output, finished line or
    // not, and the note goes below it.
    console.show(Show::Output(b"done\n"));
    console.show(Show::Cancelled);
    console.show(Show::Output(b"partial"));
    console.show(Show::Cancelled);
    assert_eq!(capture.out(), "done\n\npartial\n");

    // A spinner or an answer being drawn is erased, and the echo with it:
    // the answer so far stays and the note follows at once.
    console.show(Show::Waiting("asking the tutor"));
    console.show(Show::Cancelled);
    console.show(Show::AnswerText("The flag `-z` "));
    console.show(Show::Cancelled);
    assert_eq!(capture.out(), "done\n\npartial\n\n  The flag `-z`\n\n");
    assert_eq!(capture.err(), "· cancelled\n".repeat(4));
}

#[test]
fn the_end_of_a_lesson_counts_the_exercises_and_shows_the_recap() {
    let capture = Capture::plain();
    let mut console = console(&capture);
    let tally = Tally {
        exercises: 6,
        solved: 4,
        skipped: 1,
        revealed: 1,
    };
    console.show(Show::Complete {
        tally,
        recap: "- `-c` creates",
    });
    assert_eq!(
        lines(&capture.out()),
        [
            "",
            "Lesson complete · 4 of 6 exercises solved, 1 skipped, 1 shown",
            "",
            "• `-c` creates",
        ]
    );

    let look = capture.term().out().look();
    let line = |exercises, solved| {
        completion_line(
            &Tally {
                exercises,
                solved,
                skipped: 0,
                revealed: 0,
            },
            &look,
        )
    };
    assert_eq!(line(0, 0), "Lesson complete");
    assert_eq!(line(1, 1), "Lesson complete · 1 of 1 exercise solved");
    assert_eq!(line(5, 5), "Lesson complete · 5 of 5 exercises solved");
}

#[test]
fn the_prompt_names_the_directory_the_learner_moved_into() {
    let capture = Capture::plain();
    let err = capture.term().err();
    assert_eq!(prompt_text("", &err.look(), &err.caps()), "learn ❯ ");
    assert_eq!(
        prompt_text("docs/deep", &err.look(), &err.caps()),
        "learn docs/deep ❯ "
    );
    // A directory name cannot draw on the prompt.
    assert_eq!(
        prompt_text("a\u{1b}[2Jb", &err.look(), &err.caps()),
        "learn a\\u{1b}[2Jb ❯ "
    );
}

fn completed(dir: &Path, line: &str, posix: bool) -> Vec<(String, bool)> {
    completed_below(dir, dir, line, posix)
}

/// What Tab offers at the end of `line` in `dir`, a directory under `top`.
fn completed_below(top: &Path, dir: &Path, line: &str, posix: bool) -> Vec<(String, bool)> {
    file_names(top, dir, line, line.len(), posix)
        .into_iter()
        .map(|suggestion| {
            // What is replaced is the word the cursor is at the end of: the
            // last one that a space no backslash escapes begins.
            let word_start = line
                .rmatch_indices(' ')
                .find(|(at, _)| !line[..*at].ends_with('\\'))
                .map_or(0, |(at, _)| at + 1);
            assert_eq!(
                (suggestion.span.start, suggestion.span.end),
                (word_start, line.len())
            );
            (suggestion.value, suggestion.append_whitespace)
        })
        .collect()
}

#[test]
fn tab_completes_the_file_names_of_the_practice_directory_and_nothing_above_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let inside = dir.path().join("practice");
    std::fs::create_dir_all(inside.join("docs")).unwrap();
    for file in [
        "notes.txt",
        "notes 2.txt",
        ".hidden",
        "docs/a.txt",
        "docs/b$.txt",
    ] {
        std::fs::write(inside.join(file), "").unwrap();
    }
    std::fs::write(dir.path().join("outside.txt"), "").unwrap();
    let value = |name: &str, space: bool| (name.to_owned(), space);

    assert_eq!(
        completed(&inside, "cat no", true),
        [value("notes\\ 2.txt", true), value("notes.txt", true)]
    );
    assert_eq!(
        completed(&inside, "ls ", true),
        [
            value("docs/", false),
            value("notes\\ 2.txt", true),
            value("notes.txt", true)
        ]
    );
    assert_eq!(completed(&inside, "ls .", true), [value(".hidden", true)]);
    assert_eq!(
        completed(&inside, "tar -cf x.tar docs/", true),
        [value("docs/a.txt", true), value("docs/b\\$.txt", true)]
    );
    assert_eq!(
        completed(&inside, "no", true).len(),
        2,
        "the first word too"
    );
    // Another interpreter has another way to quote; the name is left alone.
    assert_eq!(
        completed(&inside, "cat notes ", false),
        [
            value("docs/", false),
            value("notes 2.txt", true),
            value("notes.txt", true)
        ]
    );

    assert_eq!(completed(&inside, "cat ../", true), []);
    assert_eq!(completed(&inside, "cat docs/../../", true), []);
    let absolute = format!("cat {}/", dir.path().display());
    assert_eq!(completed(&inside, &absolute, true), []);
    assert_eq!(completed(&inside, "cat missing/", true), []);
}

#[test]
fn a_name_completed_with_escapes_completes_on_inside_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("my dir/sub dir")).unwrap();
    std::fs::write(dir.path().join("my dir/a b.txt"), "").unwrap();
    let value = |name: &str, space: bool| (name.to_owned(), space);

    assert_eq!(
        completed(dir.path(), "cat my", true),
        [value("my\\ dir/", false)]
    );
    assert_eq!(
        completed(dir.path(), "cat my\\ dir/", true),
        [
            value("my\\ dir/a\\ b.txt", true),
            value("my\\ dir/sub\\ dir/", false)
        ]
    );
    assert_eq!(
        completed(dir.path(), "cat my\\ dir/a", true),
        [value("my\\ dir/a\\ b.txt", true)]
    );
    // `~` is a home directory to the shell, whatever is here.
    std::fs::create_dir(dir.path().join("~")).unwrap();
    assert_eq!(completed(dir.path(), "ls ~/", true), []);
    assert_eq!(
        completed(dir.path(), "ls \\~", true),
        [value("\\~/", false)]
    );
}

// Making a symbolic link needs a privilege on Windows that a test run does
// not have.
#[cfg(unix)]
#[test]
fn a_link_out_of_the_step_s_directory_lists_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let elsewhere = tempfile::tempdir().expect("tempdir");
    std::fs::write(elsewhere.path().join("secret.txt"), "").unwrap();
    let top = dir.path().join("step-1");
    std::fs::create_dir_all(top.join("docs")).unwrap();
    std::fs::write(top.join("docs/a.txt"), "").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), top.join("rootlink")).unwrap();
    std::os::unix::fs::symlink("docs", top.join("inside")).unwrap();

    assert_eq!(completed(&top, "cat rootlink/", true), []);
    assert_eq!(completed(&top, "cat rootlink/se", true), []);
    // A link that stays inside is followed.
    assert_eq!(
        completed(&top, "cat inside/", true),
        [("inside/a.txt".to_owned(), true)]
    );
    // From a directory the learner moved into, nothing above the step's.
    let docs = top.join("docs");
    assert_eq!(
        completed_below(&top, &docs, "cat ", true),
        [("a.txt".to_owned(), true)]
    );
    assert_eq!(completed_below(&docs, &top, "cat ", true), []);
}

#[test]
fn the_prompt_s_history_starts_with_what_was_typed_at_the_lesson_before() {
    use reedline::{SearchDirection, SearchQuery};

    let capture = Capture::plain();
    let completer = FileNames {
        here: Arc::new(Mutex::new(Here::default())),
        posix: true,
    };
    let typed = ["tar -czf a.tar.gz docs".to_owned(), "hint".to_owned()];
    let line = editor(capture.term().err().theme(), completer, &typed);
    let recalled: Vec<String> = line
        .history()
        .search(SearchQuery::everything(SearchDirection::Forward, None))
        .expect("the history")
        .into_iter()
        .map(|item| item.command_line)
        .collect();
    assert_eq!(recalled, typed);
}

#[tokio::test]
async fn the_lines_an_exercise_runs_are_shown_before_the_learner_is_asked() {
    let capture = Capture::plain();
    let mut console = console(&capture);
    let policy = gpterminal_exec::Policy::new(gpterminal_exec::Dialect::Posix);
    let setup = [
        policy.classify("mkdir docs"),
        policy.classify("rm -rf ./old"),
    ];
    let check = policy.classify("test -f docs/a.txt");
    // Without a terminal to answer at, the answer is no.
    assert!(!console.approve(&setup, Some(&check)).await);
    let shown = capture.err();
    assert!(
        shown.starts_with(
            "· the exercise is set up with\n  $ mkdir docs\n  $ rm -rf ./old\n  risk  needs \
             confirmation: "
        ),
        "{shown}"
    );
    assert!(
        shown.contains("· an attempt is checked with\n  $ test -f docs/a.txt\n"),
        "{shown}"
    );
}
