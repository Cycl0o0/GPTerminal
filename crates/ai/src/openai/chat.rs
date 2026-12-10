//! Chat Completions: the format of OpenAI-compatible servers, and of
//! OpenAI's own endpoint when `openai_api` is set to `chat`.

use std::borrow::Cow;

use gpterminal_core::settings::{Effort, ProviderKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::models::{ChatTools, Family, Reasoning, compatible_effort, takes_temperature};
use super::wire::{self, Decode, Flow};
use super::{OpenAi, asks_for_json, event_bytes, rejection};
use crate::error::AiError;
use crate::provider::{EventStream, StreamEvent, ToolCallDelta};
use crate::sse::SseEvent;
use crate::types::{ChatRequest, Content, Message, MessageRole, Part, StopReason, ToolCall, Usage};

impl OpenAi {
    pub(super) async fn stream_chat(
        &self,
        request: &ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, AiError> {
        let body = self.chat_body(request)?;
        let response = self.post("chat/completions", &body, &cancel).await?;
        if !response.status().is_success() {
            return Err(rejection(response, &cancel).await?.error.into());
        }
        let bytes = event_bytes(response, &cancel).await?;
        Ok(wire::events(bytes, ChatDecoder::default(), cancel))
    }

    fn chat_body<'a>(&self, request: &'a ChatRequest) -> Result<Body<'a>, AiError> {
        let mut body = Body {
            model: &request.model,
            messages: Vec::with_capacity(request.messages.len()),
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
                include_obfuscation: None,
            },
            max_tokens: None,
            max_completion_tokens: None,
            temperature: None,
            reasoning_effort: None,
            tools: request.tools.iter().map(Tool::from).collect(),
            response_format: asks_for_json(request).then_some(ResponseFormat {
                kind: "json_object",
            }),
            store: None,
        };
        if takes_temperature(self.vendor, &request.model, request.effort) {
            body.temperature = request.temperature;
        }
        let system_role = if let Some(family) = Family::on(self.vendor, &request.model) {
            // What the model does with tools over this API is known for
            // OpenAI's endpoint; a gateway answers for itself.
            body.reasoning_effort = if self.vendor && !request.tools.is_empty() {
                tool_effort(family, request)?
            } else {
                family.effort(request.effort)
            };
            // With reasoning switched off for the sake of tools there is
            // nothing to leave room for.
            let reasoning_off = body.reasoning_effort == Some("none");
            body.max_completion_tokens = request.max_tokens.map(|budget| {
                if reasoning_off {
                    budget
                } else {
                    family.output_cap(budget, request.effort)
                }
            });
            if self.vendor {
                // OpenAI keeps completions for its dashboard unless told
                // not to.
                body.store = Some(false);
                body.stream_options.include_obfuscation = Some(false);
            }
            match family.reasoning {
                Reasoning::OnRequest | Reasoning::Always if self.vendor => SystemRole::Developer,
                // The role every server takes; OpenAI reads it as
                // `developer` for its reasoning models.
                _ => SystemRole::System,
            }
        } else {
            // Compatible servers document the older names, and not every
            // one accepts a field it does not know.
            body.reasoning_effort = compatible_effort(request.effort);
            body.max_tokens = request.max_tokens;
            SystemRole::System
        };
        body.messages = request
            .messages
            .iter()
            .map(|message| wire_message(message, system_role))
            .collect();
        Ok(body)
    }
}

/// The effort to send with tools over Chat Completions on OpenAI's own
/// endpoint, where the GPT-5.4 and later models call functions only at
/// effort `none`, and the newest not at all.
fn tool_effort(family: Family, request: &ChatRequest) -> Result<Option<&'static str>, AiError> {
    let unsupported = |what: String| AiError::Unsupported {
        provider: ProviderKind::OpenAi,
        feature: what,
        hint: Some(
            "run `gpterminal config set openai_api auto` to use the Responses API".to_owned(),
        ),
    };
    match family.chat_tools {
        ChatTools::Yes => Ok(family.effort(request.effort)),
        ChatTools::WithoutReasoning if request.effort == Effort::None => Ok(Some("none")),
        ChatTools::WithoutReasoning => Err(unsupported(format!(
            "tool calling with {} at effort {} over Chat Completions",
            request.model, request.effort
        ))),
        ChatTools::No => Err(unsupported(format!(
            "tool calling with {} over Chat Completions",
            request.model
        ))),
    }
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    messages: Vec<WireMessage<'a>>,
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Tool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    store: Option<bool>,
}

#[derive(Serialize)]
struct StreamOptions {
    /// Without it a stream carries no token counts at all.
    include_usage: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_obfuscation: Option<bool>,
}

#[derive(Serialize)]
struct ResponseFormat {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct Tool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: Function<'a>,
}

#[derive(Serialize)]
struct Function<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}

impl<'a> From<&'a crate::types::ToolDef> for Tool<'a> {
    fn from(tool: &'a crate::types::ToolDef) -> Tool<'a> {
        Tool {
            kind: "function",
            function: Function {
                name: &tool.name,
                description: &tool.description,
                parameters: &tool.parameters,
            },
        }
    }
}

#[derive(Clone, Copy)]
enum SystemRole {
    System,
    /// What OpenAI's reasoning models call the system message.
    Developer,
}

#[derive(Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
enum WireMessage<'a> {
    System {
        content: Cow<'a, str>,
    },
    Developer {
        content: Cow<'a, str>,
    },
    User {
        content: UserContent<'a>,
    },
    Assistant {
        /// Required unless the message has tool calls; an assistant turn
        /// with neither is sent with an empty string.
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Cow<'a, str>>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<WireToolCall<'a>>,
    },
    /// The schema has no `name`: a result is matched to its call by id.
    Tool {
        tool_call_id: &'a str,
        content: Cow<'a, str>,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum UserContent<'a> {
    Text(Cow<'a, str>),
    Parts(Vec<WirePart<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WirePart<'a> {
    Text { text: &'a str },
    ImageUrl { image_url: ImageUrl<'a> },
}

#[derive(Serialize)]
struct ImageUrl<'a> {
    url: Cow<'a, str>,
    detail: &'a str,
}

#[derive(Serialize)]
struct WireToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireFunctionCall<'a>,
}

#[derive(Serialize)]
struct WireFunctionCall<'a> {
    name: &'a str,
    arguments: &'a str,
}

fn wire_message(message: &Message, system_role: SystemRole) -> WireMessage<'_> {
    match message.role {
        MessageRole::System => match system_role {
            SystemRole::System => WireMessage::System {
                content: message.text(),
            },
            SystemRole::Developer => WireMessage::Developer {
                content: message.text(),
            },
        },
        MessageRole::User => WireMessage::User {
            content: user_content(&message.content),
        },
        MessageRole::Assistant => {
            let text = message.text();
            WireMessage::Assistant {
                content: (!text.is_empty() || message.tool_calls.is_empty()).then_some(text),
                tool_calls: message.tool_calls.iter().map(wire_tool_call).collect(),
            }
        }
        MessageRole::Tool => WireMessage::Tool {
            tool_call_id: message.tool_call_id.as_deref().unwrap_or_default(),
            content: message.text(),
        },
    }
}

fn user_content(content: &Content) -> UserContent<'_> {
    let parts = match content {
        Content::Parts(parts) if content.images().next().is_some() => parts,
        _ => return UserContent::Text(content.text()),
    };
    UserContent::Parts(
        parts
            .iter()
            .map(|part| match part {
                Part::Text(text) => WirePart::Text { text },
                Part::Image(image) => WirePart::ImageUrl {
                    image_url: ImageUrl {
                        url: image.url(),
                        detail: image.detail.as_deref().unwrap_or("auto"),
                    },
                },
            })
            .collect(),
    )
}

fn wire_tool_call(call: &ToolCall) -> WireToolCall<'_> {
    WireToolCall {
        id: &call.id,
        kind: "function",
        function: WireFunctionCall {
            name: &call.name,
            arguments: sendable_arguments(call),
        },
    }
}

/// The arguments of a replayed call. Sessions written by 3.x hold an empty
/// string for a call without arguments, which is not the JSON the API
/// expects there.
pub(super) fn sendable_arguments(call: &ToolCall) -> &str {
    if call.arguments.trim().is_empty() {
        "{}"
    } else {
        &call.arguments
    }
}

#[derive(Deserialize)]
struct Chunk {
    #[serde(default)]
    choices: Option<Vec<Choice>>,
    #[serde(default)]
    usage: Option<ChunkUsage>,
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    delta: Option<Delta>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    refusal: Option<String>,
    /// Not part of OpenAI's schema: compatible servers that expose a
    /// model's thinking send it under one of these two names.
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<Value>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCallChunk>>,
}

#[derive(Deserialize)]
struct ToolCallChunk {
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<FunctionChunk>,
}

#[derive(Deserialize)]
struct FunctionChunk {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct ChunkUsage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionDetails>,
}

#[derive(Deserialize, Default)]
struct PromptDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
    #[serde(default)]
    cache_write_tokens: Option<u64>,
}

#[derive(Deserialize, Default)]
struct CompletionDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

impl From<ChunkUsage> for Usage {
    fn from(usage: ChunkUsage) -> Usage {
        let prompt = usage.prompt_tokens_details.unwrap_or_default();
        let completion = usage.completion_tokens_details.unwrap_or_default();
        let cached_input = prompt.cached_tokens.unwrap_or(0);
        let cache_write = prompt.cache_write_tokens.unwrap_or(0);
        Usage {
            // `prompt_tokens` counts cached and written tokens too.
            input: usage
                .prompt_tokens
                .unwrap_or(0)
                .saturating_sub(cached_input)
                .saturating_sub(cache_write),
            cached_input,
            cache_write,
            output: usage.completion_tokens.unwrap_or(0),
            reasoning: completion.reasoning_tokens.unwrap_or(0),
        }
    }
}

#[derive(Default)]
struct ChatDecoder {
    finish_reason: Option<String>,
    refusal: String,
    /// The model said or called something, so a refusal text beside it is
    /// not the whole answer.
    answered: bool,
    /// An event of the answer has been emitted, reasoning included.
    started: bool,
    /// Counts that arrived before the answer did. Some servers report them
    /// with every chunk, the first, role-only one included, and an event
    /// ahead of the answer would end the window in which a lost connection
    /// may be retried.
    early_usage: Option<Usage>,
}

impl Decode for ChatDecoder {
    fn event(&mut self, event: SseEvent, out: &mut Vec<Result<StreamEvent, AiError>>) -> Flow {
        let data = event.data.trim();
        if data == "[DONE]" {
            // The server's own word that the answer is complete, also from
            // the servers that never send a finish reason.
            let reason = self
                .finish_reason
                .take()
                .unwrap_or_else(|| "stop".to_owned());
            self.stop(&reason, out);
            return Flow::Done;
        }
        if data.is_empty() {
            return Flow::More;
        }
        let chunk: Chunk = match serde_json::from_str(data) {
            Ok(chunk) => chunk,
            Err(error) => {
                out.push(Err(AiError::decode("the openai stream event", error)));
                return Flow::Done;
            }
        };
        if let Some(error) = chunk.error.filter(|error| !error.is_null()) {
            out.push(Err(wire::stream_error(&error)));
            return Flow::Done;
        }
        if let Some(choice) = chunk.choices.into_iter().flatten().next() {
            if let Some(delta) = choice.delta {
                self.delta(delta, out);
            }
            if let Some(reason) = choice.finish_reason {
                self.finish_reason = Some(reason);
            }
        }
        // With `include_usage` the counts come in a last chunk of their own,
        // after the finish reason; the stop event waits for them.
        if let Some(usage) = chunk.usage {
            if self.started {
                out.push(Ok(StreamEvent::Usage(usage.into())));
            } else {
                self.early_usage.get_or_insert_default().merge(usage.into());
            }
        }
        Flow::More
    }

    /// Some servers close the connection without `[DONE]`. A finish reason
    /// says the answer was complete; without one it was cut off, and no stop
    /// event tells the caller so.
    fn closed(&mut self, out: &mut Vec<Result<StreamEvent, AiError>>) {
        if let Some(reason) = self.finish_reason.take() {
            self.stop(&reason, out);
        }
    }
}

impl ChatDecoder {
    fn delta(&mut self, delta: Delta, out: &mut Vec<Result<StreamEvent, AiError>>) {
        let reasoning = match (delta.reasoning_content, delta.reasoning) {
            (Some(text), _) | (None, Some(Value::String(text))) => Some(text),
            _ => None,
        };
        let reasoning = reasoning.filter(|text| !text.is_empty());
        let emitted = out.len();
        if let Some(text) = reasoning {
            out.push(Ok(StreamEvent::Reasoning(text)));
        }
        if let Some(text) = delta.content.filter(|text| !text.is_empty()) {
            self.answered = true;
            out.push(Ok(StreamEvent::Text(text)));
        }
        if let Some(text) = delta.refusal {
            self.refusal.push_str(&text);
        }
        for call in delta.tool_calls.into_iter().flatten() {
            self.answered = true;
            let function = call.function.unwrap_or(FunctionChunk {
                name: None,
                arguments: None,
            });
            out.push(Ok(StreamEvent::ToolCall(ToolCallDelta {
                // A server that sends no index is told apart by the ids of
                // its calls, which the turn builder does.
                index: call.index,
                id: call.id,
                name: function.name,
                arguments: function.arguments.unwrap_or_default(),
            })));
        }
        if out.len() > emitted {
            self.started = true;
            out.extend(self.early_usage.take().map(StreamEvent::Usage).map(Ok));
        }
    }

    /// Ends the answer: the counts that were held back, then the stop event.
    fn stop(&mut self, finish_reason: &str, out: &mut Vec<Result<StreamEvent, AiError>>) {
        out.extend(self.early_usage.take().map(StreamEvent::Usage).map(Ok));
        let refusal = std::mem::take(&mut self.refusal);
        out.push(Ok(match finish_reason {
            "stop" if !self.answered && !refusal.is_empty() => StreamEvent::Stop {
                reason: StopReason::Refusal,
                detail: Some(refusal),
            },
            "stop" => StreamEvent::stop(StopReason::End),
            "length" => StreamEvent::stop(StopReason::MaxTokens),
            "tool_calls" | "function_call" => StreamEvent::stop(StopReason::ToolUse),
            "content_filter" => StreamEvent::stop(StopReason::Filtered),
            other => StreamEvent::Stop {
                reason: StopReason::Other,
                detail: Some(other.to_owned()),
            },
        }));
    }
}
