//! The one way every command talks to a model.
//!
//! A [`Client`] wraps a [`Provider`] and adds what no provider should repeat
//! and no caller should forget: the budget gate, redaction of everything that
//! leaves the process, one retry policy, and usage accounting that also
//! covers turns that failed or were cancelled.
//!
//! [`Client::stream`] is the general form: a conversation front end folds its
//! events with a [`TurnBuilder`] and shows retries as they are announced. The
//! one-shot helpers ([`Client::complete`] and its siblings) are built on it
//! and return the whole answer or a typed error; an answer that was cut
//! short is never handed back as if it were complete.

mod retry;
#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{Stream, StreamExt, stream};
use gpterminal_core::env::MapEnv;
use gpterminal_core::redact::{MASK, Redactor};
use gpterminal_core::settings::{Effort, EndpointKind, ProviderKind, Settings};
use gpterminal_core::usage::UsageSink;
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::error::{AiError, TimeoutStage};
use crate::provider::{EventStream, Provider, StreamEvent};
use crate::turn::{Turn, TurnBuilder};
use crate::types::{ChatRequest, Content, Image, Message, Part, StopReason, Usage};

pub(crate) use retry::RetryPolicy;
pub use retry::{RetryNotice, RetryObserver};

/// What a model call reports while it runs.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    /// The next event of the response.
    Model(StreamEvent),
    /// The request failed before any of its response arrived and is sent
    /// again after the delay in the notice. Nothing of the failed attempt
    /// was delivered.
    Retry(RetryNotice),
}

/// The events of one model call. It ends after the provider's stop event, or
/// with the error that ended the call; a response that breaks off without a
/// stop event ends with [`AiError::Network`]. Dropping it abandons the
/// request; whatever usage had been reported by then is still recorded.
pub type ClientStream = Pin<Box<dyn Stream<Item = Result<ClientEvent, AiError>> + Send>>;

#[derive(Clone)]
pub struct Client {
    provider: Arc<dyn Provider>,
    settings: Arc<Settings>,
    usage: Arc<dyn UsageSink>,
    /// `None` when `GPTERMINAL_REDACT` turned redaction off.
    redactor: Option<Arc<Redactor>>,
    observer: Option<RetryObserver>,
    policy: RetryPolicy,
    /// How long a one-shot call may take from start to finish.
    deadline: Option<Duration>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("provider", &self.provider.kind())
            .field("model", &self.settings.model())
            .field("redacts", &self.redactor.is_some())
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Until [`Client::with_redactor`] supplies the redactor of the process,
    /// requests are redacted by one that knows the configured credentials
    /// and the usual token formats, but not the secrets of the environment.
    pub fn new(
        provider: Arc<dyn Provider>,
        settings: &Settings,
        usage: Arc<dyn UsageSink>,
    ) -> Client {
        let redactor = settings
            .redact_requests()
            .then(|| Arc::new(Redactor::for_session(&MapEnv::new(), settings)));
        Client {
            provider,
            settings: Arc::new(settings.clone()),
            usage,
            redactor,
            observer: None,
            policy: RetryPolicy::STANDARD,
            deadline: None,
        }
    }

    /// Uses the redactor built once for the process, which also masks the
    /// secrets found in the environment. Redaction stays off when the
    /// settings turned it off.
    pub fn with_redactor(mut self, redactor: Redactor) -> Client {
        if self.redactor.is_some() {
            self.redactor = Some(Arc::new(redactor));
        }
        self
    }

    /// Reports the retries of the one-shot helpers and of model listing to
    /// `observer`. [`Client::stream`] does not use it: there a retry is an
    /// event of the stream.
    pub fn with_retry_observer(mut self, observer: RetryObserver) -> Client {
        self.observer = Some(observer);
        self
    }

    /// Gives every one-shot call ([`Client::complete`] and its siblings,
    /// [`Client::list_models`]) at most `limit` from its start to its end,
    /// retries and the corrective call of [`Client::complete_checked`]
    /// included. A call that is not over by then is cancelled and fails with
    /// [`AiError::Timeout`] at the stage [`TimeoutStage::Deadline`], which
    /// is not retryable. This is for a command that must answer soon or
    /// not at all; without it a call lasts as long as the provider keeps
    /// answering. [`Client::stream`] is never cut short this way.
    pub fn with_deadline(mut self, limit: Duration) -> Client {
        self.deadline = Some(limit);
        self
    }

    /// What requests are masked with; `None` when `GPTERMINAL_REDACT`
    /// turned masking off. It is for a caller that cuts text before it sends
    /// it: a credential the cut runs through is not one the masking of the
    /// request would still recognise, so such text is masked first.
    pub fn redactor(&self) -> Option<&Redactor> {
        self.redactor.as_deref()
    }

    pub fn kind(&self) -> ProviderKind {
        self.provider.kind()
    }

    /// True when the service runs tools itself; see
    /// [`Provider::runs_own_tools`].
    pub fn runs_own_tools(&self) -> bool {
        self.provider.runs_own_tools()
    }

    /// A request for `messages` with the model, temperature, output budget
    /// and effort of the settings.
    pub fn request(&self, messages: Vec<Message>) -> ChatRequest {
        ChatRequest {
            temperature: self.settings.temperature(),
            max_tokens: self.settings.max_tokens(),
            effort: self.settings.effort(),
            ..ChatRequest::new(self.settings.model(), messages)
        }
    }

    /// The request of a quick one-shot command (suggest, fix, vibe, run,
    /// risk, commit, explain-diff). Those answer within seconds or are of no
    /// use, so they never ask for more than low effort, whatever the setting.
    ///
    /// That holds for the setting left at `none` as well. `none` sends no
    /// effort, and a hosted reasoning model then thinks at its own default,
    /// which is above low on all three vendors; a quick request asks it for
    /// low. An OpenAI-compatible server is still sent nothing: its model is
    /// unknown, and such servers reject the parameter for a model that does
    /// not reason.
    pub fn quick_request(&self, messages: Vec<Message>) -> ChatRequest {
        let mut request = self.request(messages);
        request.effort = match request.effort {
            Effort::Medium | Effort::High | Effort::Max => Effort::Low,
            Effort::None if self.model_defaults_above_low() => Effort::Low,
            effort => effort,
        };
        request
    }

    /// Whether a request that names no effort may run above low: true where
    /// the models are the vendor's own reasoning models.
    fn model_defaults_above_low(&self) -> bool {
        match self.provider.kind() {
            ProviderKind::OpenAi => self.settings.uses_vendor_endpoint(ProviderKind::OpenAi),
            ProviderKind::Anthropic | ProviderKind::Gemini => true,
            // The remote agent chooses its own model and effort.
            ProviderKind::OpenClaw => false,
        }
    }

    /// Starts one model call. Nothing happens until the stream is polled.
    ///
    /// The stream first checks the budget, then sends the request, redacted,
    /// and sends it again as [`Provider::stream`] allows: after a retryable
    /// failure that came before any event of the response, up to three
    /// attempts in all, each announced by a [`ClientEvent::Retry`]. After the
    /// first event of a response nothing is retried.
    ///
    /// How long a response may stay silent is the provider's to judge,
    /// because only it sees the connection: the HTTP providers give up when
    /// no byte arrived for
    /// [`IDLE_TIMEOUT`](gpterminal_core::http::IDLE_TIMEOUT), a service
    /// that runs tools itself goes by its own heartbeat. A model that
    /// thinks for minutes behind a server that keeps the connection alive
    /// is not cut off, and the stream sets no limit of its own.
    ///
    /// When `cancel` is cancelled the stream ends with
    /// [`AiError::Cancelled`]; keep polling until it does, so the provider
    /// can tell its service. Usage is recorded once per call that got a
    /// response, with whatever was reported before the call ended, however
    /// it ended.
    pub fn stream(&self, mut request: ChatRequest, cancel: CancellationToken) -> ClientStream {
        if let Some(redactor) = &self.redactor {
            redact_request(redactor, &mut request);
        }
        let call = Call {
            provider: Arc::clone(&self.provider),
            meter: Meter {
                sink: Arc::clone(&self.usage),
                model: request.model.clone(),
                endpoint: self.settings.endpoint_kind(self.provider.kind()),
                usage: Usage::default(),
                responded: false,
            },
            request,
            cancel,
            policy: self.policy,
            stopped: false,
            phase: Phase::Start,
        };
        stream::unfold(call, Call::next).boxed()
    }

    /// The whole answer to `request` as text.
    ///
    /// An answer that did not end normally is an error and not a shorter
    /// answer: [`AiError::Incomplete`] when the output limit, the context
    /// window, a refusal or a filter ended it, [`AiError::EmptyResponse`]
    /// when the model said nothing.
    pub async fn complete(
        &self,
        request: ChatRequest,
        cancel: &CancellationToken,
    ) -> Result<String, AiError> {
        self.complete_streaming(request, cancel, |_| {}).await
    }

    /// Like [`Client::complete`], handing each piece of the answer to
    /// `on_text` as it arrives. When the call fails after text was shown the
    /// error says why the text is not the whole answer.
    pub async fn complete_streaming(
        &self,
        request: ChatRequest,
        cancel: &CancellationToken,
        on_text: impl FnMut(&str),
    ) -> Result<String, AiError> {
        self.answer(request, cancel, self.due(), on_text).await
    }

    /// The answer to `request`, asked for as JSON and made out by `read`.
    ///
    /// `read` turns a reply into the answer, or says what is wrong with it
    /// in a clause that can follow "That reply could not be used:". A reply
    /// it refuses goes back to the model once with that clause. When it
    /// refuses the second reply too, its clause is the inner error: the
    /// calls worked and the answer did not.
    ///
    /// Both calls have one deadline between them
    /// ([`Client::with_deadline`]). A reply cut at the output limit is not
    /// asked for again: the same limit would cut the next one, and the
    /// error's hint says to raise it.
    pub async fn complete_checked<T>(
        &self,
        mut request: ChatRequest,
        cancel: &CancellationToken,
        read: impl Fn(&str) -> Result<T, String>,
    ) -> Result<Result<T, String>, AiError> {
        request.json = true;
        let due = self.due();
        let reply = self.answer(request.clone(), cancel, due, |_| {}).await?;
        let problem = match read(&reply) {
            Ok(answer) => return Ok(Ok(answer)),
            Err(problem) => problem,
        };
        request.messages.push(Message::assistant(reply));
        request.messages.push(Message::user(format!(
            "That reply could not be used: {problem}. Answer again with the JSON value alone, \
             in the form asked for, with no text before or after it."
        )));
        let reply = self.answer(request, cancel, due, |_| {}).await?;
        Ok(read(&reply))
    }

    /// Asks `question` about `image`, under the instructions in `system`,
    /// handing each piece of the answer to `on_text` as it arrives.
    pub async fn vision(
        &self,
        system: &str,
        question: &str,
        image: Image,
        cancel: &CancellationToken,
        on_text: impl FnMut(&str),
    ) -> Result<String, AiError> {
        // Text first, then the image: the order OpenAI-compatible servers
        // have always been sent.
        let ask = Message::user(vec![Part::Text(question.to_owned()), Part::Image(image)]);
        let messages = if system.is_empty() {
            vec![ask]
        } else {
            vec![Message::system(system), ask]
        };
        self.complete_streaming(self.request(messages), cancel, on_text)
            .await
    }

    /// The ids of the models the provider can chat with, under the same
    /// retry policy as every other call.
    pub async fn list_models(&self, cancel: &CancellationToken) -> Result<Vec<String>, AiError> {
        let listing = self.policy.run(cancel, self.observer.as_ref(), || {
            self.provider.list_models()
        });
        match self.due() {
            Some(due) => tokio::time::timeout_at(due, listing)
                .await
                .unwrap_or(Err(OVERDUE)),
            None => listing.await,
        }
    }

    /// When a one-shot call that starts now has to be over.
    fn due(&self) -> Option<Instant> {
        self.deadline.map(|limit| Instant::now() + limit)
    }

    /// One call for the whole answer, over by `due` if that is set.
    async fn answer(
        &self,
        request: ChatRequest,
        cancel: &CancellationToken,
        due: Option<Instant>,
        mut on_text: impl FnMut(&str),
    ) -> Result<String, AiError> {
        // The deadline cancels the call through a token of its own, and the
        // stream is then polled to its end as after any cancellation: that
        // is what lets a provider tell its service to stop.
        let stop = cancel.child_token();
        let mut events = self.stream(request, stop.clone());
        let mut turn = TurnBuilder::new();
        let mut overdue = false;
        loop {
            let event = tokio::select! {
                biased;
                () = reached(due), if !overdue => {
                    overdue = true;
                    stop.cancel();
                    continue;
                }
                event = events.next() => event,
            };
            match event {
                None => break,
                Some(Ok(ClientEvent::Model(event))) => {
                    if let StreamEvent::Text(delta) = &event {
                        on_text(delta);
                    }
                    turn.push(&event);
                }
                Some(Ok(ClientEvent::Retry(notice))) => {
                    if let Some(observer) = &self.observer {
                        observer(&notice);
                    }
                }
                Some(Err(AiError::Cancelled)) if overdue && !cancel.is_cancelled() => {
                    return Err(OVERDUE);
                }
                Some(Err(error)) => return Err(error),
            }
        }
        whole_answer(turn.finish())
    }
}

/// What a one-shot call fails with when its deadline passes.
const OVERDUE: AiError = AiError::Timeout {
    stage: TimeoutStage::Deadline,
};

/// Completes at `due`; never, without one.
async fn reached(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

/// A response that broke off: the provider's stream ended and no stop event
/// had said that the answer was complete.
fn cut_off(before: &str) -> AiError {
    AiError::network(format!("the connection closed before the answer {before}"))
}

/// Turns a finished turn into the answer a one-shot caller asked for.
fn whole_answer(turn: Turn) -> Result<String, AiError> {
    match turn.stop {
        // The stream reports a response without a stop event itself; this
        // arm is for a turn that was folded from something else.
        None => Err(cut_off("was complete")),
        Some(StopReason::End | StopReason::ToolUse) => {
            if turn.text.trim().is_empty() {
                Err(AiError::EmptyResponse)
            } else {
                Ok(turn.text)
            }
        }
        Some(reason) => Err(AiError::Incomplete {
            reason,
            detail: turn.stop_detail,
        }),
    }
}

/// One model call in progress: the state behind a [`ClientStream`].
struct Call {
    provider: Arc<dyn Provider>,
    request: ChatRequest,
    cancel: CancellationToken,
    policy: RetryPolicy,
    meter: Meter,
    /// The provider said that the answer is complete.
    stopped: bool,
    phase: Phase,
}

enum Phase {
    Start,
    /// Send the request for the `attempt`-th time.
    Open {
        attempt: u32,
    },
    /// A retry was announced; wait, then make the `attempt`-th attempt.
    Wait {
        attempt: u32,
        delay: Duration,
    },
    Streaming(EventStream),
    Done,
}

impl Call {
    async fn next(mut self) -> Option<(Result<ClientEvent, AiError>, Call)> {
        loop {
            match std::mem::replace(&mut self.phase, Phase::Done) {
                Phase::Start => match self.meter.sink.check_budget() {
                    Ok(()) => self.phase = Phase::Open { attempt: 1 },
                    Err(over) => return Some((Err(over.into()), self)),
                },
                Phase::Open { attempt } => {
                    let opened =
                        open(self.provider.as_ref(), &self.request, self.cancel.clone()).await;
                    match opened {
                        Ok((first, events)) => {
                            self.phase = Phase::Streaming(events);
                            return Some((Ok(self.delivered(first)), self));
                        }
                        Err(error) => {
                            let Some(delay) = self.policy.delay_after(&error, attempt) else {
                                return Some((Err(error), self));
                            };
                            self.phase = Phase::Wait {
                                attempt: attempt + 1,
                                delay,
                            };
                            let notice = RetryNotice {
                                attempt,
                                max_attempts: self.policy.max_attempts,
                                delay,
                                error,
                            };
                            return Some((Ok(ClientEvent::Retry(notice)), self));
                        }
                    }
                }
                Phase::Wait { attempt, delay } => {
                    tokio::select! {
                        biased;
                        () = self.cancel.cancelled() => {
                            return Some((Err(AiError::Cancelled), self));
                        }
                        () = tokio::time::sleep(delay) => self.phase = Phase::Open { attempt },
                    }
                }
                Phase::Streaming(mut events) => {
                    let item = match events.next().await {
                        Some(Ok(event)) => {
                            self.phase = Phase::Streaming(events);
                            return Some((Ok(self.delivered(event)), self));
                        }
                        Some(Err(error)) => Some(Err(error)),
                        None if !self.stopped => Some(Err(cut_off("was complete"))),
                        None => None,
                    };
                    self.meter.settle();
                    return item.map(|item| (item, self));
                }
                Phase::Done => return None,
            }
        }
    }

    fn delivered(&mut self, event: StreamEvent) -> ClientEvent {
        self.meter.observe(&event);
        self.stopped |= matches!(event, StreamEvent::Stop { .. });
        ClientEvent::Model(event)
    }
}

/// Sends the request and waits for the first event of the response. Until
/// that event the request may be sent again, so a failure up to here is
/// returned for the retry policy to judge. A response that ends before it
/// brought anything is such a failure: the connection was lost after the
/// headers, whatever the server meant to send.
async fn open(
    provider: &dyn Provider,
    request: &ChatRequest,
    cancel: CancellationToken,
) -> Result<(StreamEvent, EventStream), AiError> {
    let mut events = provider.stream(request, cancel).await?;
    match events.next().await {
        Some(Ok(event)) => Ok((event, events)),
        Some(Err(error)) => Err(error),
        None => Err(cut_off("began")),
    }
}

/// Collects what a response reports about its cost and hands it to the usage
/// sink exactly once: when the call ends, or when its stream is dropped.
struct Meter {
    sink: Arc<dyn UsageSink>,
    model: String,
    /// Whose service the call goes to, which decides what prices it.
    endpoint: EndpointKind,
    usage: Usage,
    /// Something of a response arrived and has not been recorded yet. A
    /// request that never got a response is not a call the provider bills.
    responded: bool,
}

impl Meter {
    fn observe(&mut self, event: &StreamEvent) {
        self.responded = true;
        if let StreamEvent::Usage(usage) = event {
            self.usage.merge(*usage);
        }
    }

    fn settle(&mut self) {
        if std::mem::take(&mut self.responded) {
            self.sink
                .record(&self.model, self.usage.into(), self.endpoint);
        }
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        self.settle();
    }
}

/// Masks credentials in everything of `request` that is text on its way to
/// the provider: message text of every role (tool results are messages) and
/// the arguments of replayed tool calls. The request is the caller's copy to
/// give away, so the conversation it was built from keeps the real text.
fn redact_request(redactor: &Redactor, request: &mut ChatRequest) {
    for message in &mut request.messages {
        match &mut message.content {
            Content::Text(text) => {
                redact_text(redactor, text);
            }
            Content::Parts(parts) => {
                for part in parts {
                    if let Part::Text(text) = part {
                        redact_text(redactor, text);
                    }
                }
            }
        }
        for call in &mut message.tool_calls {
            redact_arguments(redactor, &mut call.arguments);
        }
    }
}

/// True when something in `text` was masked.
fn redact_text(redactor: &Redactor, text: &mut String) -> bool {
    match redactor.redact(text) {
        Cow::Owned(masked) => {
            *text = masked;
            true
        }
        Cow::Borrowed(_) => false,
    }
}

/// Tool-call arguments are JSON in a string. Masked as that string they
/// would keep most of their secrets: inside JSON a quote is `\"` and a line
/// end is `\n`, which hides `password = "..."` and every rule that stops at
/// the end of a line from the redactor. So each string is masked decoded, as
/// the text it stands for, and the arguments are written out again only when
/// something in them was masked. Arguments that are not JSON (cut off by the
/// output limit) are masked as the text they are.
fn redact_arguments(redactor: &Redactor, arguments: &mut String) {
    match serde_json::from_str::<Value>(arguments) {
        Ok(mut value) => {
            if redact_value(redactor, &mut value) {
                *arguments = value.to_string();
            }
        }
        Err(_) => {
            redact_text(redactor, arguments);
        }
    }
}

/// Masks the strings of `value`, object keys included. True when anything
/// was masked.
fn redact_value(redactor: &Redactor, value: &mut Value) -> bool {
    match value {
        Value::String(text) => redact_text(redactor, text),
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |masked, item| redact_value(redactor, item) | masked),
        Value::Object(members) => {
            let mut masked = false;
            let mut secret_keys = Vec::new();
            for (key, member) in members.iter_mut() {
                masked |= redact_value(redactor, member);
                masked |= redact_under_key(redactor, key, member);
                if let Cow::Owned(safe) = redactor.redact(key) {
                    secret_keys.push((key.clone(), safe));
                }
            }
            for (key, safe) in secret_keys {
                if let Some(member) = members.remove(&key) {
                    members.insert(safe, member);
                    masked = true;
                }
            }
            masked
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// Some values are secrets only because of the key they are stored under
/// (`"password": "..."`), which the redactor sees when it reads the member
/// as JSON text. Where masking that text breaks it (the value holds a quote,
/// or is a number), the whole value is the secret.
fn redact_under_key(redactor: &Redactor, key: &str, member: &mut Value) -> bool {
    if !matches!(member, Value::String(_) | Value::Number(_)) {
        return false;
    }
    let pair = serde_json::json!({ key: &*member }).to_string();
    let Cow::Owned(masked) = redactor.redact(&pair) else {
        return false;
    };
    // The key may have been masked as well, so the value is found by its
    // place and not by its name.
    let safe = serde_json::from_str::<Value>(&masked)
        .ok()
        .and_then(|pair| match pair {
            Value::Object(pair) => pair.into_iter().next().map(|(_, value)| value),
            _ => None,
        })
        .unwrap_or_else(|| Value::String(MASK.to_owned()));
    let changed = safe != *member;
    *member = safe;
    changed
}
