//! `gpterminal learn`: a short hands-on lesson on a command or a task,
//! written for the machine it runs on.
//!
//! [`scout`] reads what the machine itself says about the topic, one model
//! call turns that into a [`lesson`], and [`session`] takes the learner
//! through it step by step on a [`terminal`]. Every lesson practised is
//! kept in the [`store`], with how far the learner got. Without a terminal
//! to practise on, the lesson is printed as a document and kept for later
//! where no saved lesson would give way to it; with `--no-practice` it is
//! only printed.

use std::process::ExitCode;

use anyhow::Context as _;
use gpterminal_ai::Client;
use gpterminal_core::Failure;
use gpterminal_core::error::exit;
use gpterminal_exec::{Dialect, Interpreter, Policy, Runner};
use gpterminal_ui::components::{Choice, ChoicePrompt, Spinner, Status, Table, TextInput};
use gpterminal_ui::{Role, markdown};
use tokio_util::sync::CancellationToken;

use crate::cli::learn::LearnArgs;
use crate::context::Ctx;

mod lesson;
mod prompts;
mod scout;
mod session;
mod store;
mod terminal;

use gpterminal_core::system::single_spaced;
use lesson::{Lesson, Parsed};
use prompts::Brief;
use scout::LocalHost;
use session::{Ending, LINE_TIMEOUT, Practice};
use store::{LessonStore, Record};
use terminal::TerminalConsole;

#[cfg(test)]
mod tests;

/// A topic is a command or a phrase, not a text.
const MAX_TOPIC_CHARS: usize = 300;

pub async fn run(ctx: &Ctx, args: &LearnArgs) -> anyhow::Result<ExitCode> {
    let store = LessonStore::new(&ctx.paths);
    if args.list {
        return list(ctx, &store);
    }
    // Practice needs a person at the keyboard and a screen to draw on;
    // anything else gets the lesson as a document.
    let practising = !args.no_practice && ctx.term.is_interactive() && ctx.term.out().caps().tty;
    if let Some(name) = &args.resume {
        let (name, mut record) = saved(&store, name.as_deref())?;
        return if practising {
            practise(ctx, args, &store, &name, &mut record).await
        } else {
            print_document(ctx, &record.lesson)?;
            Ok(ExitCode::SUCCESS)
        };
    }
    let topic = topic(ctx, args).await?;
    if args.no_practice {
        // Asked for only to be read: nothing is saved, and a lesson saved
        // on the topic, with whatever progress it holds, stays as it is.
        let record = new_lesson(ctx, args, &topic).await?;
        print_document(ctx, &record.lesson)?;
        return Ok(ExitCode::SUCCESS);
    }
    match slot(ctx, &store, &topic, practising).await? {
        Slot::Continue(name, mut record) => practise(ctx, args, &store, &name, &mut record).await,
        Slot::Free(name) => {
            let mut record = new_lesson(ctx, args, &topic).await?;
            if practising {
                return practise(ctx, args, &store, &name, &mut record).await;
            }
            // Reading the lesson needs no file, so it is printed before
            // it is saved, and a save that fails costs only the saving.
            print_document(ctx, &record.lesson)?;
            if let Err(failure) = store.save(&name, &record) {
                let problem = format!("the lesson is not saved: {}", sentence(&failure));
                ctx.term
                    .err()
                    .show(&Status::caution(ctx.redactor.redact(&problem)))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Slot::Unsaved(why) => {
            let record = new_lesson(ctx, args, &topic).await?;
            print_document(ctx, &record.lesson)?;
            let note = format!("this lesson is not saved; {why}");
            ctx.term
                .err()
                .show(&Status::info(ctx.redactor.redact(&note)))?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn list(ctx: &Ctx, store: &LessonStore) -> anyhow::Result<ExitCode> {
    let saved = store.list()?;
    let err = ctx.term.err();
    for (file, problem) in &saved.unreadable {
        err.show(&Status::caution(format!(
            "skipping {}: {problem}",
            file.display()
        )))?;
    }
    if saved.lessons.is_empty() {
        err.show(&Status::info(
            "no saved lessons; start one with `gpterminal learn <topic>`",
        ))?;
        return Ok(ExitCode::SUCCESS);
    }
    let mut table = Table::new(["name", "title", "progress", "last opened"]);
    for (name, record) in &saved.lessons {
        table.row([
            name.clone(),
            record.lesson.title.clone(),
            record.progress(),
            ctx.clock.local(record.opened_at).date(),
        ]);
    }
    ctx.term.out().show(&table)?;
    Ok(ExitCode::SUCCESS)
}

/// The lesson `--resume` means: the named one, or the unfinished one that
/// was opened last.
fn saved(store: &LessonStore, name: Option<&str>) -> anyhow::Result<(String, Record)> {
    let listed = "`gpterminal learn --list` shows the saved lessons";
    match name {
        Some(name) => match store.load(name)? {
            Some(record) => Ok((name.to_owned(), record)),
            None => Err(Failure::new(format!("no saved lesson is named `{name}`"))
                .with_hint(listed)
                .into()),
        },
        None => store
            .list()?
            .lessons
            .into_iter()
            .find(|(_, record)| !record.is_finished())
            .ok_or_else(|| {
                Failure::new("no unfinished lesson to continue")
                    .with_hint("start one with `gpterminal learn <topic>`")
                    .into()
            }),
    }
}

/// What to teach: the arguments, or the answer to a question where one can
/// be asked.
async fn topic(ctx: &Ctx, args: &LearnArgs) -> anyhow::Result<String> {
    let no_topic = || {
        Failure::usage("no topic to learn was given")
            .with_hint("name a command or a task: `gpterminal learn tar`")
    };
    let mut topic = single_spaced(&args.topic());
    if topic.is_empty() {
        if !ctx.term.is_interactive() {
            return Err(no_topic().into());
        }
        let term = ctx.term.clone();
        let question = TextInput::new("What do you want to learn?");
        topic = single_spaced(&tokio::task::spawn_blocking(move || question.read(&term)).await??);
        if topic.is_empty() {
            return Err(no_topic().into());
        }
    }
    if topic.chars().count() > MAX_TOPIC_CHARS {
        return Err(Failure::usage(format!(
            "the topic is longer than {MAX_TOPIC_CHARS} characters"
        ))
        .with_hint("name a command or describe a task in a few words")
        .into());
    }
    Ok(topic)
}

/// Where a new lesson on a topic goes, given the lessons saved already.
enum Slot {
    /// Under this name, where nothing would be lost.
    Free(String),
    /// No new lesson is made: the learner goes on with the one saved under
    /// this name.
    Continue(String, Box<Record>),
    /// The new lesson is only read and saved nowhere; the text says why.
    Unsaved(String),
}

/// The first of the topic's names that holds no lesson, or holds this
/// topic's; another topic's lesson keeps its name. A file that cannot be
/// read is never written over, since a newer GPTerminal may have written
/// it, progress and all: the lesson is then only read, or not made. A
/// lesson that is only read never takes a saved one's place.
async fn slot(
    ctx: &Ctx,
    store: &LessonStore,
    topic: &str,
    practising: bool,
) -> anyhow::Result<Slot> {
    for name in store::names(topic) {
        match store.load(&name) {
            Ok(None) => return Ok(Slot::Free(name)),
            Ok(Some(record)) if store::same_topic(&record.topic, topic) => {
                return earlier(ctx, name, record, practising).await;
            }
            Ok(Some(_)) => {}
            Err(failure) if practising => return Err(failure.into()),
            Err(failure) => return Ok(Slot::Unsaved(sentence(&failure))),
        }
    }
    if practising {
        return Err(
            Failure::new("no name is left to save a lesson on this topic under")
                .with_hint("`gpterminal learn --list` shows the saved lessons and their names")
                .into(),
        );
    }
    Ok(Slot::Unsaved(
        "the names it could be saved under hold other lessons".to_owned(),
    ))
}

/// What becomes of the lesson saved under `name` for the same topic. A
/// lesson to practise replaces one with progress only when the learner says
/// so: what they did would go with it.
async fn earlier(
    ctx: &Ctx,
    name: String,
    record: Record,
    practising: bool,
) -> anyhow::Result<Slot> {
    if !practising {
        return Ok(Slot::Unsaved(if record.is_finished() {
            "the completed one on this topic is kept".to_owned()
        } else if record.has_progress() {
            format!(
                "the one in progress on this topic, at {}, is kept",
                record.progress()
            )
        } else {
            "the one saved on this topic is kept".to_owned()
        }));
    }
    if record.is_finished() || !record.has_progress() {
        return Ok(Slot::Free(name));
    }
    let question = replace_question(&record.progress());
    let term = ctx.term.clone();
    let answer = tokio::task::spawn_blocking(move || question.ask(&term)).await?;
    if answer.is_interrupt() {
        return Err(Failure::interrupted().into());
    }
    Ok(if answer.is_yes() {
        Slot::Free(name)
    } else {
        Slot::Continue(name, Box::new(record))
    })
}

/// Whether a new lesson takes the place of one at `progress`. The answer
/// that keeps the progress is the one Enter, Esc and any stray key give.
fn replace_question(progress: &str) -> ChoicePrompt {
    ChoicePrompt::new(format!(
        "A lesson on this topic is at {progress}. Start a new one in its place?"
    ))
    .option_labelled(Choice::Yes, "start a new one")
    .option_labelled(Choice::No, "continue it")
}

/// A failure and its causes on one line, for a caution that does not end
/// the command.
fn sentence(failure: &Failure) -> String {
    std::iter::once(failure.message().to_owned())
        .chain(failure.causes())
        .collect::<Vec<_>>()
        .join(": ")
}

/// Scouts the machine and has the model write the lesson.
async fn new_lesson(ctx: &Ctx, args: &LearnArgs, topic: &str) -> anyhow::Result<Record> {
    let client = ctx.client()?;
    let cancel = ctx.interrupts.token();
    let system = ctx.system().await;
    let interpreter = Interpreter::for_model(ctx.env.get("SHELL").as_deref());
    let scouted = {
        let _spinner = Spinner::start(&ctx.term, "reading local docs");
        let host = LocalHost::new(interpreter.clone(), cancel.clone());
        scout::scout(topic, system, ctx.paths.home_dir(), &interpreter, &host).await
    };
    if cancel.is_cancelled() {
        return Err(Failure::interrupted().into());
    }
    let err = ctx.term.err();
    let separator = format!(" {} ", err.glyphs().info);
    err.styled(Role::Dim, &scouted.headline().join(&separator))?;

    let brief = Brief {
        topic,
        level: args.level,
        steps: args.steps,
        scouted: &scouted,
        dialect: interpreter.dialect(),
    };
    let parsed = {
        let _spinner = Spinner::start(
            &ctx.term,
            format!("writing the lesson with {}", ctx.settings.model()),
        );
        plan(&client, &brief, &cancel).await?
    };
    match parsed.steps_left_out {
        0 => {}
        1 => err.show(&Status::info(
            "1 step the model wrote could not be used and is left out",
        ))?,
        steps => err.show(&Status::info(format!(
            "{steps} steps the model wrote could not be used and are left out"
        )))?,
    }
    Ok(Record::new(
        topic,
        args.level.as_str(),
        scouted.system_summary(),
        parsed.lesson,
        ctx.clock.now(),
    ))
}

/// Asks for the lesson. A reply that is not a usable lesson goes back to
/// the model once with the reason.
async fn plan(
    client: &Client,
    brief: &Brief<'_>,
    cancel: &CancellationToken,
) -> anyhow::Result<Parsed> {
    let request = client.request(prompts::plan(brief));
    client
        .complete_checked(request, cancel, lesson::parse)
        .await?
        .map_err(|problem| {
            Failure::new(format!("the model's lesson cannot be used: {problem}"))
                .with_hint("run the command again, or try another model with `--model`")
                .into()
        })
}

/// The lesson as markdown: drawn on a terminal, as it is into a pipe.
fn print_document(ctx: &Ctx, lesson: &Lesson) -> anyhow::Result<()> {
    let out = ctx.term.out();
    let document = lesson.document();
    if out.caps().tty {
        out.text(markdown::render(
            &document,
            &out.caps(),
            ctx.term.theme_mode(),
        ))?;
    } else {
        out.fragment(&document)?;
    }
    Ok(())
}

async fn practise(
    ctx: &Ctx,
    args: &LearnArgs,
    store: &LessonStore,
    name: &str,
    record: &mut Record,
) -> anyhow::Result<ExitCode> {
    if record.is_finished() {
        return Err(Failure::new(format!("the lesson `{name}` is complete"))
            .with_hint(format!(
                "take a new one with `gpterminal learn {}`, or read this one with `gpterminal \
                 learn --resume {name} --no-practice`",
                record.topic
            ))
            .into());
    }
    let client = ctx.client()?;
    record.opened_at = ctx.clock.now();
    store.save(name, record)?;

    let shell = ctx.env.get("SHELL");
    let interpreter = Interpreter::for_model(shell.as_deref());
    let policy = Policy::new(interpreter.dialect()).relaxed(ctx.settings.exec_policy_relaxed());
    let posix = interpreter.dialect() == Dialect::Posix;
    let runner = Runner::new(interpreter).timeout(Some(LINE_TIMEOUT)).hooks(
        ctx.settings.hooks().clone(),
        Interpreter::for_user(shell.as_deref()),
    );
    let root = tempfile::Builder::new()
        .prefix(&format!("gptlearn-{name}-"))
        .tempdir()
        .context("cannot create a practice directory")?;

    let practice = Practice {
        client: &client,
        interrupts: &ctx.interrupts,
        redactor: &ctx.redactor,
        runner: &runner,
        policy,
        store,
        clock: &ctx.clock,
        name,
        root: root.path(),
    };
    let ending = {
        let mut console =
            TerminalConsole::open(&ctx.term, ctx.interrupts.token(), posix, &record.history)
                .context("cannot start the line editor")?;
        practice.run(record, &mut console).await
    };
    // The directory goes before any error is reported: it holds nothing
    // the lesson file does not, unless the learner asked to keep it.
    let root = root.keep();
    let err = ctx.term.err();
    let kept = if args.keep {
        Some(root)
    } else {
        if let Err(error) = session::remove(&root) {
            err.show(&Status::caution(format!(
                "the practice directory {} could not be removed: {error}",
                root.display()
            )))?;
        }
        None
    };
    match ending? {
        Ending::Finished => {}
        Ending::Quit => err.show(&Status::info(format!(
            "progress saved; continue with `gpterminal learn --resume {name}`"
        )))?,
        Ending::Stopped => return Ok(ExitCode::from(exit::INTERRUPTED)),
    }
    if let Some(dir) = kept {
        err.show(&Status::info(format!(
            "practice directory kept at {}",
            dir.display()
        )))?;
    }
    Ok(ExitCode::SUCCESS)
}
