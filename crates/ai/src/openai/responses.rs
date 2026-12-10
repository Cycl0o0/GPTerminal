//! The Responses API, stateless: `store` is off and every request carries
//! the whole conversation.
//!
//! What a response's reasoning needs to carry over to the next request is
//! its output items, sent back in their original order. The conversation
//! keeps them as provider state: reasoning items whole (their content is
//! encrypted and only the API can read it), messages and function calls as
//! references, because their text and arguments are sent from the message
//! itself, after redaction.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use gpterminal_core::settings::ProviderKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::chat::sendable_arguments;
use super::models::{Family, Reasoning, compatible_effort, takes_temperature};
use super::wire::{self, Decode, Flow};
use super::{OpenAi, asks_for_json, event_bytes, rejection};
use crate::error::AiError;
use crate::provider::{EventStream, StreamEvent, ToolCallDelta};
use crate::sse::SseEvent;
use crate::types::{ChatRequest, Content, Message, MessageRole, Part, StopReason, ToolCall, Usage};

/// Marks provider state written by this wire format. State of the other
/// format, or of a version that wrote another shape, is not replayed.
const STATE_API: &str = "responses";

/// Stands between the texts of two message items of one response, which
/// the conversation stores as one text.
const MESSAGE_BREAK: &str = "\n\n";

impl OpenAi {
    pub(super) async fn stream_responses(
        &self,
        request: &ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, AiError> {
        let summaries = !self.summaries_refused.load(Ordering::Relaxed);
        let body = self.responses_body(request, summaries);
        let asked_for_summary = body
            .reasoning
            .as_ref()
            .is_some_and(|reasoning| reasoning.summary.is_some());
        let mut response = self.post("responses", &body, &cancel).await?;
        if !response.status().is_success() {
            let refused = rejection(response, &cancel).await?;
            // An organisation that is not verified may not have summaries
            // written, and the API fails the whole request over it. The
            // answer matters more than the summary: ask again without one,
            // and do not ask this account again.
            if !(asked_for_summary && refused.param.as_deref() == Some("reasoning.summary")) {
                return Err(refused.error.into());
            }
            self.summaries_refused.store(true, Ordering::Relaxed);
            let body = self.responses_body(request, false);
            response = self.post("responses", &body, &cancel).await?;
            if !response.status().is_success() {
                return Err(rejection(response, &cancel).await?.error.into());
            }
        }
        let bytes = event_bytes(response, &cancel).await?;
        Ok(wire::events(bytes, ResponsesDecoder::default(), cancel))
    }

    fn responses_body<'a>(&self, request: &'a ChatRequest, summaries: bool) -> Body<'a> {
        let mut body = Body {
            model: &request.model,
            input: Vec::with_capacity(request.messages.len()),
            // The default keeps every response on OpenAI's side for at
            // least thirty days.
            store: false,
            stream: true,
            stream_options: None,
            max_output_tokens: None,
            reasoning: None,
            tools: request
                .tools
                .iter()
                .map(|tool| Tool {
                    kind: "function",
                    name: &tool.name,
                    description: &tool.description,
                    parameters: &tool.parameters,
                    // Left out, the API tries strict mode, which rejects
                    // schemas with optional parameters.
                    strict: false,
                })
                .collect(),
            text: asks_for_json(request).then(|| json!({"format": {"type": "json_object"}})),
            temperature: None,
        };
        if takes_temperature(self.vendor, &request.model, request.effort) {
            body.temperature = request.temperature;
        }
        let family = Family::on(self.vendor, &request.model);
        let (system_role, output_cap) = if let Some(family) = family {
            if family.reasoning != Reasoning::Never {
                body.reasoning = Some(ReasoningOptions {
                    effort: family.effort(request.effort),
                    // Whether a gateway passes summaries on is not known.
                    summary: (self.vendor && summaries).then_some("auto"),
                });
            }
            if self.vendor {
                body.stream_options = Some(StreamOptions {
                    include_obfuscation: false,
                });
            }
            let role = match family.reasoning {
                // GPT-6.2 appends top-level `instructions` after the input
                // and bills them uncached; a first developer message is the
                // documented place for the standing prompt.
                Reasoning::OnRequest | Reasoning::Always if self.vendor => "developer",
                _ => "system",
            };
            let cap = request
                .max_tokens
                .map(|budget| family.output_cap(budget, request.effort));
            (role, cap)
        } else {
            body.reasoning = compatible_effort(request.effort).map(|effort| ReasoningOptions {
                effort: Some(effort),
                summary: None,
            });
            ("system", request.max_tokens)
        };
        // The API rejects a cap below 16.
        body.max_output_tokens = output_cap.map(|cap| cap.max(16));
        body.reasoning = body
            .reasoning
            .filter(|reasoning| reasoning.effort.is_some() || reasoning.summary.is_some());
        for message in &request.messages {
            input_items(message, system_role, &mut body.input);
        }
        body
    }
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    input: Vec<Value>,
    store: bool,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningOptions>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Tool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
}

#[derive(Serialize)]
struct StreamOptions {
    /// Obfuscation pads every event with random characters.
    include_obfuscation: bool,
}

#[derive(Serialize)]
struct ReasoningOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

#[derive(Serialize)]
struct Tool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
    strict: bool,
}

fn input_items(message: &Message, system_role: &str, items: &mut Vec<Value>) {
    match message.role {
        MessageRole::System => {
            let text = message.text();
            if !text.is_empty() {
                items.push(json!({"role": system_role, "content": text}));
            }
        }
        MessageRole::User => {
            items.push(json!({"role": "user", "content": user_content(&message.content)}));
        }
        MessageRole::Assistant => match replayed(message) {
            Some(replay) => items.extend(replay),
            None => {
                let text = message.text();
                if !text.is_empty() {
                    items.push(json!({"role": "assistant", "content": text}));
                }
                items.extend(
                    message
                        .tool_calls
                        .iter()
                        .map(|call| function_call(call, None)),
                );
            }
        },
        MessageRole::Tool => items.push(json!({
            "type": "function_call_output",
            "call_id": message.tool_call_id.as_deref().unwrap_or_default(),
            "output": message.text(),
        })),
    }
}

fn user_content(content: &Content) -> Value {
    let parts = match content {
        Content::Parts(parts) if content.images().next().is_some() => parts,
        _ => return Value::String(content.text().into_owned()),
    };
    parts
        .iter()
        .map(|part| match part {
            Part::Text(text) => json!({"type": "input_text", "text": text}),
            Part::Image(image) => json!({
                "type": "input_image",
                "image_url": image.url(),
                "detail": image.detail.as_deref().unwrap_or("auto"),
            }),
        })
        .collect()
}

fn function_call(call: &ToolCall, item_id: Option<&Value>) -> Value {
    let mut item = json!({
        "type": "function_call",
        "call_id": call.id,
        "name": call.name,
        "arguments": sendable_arguments(call),
    });
    if let Some(id) = item_id {
        item["id"] = id.clone();
    }
    item
}

/// The output items of the response that produced `message`, rebuilt from
/// its provider state, or `None` when the state does not describe the
/// message as it is now.
///
/// Reasoning items are only valid next to the items they led to. A message
/// that was cut off, lost a tool call or came from elsewhere is therefore
/// sent without them, as plain text and calls: the API accepts that at the
/// price of the reasoning, where a reasoning item without its companion is
/// an error.
fn replayed(message: &Message) -> Option<Vec<Value>> {
    let state = message.state_for(ProviderKind::OpenAi)?;
    if state.get("api")?.as_str()? != STATE_API {
        return None;
    }
    let record = state.get("items")?.as_array()?;
    let text = message.text();
    let mut texts = message_texts(record, &text)?.into_iter();
    let mut calls: Vec<&ToolCall> = message.tool_calls.iter().collect();

    let mut items = Vec::with_capacity(record.len());
    for entry in record {
        match entry.get("type")?.as_str()? {
            "reasoning" => items.push(entry.clone()),
            "message" => {
                let mut item = json!({
                    "type": "message",
                    "id": entry.get("id")?.as_str()?,
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": texts.next()?, "annotations": []}],
                });
                if let Some(phase) = entry.get("phase") {
                    item["phase"] = phase.clone();
                }
                items.push(item);
            }
            "function_call" => {
                let call_id = entry.get("call_id")?.as_str()?;
                let position = calls.iter().position(|call| call.id == call_id)?;
                let item_id = entry.get("id").filter(|id| !id.is_null());
                items.push(function_call(calls.remove(position), item_id));
            }
            _ => return None,
        }
    }
    if !calls.is_empty() {
        return None;
    }
    while items.last().is_some_and(|item| item["type"] == "reasoning") {
        items.pop();
    }
    Some(items)
}

/// Splits the stored text of a message back into the texts of the message
/// items it was streamed as, by the lengths recorded for them.
fn message_texts<'a>(record: &[Value], text: &'a str) -> Option<Vec<&'a str>> {
    let lengths: Vec<usize> = record
        .iter()
        .filter(|entry| entry["type"] == "message")
        .map(|entry| entry["chars"].as_u64().unwrap_or(0) as usize)
        .collect();
    match lengths[..] {
        [] => text.is_empty().then(Vec::new),
        // Redaction may have changed the length; with one item there is
        // nothing to split.
        [_] => (!text.is_empty()).then(|| vec![text]),
        _ => {
            let mut texts = Vec::with_capacity(lengths.len());
            let mut rest = text;
            for (position, length) in lengths.into_iter().enumerate() {
                if position > 0 {
                    rest = rest.strip_prefix(MESSAGE_BREAK)?;
                }
                let end = match rest.char_indices().nth(length) {
                    Some((end, _)) => end,
                    None if rest.chars().count() == length => rest.len(),
                    None => return None,
                };
                let (item, after) = rest.split_at(end);
                texts.push(item);
                rest = after;
            }
            rest.is_empty().then_some(texts)
        }
    }
}

#[derive(Deserialize)]
struct WireUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    input_tokens_details: Option<InputDetails>,
    #[serde(default)]
    output_tokens_details: Option<OutputDetails>,
}

#[derive(Deserialize, Default)]
struct InputDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
    #[serde(default)]
    cache_write_tokens: Option<u64>,
}

#[derive(Deserialize, Default)]
struct OutputDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

impl From<WireUsage> for Usage {
    fn from(usage: WireUsage) -> Usage {
        let input = usage.input_tokens_details.unwrap_or_default();
        let output = usage.output_tokens_details.unwrap_or_default();
        let cached_input = input.cached_tokens.unwrap_or(0);
        let cache_write = input.cache_write_tokens.unwrap_or(0);
        Usage {
            // `input_tokens` counts cached and written tokens too.
            input: usage
                .input_tokens
                .unwrap_or(0)
                .saturating_sub(cached_input)
                .saturating_sub(cache_write),
            cached_input,
            cache_write,
            output: usage.output_tokens.unwrap_or(0),
            reasoning: output.reasoning_tokens.unwrap_or(0),
        }
    }
}

#[derive(Default)]
struct ResponsesDecoder {
    /// What the next request replays of this response, in output order.
    record: Vec<Value>,
    /// Characters of text emitted for each message item, by output index.
    said: BTreeMap<u64, usize>,
    /// The message item whose text was emitted last.
    speaking: Option<u64>,
    /// Bytes of arguments emitted for each announced function call, by
    /// output index.
    called: BTreeMap<u64, usize>,
    refusal: String,
    reasoned: bool,
    /// A new part of the reasoning summary began after earlier text.
    summary_break: bool,
}

type Out = Vec<Result<StreamEvent, AiError>>;

impl Decode for ResponsesDecoder {
    fn event(&mut self, event: SseEvent, out: &mut Out) -> Flow {
        let data = event.data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Flow::More;
        }
        let data: Value = match serde_json::from_str(data) {
            Ok(data) => data,
            Err(error) => {
                out.push(Err(AiError::decode("the openai stream event", error)));
                return Flow::Done;
            }
        };
        // The payload repeats the event name as `type`; a server that sends
        // only one of the two is understood all the same.
        let kind = data["type"].as_str().or(event.event.as_deref());
        let index = data["output_index"].as_u64().unwrap_or(0);
        let delta = data["delta"].as_str().unwrap_or_default();
        match kind.unwrap_or_default() {
            "response.output_item.added" => self.item_added(index, &data["item"], out),
            "response.output_text.delta" => self.say(index, delta, out),
            "response.refusal.delta" => self.refusal.push_str(delta),
            "response.function_call_arguments.delta" => {
                self.call(index, None, None, delta, out);
            }
            "response.reasoning_summary_part.added" => self.summary_break = self.reasoned,
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.reason(delta, out);
            }
            "response.output_item.done" => self.item_done(index, &data["item"], out),
            "response.completed" => {
                usage_event(&data["response"], out);
                let refusal = std::mem::take(&mut self.refusal);
                out.push(Ok(if self.said.is_empty() && !refusal.is_empty() {
                    StreamEvent::Stop {
                        reason: StopReason::Refusal,
                        detail: Some(refusal),
                    }
                } else {
                    // Function calls have no status of their own here; the
                    // turn builder reads them as the reason to stop.
                    StreamEvent::stop(StopReason::End)
                }));
                return Flow::Done;
            }
            "response.incomplete" => {
                usage_event(&data["response"], out);
                let reason = data["response"]["incomplete_details"]["reason"].as_str();
                out.push(Ok(match reason {
                    Some("max_output_tokens") => StreamEvent::stop(StopReason::MaxTokens),
                    Some("content_filter") => StreamEvent::stop(StopReason::Filtered),
                    other => StreamEvent::Stop {
                        reason: StopReason::Other,
                        detail: other.map(str::to_owned),
                    },
                }));
                return Flow::Done;
            }
            "response.failed" => {
                // A failure that precedes every event may be retried, and a
                // usage event would count as the start of an answer.
                if self.reasoned || !self.said.is_empty() || !self.called.is_empty() {
                    usage_event(&data["response"], out);
                }
                out.push(Err(wire::stream_error(&data["response"]["error"])));
                return Flow::Done;
            }
            "error" => {
                // Documented with `code` and `message` at the top level;
                // also seen wrapped in an `error` object.
                let error = match &data["error"] {
                    Value::Null => &data,
                    wrapped => wrapped,
                };
                out.push(Err(wire::stream_error(error)));
                return Flow::Done;
            }
            // New event types are a backward-compatible change of the API.
            _ => {}
        }
        Flow::More
    }

    /// Every complete response ends with one of the terminal events above.
    /// A connection that closes before one was cut off, and no stop event
    /// tells the caller so.
    fn closed(&mut self, _out: &mut Out) {}
}

impl ResponsesDecoder {
    fn say(&mut self, index: u64, text: &str, out: &mut Out) {
        if text.is_empty() {
            return;
        }
        if self.speaking.is_some_and(|previous| previous != index) {
            out.push(Ok(StreamEvent::Text(MESSAGE_BREAK.to_owned())));
        }
        self.speaking = Some(index);
        *self.said.entry(index).or_default() += text.chars().count();
        out.push(Ok(StreamEvent::Text(text.to_owned())));
    }

    fn reason(&mut self, text: &str, out: &mut Out) {
        if text.is_empty() {
            return;
        }
        if std::mem::take(&mut self.summary_break) {
            out.push(Ok(StreamEvent::Reasoning("\n\n".to_owned())));
        }
        self.reasoned = true;
        out.push(Ok(StreamEvent::Reasoning(text.to_owned())));
    }

    fn call(
        &mut self,
        index: u64,
        id: Option<&str>,
        name: Option<&str>,
        arguments: &str,
        out: &mut Out,
    ) {
        *self.called.entry(index).or_default() += arguments.len();
        out.push(Ok(StreamEvent::ToolCall(ToolCallDelta {
            // The output index is unique per call and orders them.
            index: usize::try_from(index).ok(),
            id: id.map(str::to_owned),
            name: name.map(str::to_owned),
            arguments: arguments.to_owned(),
        })));
    }

    fn item_added(&mut self, index: u64, item: &Value, out: &mut Out) {
        if item["type"] == "function_call" {
            self.call(
                index,
                item["call_id"].as_str(),
                item["name"].as_str(),
                item["arguments"].as_str().unwrap_or_default(),
                out,
            );
        }
    }

    /// The finished copy of an item is the one to replay; the copy in
    /// `output_item.added` may hold incomplete encrypted content.
    fn item_done(&mut self, index: u64, item: &Value, out: &mut Out) {
        match item["type"].as_str() {
            Some("reasoning") => {
                self.record.push(item.clone());
                // Not announced as state yet: a reasoning item may only be
                // replayed together with the item that follows it.
                return;
            }
            Some("message") => {
                if !self.said.contains_key(&index) {
                    // A server that sent the text only with the finished item.
                    let text: String = item["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|part| part["type"] == "output_text")
                        .filter_map(|part| part["text"].as_str())
                        .collect();
                    self.say(index, &text, out);
                }
                let mut entry = json!({
                    "type": "message",
                    "id": item["id"],
                    "chars": self.said.get(&index).copied().unwrap_or(0),
                });
                if let Some(phase) = item.get("phase").filter(|phase| !phase.is_null()) {
                    entry["phase"] = phase.clone();
                }
                self.record.push(entry);
            }
            Some("function_call") => {
                let arguments = item["arguments"].as_str().unwrap_or_default();
                match self.called.get(&index) {
                    // Never announced: the whole call arrives here.
                    None => self.call(
                        index,
                        item["call_id"].as_str(),
                        item["name"].as_str(),
                        arguments,
                        out,
                    ),
                    // Announced, but the arguments came without deltas.
                    Some(0) if !arguments.is_empty() => {
                        self.call(index, None, None, arguments, out);
                    }
                    Some(_) => {}
                }
                self.record.push(json!({
                    "type": "function_call",
                    "id": item["id"],
                    "call_id": item["call_id"],
                }));
            }
            _ => return,
        }
        out.push(Ok(StreamEvent::ProviderState(json!({
            "api": STATE_API,
            "items": self.record,
        }))));
    }
}

fn usage_event(response: &Value, out: &mut Out) {
    if let Some(usage) = response.get("usage").filter(|usage| !usage.is_null())
        && let Ok(usage) = WireUsage::deserialize(usage)
    {
        out.push(Ok(StreamEvent::Usage(usage.into())));
    }
}
