//! `s2t --mic`: the microphone transcribed while it is spoken into.
//!
//! The recorder starts once the Realtime API has accepted the session, so
//! nothing said is lost to the handshake. The first Ctrl-C stops the
//! recording and what was said until then is still transcribed, which can
//! take a few seconds; a second Ctrl-C gives that up. A session the service
//! ends, or a recorder that fails, stops the other side at once.

use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use gpterminal_ai::realtime::{
    SAMPLE_RATE, TranscriptEvent, TranscriptStream, TranscriptionOptions,
};
use gpterminal_ai::{AiError, Realtime, TimeoutStage};
use gpterminal_core::usage::TokenUsage;
use gpterminal_core::{Failure, UsageSink as _, settings};
use gpterminal_exec::{Exit, ProcessError};
use gpterminal_ui::components::{Spinner, Status};
use gpterminal_ui::layout::{self, Breaks};
use gpterminal_ui::style::Role;
use gpterminal_ui::term::Live;
use gpterminal_ui::{Printer, Term, units};
use ratatui::text::{Line, Span, Text};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use super::recorder::{self, Os, Recorder};
use crate::cli::s2t::{S2tArgs, TranscriptFormat};
use crate::commands::imagine::{chosen, print_saved, writable_file};
use crate::context::Ctx;

/// 100 ms of audio: what one read of the recorder takes at most.
const CHUNK_BYTES: usize = 4_800;

const BYTES_PER_SECOND: u64 = SAMPLE_RATE as u64 * 2;

/// The service transcribes nothing shorter than 100 ms.
const SHORTEST_AUDIO_BYTES: u64 = 4_800;

/// How long a recorder that was asked to stop may take before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// How much of the end of the recorder's error output is kept, to explain
/// why it stopped.
const COMPLAINT_BYTES: usize = 4 * 1024;

/// Rows of unfinished text shown below the transcript on a terminal.
const PARTIAL_ROWS: usize = 3;

pub(super) async fn listen(ctx: &Ctx, args: &S2tArgs) -> anyhow::Result<ExitCode> {
    if args.format != TranscriptFormat::Text {
        return Err(Failure::usage("live transcription writes plain text only")
            .with_hint(
                "leave out `--format`; a recording can be transcribed into the other formats \
                 with `gpterminal s2t <file>`",
            )
            .into());
    }
    let err = ctx.term.err();
    let (model, notes) = live_model(
        chosen(args.session_model.as_deref()),
        chosen(args.model.as_deref()),
        ctx.settings.realtime_model(),
    );
    for note in notes {
        err.show(&note)?;
    }
    // Before connecting, and before `--output` is touched: a machine that
    // cannot record learns it first.
    let os = Os::current();
    let recorder = recorder::choose(args.recorder, chosen(args.device.as_deref()), os).await?;
    let output = args
        .output
        .as_deref()
        .filter(|path| !path.as_os_str().is_empty());
    // What is said cannot be said again: a file the transcript cannot go
    // into is found out before anything is recorded.
    if let Some(path) = output {
        writable_file(path)?;
    }
    // The session holds no usage tracker; the budget is checked here.
    ctx.usage.check_budget()?;
    if err.caps().tty {
        err.show(&Status::info(
            "you are responsible for having the consent of everyone you record",
        ))?;
    }

    let options = TranscriptionOptions {
        model: model.clone(),
        language: chosen(args.language.as_deref()).map(str::to_owned),
        prompt: chosen(args.prompt.as_deref()).map(str::to_owned),
    };
    // Unbounded: the session reads the audio only while its events are
    // awaited, and a bounded feed would stop the loop that awaits them.
    // A service that stops reading ends the session within seconds.
    let (feed, audio) = mpsc::unbounded_channel::<Bytes>();
    let audio = stream::unfold(audio, |mut audio| async move {
        audio.recv().await.map(|chunk| (chunk, audio))
    });
    let transcripts = {
        let _spinner = Spinner::start(&ctx.term, "connecting to the realtime service");
        Realtime::from_settings(&ctx.settings, ctx.redactor.clone())
            .transcribe(&options, audio, ctx.interrupts.token())
            .await?
    };

    let session = record(ctx, &recorder, transcripts, feed, output).await?;
    record_usage(ctx, &model, session.summary.tokens, session.captured.bytes);
    conclude(ctx, recorder.name(), os, session, output)
}

/// How a session went, on both sides.
struct Session {
    captured: Captured,
    /// How the recorder ended.
    exit: Result<Exit, ProcessError>,
    /// How the transcription ended.
    followed: anyhow::Result<()>,
    /// The recorder's last word on its error output.
    complaint: Option<String>,
    summary: Summary,
}

/// Records until the user stops it, the recorder ends or the session does,
/// while the transcript is shown.
async fn record(
    ctx: &Ctx,
    recorder: &Recorder,
    transcripts: TranscriptStream,
    feed: mpsc::UnboundedSender<Bytes>,
    output: Option<&Path>,
) -> anyhow::Result<Session> {
    let mut child = recorder
        .start()
        .with_context(|| format!("cannot start {}", recorder.name()))?;
    let (Some(recording), Some(complaints)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(anyhow!("{} started without its output", recorder.name()));
    };
    // From here the first Ctrl-C stops the recording, not the command.
    let scope = ctx.interrupts.scope();
    let stop = scope.token();
    let halt = CancellationToken::new();
    // Shown while no unfinished text is; the transcriber draws the same
    // words under the text when there is some.
    let listening = Spinner::start(&ctx.term, activity(false));
    let mut transcriber = Transcriber::new(&ctx.term, output, stop.clone());

    let recording = async {
        let captured = capture(recording, feed, &stop, &halt).await;
        if matches!(captured.ending, Ending::Stopped) {
            listening.set_label(activity(true));
        }
        let exit = match captured.ending {
            // The recorder ended by itself; it is waited for, but not past
            // the end of the session.
            Ending::Closed => tokio::select! {
                exit = child.wait() => exit,
                () = halt.cancelled() => child.stop(STOP_GRACE).await,
            },
            _ => child.stop(STOP_GRACE).await,
        };
        (captured, exit)
    };
    let transcription = async {
        let followed = transcriber.follow(transcripts).await;
        halt.cancel();
        followed
    };
    let ((captured, exit), followed, complaint) =
        tokio::join!(recording, transcription, last_complaint(complaints));
    drop(listening);
    // The recording ended as it should and the service took too long with
    // the last words. What it did transcribe is the result: a recording
    // cannot be tried again.
    let followed = match followed {
        Err(error)
            if ran_out_of_time(&error)
                && matches!(captured.ending, Ending::Stopped | Ending::Closed) =>
        {
            transcriber.keep_unfinished()
        }
        followed => followed,
    };
    Ok(Session {
        captured,
        exit,
        followed,
        complaint,
        summary: transcriber.finish(),
    })
}

/// Reports how the session ended: the error that ended it, or what was
/// transcribed and where it was saved.
fn conclude(
    ctx: &Ctx,
    name: &str,
    os: Os,
    session: Session,
    output: Option<&Path>,
) -> anyhow::Result<ExitCode> {
    // The session's own error is the reason for anything that followed it.
    session.followed?;
    let because = session
        .complaint
        .map(|line| format!(": {line}"))
        .unwrap_or_default();
    let bytes = session.captured.bytes;
    match session.captured.ending {
        Ending::Failed(error) => {
            return Err(error).with_context(|| format!("cannot read the audio from {name}"));
        }
        _ if bytes == 0 => {
            return Err(Failure::new(format!("no audio came from {name}{because}"))
                .with_hint(recorder::no_audio_advice(os))
                .into());
        }
        Ending::Closed => {
            let exit = session
                .exit
                .with_context(|| format!("cannot learn how {name} ended"))?;
            if !exit.success() {
                return Err(Failure::new(format!(
                    "{name} stopped with {}{because}",
                    status_of(&exit)
                ))
                .with_hint(recorder::no_audio_advice(os))
                .into());
            }
        }
        Ending::Stopped | Ending::Halted => {}
    }

    let err = ctx.term.err();
    if bytes < SHORTEST_AUDIO_BYTES {
        err.show(&Status::caution(format!(
            "only {} ms of audio was recorded: too short to transcribe",
            bytes * 1000 / BYTES_PER_SECOND
        )))?;
    } else {
        err.show(&Status::info(format!(
            "transcribed {} from {} of audio",
            match session.summary.turns {
                1 => "1 turn".to_owned(),
                turns => format!("{turns} turns"),
            },
            duration_text(bytes)
        )))?;
    }
    match (&session.summary.saved, output) {
        (Some(path), _) => print_saved(&ctx.term.out(), path)?,
        (None, Some(path)) => {
            err.show(&Status::caution(format!(
                "nothing was transcribed, so {} was left as it was",
                path.display()
            )))?;
        }
        (None, _) => {}
    }
    Ok(ExitCode::SUCCESS)
}

/// The model of a live session: `--session-model`, else `--model` (3.x
/// transcribed live with the model of files), else `realtime_model`, and
/// the lines that say what was passed over.
///
/// In 3.x `--session-model` and `realtime_model` named a conversation model
/// (`gpt-realtime`) that was never used, and its setup stored one. Such a
/// value is passed over with a note rather than refused, since the
/// configurations that hold it worked.
fn live_model(
    session_flag: Option<&str>,
    model_flag: Option<&str>,
    setting: &str,
) -> (String, Vec<Status>) {
    let mut notes = Vec::new();
    if let Some(model) = session_flag {
        if !is_conversation_model(model) {
            return (model.to_owned(), notes);
        }
        notes.push(Status::caution(format!(
            "passing over `--session-model {model}`: a conversation model cannot transcribe"
        )));
    }
    if let Some(model) = model_flag {
        return (model.to_owned(), notes);
    }
    if !is_conversation_model(setting) {
        return (setting.to_owned(), notes);
    }
    let Some(default) = settings::lookup("realtime_model").and_then(|key| key.default) else {
        return (setting.to_owned(), notes);
    };
    notes.push(Status::caution(format!(
        "realtime_model is {setting}, a conversation model 3.x kept without using; transcribing \
         with {default}"
    )));
    notes.push(Status::info(format!(
        "`gpterminal config set realtime_model {default}` makes that the setting"
    )));
    (default.to_owned(), notes)
}

/// What the session is doing, with the key that ends it, for the spinner
/// and for the line under unfinished text alike. After the first Ctrl-C a
/// second one gives up the words still being transcribed.
fn activity(stopped: bool) -> &'static str {
    match stopped {
        false => "listening · ctrl+c to stop",
        true => "finishing the transcript · ctrl+c to give up",
    }
}

/// Whether the service went quiet with transcripts still owed. After the
/// audio has ended that is the wait for the last words running out.
fn ran_out_of_time(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<AiError>(),
        Some(AiError::Timeout {
            stage: TimeoutStage::Response
        })
    )
}

/// The Realtime API's conversation models. `gpt-realtime-whisper` is one of
/// its transcription models.
fn is_conversation_model(model: &str) -> bool {
    model.starts_with("gpt-realtime") && !model.starts_with("gpt-realtime-whisper")
}

/// How the recording ended.
#[derive(Debug)]
enum Ending {
    /// By the user.
    Stopped,
    /// The recorder closed its output: it ended by itself.
    Closed,
    /// The session ended first.
    Halted,
    Failed(io::Error),
}

#[derive(Debug)]
struct Captured {
    ending: Ending,
    /// Bytes of audio handed to the session.
    bytes: u64,
}

/// Hands what the recorder writes to the session until the user stops it,
/// the recorder ends or the session does. The audio ends when this returns
/// and `feed` is dropped.
async fn capture(
    mut recording: impl AsyncRead + Unpin,
    feed: mpsc::UnboundedSender<Bytes>,
    stop: &CancellationToken,
    halt: &CancellationToken,
) -> Captured {
    let mut buffer = vec![0; CHUNK_BYTES];
    let mut bytes = 0;
    let ending = loop {
        tokio::select! {
            biased;
            () = halt.cancelled() => break Ending::Halted,
            () = stop.cancelled() => break Ending::Stopped,
            read = recording.read(&mut buffer) => match read {
                Ok(0) => break Ending::Closed,
                Ok(read) => {
                    if feed.send(Bytes::copy_from_slice(&buffer[..read])).is_err() {
                        break Ending::Halted;
                    }
                    bytes += read as u64;
                }
                Err(error) => break Ending::Failed(error),
            },
        }
    };
    Captured { ending, bytes }
}

/// The last line the recorder wrote to its error output, which is where
/// recorders say why they stopped. It is read to the end so the recorder
/// never waits on a full pipe.
async fn last_complaint(mut complaints: impl AsyncRead + Unpin) -> Option<String> {
    let mut kept: Vec<u8> = Vec::new();
    let mut buffer = [0; 1024];
    loop {
        match complaints.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                kept.extend_from_slice(&buffer[..read]);
                let excess = kept.len().saturating_sub(COMPLAINT_BYTES);
                kept.drain(..excess);
            }
        }
    }
    String::from_utf8_lossy(&kept)
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map(str::to_owned)
}

fn status_of(exit: &Exit) -> String {
    match (exit.code, exit.signal) {
        (Some(code), _) => format!("exit status {code}"),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "an unknown status".to_owned(),
    }
}

fn duration_text(bytes: u64) -> String {
    let seconds = bytes as f64 / BYTES_PER_SECOND as f64;
    if seconds < 60.0 {
        format!("{seconds:.1}s")
    } else {
        let whole = seconds.round() as u64;
        format!("{}m {}s", whole / 60, whole % 60)
    }
}

/// Models billed by the minute report no tokens; their sessions are
/// recorded by the length of the audio sent.
fn record_usage(ctx: &Ctx, model: &str, tokens: Option<TokenUsage>, bytes: u64) {
    let endpoint = ctx.settings.realtime_endpoint_kind();
    match tokens {
        Some(tokens) => ctx.usage.record(model, tokens, endpoint),
        None if bytes > 0 => ctx.usage.record_audio(
            model,
            Duration::from_secs_f64(bytes as f64 / BYTES_PER_SECOND as f64),
            endpoint,
        ),
        None => {}
    }
}

/// What a session produced.
#[derive(Debug, PartialEq)]
struct Summary {
    turns: u64,
    tokens: Option<TokenUsage>,
    /// The `--output` file, once something was written to it.
    saved: Option<PathBuf>,
}

/// Shows the transcript as it comes: each finished turn as a line on
/// stdout (and in the `--output` file); on a terminal, the unfinished ones
/// below it as progress, with the line that says what is going on. Turns
/// can be transcribed at the same time; each is kept apart until it is
/// finished, so their words never mix on a line.
struct Transcriber<'a> {
    out: Printer<'a>,
    err: Printer<'a>,
    /// The unfinished text and the status line under it, on stderr with the
    /// spinner it covers while it shows: a terminal shows one such block at
    /// a time. `None` when stderr is not a terminal.
    progress: Option<Live<'a>>,
    /// Cancelled once the user has stopped the recording.
    stopped: CancellationToken,
    started: Instant,
    /// The turns being transcribed and their text so far, oldest first.
    open: Vec<(String, String)>,
    file: Option<TranscriptFile>,
    turns: u64,
    tokens: Option<TokenUsage>,
}

impl<'a> Transcriber<'a> {
    fn new(term: &'a Term, output: Option<&Path>, stopped: CancellationToken) -> Transcriber<'a> {
        let err = term.err();
        Transcriber {
            out: term.out(),
            progress: err.caps().tty.then(|| err.live()),
            err,
            stopped,
            started: Instant::now(),
            open: Vec::new(),
            file: output.map(TranscriptFile::new),
            turns: 0,
            tokens: None,
        }
    }

    async fn follow(
        &mut self,
        mut transcripts: impl Stream<Item = Result<TranscriptEvent, AiError>> + Unpin,
    ) -> anyhow::Result<()> {
        // The elapsed time under unfinished text goes on while no words
        // come; the spinner it stands in for would.
        let mut ticks = tokio::time::interval(Duration::from_secs(1));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                event = transcripts.next() => match event {
                    Some(event) => self.take(event?)?,
                    None => return Ok(()),
                },
                _ = ticks.tick(), if self.shows_progress() => self.redraw(),
            }
        }
    }

    fn shows_progress(&self) -> bool {
        self.progress.is_some() && !self.unfinished().is_empty()
    }

    /// The text of the turns being transcribed, oldest first.
    fn unfinished(&self) -> Vec<&str> {
        self.open
            .iter()
            .map(|(_, text)| text.trim())
            .filter(|text| !text.is_empty())
            .collect()
    }

    /// The session ended before the last turns were transcribed. What came
    /// of them is kept as lines of their own.
    fn keep_unfinished(&mut self) -> anyhow::Result<()> {
        let unfinished: Vec<String> = self.unfinished().into_iter().map(str::to_owned).collect();
        self.open.clear();
        self.redraw();
        self.err
            .show(&Status::caution(match unfinished.is_empty() {
                true => "the transcript of the end of the recording did not arrive in time",
                false => {
                    "the transcript of the end of the recording did not finish in time; the words \
                 that came are kept"
                }
            }))?;
        for text in unfinished {
            self.write_turn(&text)?;
        }
        Ok(())
    }

    /// A finished turn: a line on stdout and in the `--output` file.
    fn write_turn(&mut self, text: &str) -> anyhow::Result<()> {
        self.turns += 1;
        self.out.text(text)?;
        if let Some(file) = &mut self.file {
            file.append(text).with_context(|| {
                format!("cannot write the transcript to {}", file.path.display())
            })?;
        }
        Ok(())
    }

    fn take(&mut self, event: TranscriptEvent) -> anyhow::Result<()> {
        match event {
            TranscriptEvent::Delta { item, text } => {
                match self.open.iter_mut().find(|(open, _)| *open == item) {
                    Some((_, so_far)) => so_far.push_str(&text),
                    None => self.open.push((item, text)),
                }
            }
            TranscriptEvent::Completed { item, text, usage } => {
                self.open.retain(|(open, _)| *open != item);
                if let Some(usage) = usage {
                    let tokens = self.tokens.get_or_insert_with(TokenUsage::default);
                    for side in [usage.text, usage.audio] {
                        tokens.input += side.input;
                        tokens.cached_input += side.cached_input;
                        tokens.output += side.output;
                    }
                }
                // A turn without speech comes back empty; it is no line.
                let text = text.trim();
                if !text.is_empty() {
                    self.write_turn(text)?;
                }
            }
            TranscriptEvent::Failed { item, message } => {
                self.open.retain(|(open, _)| *open != item);
                self.err.show(&Status::caution(format!(
                    "a turn could not be transcribed: {message}"
                )))?;
            }
        }
        self.redraw();
        Ok(())
    }

    /// The last rows of the unfinished turns, dim, below the transcript, and
    /// under them what the session is doing and for how long, as the
    /// spinner would say it. With no unfinished text the spinner shows.
    fn redraw(&mut self) {
        let look = self.err.look();
        let width = look.width().saturating_sub(1).max(1);
        let dim = look.style(Role::Dim);
        let mut rows: Vec<Line<'static>> = self
            .unfinished()
            .into_iter()
            .flat_map(|text| {
                layout::wrap_line(&Line::styled(text.to_owned(), dim), width, 0, Breaks::Words)
            })
            .collect();
        let Some(progress) = &mut self.progress else {
            return;
        };
        if rows.is_empty() {
            progress.clear();
            return;
        }
        let skipped = rows.len().saturating_sub(PARTIAL_ROWS);
        rows.drain(..skipped);
        // A narrow terminal cuts the words, not the time beside them.
        let time = Span::styled(format!(" {}", units::clock(self.started.elapsed())), dim);
        let doing = Line::raw(format!(
            "{}{}",
            activity(self.stopped.is_cancelled()),
            look.glyphs.ellipsis
        ));
        // The status is the last line, where the cursor waits: it has the
        // pinned look's room, which keeps clear of an echoed Ctrl-C.
        let room = self
            .err
            .pinned_look()
            .width()
            .saturating_sub(layout::line_width(&time.clone().into()));
        let mut status = layout::truncate(&doing, room, look.glyphs.ellipsis);
        status.spans.push(time);
        rows.push(status);
        progress.update(&Text::from(rows));
    }

    fn finish(mut self) -> Summary {
        if let Some(progress) = &mut self.progress {
            progress.clear();
        }
        Summary {
            turns: self.turns,
            tokens: self.tokens,
            saved: self
                .file
                .filter(|file| file.opened.is_some())
                .map(|file| file.path),
        }
    }
}

/// The `--output` file. It is created, replacing what it held, only when
/// the first turn is written: a session that fails before that leaves it as
/// it was.
struct TranscriptFile {
    path: PathBuf,
    opened: Option<File>,
}

impl TranscriptFile {
    fn new(path: &Path) -> TranscriptFile {
        TranscriptFile {
            path: path.to_path_buf(),
            opened: None,
        }
    }

    fn append(&mut self, line: &str) -> io::Result<()> {
        let file = match &mut self.opened {
            Some(file) => file,
            None => {
                if let Some(parent) = self
                    .path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                {
                    std::fs::create_dir_all(parent)?;
                }
                self.opened.insert(File::create(&self.path)?)
            }
        };
        // Each line goes out whole as it is finished, so a session that is
        // killed keeps every turn written before.
        file.write_all(format!("{line}\n").as_bytes())
    }
}

#[cfg(test)]
mod tests;
