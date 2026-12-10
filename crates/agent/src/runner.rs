//! One turn of a conversation: call the model, run the tools it asks for,
//! give it the results, and repeat until it answers without asking.
//!
//! The history the turn works on stays valid for the next request whatever
//! happens: every tool call that is kept has a result after it, an assistant
//! message that says nothing is not stored, and what the model had said
//! before a cancellation or a failure is kept. That holds as well when the
//! future that runs the turn is dropped half way.

use std::time::{Duration, Instant};

use futures_util::StreamExt;
use gpterminal_ai::{
    AiError, ChatRequest, Client, ClientEvent, Effort, Message, StopReason, StreamEvent, ToolCall,
    ToolDef, Turn, TurnBuilder, Usage,
};
use gpterminal_core::pricing::PriceTable;
use gpterminal_core::settings::{ApprovalMode, EndpointKind, ProviderKind, Settings};
use gpterminal_core::system::Clock;
use tokio_util::sync::CancellationToken;

use crate::compact::{self, Automatic, Then};
use crate::events::{ContextFill, Event, EventSink, Notice, Totals, TurnEnd, UsageReport};
use crate::toolbox::{ToolOutcome, ToolProgress, ToolStatus, Toolbox};

#[cfg(test)]
mod tests;

/// Model calls allowed in one turn when neither the `max_tool_rounds`
/// setting nor `GPTERMINAL_MAX_TOOL_ROUNDS` says otherwise.
pub const DEFAULT_ROUND_CAP: u32 = 200;

/// The round cap for one turn. The settings already put the environment
/// before the file; zero in either place means "not set".
pub fn round_cap(settings: &Settings) -> u32 {
    match settings.max_tool_rounds() {
        0 => DEFAULT_ROUND_CAP,
        rounds => rounds,
    }
}

/// How a conversation calls its model. Every request of a conversation is
/// made with the same value, side requests such as compaction included:
/// providers cache on the unchanged prefix, and a history that contains tool
/// calls is only accepted together with the tools.
#[derive(Clone, Copy)]
pub struct ModelCall<'a> {
    pub client: &'a Client,
    pub model: &'a str,
    pub effort: Effort,
    pub tools: &'a [ToolDef],
    /// Names the conversation for a service that keeps conversations on its
    /// side.
    pub session_key: Option<&'a str>,
}

impl ModelCall<'_> {
    fn request(&self, messages: Vec<Message>) -> ChatRequest {
        ChatRequest {
            model: self.model.to_owned(),
            effort: self.effort,
            tools: self.tools.to_vec(),
            session: self.session_key.map(str::to_owned),
            ..self.client.request(messages)
        }
    }
}

/// What one turn runs with.
#[derive(Clone, Copy)]
pub struct TurnSetup<'a> {
    pub call: ModelCall<'a>,
    /// `None` when the conversation offers no tools.
    pub toolbox: Option<&'a dyn Toolbox>,
    pub approval: ApprovalMode,
    pub limit: CallLimit,
    /// Summarise the conversation between two rounds once a request has
    /// filled the context window past the mark of [`compact::is_due`].
    pub auto_compact: bool,
}

/// How many model calls a turn may make, and whose limit that is. At least
/// one call is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallLimit {
    /// The round cap of a conversation: what one message of the user may
    /// lead to.
    Rounds(u32),
    /// The step limit of an agent run (`--max-steps`). `resumable` says
    /// whether the run is saved under a name it can be resumed by.
    Steps { calls: u32, resumable: bool },
}

impl CallLimit {
    fn calls(self) -> u32 {
        match self {
            CallLimit::Rounds(calls) | CallLimit::Steps { calls, .. } => calls.max(1),
        }
    }

    /// How a turn that made all its `calls` is reported and ends.
    fn reached(self, calls: u32) -> (Notice, TurnEnd) {
        match self {
            CallLimit::Rounds(_) => (
                Notice::RoundCap { rounds: calls },
                TurnEnd::RoundCap { rounds: calls },
            ),
            CallLimit::Steps { resumable, .. } => (
                Notice::StepLimit {
                    steps: calls,
                    resumable,
                },
                TurnEnd::StepLimit { steps: calls },
            ),
        }
    }
}

/// What a turn left behind.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    pub end: TurnEnd,
    /// What the model said in its last call of the turn, trimmed.
    pub text: String,
    /// The latest thing the model said in the turn, trimmed: `text`, or
    /// what an earlier call said when the last one said nothing. A turn
    /// that broke off in a later round was still shown this.
    pub last_said: String,
    /// Model calls made.
    pub rounds: u32,
    /// Whether the turn added anything to the history. A turn that failed
    /// before the model said a word did not.
    pub stored: bool,
    /// How many messages each compaction between two rounds of the turn
    /// replaced, in order.
    pub compacted: Vec<usize>,
}

impl TurnOutcome {
    /// A turn that ended before it made a model call.
    pub(crate) fn unstarted(end: TurnEnd) -> TurnOutcome {
        TurnOutcome {
            end,
            text: String::new(),
            last_said: String::new(),
            rounds: 0,
            stored: false,
            compacted: Vec::new(),
        }
    }
}

/// The running usage of a conversation: what its calls cost and how full
/// they leave the context window.
#[derive(Debug, Clone)]
pub struct Ledger {
    prices: PriceTable,
    endpoint: EndpointKind,
    clock: Clock,
    totals: Totals,
    context: ContextFill,
}

impl Ledger {
    pub fn new(settings: &Settings, provider: ProviderKind, clock: Clock) -> Ledger {
        Ledger {
            prices: PriceTable::new(settings.model_prices()),
            endpoint: settings.endpoint_kind(provider),
            clock,
            totals: Totals::default(),
            context: ContextFill {
                used: 0,
                window: compact::context_window(settings.model()),
            },
        }
    }

    pub fn totals(&self) -> Totals {
        self.totals
    }

    pub fn context(&self) -> ContextFill {
        self.context
    }

    /// Follows a change of model, provider or prices. The totals stay; how
    /// full the window is has to be reported again by the next call.
    pub(crate) fn follow(&mut self, settings: &Settings, provider: ProviderKind) {
        self.prices = PriceTable::new(settings.model_prices());
        self.endpoint = settings.endpoint_kind(provider);
        self.context = ContextFill {
            used: 0,
            window: compact::context_window(settings.model()),
        };
    }

    /// The history was replaced; nothing is known about its size until the
    /// next call reports usage.
    pub(crate) fn context_replaced(&mut self) {
        self.context.used = 0;
    }

    fn record(&mut self, model: &str, usage: Usage) -> UsageReport {
        let day = self.clock.local_now().date();
        let cost = self.prices.cost(model, usage.into(), &day, self.endpoint);
        self.totals.add(usage, cost);
        self.context = ContextFill {
            used: usage.total(),
            window: compact::context_window(model),
        };
        UsageReport {
            model: model.to_owned(),
            call: usage,
            cost,
            session: self.totals,
            context: self.context,
        }
    }
}

/// One model call, folded: the turn as far as it got, and what ended it
/// early if anything did.
pub(crate) struct ModelReply {
    pub turn: Turn,
    pub error: Option<AiError>,
}

/// Makes one model call and folds its events. Retries and usage are
/// reported to `events`; `on_event` sees every event of the response.
pub(crate) async fn call_model(
    call: &ModelCall<'_>,
    messages: Vec<Message>,
    ledger: &mut Ledger,
    events: &dyn EventSink,
    cancel: &CancellationToken,
    mut on_event: impl FnMut(&StreamEvent),
) -> ModelReply {
    let mut stream = call.client.stream(call.request(messages), cancel.clone());
    let mut builder = TurnBuilder::new();
    let mut error = None;
    // The stream is polled to its end even after an error or a
    // cancellation: that is what lets a provider tell its service to stop.
    while let Some(item) = stream.next().await {
        match item {
            Ok(ClientEvent::Model(event)) => {
                on_event(&event);
                builder.push(&event);
            }
            Ok(ClientEvent::Retry(notice)) => events.emit(Event::Retry(notice)),
            Err(failure) => error = Some(failure),
        }
    }
    let turn = builder.finish();
    if let Some(usage) = turn.usage {
        events.emit(Event::Usage(ledger.record(call.model, usage)));
    }
    ModelReply { turn, error }
}

/// Runs one turn on `history`, whose last message is what the model is to
/// answer. Everything the turn produces is appended to `history` and
/// reported to `events`, except the end of the turn, which is returned.
pub async fn run_turn(
    setup: &TurnSetup<'_>,
    history: &mut Vec<Message>,
    ledger: &mut Ledger,
    events: &dyn EventSink,
    cancel: &CancellationToken,
) -> TurnOutcome {
    let provider = setup.call.client.kind();
    let max_rounds = setup.limit.calls();
    let mut auto_compact = setup.auto_compact;
    // Until the turn ends another way, returning means it was cancelled.
    let mut outcome = TurnOutcome::unstarted(TurnEnd::Cancelled);

    loop {
        if cancel.is_cancelled() {
            return outcome;
        }
        // Between rounds the history ends with tool results, which a
        // summary can stand for. Before the first round it ends with the
        // message the model has not answered yet.
        if auto_compact && outcome.rounds > 0 {
            match compact::compact_when_due(
                &setup.call,
                history,
                Then::ContinueTurn,
                ledger,
                events,
                cancel,
            )
            .await
            {
                Automatic::Done(done) => outcome.compacted.push(done.replaced),
                Automatic::Cancelled => return outcome,
                // The turn goes on with the conversation as it is; a
                // second attempt would fail the same way.
                Automatic::Failed => auto_compact = false,
                Automatic::NotNeeded => {}
            }
        }

        outcome.rounds += 1;
        let mut remote = RemoteTools::default();
        let reply = call_model(
            &setup.call,
            history.clone(),
            ledger,
            events,
            cancel,
            |event| show(event, &mut remote, events),
        )
        .await;
        let ModelReply { mut turn, error } = reply;
        remote.close(error.as_ref(), events);
        outcome.text = turn.text.trim().to_owned();
        if !outcome.text.is_empty() {
            outcome.last_said.clone_from(&outcome.text);
        }

        if let Some(error) = error {
            // Calls of a response that broke off may be incomplete.
            turn.tool_calls.clear();
            outcome.stored |= store(history, turn, provider);
            outcome.end = match error {
                AiError::Cancelled => TurnEnd::Cancelled,
                error => TurnEnd::Failed(error),
            };
            return outcome;
        }

        let detail = turn.stop_detail.clone();
        match turn.stop {
            Some(StopReason::ToolUse) => {
                let calls = turn.tool_calls.clone();
                outcome.stored |= store(history, turn, provider);
                run_calls(setup, &calls, history, events, cancel).await;
            }
            // Nothing of a response cut at the output limit runs. The model
            // is told so call by call and can split the work, which is why
            // the turn goes on.
            Some(StopReason::MaxTokens) if !turn.tool_calls.is_empty() => {
                events.emit(Event::Notice(Notice::Stopped {
                    reason: StopReason::MaxTokens,
                    detail,
                }));
                let calls = turn.tool_calls.clone();
                outcome.stored |= store(history, turn, provider);
                for call in &calls {
                    finish_unrun(call, cut_off(call), history, events);
                }
            }
            Some(StopReason::End) => {
                outcome.end = if store(history, turn, provider) {
                    outcome.stored = true;
                    TurnEnd::Complete
                } else {
                    TurnEnd::Failed(AiError::EmptyResponse)
                };
                return outcome;
            }
            Some(reason) => {
                events.emit(Event::Notice(Notice::Stopped {
                    reason,
                    detail: detail.clone(),
                }));
                turn.tool_calls.clear();
                outcome.stored |= store(history, turn, provider);
                outcome.end = TurnEnd::Stopped { reason, detail };
                return outcome;
            }
            // The client reports a response without a stop event as an
            // error, so this is a turn that ended without either.
            None => {
                turn.tool_calls.clear();
                outcome.stored |= store(history, turn, provider);
                outcome.end = TurnEnd::Failed(AiError::network(
                    "the answer ended without saying that it was complete",
                ));
                return outcome;
            }
        }

        // A turn cancelled in its last allowed round was cancelled, not capped.
        if cancel.is_cancelled() {
            return outcome;
        }
        if outcome.rounds >= max_rounds {
            let (notice, end) = setup.limit.reached(outcome.rounds);
            events.emit(Event::Notice(notice));
            outcome.end = end;
            return outcome;
        }
    }
}

/// Appends the assistant turn unless it says nothing. A message without
/// text and without calls makes the next request invalid.
fn store(history: &mut Vec<Message>, turn: Turn, provider: ProviderKind) -> bool {
    if turn.text.trim().is_empty() && turn.tool_calls.is_empty() {
        return false;
    }
    history.push(turn.into_message(provider));
    true
}

/// Shows an event of the response as it arrives.
fn show(event: &StreamEvent, remote: &mut RemoteTools, events: &dyn EventSink) {
    match event {
        StreamEvent::Text(delta) => events.emit(Event::Text {
            delta: delta.clone(),
        }),
        StreamEvent::Reasoning(delta) => events.emit(Event::Thinking {
            delta: delta.clone(),
        }),
        StreamEvent::ServerToolStart {
            id,
            name,
            arguments,
        } => remote.start(id.as_deref(), name, arguments, events),
        StreamEvent::ServerToolResult { id, name, result } => {
            remote.finish(id.as_deref(), name, result, events);
        }
        // Local tool calls are shown when they run, whole.
        StreamEvent::ToolCall(_)
        | StreamEvent::ProviderState(_)
        | StreamEvent::Usage(_)
        | StreamEvent::Stop { .. } => {}
    }
}

/// The tools a service runs on its own side, reported with the same events
/// as local ones so that no front end has to know the difference.
#[derive(Default)]
struct RemoteTools {
    running: Vec<RemoteCall>,
    started: usize,
}

struct RemoteCall {
    id: String,
    /// The service's own id for the call, when it names its calls.
    service_id: Option<String>,
    name: String,
    since: Instant,
}

impl RemoteTools {
    /// Announces a call and returns it; the caller decides whether it is
    /// still running.
    fn announce(
        &mut self,
        service_id: Option<&str>,
        name: &str,
        arguments: &str,
        events: &dyn EventSink,
    ) -> RemoteCall {
        self.started += 1;
        let id = match service_id {
            Some(id) => id.to_owned(),
            None => format!("remote_{}", self.started),
        };
        events.emit(Event::ToolStarted {
            id: id.clone(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        });
        RemoteCall {
            id,
            service_id: service_id.map(str::to_owned),
            name: name.to_owned(),
            since: Instant::now(),
        }
    }

    fn start(
        &mut self,
        service_id: Option<&str>,
        name: &str,
        arguments: &str,
        events: &dyn EventSink,
    ) {
        let call = self.announce(service_id, name, arguments, events);
        self.running.push(call);
    }

    fn finish(
        &mut self,
        service_id: Option<&str>,
        name: &str,
        result: &str,
        events: &dyn EventSink,
    ) {
        // A service that names its calls pairs by id; otherwise the oldest
        // running call of that name is the one that ended.
        let position = match service_id {
            Some(id) => self
                .running
                .iter()
                .position(|call| call.service_id.as_deref() == Some(id)),
            None => self.running.iter().position(|call| call.name == name),
        };
        let call = match position {
            Some(position) => self.running.remove(position),
            // A result whose start was never sent still gets both events.
            None => self.announce(service_id, name, "", events),
        };
        events.emit(Event::ToolFinished {
            id: call.id,
            name: call.name,
            outcome: ToolOutcome {
                status: ToolStatus::Ok,
                text: result.to_owned(),
                duration: call.since.elapsed(),
                exit_code: None,
            },
        });
    }

    /// Ends the calls no result arrived for, so that none is shown as
    /// running after the response is over.
    fn close(&mut self, error: Option<&AiError>, events: &dyn EventSink) {
        let (status, text) = match error {
            Some(AiError::Cancelled) => (ToolStatus::Cancelled, "Error: cancelled."),
            _ => (
                ToolStatus::Error,
                "Error: the answer ended before a result arrived.",
            ),
        };
        for call in self.running.drain(..) {
            events.emit(Event::ToolFinished {
                id: call.id,
                name: call.name,
                outcome: ToolOutcome {
                    status,
                    text: text.to_owned(),
                    duration: call.since.elapsed(),
                    exit_code: None,
                },
            });
        }
    }
}

/// Forwards what a running tool reports.
struct Progress<'a>(&'a dyn EventSink);

impl ToolProgress for Progress<'_> {
    fn output(&self, call_id: &str, chunk: &str) {
        self.0.emit(Event::ToolOutput {
            id: call_id.to_owned(),
            chunk: chunk.to_owned(),
        });
    }

    fn notice(&self, call_id: &str, text: &str) {
        self.0.emit(Event::Notice(Notice::Tool {
            call_id: call_id.to_owned(),
            text: text.to_owned(),
        }));
    }
}

/// The results still owed to the calls of one assistant message. Each call
/// gets one however the turn ends: when the future that runs the turn is
/// dropped in the middle of a call, the calls without a result are answered
/// here, so the history is at no time one that a provider rejects.
struct Owed<'a> {
    history: &'a mut Vec<Message>,
    calls: &'a [ToolCall],
    answered: usize,
}

impl Drop for Owed<'_> {
    fn drop(&mut self) {
        for call in self.calls.iter().skip(self.answered) {
            self.history.push(Message::tool_error(
                call,
                "Error: the turn was abandoned before this call had a result.",
            ));
        }
    }
}

/// Runs the calls of one assistant message in order and appends a result
/// for each. Once the turn is cancelled the remaining calls are answered
/// without running, so that the stored message keeps a result per call.
async fn run_calls(
    setup: &TurnSetup<'_>,
    calls: &[ToolCall],
    history: &mut Vec<Message>,
    events: &dyn EventSink,
    cancel: &CancellationToken,
) {
    let progress = Progress(events);
    let mut owed = Owed {
        history,
        calls,
        answered: 0,
    };
    for call in calls {
        events.emit(Event::ToolStarted {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        });
        let outcome = match runnable(setup, call, cancel) {
            Ok(toolbox) => toolbox.call(call, setup.approval, &progress, cancel).await,
            Err(not_run) => not_run,
        };
        finish(call, outcome, owed.history, events);
        owed.answered += 1;
    }
}

/// The tool layer to run `call` with, or the result of a call that cannot
/// run.
fn runnable<'a>(
    setup: &TurnSetup<'a>,
    call: &ToolCall,
    cancel: &CancellationToken,
) -> Result<&'a dyn Toolbox, ToolOutcome> {
    if cancel.is_cancelled() {
        return Err(unrun(
            ToolStatus::Cancelled,
            "Error: not run, the turn was cancelled first.",
        ));
    }
    if let Err(problem) = call.parsed_arguments() {
        return Err(unrun(
            ToolStatus::Error,
            format!(
                "Error: the arguments of this {} call are not valid JSON ({problem}). \
                 Send the call again with one complete JSON object.",
                call.name
            ),
        ));
    }
    setup.toolbox.ok_or_else(|| {
        unrun(
            ToolStatus::Error,
            format!(
                "Error: no tool named {} is available in this conversation.",
                call.name
            ),
        )
    })
}

fn unrun(status: ToolStatus, text: impl Into<String>) -> ToolOutcome {
    ToolOutcome {
        status,
        text: text.into(),
        duration: Duration::ZERO,
        exit_code: None,
    }
}

/// What the model reads about a call of a response that the output limit
/// cut short.
fn cut_off(call: &ToolCall) -> ToolOutcome {
    let mut text = format!(
        "Error: {} was not run. The response was cut off by the output-token limit, so the \
         call may be incomplete ({} characters of arguments arrived). Do not send the same \
         call again: it will be cut off the same way. Split the work into smaller calls.",
        call.name,
        call.arguments.chars().count()
    );
    if matches!(call.name.as_str(), "write_file" | "edit_file") {
        text.push_str(
            " For a large file, write only its first part with write_file, then add the rest \
             with edit_file calls that match the current end of the file, each well under \
             15000 characters.",
        );
    }
    unrun(ToolStatus::Error, text)
}

/// Reports and stores the result of a call that did not run.
fn finish_unrun(
    call: &ToolCall,
    outcome: ToolOutcome,
    history: &mut Vec<Message>,
    events: &dyn EventSink,
) {
    events.emit(Event::ToolStarted {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: call.arguments.clone(),
    });
    finish(call, outcome, history, events);
}

fn finish(
    call: &ToolCall,
    outcome: ToolOutcome,
    history: &mut Vec<Message>,
    events: &dyn EventSink,
) {
    history.push(match outcome.status {
        ToolStatus::Ok => Message::tool_result(call, outcome.text.as_str()),
        ToolStatus::Error | ToolStatus::Denied | ToolStatus::Cancelled => {
            Message::tool_error(call, outcome.text.as_str())
        }
    });
    events.emit(Event::ToolFinished {
        id: call.id.clone(),
        name: call.name.clone(),
        outcome,
    });
}
