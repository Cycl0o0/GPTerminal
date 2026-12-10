use std::sync::Arc;

use gpterminal_ai::fake::{FakeProvider, Reply};
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::settings::Overrides;
use gpterminal_core::system::Timestamp;
use gpterminal_core::{MapEnv, NoUsage};
use gpterminal_ui::Capture;

use super::scout::Scouted;
use super::*;
use crate::cli::learn::Level;
use crate::context::load_settings;
use crate::interrupt::Interrupts;
use crate::report;

struct Desk {
    _state: tempfile::TempDir,
    capture: Capture,
    ctx: Ctx,
}

fn desk() -> Desk {
    let state = tempfile::tempdir().expect("tempdir");
    let env = MapEnv::new().with(CONFIG_DIR_VAR, state.path().to_string_lossy());
    let loaded = load_settings(&env, &Overrides::default()).expect("settings");
    let capture = Capture::plain();
    let ctx = Ctx::new(
        loaded,
        Arc::new(env),
        capture.term().clone(),
        Interrupts::new(),
    );
    Desk {
        _state: state,
        capture,
        ctx,
    }
}

fn args(topic: &[&str]) -> LearnArgs {
    LearnArgs {
        topic: topic.iter().map(|word| (*word).to_owned()).collect(),
        level: Level::Beginner,
        steps: None,
        no_practice: false,
        list: false,
        resume: None,
        keep: false,
    }
}

fn scouted() -> Scouted {
    Scouted {
        os: "TestOS 1".to_owned(),
        arch: "aarch64".to_owned(),
        shell: "zsh".to_owned(),
        package_managers: Vec::new(),
        userland: None,
        interpreter: "sh".to_owned(),
        commands: Vec::new(),
        absent: Vec::new(),
        one_word: true,
    }
}

const LESSON: &str = r#"{
    "title": "Files",
    "summary": "Make files.",
    "steps": [{"title": "Touch", "explain": "`touch` makes a file.", "example": null, "exercise": null}],
    "recap": ""
}"#;

fn record(title: &str, opened: i64) -> Record {
    let lesson = lesson::parse(LESSON).expect("a lesson").lesson;
    let mut record = Record::new(
        "files",
        "beginner",
        "OS: TestOS 1".to_owned(),
        Lesson {
            title: title.to_owned(),
            ..lesson
        },
        Timestamp::from_unix_seconds(opened).expect("a timestamp"),
    );
    record.opened_at = record.created_at;
    record
}

async fn planned(replies: &[&str]) -> (anyhow::Result<Parsed>, FakeProvider) {
    let desk = desk();
    let fake = FakeProvider::new();
    for reply in replies {
        fake.reply(Reply::new().text(*reply));
    }
    let client = Client::new(
        Arc::new(fake.clone()),
        &desk.ctx.settings,
        Arc::new(NoUsage),
    );
    let scouted = scouted();
    let brief = Brief {
        topic: "files",
        level: Level::Beginner,
        steps: None,
        scouted: &scouted,
        dialect: Dialect::Posix,
    };
    let parsed = plan(&client, &brief, &CancellationToken::new()).await;
    (parsed, fake)
}

#[tokio::test]
async fn a_reply_that_is_no_lesson_goes_back_to_the_model_once_with_the_reason() {
    let (parsed, fake) = planned(&["Here you go: a lesson about files.", LESSON]).await;
    let parsed = parsed.expect("the second reply is a lesson");
    assert_eq!(parsed.lesson.title, "Files");

    let requests = fake.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].json);
    assert_eq!(requests[0].messages.len(), 2);
    let correction = requests[1].messages[3].text().into_owned();
    assert!(
        correction.starts_with("That reply could not be used: it holds no JSON object."),
        "{correction}"
    );
}

#[tokio::test]
async fn two_unusable_lessons_are_a_failure_that_says_what_to_try() {
    let no_steps = r#"{"title": "Files", "steps": [{"title": "Touch"}]}"#;
    let (parsed, fake) = planned(&[no_steps, no_steps]).await;
    let failure = report::failure_of(parsed.expect_err("no lesson"));
    assert_eq!(
        failure.message(),
        "the model's lesson cannot be used: none of its steps can be used (step 1: `explain` \
         is missing)"
    );
    assert_eq!(
        failure.hint(),
        Some("run the command again, or try another model with `--model`")
    );
    assert_eq!(failure.exit_code(), 1);
    assert_eq!(fake.requests().len(), 2);
}

#[tokio::test]
async fn the_topic_is_the_arguments_and_without_a_terminal_it_must_be_given() {
    let desk = desk();
    assert_eq!(
        topic(&desk.ctx, &args(&["undo  my", "last\tcommit "]))
            .await
            .expect("a topic"),
        "undo my last commit"
    );

    for none in [&[][..], &[" ", ""][..]] {
        let failure = report::failure_of(topic(&desk.ctx, &args(none)).await.unwrap_err());
        assert_eq!(failure.message(), "no topic to learn was given");
        assert_eq!(failure.exit_code(), 2);
        assert_eq!(
            failure.hint(),
            Some("name a command or a task: `gpterminal learn tar`")
        );
    }

    let long = "word ".repeat(80);
    let failure = report::failure_of(topic(&desk.ctx, &args(&[&long])).await.unwrap_err());
    assert_eq!(failure.message(), "the topic is longer than 300 characters");
    assert_eq!(failure.exit_code(), 2);
}

#[test]
fn resume_means_the_named_lesson_or_the_unfinished_one_opened_last() {
    let desk = desk();
    let store = LessonStore::new(&desk.ctx.paths);

    let nothing = report::failure_of(saved(&store, None).unwrap_err());
    assert_eq!(nothing.message(), "no unfinished lesson to continue");
    assert_eq!(
        nothing.hint(),
        Some("start one with `gpterminal learn <topic>`")
    );

    let mut finished = record("Finished", 300);
    finished.finished_at = Some(finished.opened_at);
    store.save("done", &finished).unwrap();
    store.save("older", &record("Older", 100)).unwrap();
    store.save("newer", &record("Newer", 200)).unwrap();

    let (name, latest) = saved(&store, None).expect("an unfinished lesson");
    assert_eq!(
        (name.as_str(), latest.lesson.title.as_str()),
        ("newer", "Newer")
    );
    let (name, named) = saved(&store, Some("done")).expect("the named lesson");
    assert_eq!((name.as_str(), named.is_finished()), ("done", true));

    for missing in ["tar", "../done", "Done"] {
        let failure = report::failure_of(saved(&store, Some(missing)).unwrap_err());
        assert_eq!(
            failure.message(),
            format!("no saved lesson is named `{missing}`")
        );
        assert_eq!(
            failure.hint(),
            Some("`gpterminal learn --list` shows the saved lessons")
        );
    }
}

/// Where a lesson on `topic` would go, in words.
async fn placed(desk: &Desk, store: &LessonStore, topic: &str) -> String {
    match slot(&desk.ctx, store, topic, false).await.expect("a slot") {
        Slot::Free(name) => format!("free {name}"),
        Slot::Continue(name, _) => format!("continue {name}"),
        Slot::Unsaved(why) => format!("unsaved: {why}"),
    }
}

#[tokio::test]
async fn a_lesson_that_is_only_read_never_takes_a_saved_ones_place() {
    let desk = desk();
    let store = LessonStore::new(&desk.ctx.paths);
    assert_eq!(placed(&desk, &store, "files").await, "free files");

    let mut saved = record("Files", 1);
    store.save("files", &saved).unwrap();
    assert_eq!(
        placed(&desk, &store, "files").await,
        "unsaved: the one saved on this topic is kept"
    );
    let mut finished = saved.clone();
    finished.steps[0].attempts = 2;
    finished.finished_at = Some(finished.opened_at);
    store.save("files", &finished).unwrap();
    assert_eq!(
        placed(&desk, &store, "Files").await,
        "unsaved: the completed one on this topic is kept"
    );
    assert_eq!(store.load("files").unwrap(), Some(finished));

    saved.steps[0].attempts = 2;
    store.save("files", &saved).unwrap();
    assert_eq!(
        placed(&desk, &store, "files").await,
        "unsaved: the one in progress on this topic, at step 1 of 1, is kept"
    );
    assert_eq!(store.load("files").unwrap(), Some(saved));
    assert_eq!(desk.capture.err(), "");
}

#[tokio::test]
async fn a_lesson_to_practise_takes_the_place_of_one_with_nothing_to_lose() {
    let desk = desk();
    let store = LessonStore::new(&desk.ctx.paths);
    let practised = |topic: &'static str| {
        let (desk, store) = (&desk, &store);
        async move {
            match slot(&desk.ctx, store, topic, true).await.expect("a slot") {
                Slot::Free(name) => name,
                _ => panic!("the lesson saved on {topic} is not given way to"),
            }
        }
    };

    let saved = record("Files", 1);
    store.save("files", &saved).unwrap();
    assert_eq!(practised("files").await, "files");
    let mut finished = saved;
    finished.steps[0].attempts = 2;
    finished.finished_at = Some(finished.opened_at);
    store.save("files", &finished).unwrap();
    assert_eq!(practised("Files").await, "files");
}

#[tokio::test]
async fn topics_that_share_a_name_keep_a_lesson_each() {
    let desk = desk();
    let store = LessonStore::new(&desk.ctx.paths);
    let mut c = record("The C language", 1);
    c.topic = "C language".to_owned();
    c.steps[0].attempts = 1;
    store.save("c-language", &c).unwrap();

    let [first, second] = store::names("C++ language");
    assert_eq!(first, "c-language");
    assert_eq!(
        placed(&desk, &store, "C++ language").await,
        format!("free {second}")
    );
    // The same topic written another way is the same lesson.
    assert_eq!(
        placed(&desk, &store, "c  LANGUAGE").await,
        "unsaved: the one in progress on this topic, at step 1 of 1, is kept"
    );

    let mut cpp = record("The C++ language", 2);
    cpp.topic = "C++ language".to_owned();
    store.save(&second, &cpp).unwrap();
    assert_eq!(
        placed(&desk, &store, "C++ language").await,
        "unsaved: the one saved on this topic is kept",
        "its own lesson"
    );
    let mut csharp = record("The C# language", 3);
    csharp.topic = "C# language".to_owned();
    store
        .save(&store::names("C# language")[1], &csharp)
        .unwrap();
    assert_eq!(
        placed(&desk, &store, "C# language").await,
        "unsaved: the one saved on this topic is kept"
    );
    assert_eq!(store.load("c-language").unwrap(), Some(c));
    assert_eq!(store.load(&second).unwrap(), Some(cpp));
}

#[tokio::test]
async fn a_file_that_cannot_be_read_is_never_written_over() {
    let desk = desk();
    let store = LessonStore::new(&desk.ctx.paths);
    let mut newer = serde_json::to_value(record("Files", 1)).unwrap();
    newer["schema_version"] = 2.into();
    newer["current_step"] = 1.into();
    newer["from_the_future"] = true.into();
    let text = serde_json::to_string(&newer).unwrap();
    let file = desk.ctx.paths.learn_dir().join("files.json");
    std::fs::create_dir_all(desk.ctx.paths.learn_dir()).unwrap();
    std::fs::write(&file, &text).unwrap();

    // A lesson that is only read is not saved; one to practise is not made.
    let why = format!(
        "{} is not a lesson this version can use: it was written by a newer GPTerminal (format 2)",
        file.display()
    );
    assert_eq!(
        placed(&desk, &store, "files").await,
        format!("unsaved: {why}")
    );
    let failure = slot(&desk.ctx, &store, "files", true)
        .await
        .map(|_| ())
        .expect_err("no lesson to practise");
    assert_eq!(failure.to_string(), why);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    assert_eq!(desk.capture.err(), "");
}

#[tokio::test]
async fn when_every_name_holds_another_topic_s_lesson_none_is_taken() {
    let desk = desk();
    let store = LessonStore::new(&desk.ctx.paths);
    for (index, name) in store::names("files").iter().enumerate() {
        let mut other = record("Other", 1);
        other.topic = format!("something else {index}");
        store.save(name, &other).unwrap();
    }
    assert_eq!(
        placed(&desk, &store, "files").await,
        "unsaved: the names it could be saved under hold other lessons"
    );
    let failure = slot(&desk.ctx, &store, "files", true)
        .await
        .map(|_| ())
        .expect_err("no name to practise under");
    assert_eq!(
        failure.to_string(),
        "no name is left to save a lesson on this topic under"
    );
}

#[test]
fn only_a_pressed_y_replaces_a_lesson_in_progress() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let question = replace_question("step 2 of 4");
    let replaces = |code| {
        question
            .answer(KeyEvent::new(code, KeyModifiers::NONE))
            .expect("an answer")
            .is_yes()
    };
    assert!(replaces(KeyCode::Char('y')));
    assert!(replaces(KeyCode::Char('Y')));
    for keeps in [
        KeyCode::Enter,
        KeyCode::Esc,
        KeyCode::Char('n'),
        KeyCode::Char('x'),
        KeyCode::Tab,
    ] {
        assert!(!replaces(keeps), "{keeps:?}");
    }
    let capture = Capture::plain();
    let line = question.line(&capture.term().err().look()).to_string();
    assert_eq!(
        line.trim(),
        "A lesson on this topic is at step 2 of 4. Start a new one in its place?  [y] start a \
         new one  [N] continue it"
    );
}

#[test]
fn the_list_has_a_row_per_lesson_and_a_line_for_a_file_it_cannot_read() {
    let desk = desk();
    let store = LessonStore::new(&desk.ctx.paths);
    assert_eq!(
        list(&desk.ctx, &store).expect("an empty list"),
        ExitCode::SUCCESS
    );
    assert_eq!(desk.capture.out(), "");
    assert_eq!(
        desk.capture.err(),
        "· no saved lessons; start one with `gpterminal learn <topic>`\n"
    );

    let mut finished = record("Archive files", 86_400 * 2);
    finished.finished_at = Some(finished.opened_at);
    store.save("tar", &finished).unwrap();
    store
        .save("git-undo", &record("Undo a commit", 86_400 * 400))
        .unwrap();
    std::fs::write(desk.ctx.paths.learn_dir().join("broken.json"), "{").unwrap();

    assert_eq!(list(&desk.ctx, &store).expect("a list"), ExitCode::SUCCESS);
    let out = desk.capture.out();
    let rows: Vec<Vec<&str>> = out
        .lines()
        .map(|row| {
            row.split("  ")
                .filter(|cell| !cell.is_empty())
                .map(str::trim)
                .collect()
        })
        .collect();
    let day = |record: &Record| desk.ctx.clock.local(record.opened_at).date();
    assert_eq!(
        rows,
        [
            vec!["name", "title", "progress", "last opened"],
            vec![
                "git-undo",
                "Undo a commit",
                "step 1 of 1",
                &day(&record("", 86_400 * 400))
            ],
            vec!["tar", "Archive files", "complete", &day(&finished)],
        ]
    );
    let err = desk.capture.err();
    let caution = err.lines().last().expect("a caution");
    assert!(
        caution.starts_with("! skipping ") && caution.contains("broken.json: "),
        "{caution}"
    );
}

#[test]
fn a_lesson_goes_into_a_pipe_as_the_markdown_it_is() {
    let desk = desk();
    let lesson = lesson::parse(LESSON).expect("a lesson").lesson;
    print_document(&desk.ctx, &lesson).expect("printed");
    assert_eq!(
        desk.capture.out(),
        "# Files\n\nMake files.\n\n## 1. Touch\n\n`touch` makes a file.\n"
    );
}

#[tokio::test]
async fn a_finished_lesson_is_not_practised_again() {
    let desk = desk();
    let store = LessonStore::new(&desk.ctx.paths);
    let mut finished = record("Finished", 1);
    finished.finished_at = Some(finished.opened_at);
    let refused = practise(&desk.ctx, &args(&[]), &store, "files", &mut finished)
        .await
        .unwrap_err();
    let failure = report::failure_of(refused);
    assert_eq!(failure.message(), "the lesson `files` is complete");
    assert_eq!(
        failure.hint(),
        Some(
            "take a new one with `gpterminal learn files`, or read this one with `gpterminal \
             learn --resume files --no-practice`"
        )
    );
}
