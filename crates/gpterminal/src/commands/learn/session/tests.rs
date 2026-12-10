use std::collections::VecDeque;
use std::sync::Arc;

use gpterminal_ai::fake::{FakeProvider, Reply};
use gpterminal_core::settings::{ConfigFile, Overrides};
use gpterminal_core::system::Timestamp;
use gpterminal_core::{MapEnv, NoUsage, Paths, Settings};
use gpterminal_exec::{Dialect, Interpreter, Termination};

use super::*;
use crate::commands::learn::lesson::{Check, Example, Lesson};
use crate::interrupt::Delivery;

/// A learner whose every line is known in advance, and who writes down
/// what the loop shows.
#[derive(Default)]
struct Learner {
    lines: VecDeque<Typed>,
    /// The answers to "Run it?", in order; no once they run out.
    answers: VecDeque<bool>,
    /// The answers to running an exercise's lines, in order; yes once they
    /// run out, so that the exercises of a test are there to practise.
    approvals: VecDeque<bool>,
    asked: Vec<String>,
    shown: Vec<String>,
    places: Vec<String>,
    /// Presses Ctrl-C once, when a running line first prints something.
    ctrl_c_on_output: Option<Interrupts>,
}

impl Learner {
    fn typing(lines: &[&str]) -> Learner {
        Learner {
            lines: lines
                .iter()
                .map(|line| Typed::Line((*line).to_owned()))
                .collect(),
            ..Learner::default()
        }
    }

    fn shown_from(&self, start: &str) -> &[String] {
        let at = self
            .shown
            .iter()
            .position(|shown| shown == start)
            .unwrap_or_else(|| panic!("`{start}` was not shown: {:#?}", self.shown));
        &self.shown[at..]
    }

    fn saw(&self, line: &str) -> bool {
        self.shown.iter().any(|shown| shown == line)
    }
}

#[async_trait]
impl Console for Learner {
    async fn read_line(&mut self, place: Place<'_>) -> Typed {
        self.places.push(place.within.to_owned());
        self.lines.pop_front().unwrap_or(Typed::End)
    }

    async fn confirm(&mut self, verdict: &Verdict) -> bool {
        self.asked.push(verdict.command().to_owned());
        self.answers.pop_front().unwrap_or(false)
    }

    async fn approve(&mut self, setup: &[Verdict], check: Option<&Verdict>) -> bool {
        let mut parts = Vec::new();
        if !setup.is_empty() {
            let lines: Vec<&str> = setup.iter().map(Verdict::command).collect();
            parts.push(format!("setup: {}", lines.join("; ")));
        }
        if let Some(check) = check {
            parts.push(format!("check: {}", check.command()));
        }
        self.shown
            .push(format!("asked to run: {}", parts.join(" | ")));
        self.approvals.pop_front().unwrap_or(true)
    }

    fn show(&mut self, item: Show<'_>) {
        let shown = match item {
            Show::Opening { title, .. } => format!("opening: {title}"),
            Show::Step {
                number,
                total,
                step,
            } => format!("step {number}/{total}: {}", step.title),
            Show::Offer(offer) => match offer {
                Offer::Concept => "concept".to_owned(),
                Offer::Exercise(exercise) => format!("exercise: {}", exercise.task),
                Offer::LeftOut(why) => format!("left out: {why}"),
            },
            Show::Output(bytes) => {
                if let Some(interrupts) = self.ctrl_c_on_output.take() {
                    interrupts.deliver(Termination::Interrupt);
                }
                format!("output: {}", String::from_utf8_lossy(bytes).trim_end())
            }
            Show::Waiting(label) => format!("waiting: {label}"),
            Show::AnswerText(piece) => format!("answer: {piece}"),
            Show::AnswerEnd => "answer end".to_owned(),
            Show::Correct { remark: None } => "correct".to_owned(),
            Show::Correct {
                remark: Some(remark),
            } => format!("correct: {remark}"),
            Show::NotYet { remark } => format!("not yet: {remark}"),
            Show::Hint {
                number,
                total,
                text,
            } => format!("hint {number}/{total}: {text}"),
            Show::Solution(command) => format!("solution: {command}"),
            Show::Note(text) => format!("note: {text}"),
            Show::Caution(text) => format!("caution: {text}"),
            Show::Cancelled => "cancelled".to_owned(),
            Show::Complete { tally, recap } => format!(
                "complete: {} of {} solved, {} skipped, {} shown | {recap}",
                tally.solved, tally.exercises, tally.skipped, tally.revealed
            ),
        };
        self.shown.push(shown);
    }
}

/// Everything a sitting needs, in directories of its own.
struct Desk {
    _state: tempfile::TempDir,
    root: tempfile::TempDir,
    fake: FakeProvider,
    client: Client,
    interrupts: Interrupts,
    redactor: Redactor,
    runner: Runner,
    store: LessonStore,
    clock: Clock,
}

const NOW: i64 = 1_800_000_000;

impl Desk {
    fn new() -> Desk {
        let state = tempfile::tempdir().expect("tempdir");
        let settings = Settings::resolve(
            &ConfigFile::default(),
            &MapEnv::new(),
            &Overrides::default(),
        )
        .expect("default settings");
        let fake = FakeProvider::new();
        Desk {
            store: LessonStore::new(&Paths::at(state.path())),
            _state: state,
            root: tempfile::tempdir().expect("tempdir"),
            client: Client::new(Arc::new(fake.clone()), &settings, Arc::new(NoUsage)),
            fake,
            interrupts: Interrupts::new(),
            redactor: Redactor::new(),
            runner: Runner::new(Interpreter::for_model(Some("/bin/sh")))
                .timeout(Some(LINE_TIMEOUT)),
            clock: Clock::fixed(Timestamp::from_unix_seconds(NOW).expect("a timestamp")),
        }
    }

    async fn sit(&self, record: &mut Record, learner: &mut Learner) -> Ending {
        let practice = Practice {
            client: &self.client,
            interrupts: &self.interrupts,
            redactor: &self.redactor,
            runner: &self.runner,
            policy: Policy::new(Dialect::Posix),
            store: &self.store,
            clock: &self.clock,
            name: "files",
            root: self.root.path(),
        };
        practice.run(record, learner).await.expect("the sitting")
    }

    fn step_dir(&self, number: usize) -> PathBuf {
        self.root.path().join(format!("step-{number}"))
    }

    fn saved(&self) -> Record {
        self.store
            .load("files")
            .expect("the saved lesson")
            .expect("a saved lesson")
    }
}

fn concept(title: &str) -> Step {
    Step {
        title: title.to_owned(),
        explain: "Words.".to_owned(),
        example: Some(Example {
            command: "ls".to_owned(),
            explain: "lists".to_owned(),
        }),
        exercise: None,
    }
}

fn exercise(title: &str, setup: &[&str], check: Check, solution: &str) -> Step {
    Step {
        exercise: Some(Exercise {
            task: format!("Task of {title}."),
            setup: setup.iter().map(|line| (*line).to_owned()).collect(),
            check,
            hints: vec!["first hint".to_owned(), "second hint".to_owned()],
            solution: solution.to_owned(),
            interactive: false,
        }),
        ..concept(title)
    }
}

fn copy_step() -> Step {
    exercise(
        "Copy",
        &["mkdir docs", "echo one > docs/a.txt"],
        Check::Command {
            run: "test -f docs/b.txt".to_owned(),
        },
        "cp docs/a.txt docs/b.txt",
    )
}

fn marker_step() -> Step {
    exercise(
        "Mark",
        &[],
        Check::FileExists {
            path: "marker".to_owned(),
        },
        "touch marker",
    )
}

fn record(steps: Vec<Step>) -> Record {
    let lesson = Lesson {
        title: "Files".to_owned(),
        summary: "Work with files.".to_owned(),
        steps,
        recap: "- recap".to_owned(),
    };
    Record::new(
        "files",
        "beginner",
        "OS: TestOS 1".to_owned(),
        lesson,
        Timestamp::from_unix_seconds(NOW - 60).expect("a timestamp"),
    )
}

fn statuses(record: &Record) -> Vec<(Status, u32)> {
    record
        .steps
        .iter()
        .map(|step| (step.status, step.attempts))
        .collect()
}

#[tokio::test]
async fn a_lesson_runs_from_its_first_step_to_the_recap() {
    let desk = Desk::new();
    desk.fake
        .reply(Reply::new().text("You listed the files,\nbut did not copy one."));
    desk.fake
        .reply(Reply::new().text(r#"{"pass": false, "feedback": "That printed another word."}"#));
    desk.fake
        .reply(Reply::new().text(r#"{"pass": true, "feedback": "Exactly the word."}"#));
    let mut record = record(vec![
        concept("Idea"),
        copy_step(),
        exercise(
            "List",
            &["mkdir docs", "touch docs/a.txt"],
            Check::OutputContains {
                text: "a.txt".to_owned(),
            },
            "ls docs",
        ),
        exercise("Say", &[], Check::Judge, "echo done"),
    ]);
    let mut learner = Learner::typing(&[
        "",
        "ls docs",
        "hint",
        "",
        "cp docs/a.txt docs/b.txt",
        "",
        "ls docs",
        "",
        "echo nope",
        "echo done",
        "",
    ]);

    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Finished);

    assert_eq!(
        learner.shown,
        [
            "opening: Files",
            "step 1/4: Idea",
            "concept",
            "step 2/4: Copy",
            "asked to run: setup: mkdir docs; echo one > docs/a.txt | check: test -f docs/b.txt",
            "waiting: preparing the exercise",
            "exercise: Task of Copy.",
            "output: a.txt",
            "waiting: looking at what went wrong",
            "not yet: You listed the files, but did not copy one.",
            "hint 1/2: first hint",
            "note: the exercise is not solved yet; type skip to move on",
            "correct",
            "note: press enter for the next step",
            "step 3/4: List",
            "asked to run: setup: mkdir docs; touch docs/a.txt",
            "waiting: preparing the exercise",
            "exercise: Task of List.",
            "output: a.txt",
            "correct",
            "note: press enter for the next step",
            "step 4/4: Say",
            "exercise: Task of Say.",
            "output: nope",
            "waiting: checking the attempt",
            "not yet: That printed another word.",
            "output: done",
            "waiting: checking the attempt",
            "correct: Exactly the word.",
            "note: press enter to finish the lesson",
            "complete: 3 of 3 solved, 0 skipped, 0 shown | - recap",
        ]
    );
    assert_eq!(
        statuses(&record),
        [
            (Status::Passed, 0),
            (Status::Passed, 2),
            (Status::Passed, 1),
            (Status::Passed, 2)
        ]
    );
    assert_eq!(record.current_step, 4);
    assert_eq!(record.finished_at, Timestamp::from_unix_seconds(NOW));
    // What was typed is the lesson's history, empty lines aside.
    assert_eq!(
        record.history,
        [
            "ls docs",
            "hint",
            "cp docs/a.txt docs/b.txt",
            "ls docs",
            "echo nope",
            "echo done"
        ]
    );
    assert_eq!(desk.saved(), record);

    // Each step had a directory of its own, built by its setup.
    assert!(desk.step_dir(2).join("docs/b.txt").is_file());
    assert!(!desk.step_dir(3).join("docs/b.txt").exists());
    assert!(desk.step_dir(4).read_dir().unwrap().next().is_none());

    let requests = desk.fake.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(desk.fake.unused_replies(), 0);
    let remark_data = requests[0].messages[1].text().into_owned();
    assert!(remark_data.contains("The learner's command:\n```\nls docs\n```"));
    assert!(remark_data.contains("`test -f docs/b.txt` must succeed afterwards"));
    assert!(remark_data.ends_with("Exit status:\n```\n0\n```\n\nOutput:\n```\na.txt\n```"));
    assert!(requests[1].json, "a verdict is asked for as JSON");
    assert!(
        requests[2].messages[1]
            .text()
            .contains("The learner's command:\n```\necho done\n```")
    );
    assert!(requests[0].messages[0].text().ends_with("OS: TestOS 1"));
}

#[tokio::test]
async fn a_line_the_policy_denies_never_reaches_the_runner() {
    // Nothing in this line is dangerous; the policy denies it because it
    // nests further than it will follow.
    let mut denied = "touch marker".to_owned();
    for _ in 0..40 {
        denied = format!("echo $({denied})");
    }
    let verdict = Policy::new(Dialect::Posix).classify(&denied);
    assert!(verdict.is_denied(), "the test needs a denied line");

    let desk = Desk::new();
    let mut record = record(vec![marker_step()]);
    let mut learner = Learner::typing(&[&denied]);
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Quit);

    assert!(!desk.step_dir(1).join("marker").exists());
    assert_eq!(
        learner.shown[3..],
        [format!(
            "caution: not run: the safety policy blocks this command ({})",
            verdict.reason_line()
        )]
    );
    assert_eq!(
        learner.asked,
        Vec::<String>::new(),
        "a denial is not asked about"
    );
    assert_eq!(statuses(&record), [(Status::Pending, 0)]);
    assert_eq!(desk.fake.requests().len(), 0);
}

#[tokio::test]
async fn a_line_that_needs_confirmation_runs_only_after_a_yes() {
    let line = "rm -rf ./old && touch marker";
    assert_eq!(
        Policy::new(Dialect::Posix).classify(line).decision(),
        Decision::NeedsConfirm,
        "the test needs a line the policy wants confirmed"
    );
    let desk = Desk::new();
    let mut record = record(vec![marker_step()]);
    let mut learner = Learner::typing(&[line, line]);
    learner.answers = VecDeque::from([false, true]);
    desk.sit(&mut record, &mut learner).await;

    assert_eq!(learner.asked, [line, line]);
    assert_eq!(
        learner.shown[3..],
        [
            "note: not run",
            "correct",
            "note: press enter to finish the lesson"
        ]
    );
    assert!(desk.step_dir(1).join("marker").is_file());
    assert_eq!(statuses(&record), [(Status::Passed, 1)]);
}

#[tokio::test]
async fn lines_that_reach_outside_never_run_and_the_others_only_on_a_yes() {
    let desk = Desk::new();
    let victim = desk.root.path().join("victim.txt");
    std::fs::write(&victim, "keep me\n").unwrap();
    let escapes = exercise(
        "Escape",
        &["touch made", "printf x > ../escaped.txt"],
        Check::ExitCode { code: 0 },
        "true",
    );
    let deletes = exercise(
        "Delete",
        &["touch made"],
        Check::Command {
            run: "rm -f ../victim.txt".to_owned(),
        },
        "true",
    );
    let declined = exercise(
        "Clean",
        &["touch made", "rm -rf ./old"],
        Check::ExitCode { code: 0 },
        "true",
    );
    let failing = exercise(
        "Broken",
        &["touch made", "cat no-such-file", "touch later"],
        Check::ExitCode { code: 0 },
        "true",
    );
    let mut record = record(vec![escapes, deletes, declined, failing]);
    // The second step is left with a try at its exercise first.
    let mut learner = Learner::typing(&["", "true", "", "", ""]);
    learner.approvals = VecDeque::from([false, true]);

    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Finished);

    assert_eq!(
        learner.shown,
        [
            "opening: Files",
            "step 1/4: Escape",
            "left out: its setup reaches outside the practice directory: `../escaped.txt`",
            "step 2/4: Delete",
            "left out: its check reaches outside the practice directory: `../victim.txt`",
            "step 3/4: Clean",
            "asked to run: setup: touch made; rm -rf ./old",
            "left out: you chose not to run its commands",
            "step 4/4: Broken",
            "asked to run: setup: touch made; cat no-such-file; touch later",
            "waiting: preparing the exercise",
            "left out: its setup failed: `cat no-such-file` ended with status 1",
            "complete: 0 of 4 solved, 4 skipped, 0 shown | - recap",
        ]
    );
    // Not one line of a setup that was refused or declined ran, a setup
    // that failed stopped where it failed, and a line typed at a step whose
    // exercise is left out ran but checked nothing.
    assert!(!desk.root.path().join("escaped.txt").exists());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me\n");
    for step in 1..=3 {
        assert!(!desk.step_dir(step).join("made").exists(), "step {step}");
    }
    assert!(desk.step_dir(4).join("made").exists());
    assert!(!desk.step_dir(4).join("later").exists());
    assert_eq!(statuses(&record), [(Status::Skipped, 0); 4]);
    assert_eq!(desk.fake.requests().len(), 0);
}

#[tokio::test]
async fn an_exercise_that_is_left_out_still_has_its_hints_and_solution() {
    let desk = Desk::new();
    desk.fake
        .reply(Reply::new().text("`true` always succeeds."));
    let mut record = record(vec![exercise(
        "Escape",
        &["touch ../outside"],
        Check::ExitCode { code: 0 },
        "true",
    )]);
    let mut learner = Learner::typing(&["hint", "hint", "hint", "solution", ""]);
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Finished);

    assert_eq!(
        learner
            .shown_from("left out: its setup reaches outside the practice directory: `../outside`"),
        [
            "left out: its setup reaches outside the practice directory: `../outside`",
            "hint 1/2: first hint",
            "hint 2/2: second hint",
            "note: no more hints; type solution to see the answer",
            "solution: true",
            "waiting: asking the tutor",
            "answer: `true` always succeeds.",
            "answer end",
            "note: press enter to finish the lesson",
            "complete: 0 of 1 solved, 0 skipped, 1 shown | - recap",
        ]
    );
    assert_eq!(statuses(&record), [(Status::Revealed, 0)]);
}

#[tokio::test]
async fn hints_run_out_the_solution_is_recorded_as_shown_and_stays_so() {
    let desk = Desk::new();
    desk.fake
        .reply(Reply::new().text("`cp` copies ").text("its first operand."));
    let mut record = record(vec![copy_step()]);
    let mut learner = Learner::typing(&[
        "hint",
        "hint",
        "hint",
        "solution",
        "cp docs/a.txt docs/b.txt",
        "",
    ]);
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Finished);

    assert_eq!(
        learner.shown_from("hint 1/2: first hint"),
        [
            "hint 1/2: first hint",
            "hint 2/2: second hint",
            "note: no more hints; type solution to see the answer",
            "solution: cp docs/a.txt docs/b.txt",
            "waiting: asking the tutor",
            "answer: `cp` copies ",
            "answer: its first operand.",
            "answer end",
            "note: press enter to finish the lesson",
            // Typing it afterwards is practice, not a pass.
            "complete: 0 of 1 solved, 0 skipped, 1 shown | - recap",
        ]
    );
    assert_eq!(statuses(&record), [(Status::Revealed, 0)]);
    let asked = &desk.fake.requests()[0];
    assert!(asked.messages[0].text().contains("Reference solution:"));
    assert!(
        asked.messages[1]
            .text()
            .starts_with("The learner has been shown the solution.")
    );
}

#[tokio::test]
async fn the_solution_is_offered_after_three_failures_and_a_silent_tutor_costs_only_the_remark() {
    let desk = Desk::new();
    desk.fake.reply(Reply::failure(AiError::EmptyResponse));
    // A remark that is the solution is not passed on.
    desk.fake
        .reply(Reply::new().text("Run `cp docs/a.txt docs/b.txt`."));
    desk.fake
        .reply(Reply::new().text("Nothing was copied yet."));
    let mut record = record(vec![copy_step()]);
    let mut learner = Learner::typing(&["true", "true", "false"]);
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Quit);

    let remarks: Vec<&String> = learner
        .shown
        .iter()
        .filter(|shown| shown.starts_with("not yet") || shown.starts_with("note"))
        .collect();
    assert_eq!(
        remarks,
        [
            "not yet: that did not do what the task asks; `hint` gives a nudge",
            "not yet: that did not do what the task asks; `hint` gives a nudge",
            "note: exit status 1",
            "not yet: Nothing was copied yet.",
            "note: type solution to see the answer, or hint for a nudge",
        ]
    );
    assert_eq!(statuses(&record), [(Status::Pending, 3)]);
    assert_eq!(desk.saved(), record, "every attempt is saved as it is made");
}

#[tokio::test]
async fn skip_back_and_quit_move_through_the_lesson_and_a_resumed_one_starts_fresh() {
    let desk = Desk::new();
    desk.fake.reply(Reply::new().text("Nothing was copied."));
    let mut record = record(vec![concept("Idea"), copy_step(), marker_step()]);
    let mut learner = Learner::typing(&[
        "back",
        "skip",
        "touch docs/left-behind",
        "skip",
        "back",
        "cp docs/a.txt docs/b.txt",
        "",
        "quit",
    ]);
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Quit);

    assert!(learner.saw("note: this is the first step"));
    assert_eq!(
        statuses(&record),
        [
            (Status::Passed, 0),
            // Skipped first, solved on the way back: a skip is not final.
            (Status::Passed, 2),
            (Status::Pending, 0)
        ]
    );
    assert_eq!(record.current_step, 2);
    assert_eq!(record.finished_at, None);
    assert_eq!(desk.saved(), record);
    // Coming back to a step gives it a fresh directory.
    assert!(!desk.step_dir(2).join("docs/left-behind").exists());

    let mut resumed = desk.saved();
    let mut learner = Learner::typing(&["exit"]);
    assert_eq!(desk.sit(&mut resumed, &mut learner).await, Ending::Quit);
    assert_eq!(
        learner.shown,
        [
            "opening: Files",
            "note: continuing at step 3 of 3",
            "step 3/3: Mark",
            "exercise: Task of Mark.",
        ]
    );
}

#[tokio::test]
async fn cd_moves_the_learner_but_never_out_of_the_step_s_directory() {
    let desk = Desk::new();
    desk.fake
        .reply(Reply::new().text("A link is not the marker."));
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let mut record = record(vec![exercise(
        "Move",
        &["mkdir -p docs/deep"],
        Check::FileExists {
            path: "docs/deep/marker".to_owned(),
        },
        "touch docs/deep/marker",
    )]);
    let link_out = format!("ln -s '{}' out", elsewhere.path().display());
    let mut learner = Learner::typing(&[
        &link_out,
        "cd docs/deep",
        "cd ../../..",
        "cd /",
        "cd ../../out",
        "cd nowhere",
        "touch marker",
        "cd",
        "cd -",
    ]);
    // Whatever of this the policy wants confirmed is the learner's to run.
    learner.answers = VecDeque::from([true; 9]);
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Quit);

    let deep = Path::new("docs").join("deep").display().to_string();
    assert_eq!(
        learner.places,
        ["", "", &deep, &deep, &deep, &deep, &deep, &deep, "", &deep]
    );
    let cautions: Vec<&String> = learner
        .shown
        .iter()
        .filter(|shown| shown.starts_with("caution"))
        .collect();
    assert_eq!(cautions.len(), 4, "{cautions:#?}");
    for refused in &cautions[..3] {
        assert_eq!(
            refused.as_str(),
            "caution: cd: the lesson stays inside its practice directory"
        );
    }
    assert!(cautions[3].starts_with("caution: cd: "), "{}", cautions[3]);
    // The line after the moves ran where they led, and a `cd` is no
    // attempt at the exercise.
    assert!(desk.step_dir(1).join("docs/deep/marker").is_file());
    assert!(learner.saw("correct"));
    assert_eq!(statuses(&record), [(Status::Passed, 2)]);
    assert!(elsewhere.path().read_dir().unwrap().next().is_none());
}

#[tokio::test]
async fn a_check_that_a_link_leads_outside_is_not_made() {
    let desk = Desk::new();
    let elsewhere = tempfile::tempdir().expect("tempdir");
    std::fs::write(elsewhere.path().join("marker"), "").unwrap();
    let mut record = record(vec![marker_step()]);
    let link = format!(
        "ln -s '{}' marker",
        elsewhere.path().join("marker").display()
    );
    let mut learner = Learner::typing(&[&link]);
    learner.answers = VecDeque::from([true]);
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Quit);

    assert_eq!(
        learner.shown[3..],
        [
            "caution: this attempt could not be checked: its path `marker` leads outside the \
             practice directory",
            "note: try again, or type skip to move on or solution to see the answer",
        ]
    );
    assert_eq!(statuses(&record), [(Status::Pending, 0)]);
}

#[tokio::test]
async fn questions_go_to_the_tutor_with_the_step_and_what_was_tried() {
    let desk = Desk::new();
    desk.fake
        .reply(Reply::new().text("Listing copies nothing."));
    desk.fake.reply(Reply::new().text("It names the copy."));
    desk.fake
        .reply(Reply::new().text("Think of a photocopier."));
    desk.fake.reply(Reply::failure(AiError::InvalidRequest {
        message: "no such model".to_owned(),
    }));
    let mut record = record(vec![copy_step()]);
    let mut learner = Learner::typing(&[
        "ls",
        "? what is the second operand",
        "explain",
        "?",
        "? and now",
    ]);
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Quit);

    let talk = learner.shown_from("waiting: asking the tutor");
    assert_eq!(
        talk[..9],
        [
            "waiting: asking the tutor",
            "answer: It names the copy.",
            "answer end",
            "waiting: asking the tutor",
            "answer: Think of a photocopier.",
            "answer end",
            "note: type the question after the ?",
            "waiting: asking the tutor",
            "answer end",
        ]
    );
    assert_eq!(talk.len(), 10);
    assert!(
        talk[9].starts_with("caution: the tutor could not answer: ")
            && talk[9].contains("no such model"),
        "{}",
        talk[9]
    );
    // The first request was for the remark on the failed attempt.
    let requests = &desk.fake.requests()[1..];
    assert_eq!(requests.len(), 3);
    let first = &requests[0].messages;
    assert!(first[0].text().contains("step 1 of 1, \"Copy\""));
    assert_eq!(
        first[1].text(),
        "The exercise is not solved yet.\n\
         \n\
         Question:\n```\nwhat is the second operand\n```\n\
         \n\
         What the learner ran before asking:\n```\n$ ls\n(exit status 0)\ndocs\n```"
    );
    assert!(!requests[0].json);
    // The talk so far goes with the next message; a failed one is dropped.
    let second = &requests[1].messages;
    assert_eq!(second.len(), 4);
    assert_eq!(second[2].text(), "It names the copy.");
    assert!(second[3].text().contains("Explain this step again"));
    assert_eq!(requests[2].messages.len(), 6);
    // A question is no attempt.
    assert_eq!(statuses(&record), [(Status::Pending, 1)]);
}

#[tokio::test]
async fn a_verdict_that_cannot_be_had_leaves_the_attempt_unjudged() {
    let desk = Desk::new();
    desk.fake.reply(Reply::new().text("It looks fine to me."));
    desk.fake.reply(Reply::new().text("Still fine."));
    desk.fake.reply(Reply::failure(AiError::InvalidRequest {
        message: "no such model".to_owned(),
    }));
    let mut record = record(vec![exercise("Say", &[], Check::Judge, "echo done")]);
    let mut learner = Learner::typing(&["echo done", "echo done"]);
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Quit);

    let cautions: Vec<&String> = learner
        .shown
        .iter()
        .filter(|shown| shown.starts_with("caution"))
        .collect();
    assert_eq!(cautions.len(), 2);
    assert!(
        cautions[0].starts_with(
            "caution: this attempt could not be checked: the tutor's verdict cannot be used: "
        ),
        "{}",
        cautions[0]
    );
    assert!(
        cautions[1]
            .starts_with("caution: this attempt could not be checked: the tutor gave no verdict: ")
            && cautions[1].contains("no such model"),
        "{}",
        cautions[1]
    );
    // The model was asked again once with what was wrong with its reply.
    assert_eq!(desk.fake.requests().len(), 3);
    assert_eq!(statuses(&record), [(Status::Pending, 0)]);
}

#[tokio::test]
async fn ctrl_c_twice_ctrl_d_or_a_stopped_command_end_the_sitting_with_progress_kept() {
    let desk = Desk::new();
    let mut record = record(vec![concept("Idea"), marker_step()]);
    let mut learner = Learner {
        lines: VecDeque::from([
            Typed::Line(String::new()),
            Typed::Interrupted,
            Typed::Line("touch marker".to_owned()),
            Typed::Interrupted,
            Typed::Interrupted,
        ]),
        ..Learner::default()
    };
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Quit);
    let asked_twice = learner
        .shown
        .iter()
        .filter(|shown| *shown == "note: press ctrl+c again to quit, or type quit")
        .count();
    assert_eq!(asked_twice, 2, "a line in between starts the count again");
    assert_eq!(desk.saved().steps[1].status, Status::Passed);
    assert_eq!(desk.saved().current_step, 1);

    // The end of input leaves at once.
    let mut learner = Learner::default();
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Quit);

    // A command that was told to stop does not go on to the next prompt.
    desk.interrupts.deliver(Termination::Terminate);
    let mut learner = Learner::typing(&["touch never"]);
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Stopped);
    assert_eq!(learner.places, Vec::<String>::new());
}

#[tokio::test]
async fn ctrl_c_stops_the_running_line_only_and_it_is_no_attempt() {
    let desk = Desk::new();
    let mut record = record(vec![marker_step()]);
    // Were the line not stopped, the test would wait out the sleep and
    // then fail on what was shown.
    let mut learner = Learner {
        ctrl_c_on_output: Some(desk.interrupts.clone()),
        ..Learner::typing(&["echo started; sleep 30; touch marker", "touch marker"])
    };
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Quit);
    assert_eq!(
        learner.shown_from("output: started"),
        [
            "output: started",
            "cancelled",
            "correct",
            "note: press enter to finish the lesson",
        ]
    );
    assert!(desk.interrupts.stopped_by().is_none());
    assert_eq!(statuses(&record), [(Status::Passed, 1)]);
}

#[tokio::test]
async fn an_exercise_on_the_terminal_runs_uncaptured_and_is_checked_by_what_it_left() {
    let desk = Desk::new();
    let mut step = marker_step();
    step.exercise.as_mut().unwrap().interactive = true;
    let mut record = record(vec![step]);
    let mut learner = Learner::typing(&["touch marker"]);
    desk.sit(&mut record, &mut learner).await;

    assert!(
        !learner
            .shown
            .iter()
            .any(|shown| shown.starts_with("output"))
    );
    assert!(learner.saw("correct"));
    assert_eq!(statuses(&record), [(Status::Passed, 1)]);
}

#[tokio::test]
async fn ctrl_c_that_ends_a_line_on_the_terminal_is_no_attempt_and_one_taken_in_is() {
    let desk = Desk::new();
    let mut step = marker_step();
    step.exercise.as_mut().unwrap().interactive = true;
    let mut record = record(vec![step]);
    // Each line waits as a program on the terminal would until the test
    // has pressed Ctrl-C; the first then ends by it, the second takes the
    // key in and does the task. Each line has files of its own: the next
    // line can start before a poll would see that the previous one ended.
    let waits = |n: u8| format!("touch started{n}; until [ -f go{n} ]; do sleep 0.05; done");
    let mut learner = Learner::typing(&[
        &format!("{}; exit 130", waits(1)),
        &format!("{}; touch marker", waits(2)),
    ]);
    let dir = desk.step_dir(1);
    let interrupts = desk.interrupts.clone();
    let presser = tokio::spawn(async move {
        for n in 1..=2 {
            let started = dir.join(format!("started{n}"));
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while !started.exists() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "line {n} does not start"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(
                interrupts.deliver(Termination::Interrupt),
                Delivery::Operation
            );
            std::fs::write(dir.join(format!("go{n}")), "").unwrap();
        }
    });
    // A lesson that never ends fails the test instead of holding it.
    let sat = tokio::time::timeout(Duration::from_secs(60), desk.sit(&mut record, &mut learner))
        .await
        .expect("the lesson ends");
    assert_eq!(sat, Ending::Quit);
    presser.await.expect("the presser");

    assert_eq!(
        learner.shown[3..],
        [
            "cancelled",
            "correct",
            "note: press enter to finish the lesson"
        ]
    );
    assert!(desk.interrupts.stopped_by().is_none());
    assert_eq!(statuses(&record), [(Status::Passed, 1)]);
}

#[tokio::test]
async fn a_step_whose_directory_its_exercise_locked_is_entered_again() {
    let desk = Desk::new();
    let mut record = record(vec![
        concept("Idea"),
        exercise(
            "Lock",
            &["mkdir private", "touch private/notes.txt"],
            Check::ExitCode { code: 0 },
            "chmod 000 private",
        ),
    ]);
    let mut learner = Learner::typing(&["", "chmod 000 private", "back", "", "quit"]);
    assert_eq!(desk.sit(&mut record, &mut learner).await, Ending::Quit);

    assert_eq!(
        learner
            .shown
            .iter()
            .filter(|shown| *shown == "step 2/2: Lock")
            .count(),
        2
    );
    // The second visit has a fresh directory, built again by the setup.
    assert!(desk.step_dir(2).join("private/notes.txt").is_file());
    assert_eq!(record.current_step, 1);
    assert_eq!(
        statuses(&record),
        [(Status::Passed, 0), (Status::Passed, 1)]
    );
}

#[test]
fn what_cannot_be_cleared_for_a_step_is_left_for_a_directory_of_another_name() {
    let root = tempfile::tempdir().expect("tempdir");
    // Not a directory the lesson made: it stays as it is.
    std::fs::write(root.path().join("step-1"), "a file").unwrap();
    let dir = fresh_directory(root.path(), 1).expect("a directory");
    assert_ne!(dir, root.path().join("step-1"));
    assert!(
        dir.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("step-1-")
    );
    assert!(dir.read_dir().unwrap().next().is_none());
    assert_eq!(
        std::fs::read_to_string(root.path().join("step-1")).unwrap(),
        "a file"
    );

    // What an earlier visit left is cleared away.
    let again = fresh_directory(root.path(), 2).expect("a directory");
    std::fs::write(again.join("left.txt"), "").unwrap();
    assert_eq!(fresh_directory(root.path(), 2).unwrap(), again);
    assert!(again.read_dir().unwrap().next().is_none());
}

#[test]
fn a_directory_that_keeps_its_owner_out_is_removed_all_the_same() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().expect("tempdir");
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("practice");
    std::fs::create_dir_all(dir.join("private/deeper")).unwrap();
    std::fs::write(dir.join("private/deeper/notes.txt"), "").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), dir.join("out")).unwrap();
    let locked = std::fs::Permissions::from_mode(0o000);
    std::fs::set_permissions(dir.join("private/deeper"), locked.clone()).unwrap();
    std::fs::set_permissions(dir.join("private"), locked.clone()).unwrap();
    std::fs::set_permissions(elsewhere.path(), std::fs::Permissions::from_mode(0o500)).unwrap();

    remove(&dir).expect("removed");
    assert!(!dir.exists());
    remove(&dir).expect("what is not there is removed already");
    // A link inside was not followed: what it led to is as it was.
    let mode = std::fs::metadata(elsewhere.path())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o500);
    std::fs::set_permissions(elsewhere.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn what_is_typed_is_a_word_of_the_loop_a_question_or_a_command() {
    let kind = |line| match request(line) {
        Request::Next => "next".to_owned(),
        Request::Hint => "hint".to_owned(),
        Request::Solution => "solution".to_owned(),
        Request::Skip => "skip".to_owned(),
        Request::Back => "back".to_owned(),
        Request::Explain => "explain".to_owned(),
        Request::Quit => "quit".to_owned(),
        Request::Ask(question) => format!("ask {question:?}"),
        Request::Run(line) => format!("run {line:?}"),
    };
    assert_eq!(kind("   "), "next");
    assert_eq!(kind(" hint "), "hint");
    assert_eq!(kind("solution"), "solution");
    assert_eq!(kind("skip"), "skip");
    assert_eq!(kind("back"), "back");
    assert_eq!(kind("explain"), "explain");
    assert_eq!(kind("quit"), "quit");
    assert_eq!(kind("exit"), "quit");
    assert_eq!(kind("?  why -z "), "ask \"why -z\"");
    assert_eq!(kind("?"), "ask \"\"");
    // Anything else is the learner's command, as typed.
    assert_eq!(kind("exit 3"), "run \"exit 3\"");
    assert_eq!(kind("hint me"), "run \"hint me\"");
    assert_eq!(kind("ls ?.txt"), "run \"ls ?.txt\"");
}
