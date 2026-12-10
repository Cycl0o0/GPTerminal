use gpterminal_core::Paths;
use gpterminal_core::system::Timestamp;

use super::*;
use crate::commands::learn::lesson::{Check, Exercise, Lesson, Step};

fn at(seconds: i64) -> Timestamp {
    Timestamp::from_unix_seconds(seconds).expect("a timestamp")
}

fn step(with_exercise: bool) -> Step {
    Step {
        title: "A step".to_owned(),
        explain: "Words.".to_owned(),
        example: None,
        exercise: with_exercise.then(|| Exercise {
            task: "Do it.".to_owned(),
            setup: vec!["mkdir docs".to_owned()],
            check: Check::FileExists {
                path: "docs/a.txt".to_owned(),
            },
            hints: vec!["touch".to_owned()],
            solution: "touch docs/a.txt".to_owned(),
            interactive: false,
        }),
    }
}

fn record(title: &str, opened: i64) -> Record {
    let lesson = Lesson {
        title: title.to_owned(),
        summary: "A summary.".to_owned(),
        steps: vec![step(false), step(true), step(true), step(true)],
        recap: "- recap".to_owned(),
    };
    Record::new(
        "tar",
        "beginner",
        "OS: TestOS 1".to_owned(),
        lesson,
        at(opened),
    )
}

fn store() -> (tempfile::TempDir, LessonStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = LessonStore::new(&Paths::at(dir.path()));
    (dir, store)
}

#[test]
fn a_topic_becomes_a_name_of_lower_case_words_and_dashes() {
    assert_eq!(slug("tar"), "tar");
    assert_eq!(
        slug("  Undo my last Git commit!  "),
        "undo-my-last-git-commit"
    );
    assert_eq!(slug("c++ / g++"), "c-g");
    assert_eq!(slug("../../etc/passwd"), "etc-passwd");
    let long = slug(&"word ".repeat(40));
    assert!(long.len() <= 48 && !long.ends_with('-'), "{long}");

    // A topic with no ASCII letter or digit still gets a name, and another
    // such topic another one.
    let japanese = slug("圧縮と展開");
    assert!(
        japanese.starts_with("lesson-") && japanese.len() == 15,
        "{japanese}"
    );
    assert_eq!(japanese, slug(" 圧縮と展開 "));
    assert_ne!(japanese, slug("権限"));

    for name in [
        "tar",
        "undo-my-last-git-commit",
        japanese.as_str(),
        long.as_str(),
    ] {
        assert!(is_name(name), "{name}");
    }
    for name in [
        "", "../tar", "tar.json", "Tar", "-tar", "tar-", "a/b", "a b",
    ] {
        assert!(!is_name(name), "{name:?}");
    }
}

#[test]
fn topics_one_slug_cannot_tell_apart_have_second_names_that_differ() {
    let [c, c_second] = names("C");
    let [cpp, cpp_second] = names("C++");
    let [sharp, sharp_second] = names("C#");
    assert_eq!((c.as_str(), cpp.as_str(), sharp.as_str()), ("c", "c", "c"));
    assert_ne!(c_second, cpp_second);
    assert_ne!(cpp_second, sharp_second);
    assert!(c_second.starts_with("c-") && c_second.len() == 2 + HASH_CHARS);

    // Case and spacing do not make another topic, or another name.
    assert!(same_topic("Git  rebase", "git rebase"));
    assert!(!same_topic("grep", "grep の使い方"));
    assert_eq!(names("Git  rebase"), names("git rebase"));
    assert_ne!(names("grep")[1], names("grep の使い方")[1]);

    let first = format!("{} one", "word ".repeat(20));
    let second = format!("{} two", "word ".repeat(20));
    assert_eq!(names(&first)[0], names(&second)[0]);
    assert_ne!(names(&first)[1], names(&second)[1]);
    for name in names(&first).iter().chain(&names("圧縮と展開")) {
        assert!(is_name(name), "{name}");
    }
}

#[test]
fn the_history_keeps_the_last_lines_typed_without_repeats() {
    let mut record = record("Tar", 0);
    for line in ["ls", "  ls ", "", "hint", "ls"] {
        record.remember(line);
    }
    assert_eq!(record.history, ["ls", "hint", "ls"]);
    for number in 0..MAX_HISTORY + 5 {
        record.remember(&format!("echo {number}"));
    }
    assert_eq!(record.history.len(), MAX_HISTORY);
    assert_eq!(record.history[0], "echo 5");
}

#[test]
fn a_lesson_is_saved_privately_and_reads_back_as_it_was() {
    let (dir, store) = store();
    let mut saved = record("Archives", 1_800_000_000);
    saved.steps[1].settle(Status::Passed);
    saved.steps[1].attempts = 3;
    saved.current_step = 2;
    assert!(
        serde_json::to_value(&saved)
            .unwrap()
            .get("history")
            .is_none(),
        "a lesson nobody typed in has no history"
    );
    saved.remember("tar -czf a.tar.gz docs");
    store.save("tar", &saved).expect("save");

    let file = dir.path().join("learn").join("tar.json");
    let text = std::fs::read_to_string(&file).expect("the lesson file");
    let json: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["topic"], "tar");
    assert_eq!(json["level"], "beginner");
    assert_eq!(json["created_at"], "2027-01-15T08:00:00Z");
    assert_eq!(json["system"], "OS: TestOS 1");
    assert_eq!(json["lesson"]["title"], "Archives");
    assert_eq!(json["current_step"], 2);
    assert_eq!(
        json["steps"][1],
        serde_json::json!({"status": "passed", "attempts": 3})
    );
    assert_eq!(json["steps"][0]["status"], "pending");
    assert!(json.get("finished_at").is_none());
    assert_eq!(
        json["history"],
        serde_json::json!(["tar -czf a.tar.gz docs"])
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    assert_eq!(store.load("tar").expect("load"), Some(saved));
    assert_eq!(store.load("git").expect("load"), None);
}

#[test]
fn no_lessons_directory_holds_no_lesson() {
    let (dir, store) = store();
    std::fs::write(dir.path().join("learn"), "a file").unwrap();
    assert_eq!(store.load("tar").expect("no error"), None);
}

#[test]
fn a_name_that_is_no_lesson_name_reaches_no_file() {
    let (dir, store) = store();
    std::fs::write(dir.path().join("secret.json"), "{}").unwrap();
    assert_eq!(store.load("../secret").expect("no error"), None);
    assert_eq!(store.load("").expect("no error"), None);
}

#[test]
fn a_file_that_is_not_a_usable_lesson_is_an_error_with_a_way_out() {
    let (dir, store) = store();
    let learn = dir.path().join("learn");
    std::fs::create_dir_all(&learn).unwrap();
    let write = |name: &str, record: &serde_json::Value| {
        std::fs::write(learn.join(format!("{name}.json")), record.to_string()).unwrap();
    };
    let good = serde_json::to_value(record("Archives", 1)).unwrap();

    std::fs::write(learn.join("broken.json"), "{ not json").unwrap();
    let broken = store.load("broken").unwrap_err();
    assert!(
        broken
            .message()
            .contains("is not a lesson this version can use"),
        "{}",
        broken.message()
    );
    assert_eq!(
        broken.hint(),
        Some("move or remove the file, and the lesson can be started again")
    );

    let mut newer = good.clone();
    newer["schema_version"] = 2.into();
    write("newer", &newer);
    let newer = store.load("newer").unwrap_err();
    assert!(
        newer
            .message()
            .ends_with("it was written by a newer GPTerminal (format 2)"),
        "{}",
        newer.message()
    );

    let mut short = good.clone();
    short["steps"].as_array_mut().unwrap().pop();
    write("short", &short);
    let mut beyond = good.clone();
    beyond["current_step"] = 9.into();
    write("beyond", &beyond);
    for name in ["short", "beyond"] {
        let mismatch = store.load(name).unwrap_err();
        assert!(
            mismatch
                .message()
                .ends_with("its progress does not match its steps"),
            "{}",
            mismatch.message()
        );
    }

    // A member this version does not know is no reason to refuse a file.
    let mut extended = good;
    extended["added_later"] = true.into();
    write("extended", &extended);
    assert!(store.load("extended").expect("load").is_some());
}

#[test]
fn lessons_are_listed_latest_first_and_unreadable_files_apart() {
    let (dir, store) = store();
    assert!(store.list().expect("no directory yet").lessons.is_empty());

    store.save("old", &record("Old", 100)).unwrap();
    store.save("new", &record("New", 300)).unwrap();
    store.save("mid-b", &record("Middle B", 200)).unwrap();
    store.save("mid-a", &record("Middle A", 200)).unwrap();
    let learn = dir.path().join("learn");
    std::fs::write(learn.join("broken.json"), "[]").unwrap();
    std::fs::write(learn.join("notes.txt"), "not a lesson").unwrap();
    std::fs::write(learn.join("Not A Name.json"), "{}").unwrap();

    let saved = store.list().expect("list");
    let names: Vec<&str> = saved
        .lessons
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(names, ["new", "mid-a", "mid-b", "old"]);
    assert_eq!(saved.unreadable.len(), 1);
    assert_eq!(saved.unreadable[0].0, learn.join("broken.json"));
}

#[test]
fn a_solved_or_shown_exercise_keeps_its_status_and_a_skipped_one_can_be_solved() {
    let mut progress = Progress {
        status: Status::Pending,
        attempts: 0,
    };
    progress.settle(Status::Skipped);
    assert_eq!(progress.status, Status::Skipped);
    progress.settle(Status::Passed);
    assert_eq!(progress.status, Status::Passed);
    progress.settle(Status::Skipped);
    progress.settle(Status::Revealed);
    assert_eq!(progress.status, Status::Passed);

    let mut shown = Progress {
        status: Status::Revealed,
        attempts: 1,
    };
    shown.settle(Status::Passed);
    assert_eq!(shown.status, Status::Revealed);
}

#[test]
fn the_tally_counts_exercises_and_the_progress_names_the_step() {
    let mut record = record("Archives", 1);
    assert!(!record.has_progress());
    assert_eq!(record.progress(), "step 1 of 4");
    assert_eq!(
        record.tally(),
        Tally {
            exercises: 3,
            solved: 0,
            skipped: 0,
            revealed: 0
        }
    );

    // The first step only explains: reading it is no solved exercise.
    record.steps[0].settle(Status::Passed);
    record.steps[1].settle(Status::Passed);
    record.steps[2].settle(Status::Skipped);
    record.steps[3].settle(Status::Revealed);
    record.current_step = 3;
    assert!(record.has_progress());
    assert_eq!(record.progress(), "step 4 of 4");
    assert_eq!(
        record.tally(),
        Tally {
            exercises: 3,
            solved: 1,
            skipped: 1,
            revealed: 1
        }
    );

    record.current_step = 4;
    assert_eq!(record.progress(), "step 4 of 4");
    record.finished_at = Some(at(2));
    assert!(record.is_finished());
    assert_eq!(record.progress(), "complete");

    let mut tried = self::record("Archives", 1);
    tried.steps[1].attempts = 1;
    assert!(tried.has_progress(), "an attempt is progress");
}
