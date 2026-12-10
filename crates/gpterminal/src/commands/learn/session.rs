//! The practice loop: one step at a time, the learner at a prompt.
//!
//! The loop decides what happens and a [`Console`] shows it and reads the
//! keyboard, so a test can sit in the learner's place. Whatever is run here
//! goes the one way a command line reaches a process: the local policy
//! classifies it, an authorisation is obtained from the verdict, and the
//! runner takes that. The learner's own lines are asked about when the
//! policy wants them confirmed. The lesson's setup and check lines were
//! written by a model: those the policy finds only read run unasked, the
//! others are shown to the learner and run on a yes, and an exercise with a
//! line the policy blocks, or one that reaches outside its directory, is
//! not offered.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use gpterminal_ai::{AiError, Client, Message};
use gpterminal_core::{Clock, Redactor};
use gpterminal_exec::{
    Authorized, Consent, Decision, Exit, Policy, Run, RunError, RunEvent, RunOutput, Runner,
    Verdict, Workspace,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::lesson::{Attempt, Exercise, Settled, Step};
use super::prompts::{self, Position, Standing, Tried};
use super::store::{LessonStore, Record, Status, Tally};
use crate::interrupt::Interrupts;

// The loop is tested with real command lines, read by the POSIX policy and
// run by `sh`. On Windows the policy confirms nearly every line, so the
// same lessons would offer no exercise there.
#[cfg(all(test, unix))]
mod tests;

/// How long one line of a lesson may run: the learner's, a setup line, a
/// check.
pub const LINE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the verdict on an attempt, or the remark on a failed one, may
/// take. The learner is waiting at the prompt.
const VERDICT_DEADLINE: Duration = Duration::from_secs(45);
const OFFER_SOLUTION_AFTER: u32 = 3;
/// How many of the learner's last lines go with a question to the tutor.
const REMEMBERED_LINES: usize = 3;
/// How many messages of the talk with the tutor are sent again.
const REMEMBERED_MESSAGES: usize = 6;

const NO_REMARK: &str = "that did not do what the task asks; `hint` gives a nudge";

/// What came from the prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typed {
    Line(String),
    /// Ctrl-C on an empty line.
    Interrupted,
    /// Ctrl-D, or a terminal that is gone.
    End,
}

/// Where the learner stands when a line is read.
#[derive(Debug, Clone, Copy)]
pub struct Place<'a> {
    /// The step's directory, which the learner cannot leave.
    pub top: &'a Path,
    /// The working directory: file names complete from here.
    pub dir: &'a Path,
    /// The same, as a path under the step's directory; empty at its top.
    pub within: &'a str,
}

/// What a step offers to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer<'a> {
    /// Nothing: the step explains.
    Concept,
    Exercise(&'a Exercise),
    /// The step has an exercise that cannot be practised here; why.
    LeftOut(&'a str),
}

/// One thing for the learner to see.
#[derive(Debug, Clone, Copy)]
pub enum Show<'a> {
    /// The lesson, before its first step.
    Opening {
        title: &'a str,
        summary: &'a str,
    },
    /// A step's text: heading, explanation, example.
    Step {
        number: usize,
        total: usize,
        step: &'a Step,
    },
    /// What the step offers to do, below its text.
    Offer(Offer<'a>),
    /// What a running command prints, as it arrives.
    Output(&'a [u8]),
    /// An answer is being waited for; whatever is shown next ends the wait.
    Waiting(&'a str),
    /// The next piece of the tutor's answer, which is markdown.
    AnswerText(&'a str),
    AnswerEnd,
    Correct {
        remark: Option<&'a str>,
    },
    NotYet {
        remark: &'a str,
    },
    Hint {
        number: usize,
        total: usize,
        text: &'a str,
    },
    Solution(&'a str),
    Note(&'a str),
    Caution(&'a str),
    /// The learner stopped what was running, with Ctrl-C. An answer that
    /// was arriving ends here, in place of [`Show::AnswerEnd`].
    Cancelled,
    Complete {
        tally: Tally,
        recap: &'a str,
    },
}

/// The learner's side of the loop.
#[async_trait]
pub trait Console: Send {
    async fn read_line(&mut self, place: Place<'_>) -> Typed;
    /// Asks whether to run a line the policy wants confirmed. Anything but
    /// a clear yes is no.
    async fn confirm(&mut self, verdict: &Verdict) -> bool;
    /// Shows the lines the lesson runs for an exercise, its setup and its
    /// check, and asks whether they may run. Anything but a clear yes is
    /// no.
    async fn approve(&mut self, setup: &[Verdict], check: Option<&Verdict>) -> bool;
    fn show(&mut self, item: Show<'_>);
}

/// How a sitting ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// The last step is done.
    Finished,
    /// The learner left; the lesson can be resumed.
    Quit,
    /// The command was told to stop.
    Stopped,
}

/// One sitting with a lesson.
pub struct Practice<'a> {
    pub client: &'a Client,
    pub interrupts: &'a Interrupts,
    /// For error texts that are shown without passing through `report`.
    pub redactor: &'a Redactor,
    /// Runs every line, under [`LINE_TIMEOUT`].
    pub runner: &'a Runner,
    /// Classifies what the learner types.
    pub policy: Policy,
    pub store: &'a LessonStore,
    pub clock: &'a Clock,
    /// The name the lesson is saved under.
    pub name: &'a str,
    /// The directory the steps' practice directories are made in.
    pub root: &'a Path,
}

enum Leave {
    Next,
    Back,
    Quit,
    Stopped,
}

/// An exercise that can be practised.
struct Ready {
    exercise: Exercise,
    /// The line of a `command` check, authorised when the step was
    /// entered; every such check has one.
    check: Option<Authorized>,
}

/// A line the learner ran, kept for the tutor.
struct Ran {
    command: String,
    exit: Exit,
    /// `None` when the line had the terminal.
    output: Option<String>,
}

/// The step the learner is on.
struct Stage {
    index: usize,
    step: Step,
    practice: Workspace,
    cwd: PathBuf,
    previous: Option<PathBuf>,
    exercise: Option<Ready>,
    hints_shown: usize,
    failures: u32,
    /// Enter moves on: there is nothing left to solve here.
    done: bool,
    /// The last thing typed was Ctrl-C on an empty line.
    asked_to_leave: bool,
    lines: Vec<Ran>,
    tutor: String,
    exchanges: Vec<Message>,
}

/// What became of a line the learner typed.
enum Executed {
    Ran(Ran),
    /// It was a `cd`: the learner moved, or was told why not.
    Moved,
    /// The learner stopped it with Ctrl-C.
    Cancelled,
}

enum Outcome {
    Passed(Option<String>),
    Failed(Option<String>),
    Unverifiable(String),
    /// The learner stopped the check; the attempt is not counted.
    Cancelled,
}

/// What a running line reports while it runs.
enum Reported {
    Output(Vec<u8>),
    HookFailed(String),
}

enum Request<'a> {
    Next,
    Hint,
    Solution,
    Skip,
    Back,
    Explain,
    Quit,
    Ask(&'a str),
    Run(&'a str),
}

fn request(line: &str) -> Request<'_> {
    match line.trim() {
        "" => Request::Next,
        "hint" => Request::Hint,
        "solution" => Request::Solution,
        "skip" => Request::Skip,
        "back" => Request::Back,
        "explain" => Request::Explain,
        // What one types to leave anything that looks like a shell.
        "quit" | "exit" => Request::Quit,
        line => match line.strip_prefix('?') {
            Some(question) => Request::Ask(question.trim()),
            None => Request::Run(line),
        },
    }
}

impl Practice<'_> {
    /// Takes the learner from the lesson's current step to its end, or to
    /// where they leave. Progress is saved as it is made.
    pub async fn run(
        &self,
        record: &mut Record,
        console: &mut dyn Console,
    ) -> anyhow::Result<Ending> {
        console.show(Show::Opening {
            title: &record.lesson.title,
            summary: &record.lesson.summary,
        });
        if record.current_step > 0 {
            console.show(Show::Note(&format!("continuing at {}", record.progress())));
        }
        loop {
            if self.stopping() {
                return Ok(Ending::Stopped);
            }
            let index = record.current_step;
            let Some(step) = record.lesson.steps.get(index).cloned() else {
                if !record.is_finished() {
                    record.finished_at = Some(self.clock.now());
                    self.save(record)?;
                }
                console.show(Show::Complete {
                    tally: record.tally(),
                    recap: &record.lesson.recap,
                });
                return Ok(Ending::Finished);
            };
            let mut stage = self.enter(record, index, step, console).await?;
            // Leaving keeps what was typed for the prompt's history; the
            // progress itself was saved as it was made.
            match self.work(record, &mut stage, console).await? {
                Leave::Next => record.current_step = index + 1,
                Leave::Back => record.current_step = index.saturating_sub(1),
                Leave::Quit => {
                    self.save(record)?;
                    return Ok(Ending::Quit);
                }
                Leave::Stopped => {
                    self.save(record)?;
                    return Ok(Ending::Stopped);
                }
            }
            self.save(record)?;
        }
    }

    fn stopping(&self) -> bool {
        self.interrupts.token().is_cancelled()
    }

    fn save(&self, record: &Record) -> anyhow::Result<()> {
        Ok(self.store.save(self.name, record)?)
    }

    /// Gives the step a fresh practice directory, prepares its exercise
    /// and shows it.
    async fn enter(
        &self,
        record: &Record,
        index: usize,
        step: Step,
        console: &mut dyn Console,
    ) -> anyhow::Result<Stage> {
        let dir = fresh_directory(self.root, index + 1).with_context(|| {
            format!(
                "cannot make a practice directory in {}",
                self.root.display()
            )
        })?;
        let practice = Workspace::new(&dir)?;

        let total = record.lesson.steps.len();
        console.show(Show::Step {
            number: index + 1,
            total,
            step: &step,
        });
        let mut left_out = None;
        let exercise = match &step.exercise {
            None => None,
            Some(exercise) => match self.prepare(exercise, practice.root(), console).await {
                Ok(check) => Some(Ready {
                    exercise: exercise.clone(),
                    check,
                }),
                Err(why) => {
                    left_out = Some(why);
                    None
                }
            },
        };
        let offer = match (&exercise, &left_out) {
            (Some(ready), _) => Offer::Exercise(&ready.exercise),
            (None, Some(why)) => Offer::LeftOut(why),
            (None, None) => Offer::Concept,
        };
        console.show(Show::Offer(offer));
        let status = record.steps[index].status;
        let done = match (&exercise, status) {
            (None, _) => true,
            (Some(_), Status::Passed) => {
                console.show(Show::Note("you solved this one; press enter to move on"));
                true
            }
            (Some(_), Status::Revealed) => {
                console.show(Show::Note(
                    "you have seen this solution; press enter to move on",
                ));
                true
            }
            (Some(_), Status::Pending | Status::Skipped) => false,
        };
        let tutor = prompts::tutor_instructions(&Position {
            lesson: &record.lesson.title,
            step: &step,
            number: index + 1,
            total,
            system: &record.system,
        });
        Ok(Stage {
            index,
            cwd: practice.root().to_path_buf(),
            practice,
            previous: None,
            exercise,
            hints_shown: 0,
            failures: 0,
            done,
            asked_to_leave: false,
            lines: Vec::new(),
            tutor,
            exchanges: Vec::new(),
            step,
        })
    }

    /// Runs the exercise's setup in `dir` and returns its check command,
    /// authorised. Unless the policy finds that every one of these lines
    /// only reads, they run only if the learner allows them. Fails with the
    /// reason the exercise cannot be offered.
    async fn prepare(
        &self,
        exercise: &Exercise,
        dir: &Path,
        console: &mut dyn Console,
    ) -> Result<Option<Authorized>, String> {
        // The lines are the model's: the switch that relaxes the policy for
        // the learner's own lines has no say over them.
        let vetted = exercise.vet(&Policy::new(self.runner.interpreter().dialect()))?;
        if !vetted.reads_only() && !console.approve(&vetted.setup, vetted.check.as_ref()).await {
            return Err("you chose not to run its commands".to_owned());
        }
        // A line that may do more than read was shown to the learner, who
        // allowed it.
        let authorize = |verdict: &Verdict| {
            let consent = if verdict.is_read_only() {
                Consent::None
            } else {
                Consent::User
            };
            verdict
                .authorize(consent)
                .map_err(|refusal| format!("`{}` may not run: {refusal}", verdict.command()))
        };
        let setup = vetted
            .setup
            .iter()
            .map(authorize)
            .collect::<Result<Vec<_>, _>>()?;
        let check = vetted.check.as_ref().map(authorize).transpose()?;
        if setup.is_empty() {
            return Ok(check);
        }

        console.show(Show::Waiting("preparing the exercise"));
        let scope = self.interrupts.scope();
        for line in &setup {
            match self
                .captured(line, dir, scope.token(), false, console)
                .await
            {
                Ok(done) if done.success() => {}
                Ok(done) if done.exit.timed_out => {
                    return Err(format!(
                        "its setup ran longer than {} seconds",
                        LINE_TIMEOUT.as_secs()
                    ));
                }
                Ok(done) => {
                    return Err(format!(
                        "its setup failed: `{}` ended with status {}",
                        line.command(),
                        done.exit.shell_code()
                    ));
                }
                Err(error) if error.is_cancelled() => {
                    return Err("its setup was cancelled".to_owned());
                }
                Err(error) => return Err(format!("its setup could not run: {error}")),
            }
        }
        Ok(check)
    }

    /// Serves the prompt of one step until the learner leaves it.
    async fn work(
        &self,
        record: &mut Record,
        stage: &mut Stage,
        console: &mut dyn Console,
    ) -> anyhow::Result<Leave> {
        loop {
            let within = stage
                .cwd
                .strip_prefix(stage.practice.root())
                .map(|within| within.display().to_string())
                .unwrap_or_default();
            let typed = console
                .read_line(Place {
                    top: stage.practice.root(),
                    dir: &stage.cwd,
                    within: &within,
                })
                .await;
            if self.stopping() {
                return Ok(Leave::Stopped);
            }
            let line = match typed {
                Typed::Line(line) => {
                    record.remember(&line);
                    line
                }
                Typed::End => return Ok(Leave::Quit),
                Typed::Interrupted if stage.asked_to_leave => return Ok(Leave::Quit),
                Typed::Interrupted => {
                    stage.asked_to_leave = true;
                    console.show(Show::Note("press ctrl+c again to quit, or type quit"));
                    continue;
                }
            };
            stage.asked_to_leave = false;

            let progress = &mut record.steps[stage.index];
            match request(&line) {
                Request::Quit => return Ok(Leave::Quit),
                Request::Back if stage.index == 0 => {
                    console.show(Show::Note("this is the first step"));
                }
                Request::Back => return Ok(Leave::Back),
                Request::Next if stage.done => {
                    // An exercise that was open here is solved or shown by
                    // now, and neither changes; one that was left out was
                    // not done.
                    progress.settle(match (&stage.step.exercise, &stage.exercise) {
                        (Some(_), None) => Status::Skipped,
                        _ => Status::Passed,
                    });
                    return Ok(Leave::Next);
                }
                Request::Next => {
                    console.show(Show::Note(
                        "the exercise is not solved yet; type skip to move on",
                    ));
                }
                Request::Skip => {
                    progress.settle(match stage.step.exercise {
                        Some(_) => Status::Skipped,
                        None => Status::Passed,
                    });
                    return Ok(Leave::Next);
                }
                // An exercise that is left out still has its hints and its
                // solution to read.
                Request::Hint => {
                    let hints = stage.step.exercise.as_ref().map(|exercise| &exercise.hints);
                    match hints.map(|hints| (hints.get(stage.hints_shown), hints.len())) {
                        None => console.show(Show::Note("this step has no exercise")),
                        Some((Some(text), total)) => {
                            console.show(Show::Hint {
                                number: stage.hints_shown + 1,
                                total,
                                text,
                            });
                            stage.hints_shown += 1;
                        }
                        Some((None, _)) => console
                            .show(Show::Note("no more hints; type solution to see the answer")),
                    }
                }
                Request::Solution => match &stage.step.exercise {
                    None => console.show(Show::Note("this step has no exercise")),
                    Some(exercise) => {
                        progress.settle(Status::Revealed);
                        self.save(record)?;
                        console.show(Show::Solution(&exercise.solution));
                        stage.done = true;
                        self.ask_tutor(stage, prompts::why_it_works(), console)
                            .await;
                        console.show(Show::Note(self.how_to_go_on(record, stage)));
                    }
                },
                Request::Explain => {
                    let standing = standing(record, stage);
                    self.ask_tutor(stage, prompts::explain_again(standing), console)
                        .await;
                }
                Request::Ask("") => {
                    console.show(Show::Note("type the question after the ?"));
                }
                Request::Ask(question) => {
                    let message = {
                        let earlier: Vec<Tried<'_>> = stage.lines.iter().map(Ran::tried).collect();
                        prompts::question(
                            question,
                            standing(record, stage),
                            &earlier,
                            self.client.redactor(),
                        )
                    };
                    self.ask_tutor(stage, message, console).await;
                }
                Request::Run(line) => self.attempt(record, stage, line, console).await?,
            }
            if self.stopping() {
                return Ok(Leave::Stopped);
            }
        }
    }

    fn how_to_go_on(&self, record: &Record, stage: &Stage) -> &'static str {
        if stage.index + 1 == record.lesson.steps.len() {
            "press enter to finish the lesson"
        } else {
            "press enter for the next step"
        }
    }

    /// Runs one line the learner typed and, while the exercise is open,
    /// checks it.
    async fn attempt(
        &self,
        record: &mut Record,
        stage: &mut Stage,
        line: &str,
        console: &mut dyn Console,
    ) -> anyhow::Result<()> {
        let verdict = self.policy.classify(line);
        let consent = match verdict.decision() {
            Decision::Denied => {
                console.show(Show::Caution(&format!(
                    "not run: the safety policy blocks this command ({})",
                    verdict.reason_line()
                )));
                return Ok(());
            }
            Decision::NeedsConfirm => {
                if !console.confirm(&verdict).await {
                    console.show(Show::Note("not run"));
                    return Ok(());
                }
                Consent::User
            }
            Decision::Allowed => Consent::None,
        };
        let authorized = match verdict.authorize(consent) {
            Ok(authorized) => authorized,
            Err(refusal) => {
                console.show(Show::Caution(&format!("not run: {refusal}")));
                return Ok(());
            }
        };

        let ran = match self.execute(&authorized, stage, console).await {
            Ok(Executed::Ran(ran)) => ran,
            Ok(Executed::Moved) => return Ok(()),
            Ok(Executed::Cancelled) => {
                console.show(Show::Cancelled);
                return Ok(());
            }
            Err(error) => {
                let problem = format!("the command could not be run: {error}");
                console.show(Show::Caution(&self.redactor.redact(&problem)));
                return Ok(());
            }
        };
        if ran.exit.timed_out {
            console.show(Show::Caution(&format!(
                "stopped: the command ran longer than {} seconds",
                LINE_TIMEOUT.as_secs()
            )));
            return Ok(());
        }
        let exit_code = ran.exit.shell_code();
        if exit_code != 0 {
            console.show(Show::Note(&format!("exit status {exit_code}")));
        }
        stage.lines.push(ran);
        if stage.lines.len() > REMEMBERED_LINES {
            stage.lines.remove(0);
        }
        if stage.done {
            return Ok(());
        }
        let (Some(ready), Some(ran)) = (&stage.exercise, stage.lines.last()) else {
            return Ok(());
        };

        let attempt = Attempt {
            exit_code,
            output: ran.output.as_deref().unwrap_or_default(),
        };
        let outcome = match &ready.check {
            Some(check) => self.check_by_command(check, stage, console).await,
            None => match ready.exercise.check.settle(&attempt, &stage.practice) {
                Some(Settled::Passed) => Outcome::Passed(None),
                Some(Settled::Failed) => Outcome::Failed(None),
                Some(Settled::Unverifiable(why)) => Outcome::Unverifiable(why),
                // A command's check has its line; what is left is the
                // model's to judge.
                None => self.judge(record, ready, ran, console).await,
            },
        };
        let outcome = match outcome {
            Outcome::Failed(None) => Outcome::Failed(Some(
                self.what_went_wrong(record, ready, ran, console).await,
            )),
            outcome => outcome,
        };

        let progress = &mut record.steps[stage.index];
        match outcome {
            Outcome::Cancelled => console.show(Show::Cancelled),
            Outcome::Unverifiable(why) => {
                console.show(Show::Caution(&format!(
                    "this attempt could not be checked: {why}"
                )));
                console.show(Show::Note(
                    "try again, or type skip to move on or solution to see the answer",
                ));
            }
            Outcome::Passed(remark) => {
                progress.attempts += 1;
                progress.settle(Status::Passed);
                self.save(record)?;
                stage.done = true;
                console.show(Show::Correct {
                    remark: remark.as_deref(),
                });
                console.show(Show::Note(self.how_to_go_on(record, stage)));
            }
            Outcome::Failed(remark) => {
                progress.attempts += 1;
                self.save(record)?;
                stage.failures += 1;
                console.show(Show::NotYet {
                    remark: remark.as_deref().unwrap_or(NO_REMARK),
                });
                if stage.failures >= OFFER_SOLUTION_AFTER {
                    console.show(Show::Note(
                        "type solution to see the answer, or hint for a nudge",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Runs an authorised line where the learner stands. A line that only
    /// changes directory moves the learner and yields nothing to check.
    async fn execute(
        &self,
        line: &Authorized,
        stage: &mut Stage,
        console: &mut dyn Console,
    ) -> Result<Executed, RunError> {
        let on_terminal = stage
            .exercise
            .as_ref()
            .is_some_and(|ready| ready.exercise.interactive);
        let scope = self.interrupts.scope();
        let (run, mut reported) = self.wired(line, &stage.cwd, scope.token(), !on_terminal);
        let moved = run
            .change_directory(Some(stage.practice.root()), stage.previous.as_deref())
            .await;
        while let Ok(reported) = reported.try_recv() {
            self.report(reported, console);
        }
        if let Some(moved) = moved? {
            // The runner says where a `cd` leads as the line spells it;
            // whether that is still the step's directory is asked of the
            // file system, links followed.
            let inside = moved.map_err(|error| error.to_string()).and_then(|dir| {
                stage
                    .practice
                    .resolve(Path::new(""), dir)
                    .map_err(|_| "the lesson stays inside its practice directory".to_owned())
            });
            match inside {
                Ok(dir) => stage.previous = Some(std::mem::replace(&mut stage.cwd, dir)),
                Err(problem) => console.show(Show::Caution(&format!("cd: {problem}"))),
            }
            return Ok(Executed::Moved);
        }
        drop(run);

        let (exit, output) = if on_terminal {
            // The command has the terminal and gets the Ctrl-C itself, so
            // none of them cancels it here: only the end of the lesson
            // does. Each one closes the open scope, and the next is to find
            // a scope too, or it would end the lesson.
            let (run, mut reported) = self.wired(line, &stage.cwd, self.interrupts.token(), false);
            let mut pressed = false;
            let exit = {
                let running = run.interactive();
                tokio::pin!(running);
                let mut scope = scope;
                loop {
                    let interrupted = scope.token();
                    tokio::select! {
                        exit = &mut running => break exit,
                        () = interrupted.cancelled() => {
                            if self.stopping() {
                                break running.await;
                            }
                            pressed = true;
                            scope = self.interrupts.scope();
                        }
                    }
                }
            };
            while let Ok(reported) = reported.try_recv() {
                self.report(reported, console);
            }
            match exit {
                // A command the key ended was stopped, as a captured one
                // is. One that took it and went on, as an editor does, made
                // an attempt like any other.
                Ok(exit) if pressed && !exit.success() => return Ok(Executed::Cancelled),
                Ok(exit) => (exit, None),
                Err(error) if error.is_cancelled() => return Ok(Executed::Cancelled),
                Err(error) => return Err(error),
            }
        } else {
            match self
                .captured(line, &stage.cwd, scope.token(), true, console)
                .await
            {
                Ok(done) => (done.exit, Some(done.output)),
                Err(error) if error.is_cancelled() => return Ok(Executed::Cancelled),
                Err(error) => return Err(error),
            }
        };
        Ok(Executed::Ran(Ran {
            command: line.command().to_owned(),
            exit,
            output,
        }))
    }

    /// A run of `line` in `dir` whose output, when `live`, and whose hook
    /// failures arrive on the returned queue. The runner's sink may not
    /// block and the console may, so the two are a queue apart.
    fn wired<'r>(
        &'r self,
        line: &'r Authorized,
        dir: &Path,
        cancel: CancellationToken,
        live: bool,
    ) -> (Run<'r>, mpsc::UnboundedReceiver<Reported>) {
        let (reports, reported) = mpsc::unbounded_channel();
        let run = self
            .runner
            .command(line)
            .current_dir(dir)
            .cancel(cancel)
            .on_event(move |event| {
                let report = match event {
                    RunEvent::Output(bytes) if live => Reported::Output(bytes.to_vec()),
                    RunEvent::Output(_) => return,
                    RunEvent::Hook(hook) => match hook.failure() {
                        Some(failure) => Reported::HookFailed(failure),
                        None => return,
                    },
                };
                // Nobody is left to tell once the receiving end is gone.
                let _ = reports.send(report);
            });
        (run, reported)
    }

    fn report(&self, reported: Reported, console: &mut dyn Console) {
        match reported {
            Reported::Output(bytes) => console.show(Show::Output(&bytes)),
            Reported::HookFailed(failure) => {
                console.show(Show::Caution(&self.redactor.redact(&failure)));
            }
        }
    }

    /// Runs `line` to its end with its output captured, passing on what it
    /// reports while it runs. The queue is emptied before the process is
    /// read again, so a slow terminal holds the command back and nothing
    /// piles up.
    async fn captured(
        &self,
        line: &Authorized,
        dir: &Path,
        cancel: CancellationToken,
        live: bool,
        console: &mut dyn Console,
    ) -> Result<RunOutput, RunError> {
        let (run, mut reported) = self.wired(line, dir, cancel, live);
        let finished = {
            let running = run.output();
            tokio::pin!(running);
            loop {
                tokio::select! {
                    biased;
                    Some(report) = reported.recv() => self.report(report, console),
                    finished = &mut running => break finished,
                }
            }
        };
        while let Ok(report) = reported.try_recv() {
            self.report(report, console);
        }
        finished
    }

    async fn check_by_command(
        &self,
        check: &Authorized,
        stage: &Stage,
        console: &mut dyn Console,
    ) -> Outcome {
        let scope = self.interrupts.scope();
        let checked = self
            .captured(check, stage.practice.root(), scope.token(), false, console)
            .await;
        match checked {
            Ok(done) if done.exit.timed_out => Outcome::Unverifiable(format!(
                "the check ran longer than {} seconds",
                LINE_TIMEOUT.as_secs()
            )),
            Ok(done) if done.success() => Outcome::Passed(None),
            Ok(_) => Outcome::Failed(None),
            Err(error) if error.is_cancelled() => Outcome::Cancelled,
            Err(error) => Outcome::Unverifiable(
                self.redactor
                    .redact(&format!("the check could not run: {error}"))
                    .into_owned(),
            ),
        }
    }

    /// Has the model decide a `judge` check.
    async fn judge(
        &self,
        record: &Record,
        ready: &Ready,
        ran: &Ran,
        console: &mut dyn Console,
    ) -> Outcome {
        console.show(Show::Waiting("checking the attempt"));
        let client = self.client.clone().with_deadline(VERDICT_DEADLINE);
        let request = client.request(prompts::judge(
            &ready.exercise,
            &ran.tried(),
            &record.system,
            client.redactor(),
        ));
        let scope = self.interrupts.scope();
        let read = |reply: &str| prompts::read_judgement(reply, &ready.exercise.solution);
        match client.complete_checked(request, &scope.token(), read).await {
            Ok(Ok(judgement)) if judgement.pass => Outcome::Passed(judgement.remark),
            Ok(Ok(judgement)) => Outcome::Failed(Some(
                judgement.remark.unwrap_or_else(|| NO_REMARK.to_owned()),
            )),
            Ok(Err(problem)) => {
                Outcome::Unverifiable(format!("the tutor's verdict cannot be used: {problem}"))
            }
            Err(AiError::Cancelled) => Outcome::Cancelled,
            Err(error) => Outcome::Unverifiable(self.trouble("the tutor gave no verdict", &error)),
        }
    }

    /// One line on what was wrong with a failed attempt. A model that
    /// cannot be asked, or that answers with the solution, costs the
    /// learner nothing but the remark.
    async fn what_went_wrong(
        &self,
        record: &Record,
        ready: &Ready,
        ran: &Ran,
        console: &mut dyn Console,
    ) -> String {
        console.show(Show::Waiting("looking at what went wrong"));
        let client = self.client.clone().with_deadline(VERDICT_DEADLINE);
        let request = client.request(prompts::what_went_wrong(
            &ready.exercise,
            &ran.tried(),
            &record.system,
            client.redactor(),
        ));
        let scope = self.interrupts.scope();
        client
            .complete(request, &scope.token())
            .await
            .ok()
            .and_then(|reply| prompts::remark(&reply, &ready.exercise.solution))
            .unwrap_or_else(|| NO_REMARK.to_owned())
    }

    /// Sends `message` to the tutor of this step and shows the answer as
    /// it arrives. The talk is remembered within the step, so a question
    /// can follow up on the last answer.
    async fn ask_tutor(&self, stage: &mut Stage, message: String, console: &mut dyn Console) {
        console.show(Show::Waiting("asking the tutor"));
        let mut messages = vec![Message::system(stage.tutor.clone())];
        messages.extend(stage.exchanges.iter().cloned());
        messages.push(Message::user(message.clone()));
        let scope = self.interrupts.scope();
        let answered = self
            .client
            .complete_streaming(self.client.request(messages), &scope.token(), |piece| {
                console.show(Show::AnswerText(piece));
            })
            .await;
        if let Err(AiError::Cancelled) = answered {
            console.show(Show::Cancelled);
            return;
        }
        console.show(Show::AnswerEnd);
        match answered {
            Ok(answer) => {
                stage
                    .exchanges
                    .extend([Message::user(message), Message::assistant(answer)]);
                let surplus = stage.exchanges.len().saturating_sub(REMEMBERED_MESSAGES);
                stage.exchanges.drain(..surplus);
            }
            Err(error) => {
                console.show(Show::Caution(
                    &self.trouble("the tutor could not answer", &error),
                ));
            }
        }
    }

    /// `what`, why, and the next step when the error names one, masked.
    fn trouble(&self, what: &str, error: &AiError) -> String {
        let text = match error.hint() {
            Some(hint) => format!("{what}: {error} ({hint})"),
            None => format!("{what}: {error}"),
        };
        self.redactor.redact(&text).into_owned()
    }
}

/// An empty directory for step `number` under `root`: `step-N`, cleared of
/// what an earlier visit left there. If that cannot be removed, the step
/// gets a directory of another name instead.
fn fresh_directory(root: &Path, number: usize) -> io::Result<PathBuf> {
    let dir = root.join(format!("step-{number}"));
    match remove(&dir) {
        Ok(()) => {
            fs::create_dir(&dir)?;
            Ok(dir)
        }
        Err(_) => Ok(tempfile::Builder::new()
            .prefix(&format!("step-{number}-"))
            .tempdir_in(root)?
            .keep()),
    }
}

/// Removes the directory `dir` and everything in it; one that is not there
/// is removed already. A lesson on permissions leaves directories that keep
/// even their owner out, so the owner's access to every directory in it is
/// given back first.
pub fn remove(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    give_back(dir);
    match fs::remove_dir_all(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// Gives the owner read, write and search permission on `dir` and on every
/// directory below it. Links are not followed: what they lead to is not the
/// lesson's. A change that fails leaves the directory as it was, for the
/// removal to report.
#[cfg(unix)]
fn give_back(dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;

    let Ok(metadata) = fs::symlink_metadata(dir) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }
    let mode = metadata.permissions().mode();
    if mode & 0o700 != 0o700 {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o700));
    }
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            give_back(&entry.path());
        }
    }
}

fn standing(record: &Record, stage: &Stage) -> Standing {
    match (&stage.step.exercise, record.steps[stage.index].status) {
        (None, _) => Standing::NoExercise,
        (Some(_), Status::Passed) => Standing::Solved,
        (Some(_), Status::Revealed) => Standing::SolutionShown,
        (Some(_), Status::Pending | Status::Skipped) => Standing::Unsolved,
    }
}

impl Ran {
    fn tried(&self) -> Tried<'_> {
        Tried {
            command: &self.command,
            exit_code: self.exit.shell_code(),
            output: self.output.as_deref(),
        }
    }
}
