//! One prompt, from the conversation it belongs to down to its `done`.
//!
//! A session's conversation is an engine that stays alive between the
//! prompts of the connection that name it, so the model's reasoning state
//! and the provider's cache carry over. A prompt without a session is a
//! conversation of its own, as in 3.x. What a prompt may change for its own
//! turn (provider, model, effort, approval mode) is applied to the engine
//! before the turn and holds for that turn only: the next prompt is
//! measured against the settings in force again.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gpterminal_agent::approval::Approver;
use gpterminal_agent::engine::{Engine, Mode};
use gpterminal_agent::events::{Event as TurnEvent, EventSink, Notice, TurnEnd};
use gpterminal_agent::toolbox::ToolStatus;
use gpterminal_ai::Message;
use gpterminal_core::session::{Session, SessionError, SessionKind};
use gpterminal_core::{Failure, Redactor, SessionStore, Settings};
use tokio_util::sync::CancellationToken;

use super::approvals::{Approvals, RiskAdvisor};
use super::protocol::{DETAIL_ROUND_CAP, Event, STOP_CANCELED, STOP_COMPLETE, STOP_ERROR};
use super::wire::Wire;
use super::{Live, Server, VERSION};
use crate::context::Ctx;
use crate::conversation::{Options, ToolAccess};
use crate::report;

/// What a prompt without text is answered with.
pub const NO_TEXT: &str = "the prompt has no text";

/// A `prompt` request that can be run.
pub struct Prompt {
    pub request_id: String,
    pub text: String,
    /// The session as the request named it; `None` for a prompt that is a
    /// conversation of its own.
    pub session: Option<String>,
    /// Where the turn works.
    pub dir: PathBuf,
    /// The settings in force, with what the request changes for its turn.
    pub settings: Settings,
    /// Whether the model's risk assessment is wanted with command approvals.
    pub risk: bool,
}

pub struct Conversation {
    engine: Engine,
    work_dir: PathBuf,
    /// The name of what runs the conversation's commands.
    interpreter: String,
    /// Which reading of the settings the engine's client was made from.
    generation: u64,
    /// Whether the client was told that this provider runs tools itself.
    remote_noted: bool,
}

impl Conversation {
    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    /// Brings the engine to `settings` for the coming turn.
    fn follow(&mut self, live: &Live<'_>, settings: &Settings) -> anyhow::Result<()> {
        let engine = &mut self.engine;
        if self.generation != live.generation || engine.provider() != settings.provider() {
            // Another provider, or settings read anew: a credential or an
            // endpoint may differ, and the client carries both.
            engine.reconnect(live.ctx().client_for(settings)?, settings.clone());
            self.generation = live.generation;
        } else {
            engine.set_model(settings.model());
            engine.set_effort(settings.effort());
            engine.set_approval_mode(settings.approval_mode());
        }
        Ok(())
    }

    async fn advisor(&self, ctx: &Ctx, settings: &Settings) -> anyhow::Result<RiskAdvisor> {
        let mut system = ctx.system().await.clone();
        system.work_dir = self.work_dir.display().to_string();
        Ok(RiskAdvisor::new(
            ctx.client_for(settings)?,
            system,
            self.interpreter.clone(),
        ))
    }
}

/// Why a prompt ended before its turn began.
enum Stop {
    Failed(Failure),
    Cancelled,
}

/// Runs `prompt` and reports it to the client, ending with its `done`.
/// Returns the conversation to keep for the next prompt of the same
/// session: `existing` again when the prompt was refused.
pub async fn run(
    server: &Server<'_>,
    live: Live<'_>,
    prompt: Prompt,
    existing: Option<Conversation>,
    cancel: CancellationToken,
) -> Option<Conversation> {
    let ctx = live.ctx();
    let wire = &server.wire;
    let id = prompt.request_id.as_str();

    let mut kept = existing;
    let mut conversation = match open(server, &live, &prompt, &mut kept, &cancel).await {
        Ok(conversation) => conversation,
        Err(stop) => {
            let reason = match stop {
                Stop::Cancelled => STOP_CANCELED,
                Stop::Failed(failure) => {
                    wire.send(Event::failure(&failure, &ctx.redactor).for_request(id));
                    STOP_ERROR
                }
            };
            wire.send(Event::done(reason).for_request(id));
            return kept;
        }
    };
    let advisor = if prompt.risk {
        match conversation.advisor(ctx, &prompt.settings).await {
            Ok(advisor) => Some(advisor),
            Err(error) => {
                let failure = report::failure_of(error);
                wire.send(Event::failure(&failure, &ctx.redactor).for_request(id));
                wire.send(Event::done(STOP_ERROR).for_request(id));
                return Some(conversation);
            }
        }
    } else {
        None
    };

    wire.send(Event::session_started(prompt.session.as_deref(), VERSION).for_request(id));
    if conversation.engine.runs_own_tools() && !conversation.remote_noted {
        conversation.remote_noted = true;
        wire.send(
            Event::log(
                "warn",
                "this provider runs its own agent with its own tools; approval modes do not \
                 constrain it",
            )
            .for_request(id),
        );
    }

    server
        .approvals
        .begin_prompt(id, ctx.redactor.clone(), advisor);
    let translator = Translator::new(wire, id, &ctx.redactor, &server.approvals);
    let report = conversation
        .engine
        .send(prompt.text.as_str(), &translator, &cancel)
        .await;
    server.approvals.end_prompt();

    // A turn that stored nothing left the conversation as it was.
    if report.stored && conversation.engine.session_name().is_some() {
        let store = SessionStore::new(&ctx.paths, ctx.clock.clone());
        if let Err(error) = conversation.engine.save(&store) {
            let text = format!("the session was not saved: {error}");
            wire.send(Event::log("error", ctx.redactor.redact(&text)).for_request(id));
        }
    }
    for notice in ctx.usage.take_notices() {
        wire.send(Event::log("warn", ctx.redactor.redact(&notice.to_string())).for_request(id));
    }

    let done = match report.end {
        TurnEnd::Complete => Event::done(STOP_COMPLETE),
        // 3.x ended such a turn as `complete`, and its clients know no
        // other value for it. The `log` before says what happened.
        TurnEnd::Stopped { reason, .. } => Event {
            stop_detail: Some(reason.as_str()),
            ..Event::done(STOP_COMPLETE)
        },
        TurnEnd::RoundCap { .. } | TurnEnd::StepLimit { .. } => Event {
            stop_detail: Some(DETAIL_ROUND_CAP),
            ..Event::done(STOP_COMPLETE)
        },
        TurnEnd::Cancelled => Event::done(STOP_CANCELED),
        // A request that broke because it was cancelled is a cancellation.
        TurnEnd::Failed(_) if cancel.is_cancelled() => Event::done(STOP_CANCELED),
        TurnEnd::Failed(error) => {
            wire.send(Event::failure(&Failure::from(error), &ctx.redactor).for_request(id));
            Event::done(STOP_ERROR)
        }
        TurnEnd::EmptyMessage => {
            wire.send(Event::error(NO_TEXT).for_request(id));
            Event::done(STOP_ERROR)
        }
    };
    wire.send(done.for_request(id));
    Some(conversation)
}

/// The conversation `prompt` continues, ready for its turn. It is taken
/// out of `kept`, where the one the connection has for the session is left
/// as it was when there is a reason not to run the prompt.
async fn open(
    server: &Server<'_>,
    live: &Live<'_>,
    prompt: &Prompt,
    kept: &mut Option<Conversation>,
    cancel: &CancellationToken,
) -> Result<Conversation, Stop> {
    let mut conversation = match kept.take() {
        Some(conversation) if same_directory(&conversation.work_dir, &prompt.dir) => conversation,
        // The tool layer is confined to the directory the conversation
        // started in, so another directory takes a new one, which comes
        // back from the session's file.
        elsewhere => match start(server, live, prompt, cancel).await {
            Ok(started) => started,
            Err(stop) => {
                *kept = elsewhere;
                return Err(stop);
            }
        },
    };
    if let Err(error) = conversation.follow(live, &prompt.settings) {
        *kept = Some(conversation);
        return Err(Stop::Failed(report::failure_of(error)));
    }
    Ok(conversation)
}

/// A conversation in `prompt.dir`: the saved session of that name when
/// there is one, otherwise a new one.
async fn start(
    server: &Server<'_>,
    live: &Live<'_>,
    prompt: &Prompt,
    cancel: &CancellationToken,
) -> Result<Conversation, Stop> {
    let ctx = live.ctx();
    let saved = match &prompt.session {
        Some(name) => saved_conversation(ctx, name).map_err(|error| Stop::Failed(error.into()))?,
        None => None,
    };
    // A session keeps its kind: one that `chat` made stays a chat, with
    // the tools a chat has, and is saved as one.
    let chat = saved
        .as_ref()
        .is_some_and(|session| session.kind() == SessionKind::Chat);
    let mode = if chat { Mode::Chat } else { Mode::Code };
    let mut options = Options::new(mode.clone(), &prompt.settings);
    options.work_dir = Some(prompt.dir.clone());
    if chat {
        options.tools = ToolAccess::ReadOnly;
    }
    let approver: Arc<dyn Approver> = server.approvals.clone();
    let setup = tokio::select! {
        setup = server.services.setup(ctx, options, approver) => setup,
        () = cancel.cancelled() => return Err(Stop::Cancelled),
    };
    let setup = match setup {
        Ok(setup) => setup,
        Err(_) if cancel.is_cancelled() => return Err(Stop::Cancelled),
        Err(error) => return Err(Stop::Failed(report::failure_of(error))),
    };
    let interpreter = setup.interpreter.name().to_owned();
    let engine = match (saved, &prompt.session) {
        (Some(session), _) => {
            Engine::resume(session, setup).map_err(|error| Stop::Failed(error.into()))?
        }
        (None, Some(name)) => {
            let mut engine = Engine::new(mode, setup);
            engine.name_session(name);
            engine
        }
        (None, None) => Engine::new(mode, setup),
    };
    Ok(Conversation {
        engine,
        work_dir: prompt.dir.clone(),
        interpreter,
        generation: live.generation,
        remote_noted: false,
    })
}

/// The saved chat or code session `name`, or `None` when the name is free.
/// A name that belongs to an agent or gptdo run is refused: its file is
/// never taken over.
fn saved_conversation(ctx: &Ctx, name: &str) -> Result<Option<Session<Message>>, SessionError> {
    let store = SessionStore::new(&ctx.paths, ctx.clock.clone());
    match store.open(name, SessionKind::Code) {
        Err(SessionError::KindMismatch {
            existing: SessionKind::Chat,
            ..
        }) => store.open(name, SessionKind::Chat),
        opened => opened,
    }
}

/// Whether two spellings name one directory.
fn same_directory(one: &Path, other: &Path) -> bool {
    one == other
        || matches!(
            (one.canonicalize(), other.canonicalize()),
            (Ok(one), Ok(other)) if one == other
        )
}

/// Turns what the engine reports into the events of the protocol.
///
/// The model's own words go out as it wrote them; it was only ever shown
/// masked text. What tools printed or returned, and every notice, is
/// masked here: it comes from the machine and is on its way to a client
/// that may keep it.
struct Translator<'a> {
    wire: &'a Wire,
    request_id: &'a str,
    redactor: &'a Redactor,
    approvals: &'a Approvals,
    /// By call: the end of its live output that cannot go out yet. Output
    /// arrives cut wherever the pipe cut it, and a credential in two pieces
    /// is one the redactor cannot see; see [`release`].
    unfinished: Mutex<HashMap<String, String>>,
}

/// How long an unfinished line of live output grows before part of it goes
/// out.
const LONGEST_HELD_LINE: usize = 8 * 1024;
/// What is kept of such a line when the rest goes out: more than a
/// credential on one line is long, a JWT or a key inside JSON included.
const KEPT_TAIL: usize = 4 * 1024;
/// The most that is held for a call. Past it, what is held goes out masked
/// as it is: output that keeps a private key block open for this long is
/// not a key.
const MOST_HELD: usize = 64 * 1024;
/// A line of what a private key holds. Where the redactor masks it together
/// with the text before, a key block is open there.
const KEY_MATERIAL: &str = "QUJD";

/// Takes from the live output `held` for a call what can go out now, masked.
///
/// What goes out is masked on its own, so it must not end inside a
/// credential. It ends at the end of a line, where none of one line
/// continues, unless a private key block, which runs over lines, is still
/// open there. A line that never ends goes out but for its last
/// [`KEPT_TAIL`] bytes, where any credential still unfinished at the end
/// fits, and only at a point that no credential already there spans.
fn release(redactor: &Redactor, held: &mut String) -> Option<String> {
    // A carriage return ends a line too: progress output is redrawn with it
    // and may never send a line feed. One at the very end may be the first
    // half of a CRLF.
    let lines = held.strip_suffix('\r').unwrap_or(held);
    let cut = match lines.rfind(['\n', '\r']) {
        Some(end) => Some(end + 1).filter(|&cut| !key_block_open(redactor, &held[..cut])),
        None if held.len() > LONGEST_HELD_LINE => {
            Some(held.floor_char_boundary(held.len() - KEPT_TAIL))
                .filter(|&cut| spans_nothing(redactor, held, cut))
        }
        None => None,
    };
    let cut = cut.or((held.len() > MOST_HELD).then_some(held.len()))?;
    let out: String = held.drain(..cut).collect();
    Some(redactor.redact(&out).into_owned())
}

/// Whether a private key block is still open at the end of `text`, so that
/// lines after it would be masked as part of the key.
fn key_block_open(redactor: &Redactor, text: &str) -> bool {
    let probe = format!("{text}{KEY_MATERIAL}");
    redactor.redact(&probe).strip_suffix(KEY_MATERIAL) != Some(&*redactor.redact(text))
}

/// Whether no credential in `text` spans `at`: masked apart, the two parts
/// read as the whole does masked.
fn spans_nothing(redactor: &Redactor, text: &str, at: usize) -> bool {
    let (before, after) = text.split_at(at);
    redactor.redact(before) + redactor.redact(after) == redactor.redact(text)
}

impl<'a> Translator<'a> {
    fn new(
        wire: &'a Wire,
        request_id: &'a str,
        redactor: &'a Redactor,
        approvals: &'a Approvals,
    ) -> Translator<'a> {
        Translator {
            wire,
            request_id,
            redactor,
            approvals,
            unfinished: Mutex::default(),
        }
    }

    fn masked(&self, text: &str) -> String {
        self.redactor.redact(text).into_owned()
    }

    fn send(&self, event: Event) {
        self.wire.send(event.for_request(self.request_id));
    }

    fn unfinished(&self) -> MutexGuard<'_, HashMap<String, String>> {
        // Every change to the map is complete before the lock is let go.
        self.unfinished
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// What can go out of the call's live output once `chunk` is added,
    /// masked, in order.
    fn releasable(&self, call_id: &str, chunk: &str) -> Vec<String> {
        let mut unfinished = self.unfinished();
        let held = unfinished.entry(call_id.to_owned()).or_default();
        held.push_str(chunk);
        std::iter::from_fn(|| release(self.redactor, held)).collect()
    }
}

impl EventSink for Translator<'_> {
    fn emit(&self, event: TurnEvent) {
        match event {
            TurnEvent::Thinking { delta } => self.send(Event::thinking(delta)),
            TurnEvent::Text { delta } => self.send(Event::content(delta)),
            TurnEvent::ToolStarted {
                id,
                name,
                arguments,
            } => {
                self.approvals.call_started(&id, &name);
                self.send(Event::tool_call(id, name, arguments));
            }
            TurnEvent::ToolOutput { id, chunk } => {
                for part in self.releasable(&id, &chunk) {
                    self.send(Event::tool_output(id.clone(), part));
                }
            }
            TurnEvent::ToolFinished { id, name, outcome } => {
                let declined = self.approvals.call_finished(&id);
                let rest = self.unfinished().remove(&id).unwrap_or_default();
                if !rest.is_empty() {
                    self.send(Event::tool_output(id.clone(), self.masked(&rest)));
                }
                let result = match declined {
                    Some(rejection) if outcome.status == ToolStatus::Cancelled => {
                        rejection.to_owned()
                    }
                    _ => self.masked(&outcome.text),
                };
                self.send(Event::tool_result(id, name, result, outcome.status));
            }
            TurnEvent::Retry(retry) => self.send(Event::log(
                "warn",
                self.masked(&format!(
                    "the request failed ({}); attempt {} of {} follows in {:.1}s",
                    retry.error,
                    retry.attempt + 1,
                    retry.max_attempts,
                    retry.delay.as_secs_f64()
                )),
            )),
            TurnEvent::Usage(usage) => self.send(Event {
                context_used: Some(usage.context.used),
                context_window: Some(usage.context.window),
                ..Event::usage(usage.call.prompt_tokens(), usage.call.output, usage.cost)
            }),
            TurnEvent::Notice(notice) => {
                let mut event =
                    Event::log(notice.level().as_str(), self.masked(&notice.to_string()));
                if let Notice::Tool { call_id, .. } = notice {
                    event.call_id = Some(call_id);
                }
                self.send(event);
            }
            // The prompt reports its own end, once its session is saved.
            TurnEvent::Finished { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpterminal_agent::events::{ContextFill, Totals, UsageReport};
    use gpterminal_agent::toolbox::ToolOutcome;
    use gpterminal_ai::{AiError, RetryNotice, StopReason, Usage};
    use gpterminal_core::redact::MASK;
    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    use super::*;

    const KEY: &str = "sk-proj-SECRETabcdefghijklmnopqrstuvwxyz0123456789";

    /// What the translator sends for `events` of the request `r1`.
    fn translated(events: Vec<TurnEvent>) -> Vec<Value> {
        let (sent, mut frames) = mpsc::unbounded_channel();
        let wire = Wire::through(move |line| {
            let frame = serde_json::from_slice(line).expect("an event is JSON");
            sent.send(frame).map_err(std::io::Error::other)
        });
        let approvals = Approvals::new(wire.clone());
        let redactor = Redactor::new();
        let translator = Translator::new(&wire, "r1", &redactor, &approvals);
        for event in events {
            translator.emit(event);
        }
        let mut seen = Vec::new();
        while let Ok(frame) = frames.try_recv() {
            seen.push(frame);
        }
        seen
    }

    fn output(chunk: &str) -> TurnEvent {
        TurnEvent::ToolOutput {
            id: "call_1".into(),
            chunk: chunk.into(),
        }
    }

    fn finished(status: ToolStatus, text: &str) -> TurnEvent {
        TurnEvent::ToolFinished {
            id: "call_1".into(),
            name: "run_command".into(),
            outcome: ToolOutcome {
                status,
                text: text.into(),
                duration: Duration::from_millis(3),
                exit_code: Some(0),
            },
        }
    }

    #[test]
    fn each_event_of_a_turn_is_one_event_of_the_protocol() {
        let frames = translated(vec![
            TurnEvent::Thinking { delta: "hm".into() },
            TurnEvent::Text {
                delta: "I will look.".into(),
            },
            TurnEvent::ToolStarted {
                id: "call_1".into(),
                name: "run_command".into(),
                arguments: "{\"command\":\"ls\"}".into(),
            },
            finished(
                ToolStatus::Ok,
                "Command: ls\nExit code: 0\nOutput:\nCargo.toml",
            ),
            TurnEvent::Usage(UsageReport {
                model: "gpt-6.2-sol".into(),
                call: Usage {
                    input: 100,
                    cached_input: 20,
                    cache_write: 1,
                    output: 7,
                    reasoning: 2,
                },
                cost: Some(0.0125),
                session: Totals::default(),
                context: ContextFill {
                    used: 128,
                    window: 100_000,
                },
            }),
            TurnEvent::Finished {
                end: TurnEnd::Complete,
            },
        ]);
        assert_eq!(
            frames,
            [
                json!({"type": "thinking", "request_id": "r1", "delta": "hm"}),
                json!({"type": "content", "request_id": "r1", "delta": "I will look."}),
                json!({
                    "type": "tool_call", "request_id": "r1", "call_id": "call_1",
                    "name": "run_command", "args": "{\"command\":\"ls\"}",
                }),
                json!({
                    "type": "tool_result", "request_id": "r1", "call_id": "call_1",
                    "name": "run_command",
                    "result": "Command: ls\nExit code: 0\nOutput:\nCargo.toml", "status": "ok",
                }),
                // Everything the request put before the model counts as input.
                json!({
                    "type": "usage", "request_id": "r1", "input_tokens": 121, "output_tokens": 7,
                    "cost": 0.0125, "context_used": 128, "context_window": 100_000,
                }),
            ]
        );
    }

    #[test]
    fn an_unpriced_call_reports_no_cost() {
        let frames = translated(vec![TurnEvent::Usage(UsageReport {
            model: "local-model".into(),
            call: Usage {
                input: 5,
                output: 1,
                ..Usage::default()
            },
            cost: None,
            session: Totals::default(),
            context: ContextFill::default(),
        })]);
        assert_eq!(frames[0].get("cost"), None);
        assert_eq!(frames[0]["input_tokens"], 5);
    }

    #[test]
    fn notices_and_retries_are_logs_with_a_level() {
        let frames = translated(vec![
            TurnEvent::Retry(RetryNotice {
                attempt: 1,
                max_attempts: 3,
                delay: Duration::from_millis(500),
                error: AiError::network(format!("connection reset with {KEY}")),
            }),
            TurnEvent::Notice(Notice::Compacted { messages: 12 }),
            TurnEvent::Notice(Notice::Stopped {
                reason: StopReason::MaxTokens,
                detail: None,
            }),
            TurnEvent::Notice(Notice::Tool {
                call_id: "call_1".into(),
                text: "the post_command hook failed".into(),
            }),
        ]);
        let retry = frames[0]["text"].as_str().expect("text");
        assert!(retry.starts_with("the request failed ("), "{retry}");
        assert!(
            retry.ends_with("); attempt 2 of 3 follows in 0.5s"),
            "{retry}"
        );
        assert!(!retry.contains("SECRET"), "{retry}");
        assert_eq!(frames[0]["level"], "warn");
        assert_eq!(
            frames[1],
            json!({
                "type": "log", "request_id": "r1", "level": "info",
                "text": "conversation compacted: 12 messages summarised",
            })
        );
        assert_eq!(frames[2]["level"], "warn");
        assert_eq!(
            frames[3],
            json!({
                "type": "log", "request_id": "r1", "level": "warn",
                "text": "the post_command hook failed", "call_id": "call_1",
            })
        );
    }

    #[test]
    fn live_output_goes_out_in_whole_lines_so_a_credential_cut_in_two_is_still_masked() {
        let (head, tail) = KEY.split_at(20);
        let frames = translated(vec![
            output("building\ntoken: "),
            output(head),
            output(&format!("{tail}\nhalf a li")),
            output("ne"),
            finished(ToolStatus::Ok, &format!("Output:\ntoken: {KEY}")),
        ]);
        let texts: Vec<&str> = frames
            .iter()
            .filter(|frame| frame["type"] == "log")
            .map(|frame| frame["text"].as_str().expect("text"))
            .collect();
        assert_eq!(texts.len(), 3, "{frames:#?}");
        assert_eq!(texts[0], "building\n");
        assert!(texts[1].starts_with("token: "), "{}", texts[1]);
        // What was left of the last line arrives before the result.
        assert_eq!(texts[2], "half a line");
        assert_eq!(frames[3]["type"], "tool_result");
        for frame in &frames {
            assert!(!frame.to_string().contains("SECRET"), "{frame}");
        }
    }

    /// The text of the live output among `frames`, joined.
    fn live_text(frames: &[Value]) -> String {
        frames
            .iter()
            .filter(|frame| frame["type"] == "log" && frame.get("level").is_none())
            .map(|frame| frame["text"].as_str().expect("text"))
            .collect()
    }

    #[test]
    fn a_line_that_never_ends_is_not_held_back_for_good() {
        let frames = translated(vec![
            output(&"x".repeat(LONGEST_HELD_LINE)),
            output("y"),
            output("progress 10%\rprogress 20%\rprog"),
        ]);
        assert_eq!(frames.len(), 2, "{frames:#?}");
        // All but the last few KiB went out as soon as the line grew too
        // long; the rest with the lines that the carriage returns ended.
        assert_eq!(
            frames[0]["text"],
            "x".repeat(LONGEST_HELD_LINE + 1 - KEPT_TAIL)
        );
        assert_eq!(
            frames[1]["text"],
            format!("{}yprogress 10%\rprogress 20%\r", "x".repeat(KEPT_TAIL - 1))
        );
    }

    #[test]
    fn a_credential_in_a_line_too_long_to_hold_is_never_cut_in_two() {
        // A minified file is one line; the pipe cuts it every 16 KiB. Here
        // the first cut falls inside the key.
        let bundle = format!(
            "{}apiKey='{KEY}';{}",
            "x".repeat(16_370),
            "cf".repeat(10_000)
        );
        let mut events: Vec<TurnEvent> = bundle
            .as_bytes()
            .chunks(16_384)
            .map(|chunk| output(std::str::from_utf8(chunk).expect("ASCII")))
            .collect();
        events.push(finished(ToolStatus::Ok, "(the result)"));
        let frames = translated(events);
        let live = live_text(&frames);
        assert!(!live.contains("SECRET"), "{live}");
        assert_eq!(live, Redactor::new().redact(&bundle));

        // Wherever the place to cut a line that is too long falls inside a
        // credential, the line is held until it can be cut beside it.
        let line = format!(
            "{} {KEY} {}",
            "x".repeat(LONGEST_HELD_LINE),
            "y".repeat(KEPT_TAIL - KEY.len() / 2 - 1)
        );
        assert!(translated(vec![output(&line)]).is_empty());
        let frames = translated(vec![output(&line), output(&"z".repeat(100))]);
        assert_eq!(frames.len(), 1, "{frames:#?}");
        let text = frames[0]["text"].as_str().expect("text");
        assert!(text.contains(&format!(" {MASK} ")), "{text}");
        assert!(!text.contains("SECRET"), "{text}");
    }

    #[test]
    fn a_private_key_that_two_reads_cut_in_two_is_held_until_it_ends() {
        let first = "listing\n-----BEGIN RSA PRIVATE KEY-----\n\
                     MIIBOgIBAAJBAKj34GkxFhD90vcNLYLInFEX6Ppy1tPf9Cnzj4p4WGeKLs1Pt8Qu\n";
        let second = "KTEJsy0sB9FqNgdBNXuAz35bEOKMWwUHm6rkCAwEAAQJAU1fP4ZstKHHJuyAm6m\n\
                      -----END RSA PRIVATE KEY-----\ndone\n";
        let frames = translated(vec![output(first), output(second)]);
        assert_eq!(frames.len(), 1, "{frames:#?}");
        assert_eq!(frames[0]["text"], format!("listing\n{MASK}\ndone\n"));

        // A block that is announced and never ends goes out in the end.
        let material = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo=\n".repeat(2_000);
        let frames = translated(vec![
            output("-----BEGIN OPENSSH PRIVATE KEY-----\n"),
            output(&material),
        ]);
        assert_eq!(frames.len(), 1, "{frames:#?}");
        assert_eq!(frames[0]["text"], format!("{MASK}\n"));
    }

    #[test]
    fn a_result_that_is_not_a_success_keeps_the_text_3x_clients_test_for() {
        let frames = translated(vec![finished(
            ToolStatus::Denied,
            "Command rejected by user.",
        )]);
        assert_eq!(
            frames,
            [json!({
                "type": "tool_result", "request_id": "r1", "call_id": "call_1",
                "name": "run_command", "result": "Command rejected by user.",
                "is_error": true, "status": "denied",
            })]
        );
    }
}
