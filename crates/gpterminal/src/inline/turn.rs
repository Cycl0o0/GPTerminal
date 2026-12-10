//! One turn, drawn while it runs.
//!
//! The engine's events are drawn where they arrive, on the task that runs
//! the turn: writing a line to a terminal is what every command does there,
//! and a terminal that is slow to take output slows the turn down instead of
//! letting a backlog grow. What has to move by itself, the spinner, has its
//! own thread in `gpterminal-ui`.
//!
//! One wait has no event to draw it from. A model that has begun its answer
//! and then writes the arguments of a tool call says nothing for as long as
//! that takes, and the engine reports the call only once it is whole. So the
//! same task looks at the turn between events, and shows the wait under the
//! text that has stopped coming.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpterminal_agent::engine::{Agent, Engine};
use gpterminal_agent::events::{Event, EventSink, Level, Notice, TurnEnd, TurnReport};
use gpterminal_agent::toolbox::ToolOutcome;
use gpterminal_ai::RetryNotice;
use gpterminal_ai::types::Content;
use gpterminal_core::settings::ThemeMode;
use gpterminal_ui::MarkdownStream;
use gpterminal_ui::components::{Render, Spinner, Status};
use gpterminal_ui::style::{Glyphs, Role};
use gpterminal_ui::term::Live;
use gpterminal_ui::{layout, units};
use ratatui::text::{Line, Span, Text};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use super::keys::Listener;
use super::stage::{Block, Side};
use super::summary;
use super::tool_line::Call;
use super::{Running, Shared, Stop, lock};

/// How much of the model's reasoning is kept to draw its one line from.
const GIST_BYTES: usize = 600;

/// How long a model may say nothing in the middle of its answer before the
/// wait is shown.
const SILENCE: Duration = Duration::from_secs(1);

/// What a turn consists of.
pub(super) enum Drive<'a> {
    Send(&'a mut Engine, Content),
    Plan(&'a mut Agent),
    Run(&'a mut Agent),
}

/// Clears the record of the turn in progress when the turn is over, however
/// it ends.
struct InProgress<'a>(&'a Shared);

impl Drop for InProgress<'_> {
    fn drop(&mut self) {
        *lock(&self.0.turn) = None;
    }
}

pub(super) async fn run(
    shared: &Arc<Shared>,
    model: &str,
    drive: Drive<'_>,
    cancel: &CancellationToken,
) -> TurnReport {
    // Esc and an interrupted prompt end this turn and nothing around it.
    let cancel = cancel.child_token();
    *lock(&shared.stopped) = None;
    // What was typed during an earlier turn and never asked for is not the
    // start of the message after this one.
    shared.keyboard.take_typed();
    *lock(&shared.turn) = Some(Running {
        cancel: cancel.clone(),
        answering: Duration::ZERO,
    });
    let in_progress = InProgress(shared);
    let listener = Listener::start(shared, &cancel);

    let screen = Screen(Mutex::new(View::open(shared, model)));
    let report = match drive {
        Drive::Send(engine, message) => {
            screen
                .watching(engine.send(message, &screen, &cancel))
                .await
        }
        Drive::Plan(agent) => screen.watching(agent.make_plan(&screen, &cancel)).await,
        Drive::Run(agent) => screen.watching(agent.run(&screen, &cancel)).await,
    };
    // The terminal is back in line mode before the last lines are printed.
    drop(listener);
    // A key heard after the turn had ended by itself ended nothing.
    if report.end != TurnEnd::Cancelled {
        *lock(&shared.stopped) = None;
    }

    let mut view = screen
        .0
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    view.close(&report);
    drop(in_progress);
    report
}

struct Screen<'a>(Mutex<View<'a>>);

impl Screen<'_> {
    /// Awaits `turn`, the turn that is drawn here, and looks at what is
    /// drawn once per frame of a spinner for as long as that takes.
    async fn watching(&self, turn: impl Future<Output = TurnReport>) -> TurnReport {
        tokio::pin!(turn);
        let mut frames = tokio::time::interval(Glyphs::SPINNER_INTERVAL);
        // A turn that kept its task busy owes the wait no frames.
        frames.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                report = &mut turn => return report,
                _ = frames.tick() => lock(&self.0).between_events(Instant::now()),
            }
        }
    }
}

impl EventSink for Screen<'_> {
    fn emit(&self, event: Event) {
        lock(&self.0).draw(event);
    }
}

/// The answer on its way to stdout.
enum Answer<'a> {
    /// A terminal: markdown, drawn as it is written.
    Drawn {
        /// The text of the model call in progress; `None` between two.
        stream: Option<Box<MarkdownStream>>,
        /// Blank lines that came before any text of the call.
        lead: String,
        tail: Live<'a>,
        mode: ThemeMode,
    },
    /// A pipe or a file: the text as it is, one line break after each
    /// model call's part of it and a blank line between two.
    Plain {
        /// Something of the model call in progress has been written.
        open: bool,
        /// An earlier model call of the turn wrote something.
        written: bool,
        /// Blanks that end what was written so far. They are written once
        /// text follows them, so the answer never ends in any.
        held: String,
    },
}

struct Thinking {
    since: Instant,
    /// The start of what was thought.
    gist: String,
}

struct View<'a> {
    shared: &'a Shared,
    /// What the spinner says while the model is awaited.
    asking: String,
    model: String,
    answer: Answer<'a>,
    thinking: Option<Thinking>,
    /// Tool calls that have started and not ended, oldest first.
    calls: Vec<Call>,
    /// When the model call in progress last showed text; `None` when it
    /// has shown none. A failure after that cuts an answer off.
    said: Option<Instant>,
}

impl<'a> View<'a> {
    fn open(shared: &'a Shared, model: &str) -> View<'a> {
        let out = shared.term.out();
        let answer = if out.caps().tty {
            Answer::Drawn {
                stream: None,
                lead: String::new(),
                tail: out.live(),
                mode: shared.term.theme_mode(),
            }
        } else {
            Answer::Plain {
                open: false,
                written: false,
                held: String::new(),
            }
        };
        let view = View {
            shared,
            asking: format!("asking {model}"),
            model: model.to_owned(),
            answer,
            thinking: None,
            calls: Vec::new(),
            said: None,
        };
        let mut stage = lock(&shared.stage);
        stage.open();
        stage.wait(&shared.term, view.asking.clone());
        drop(stage);
        view
    }

    fn draw(&mut self, event: Event) {
        match event {
            Event::Thinking { delta } => self.think(&delta),
            Event::Text { delta } => self.say(&delta),
            Event::ToolStarted {
                id,
                name,
                arguments,
            } => {
                self.end_part();
                let call = Call::started(&id, &name, &arguments);
                self.wait(call.running(&self.shared.term.err().look()));
                self.calls.push(call);
            }
            Event::ToolOutput { id, chunk } => self.tool_output(&id, &chunk),
            Event::ToolFinished { id, name, outcome } => self.tool_finished(&id, &name, &outcome),
            Event::Retry(notice) => self.retry(&notice),
            Event::Usage(report) => self.model = report.model,
            Event::Notice(notice) => self.notice(&notice),
            Event::Finished { end } => self.finished(&end),
        }
    }

    fn wait(&self, label: impl Into<String>) {
        lock(&self.shared.stage).wait(&self.shared.term, label);
    }

    /// Prints lines of `block` on stderr, apart from a block of another
    /// kind above them.
    fn activity(&self, block: Block, text: impl Into<Text<'static>>) {
        let term = &self.shared.term;
        lock(&self.shared.stage).begin(term, Side::Err, block);
        // A stream that takes no more lines fails every write that
        // follows; the turn itself is not what failed.
        let _ = term.err().text(text);
    }

    fn status(&self, status: &Status) {
        self.activity(
            Block::Activity,
            status.render(&self.shared.term.err().look()),
        );
    }

    fn think(&mut self, delta: &str) {
        if self.thinking.is_none() {
            // Nothing thought yet is nothing to show a line for later.
            if delta.is_empty() {
                return;
            }
            self.end_text();
            self.thinking = Some(Thinking {
                since: Instant::now(),
                gist: String::new(),
            });
            self.wait("thinking");
        }
        if let Some(thinking) = &mut self.thinking
            && thinking.gist.len() < GIST_BYTES
        {
            thinking.gist.push_str(delta);
        }
    }

    /// Leaves the reasoning behind as its one line: how long it took, and
    /// how it began.
    fn end_thinking(&mut self) {
        let Some(thinking) = self.thinking.take() else {
            return;
        };
        let look = self.shared.term.err().look();
        let dim = look.style(Role::Dim);
        let took = thinking.since.elapsed();
        let mut words = "thought".to_owned();
        if took.as_secs() >= 1 {
            words.push_str(&format!(" for {}", units::duration(took)));
        }
        // Summaries of reasoning open with a heading in markdown.
        let gist = thinking
            .gist
            .lines()
            .map(|line| line.trim().trim_matches(['*', '#', '_', '`', ' ']))
            .find(|line| !line.is_empty());
        if let Some(gist) = gist {
            words.push_str(&format!(": {gist}"));
        }
        let line = Line::from(vec![
            Span::styled(look.glyphs.info, dim),
            Span::raw(" "),
            Span::styled(words, dim),
        ]);
        let line = layout::truncate(&line, look.width(), look.glyphs.ellipsis);
        lock(&self.shared.stage).settle();
        self.activity(Block::Activity, line);
    }

    fn say(&mut self, delta: &str) {
        self.end_thinking();
        let term = &self.shared.term;
        let out = term.out();
        match &mut self.answer {
            Answer::Drawn {
                stream,
                lead,
                tail,
                mode,
            } => {
                let piece = if stream.is_some() {
                    Cow::Borrowed(delta)
                } else {
                    // An answer that opens with blank lines has not begun.
                    lead.push_str(delta);
                    if lead.trim().is_empty() {
                        return;
                    }
                    let mut stage = lock(&self.shared.stage);
                    stage.settle();
                    stage.begin(term, Side::Out, Block::Text);
                    drop(stage);
                    let begun = std::mem::take(lead);
                    Cow::Owned(begun.trim_start_matches(['\n', '\r']).to_owned())
                };
                let stream =
                    stream.get_or_insert_with(|| Box::new(MarkdownStream::new(&out.caps(), *mode)));
                let finished = stream.push(&piece);
                let _ = out.text(finished);
                // Without the line of a wait that this text has ended.
                tail.update(&Text::from(stream.tail().to_vec()));
                self.said = Some(Instant::now());
            }
            Answer::Plain {
                open,
                written,
                held,
            } => {
                let text = if *open { delta } else { delta.trim_start() };
                if text.is_empty() {
                    return;
                }
                // A spinner on a terminal that a pipeline's last program
                // also writes to would be drawn over its text: the one of
                // the wait for the answer, and the one of a wait within it.
                lock(&self.shared.stage).settle();
                if !*open {
                    if *written {
                        let _ = out.fragment("\n");
                    }
                    (*open, *written) = (true, true);
                }
                self.said = Some(Instant::now());
                let body = text.trim_end();
                if !body.is_empty() {
                    let _ = out.fragment(&format!("{held}{body}"));
                    held.clear();
                }
                held.push_str(&text[body.len()..]);
            }
        }
    }

    /// Ends what the model call in progress has said.
    fn end_text(&mut self) {
        let out = self.shared.term.out();
        match &mut self.answer {
            Answer::Drawn {
                stream, lead, tail, ..
            } => {
                lead.clear();
                if let Some(mut stream) = stream.take() {
                    let rest = stream.finish();
                    tail.clear();
                    let _ = out.text(rest);
                }
            }
            Answer::Plain { open, held, .. } => {
                held.clear();
                if std::mem::take(open) {
                    let _ = out.fragment("\n");
                }
            }
        }
    }

    /// Ends what a model call has thought and said: something else follows.
    fn end_part(&mut self) {
        self.end_thinking();
        self.end_text();
        self.said = None;
    }

    /// Called now and then while the turn runs. An answer that has stopped
    /// in the middle is not over: the model is at work on what the engine
    /// reports only when it is whole, a tool call's arguments as a rule.
    /// From [`SILENCE`] on that wait is shown, until the next text ends it.
    fn between_events(&mut self, now: Instant) {
        let Some(waited) = self
            .said
            .map(|at| now.saturating_duration_since(at))
            .filter(|waited| *waited >= SILENCE)
        else {
            return;
        };
        let term = &self.shared.term;
        match &mut self.answer {
            Answer::Drawn {
                stream: Some(stream),
                tail,
                ..
            } => {
                let mut block = stream.tail().to_vec();
                block.push(Spinner::frame(&self.asking, waited, &term.out().look()));
                tail.update(&Text::from(block));
            }
            Answer::Plain { open: true, .. } => {
                let mut stage = lock(&self.shared.stage);
                if !stage.is_waiting() {
                    stage.wait(term, self.asking.clone());
                }
            }
            // Its text has ended: what follows it has a spinner of its own.
            Answer::Drawn { stream: None, .. } | Answer::Plain { open: false, .. } => {}
        }
    }

    fn tool_output(&mut self, id: &str, chunk: &str) {
        let look = self.shared.term.err().look();
        let Some(index) = self.calls.iter().position(|call| call.id == id) else {
            return;
        };
        self.calls[index].output(chunk);
        // The spinner shows the call that started last.
        if index + 1 == self.calls.len() {
            lock(&self.shared.stage).relabel(self.calls[index].running(&look));
        }
    }

    fn tool_finished(&mut self, id: &str, name: &str, outcome: &ToolOutcome) {
        let err = self.shared.term.err();
        let look = err.look();
        let call = match self.calls.iter().position(|call| call.id == id) {
            Some(index) => self.calls.remove(index),
            // A result whose start was never announced still gets its line.
            None => Call::started(id, name, ""),
        };
        lock(&self.shared.stage).settle();
        self.activity(Block::Activity, call.finished(outcome, &look));
        // Another call is still running, or the model is asked again.
        match self.calls.last() {
            Some(running) => self.wait(running.running(&look)),
            None => self.wait(self.asking.clone()),
        }
    }

    fn retry(&mut self, notice: &RetryNotice) {
        let error = notice.error.to_string();
        self.status(&Status::caution(format!(
            "{}; trying again in {}",
            self.shared.redactor.redact(&error),
            units::duration(notice.delay)
        )));
        lock(&self.shared.stage).relabel(format!(
            "{}, attempt {} of {}",
            self.asking,
            notice.attempt.saturating_add(1),
            notice.max_attempts
        ));
    }

    fn notice(&mut self, notice: &Notice) {
        match notice {
            // These stand after what the model said, not above it.
            Notice::Stopped { .. } | Notice::RoundCap { .. } | Notice::StepLimit { .. } => {
                self.end_part();
            }
            Notice::Compacting
            | Notice::Compacted { .. }
            | Notice::CompactionFailed { .. }
            | Notice::Tool { .. } => {}
        }
        // A notice may carry a provider's or a hook's own words.
        let text = notice.to_string();
        let text = self.shared.redactor.redact(&text).into_owned();
        self.status(&match notice.level() {
            Level::Info => Status::info(text),
            Level::Warning => Status::caution(text),
        });
        match notice {
            Notice::Compacting => self.wait("summarising the conversation"),
            Notice::Compacted { .. } | Notice::CompactionFailed { .. } => {
                self.wait(self.asking.clone());
            }
            Notice::Stopped { .. }
            | Notice::RoundCap { .. }
            | Notice::StepLimit { .. }
            | Notice::Tool { .. } => {}
        }
    }

    fn finished(&mut self, end: &TurnEnd) {
        let cut_off = self.said.is_some();
        self.end_part();
        lock(&self.shared.stage).settle();
        match end {
            // The notice that came with these has said it.
            TurnEnd::Complete
            | TurnEnd::Stopped { .. }
            | TurnEnd::RoundCap { .. }
            | TurnEnd::StepLimit { .. } => {}
            TurnEnd::Cancelled => {
                let nobody_to_ask = *lock(&self.shared.stopped) == Some(Stop::NobodyToAsk);
                self.status(&Status::caution(if nobody_to_ask {
                    "stopped: an approval was needed and there is no terminal to ask on"
                } else {
                    "cancelled"
                }));
            }
            // The error is the caller's to report. What is marked here is
            // that the text above it is not a whole answer.
            TurnEnd::Failed(_) => {
                if cut_off {
                    self.status(&Status::caution("the answer was cut off"));
                }
            }
            TurnEnd::EmptyMessage => {
                self.status(&Status::caution("nothing was sent: the message is empty"));
            }
        }
    }

    /// The closing line, once the engine has returned what the turn used.
    fn close(&mut self, report: &TurnReport) {
        // An engine that returned without its last event leaves nothing
        // half-drawn either.
        self.end_part();
        lock(&self.shared.stage).settle();
        let look = self.shared.term.err().look();
        let separator = format!(" {} ", look.glyphs.info);
        let answering = lock(&self.shared.turn)
            .as_ref()
            .map_or(Duration::ZERO, |running| running.answering);
        let took = report.duration.saturating_sub(answering);
        let line = summary::line(&self.model, report, took, &separator, look.width());
        if let Some(line) = line {
            self.activity(
                Block::Summary,
                Line::from(Span::styled(line, look.style(Role::Dim))),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpterminal_agent::toolbox::ToolStatus;
    use gpterminal_ui::Capture;

    use super::*;
    use crate::inline::Inline;
    use crate::inline::tests::{ASKING, Rig, screen, terminal, unattended};

    fn started(id: &str, name: &str, arguments: &str) -> Event {
        Event::ToolStarted {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        }
    }

    fn finished(id: &str, name: &str, status: ToolStatus, text: &str) -> Event {
        Event::ToolFinished {
            id: id.to_owned(),
            name: name.to_owned(),
            outcome: ToolOutcome {
                status,
                text: text.to_owned(),
                duration: Duration::from_millis(20),
                exit_code: None,
            },
        }
    }

    fn said(text: &str) -> Event {
        Event::Text {
            delta: text.to_owned(),
        }
    }

    /// The model wrote a sentence and is now writing the arguments of a
    /// tool call, of which the engine says nothing until they are whole.
    #[test]
    fn an_answer_that_stops_in_the_middle_shows_the_wait_under_what_was_said() {
        let rig = Rig::new(Capture::new(terminal(), terminal()));
        let inline = Inline::new(&rig.ctx, ASKING);
        let mut view = View::open(&inline.shared, "test-model");
        view.draw(said("I will update the file."));
        let last = view.said.expect("text was shown");
        let after = |millis: u64| last + Duration::from_millis(millis);

        // A model that pauses between two words is not waited for.
        view.between_events(after(900));
        assert_eq!(screen(&rig.out()), ["I will update the file."]);

        view.between_events(after(1_500));
        let first = screen(&rig.out());
        assert_eq!(first[0], "I will update the file.");
        let (glyph, label) = first[1].split_once(' ').expect("a glyph and a label");
        assert!(
            Glyphs::for_unicode(true).spinner.contains(&glyph),
            "{first:?}"
        );
        assert_eq!(label, "asking test-model…");
        // It moves, and from two seconds on it says how long it has been.
        view.between_events(after(1_580));
        assert_ne!(screen(&rig.out()), first);
        view.between_events(after(75_000));
        let later = screen(&rig.out());
        assert!(
            later[1].ends_with(" asking test-model… 1m 15s"),
            "{later:?}"
        );

        // More of the answer takes the wait's place.
        view.draw(said(" It is short."));
        assert_eq!(screen(&rig.out()), ["I will update the file. It is short."]);

        // Once the call is announced it has a spinner of its own, and the
        // answer's block is no longer drawn into.
        view.draw(started("a", "write_file", r#"{"path":"notes.txt"}"#));
        let ended = rig.out();
        view.between_events(Instant::now() + Duration::from_secs(60));
        assert_eq!(rig.out(), ended);
    }

    #[test]
    fn an_answer_on_its_way_to_a_pipe_gets_the_spinner_back_while_it_waits() {
        let rig = Rig::new(unattended());
        let inline = Inline::new(&rig.ctx, ASKING);
        let waiting = || lock(&inline.shared.stage).is_waiting();
        let mut view = View::open(&inline.shared, "test-model");
        assert!(waiting(), "the model is awaited");
        view.draw(said("Half an ans"));
        assert!(!waiting());
        let last = view.said.expect("text was shown");

        view.between_events(last + Duration::from_millis(900));
        assert!(!waiting());
        view.between_events(last + Duration::from_secs(2));
        assert!(waiting());
        view.draw(said("wer"));
        assert!(!waiting());
        assert_eq!(rig.out(), "Half an answer");
    }

    /// What no scripted turn of the tests beside the front end brings
    /// about: the engine compacting a conversation, and an agent running
    /// out of steps.
    #[test]
    fn every_notice_of_the_engine_gets_its_line() {
        let rig = Rig::new(unattended());
        let inline = Inline::new(&rig.ctx, ASKING);
        let mut view = View::open(&inline.shared, "test-model");
        for notice in [
            Notice::Compacting,
            Notice::Compacted { messages: 12 },
            Notice::Compacting,
            Notice::CompactionFailed {
                reason: "the model returned no summary".into(),
            },
            Notice::StepLimit {
                steps: 50,
                resumable: true,
            },
        ] {
            view.draw(Event::Notice(notice));
        }
        view.draw(Event::Finished {
            end: TurnEnd::StepLimit { steps: 50 },
        });

        assert_eq!(
            rig.err(),
            [
                "· the context window is nearly full: summarising the conversation",
                "· conversation compacted: 12 messages summarised",
                "· the context window is nearly full: summarising the conversation",
                "! could not compact the conversation: the model returned no summary",
                "! stopped after 50 model calls, the step limit of this run (--max-steps); resume its \
                 session to go on",
            ]
        );
    }

    #[test]
    fn a_credential_in_a_notice_is_masked() {
        let key = "sk-test-0123456789abcdefghijklmnopqrstuv";
        let rig = Rig::configured(
            &format!("model: test-model\napi_key: {key}\n"),
            unattended(),
        );
        let inline = Inline::new(&rig.ctx, ASKING);
        let mut view = View::open(&inline.shared, "test-model");
        view.draw(Event::Notice(Notice::CompactionFailed {
            reason: format!("the provider refused the key {key}"),
        }));

        let err = rig.err();
        assert_eq!(err.len(), 1);
        assert!(
            err[0]
                .starts_with("! could not compact the conversation: the provider refused the key "),
            "{err:?}"
        );
        assert!(!err[0].contains(key), "{err:?}");
    }

    /// A service that runs its own tools reports calls that overlap, and
    /// may report a result whose call it never announced.
    #[test]
    fn calls_that_overlap_each_get_their_line_as_they_end() {
        let rig = Rig::new(unattended());
        let inline = Inline::new(&rig.ctx, ASKING);
        let mut view = View::open(&inline.shared, "test-model");
        view.draw(started("a", "search", r#"{"q":"ratchet"}"#));
        view.draw(started("b", "read", r#"{"file":"notes.txt"}"#));
        view.draw(Event::ToolOutput {
            id: "a".into(),
            chunk: "searching\n".into(),
        });
        view.draw(finished("b", "read", ToolStatus::Ok, "left drawer"));
        view.draw(finished(
            "a",
            "search",
            ToolStatus::Error,
            "Error: the index is gone",
        ));
        view.draw(finished("c", "exec", ToolStatus::Ok, "done"));
        view.draw(Event::Finished {
            end: TurnEnd::Complete,
        });

        assert_eq!(
            rig.err(),
            [
                r#"⏵ read  {"file":"notes.txt"}"#,
                r#"✗ search  {"q":"ratchet"} · the index is gone"#,
                "  │ searching",
                "⏵ exec",
            ]
        );
    }
}
