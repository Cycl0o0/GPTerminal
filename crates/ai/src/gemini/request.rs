//! A [`ChatRequest`] as the body of `generateContent`.

use std::iter;

use gpterminal_core::settings::ProviderKind;
use serde::Serialize;
use serde_json::{Map, Value};

use super::model::{Level, Model};
use super::state::{PartState, TurnState};
use crate::error::AiError;
use crate::types::{
    ChatRequest, Content as MessageContent, Image, ImageSource, Message, MessageRole,
    Part as MessagePart, ToolCall, ToolDef,
};

#[cfg(test)]
mod tests;

const PROVIDER: ProviderKind = ProviderKind::Gemini;

/// What the API accepts in place of the signature of a function call it did
/// not produce itself: one made by another provider or an older model, or a
/// call whose signature is gone.
const UNSIGNED_CALL: &str = "skip_thought_signature_validator";

const IMAGE_TYPES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/heic",
    "image/heif",
];

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GenerateContentRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<Content>,
    contents: Vec<Content>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Tool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<GenerationConfig>,
    /// Set for the later hops of an answer longer than one request returns.
    /// Everything else is sent again unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) continuation_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Content {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<Role>,
    parts: Vec<Part>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Role {
    User,
    Model,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Part {
    #[serde(flatten)]
    data: PartData,
    #[serde(skip_serializing_if = "Option::is_none")]
    thought_signature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum PartData {
    Text(String),
    InlineData(Blob),
    FunctionCall(FunctionCall),
    FunctionResponse(FunctionResponse),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Blob {
    mime_type: String,
    data: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct FunctionCall {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    name: String,
    args: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct FunctionResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    name: String,
    response: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Tool {
    function_declarations: Vec<FunctionDeclaration>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct FunctionDeclaration {
    name: String,
    description: String,
    /// Plain JSON Schema, which this field takes as it is. Its older
    /// sibling `parameters` wants an OpenAPI subset and loses `enum`, unions
    /// and `additionalProperties` on the way.
    parameters_json_schema: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_mime_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_config: Option<ThinkingConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ThinkingConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_level: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_budget: Option<u32>,
    /// Asks for the summaries of the model's reasoning that are shown as
    /// "thinking".
    include_thoughts: bool,
}

impl Content {
    fn user(parts: Vec<Part>) -> Content {
        Content {
            role: Some(Role::User),
            parts,
        }
    }
}

impl Part {
    fn text(text: impl Into<String>) -> Part {
        Part {
            data: PartData::Text(text.into()),
            thought_signature: None,
        }
    }

    fn is_call(&self) -> bool {
        matches!(self.data, PartData::FunctionCall(_))
    }
}

/// A call as it went into a model turn, for the results that answer it.
struct SentCall<'a> {
    call: &'a ToolCall,
    /// Whether its id is Gemini's own and so belongs on the wire.
    has_wire_id: bool,
}

pub(super) fn build(request: &ChatRequest) -> Result<GenerateContentRequest, AiError> {
    let model = Model::new(&request.model);
    let mut contents = contents(&request.messages, model)?;
    let mut system = request.system_text();
    if contents.is_empty()
        && let Some(prompt) = system.take()
    {
        // The API rejects a request without contents. A conversation that
        // so far is only its system prompt is sent with that prompt as the
        // user's turn, which is how the chat APIs that keep the system
        // prompt in the message list read it.
        contents.push(Content::user(vec![Part::text(prompt)]));
    }
    if contents.is_empty() {
        // Sent anyway, it comes back as a 400 about `contents` that tells
        // the user nothing about what they did.
        return Err(AiError::unsupported(
            PROVIDER,
            "a request without any content",
        ));
    }
    Ok(GenerateContentRequest {
        system_instruction: system.map(|text| Content {
            role: None,
            parts: vec![Part::text(text)],
        }),
        contents,
        tools: tools(&request.tools),
        generation_config: generation_config(request, model),
        continuation_token: None,
    })
}

fn contents(messages: &[Message], model: Model<'_>) -> Result<Vec<Content>, AiError> {
    let mut contents = Vec::new();
    // The calls of the model turn just before, which the next tool results
    // answer.
    let mut asked: Vec<SentCall<'_>> = Vec::new();
    let mut messages = messages.iter().peekable();
    while let Some(message) = messages.next() {
        let content = match message.role {
            MessageRole::System => continue,
            MessageRole::User => {
                asked.clear();
                Content::user(user_parts(&message.content)?)
            }
            MessageRole::Assistant => {
                let (parts, sent) = model_parts(message, model.validates_signatures());
                asked = sent;
                Content {
                    role: Some(Role::Model),
                    parts,
                }
            }
            MessageRole::Tool => {
                // The answers to all calls of one model turn go into one
                // content. One content per answer is rejected as soon as a
                // turn made two calls.
                let results: Vec<&Message> = iter::once(message)
                    .chain(iter::from_fn(|| {
                        // A system message is no turn and splits nothing.
                        while messages
                            .next_if(|next| next.role == MessageRole::System)
                            .is_some()
                        {}
                        messages.next_if(|next| next.role == MessageRole::Tool)
                    }))
                    .collect();
                let parts = result_parts(&results, &asked)?;
                asked.clear();
                Content::user(parts)
            }
        };
        // A content without parts is an error, and a message that says
        // nothing has nothing to send.
        if !content.parts.is_empty() {
            contents.push(content);
        }
    }
    Ok(contents)
}

fn user_parts(content: &MessageContent) -> Result<Vec<Part>, AiError> {
    match content {
        MessageContent::Text(text) if text.is_empty() => Ok(Vec::new()),
        MessageContent::Text(text) => Ok(vec![Part::text(text.as_str())]),
        MessageContent::Parts(parts) => parts
            .iter()
            .filter(|part| !matches!(part, MessagePart::Text(text) if text.is_empty()))
            .map(|part| match part {
                MessagePart::Text(text) => Ok(Part::text(text.as_str())),
                MessagePart::Image(image) => inline_image(image),
            })
            .collect(),
    }
}

fn inline_image(image: &Image) -> Result<Part, AiError> {
    let ImageSource::Base64 { media_type, data } = &image.source else {
        return Err(AiError::Unsupported {
            provider: PROVIDER,
            feature: "an image given as a URL".to_owned(),
            hint: Some("attach the image file itself".to_owned()),
        });
    };
    let mime_type = media_type.to_ascii_lowercase();
    if !IMAGE_TYPES.contains(&mime_type.as_str()) {
        return Err(AiError::Unsupported {
            provider: PROVIDER,
            feature: format!("an image of type {media_type}"),
            hint: Some("convert it to PNG, JPEG, WebP, HEIC or HEIF".to_owned()),
        });
    }
    Ok(Part {
        data: PartData::InlineData(Blob {
            mime_type,
            data: data.clone(),
        }),
        thought_signature: None,
    })
}

/// The parts of a model turn, and its calls in the order they were put.
///
/// With the state Gemini's own turn was stored with, the parts come out as
/// they arrived: each signature on the part it belongs to, each call under
/// the id Gemini gave it. Where the message no longer matches the state, as
/// much of that is kept as still applies. A turn that was edited, or that
/// another provider produced, goes out as text followed by its calls.
fn model_parts(message: &Message, sign_calls: bool) -> (Vec<Part>, Vec<SentCall<'_>>) {
    let text = message.text();
    let calls = &message.tool_calls;
    let state = message
        .state_for(PROVIDER)
        .and_then(TurnState::read)
        .unwrap_or_default();

    let splits = state.splits(&text);
    // A call Gemini gave no id is found by its position, which only means
    // something while no call was dropped from the turn.
    let by_position = state.calls() == calls.len();
    let mut used = vec![false; calls.len()];
    let mut parts = Vec::new();
    let mut sent = Vec::new();
    let mut offset = 0;
    let mut text_placed = false;
    let mut call_position = 0;

    for part in &state.parts {
        match part {
            PartState::Text { bytes, signature } => {
                let run = if splits {
                    let run = &text[offset..offset + bytes];
                    offset += bytes;
                    run
                } else if text_placed {
                    ""
                } else {
                    // The text changed since it arrived, so the runs cannot
                    // be told apart: all of it goes where the first one was.
                    // A signed part keeps its place, empty, which is the
                    // form a stream delivers a signature in anyway.
                    text_placed = true;
                    &*text
                };
                if !run.is_empty() || signature.is_some() {
                    parts.push(Part {
                        data: PartData::Text(run.to_owned()),
                        thought_signature: signature.clone(),
                    });
                }
            }
            PartState::Call { id, signature } => {
                let position = call_position;
                call_position += 1;
                let found = match id {
                    Some(id) => (0..calls.len()).find(|&at| !used[at] && calls[at].id == *id),
                    None => Some(position).filter(|&at| by_position && !used[at]),
                };
                // Not found: the call was dropped from the stored turn.
                if let Some(at) = found {
                    used[at] = true;
                    parts.push(call_part(&calls[at], id.clone(), signature.clone()));
                    sent.push(SentCall {
                        call: &calls[at],
                        has_wire_id: id.is_some(),
                    });
                }
            }
        }
    }

    if !splits && !text_placed && !text.is_empty() {
        parts.insert(0, Part::text(&*text));
    }
    for (call, _) in calls.iter().zip(&used).filter(|(_, used)| !**used) {
        parts.push(call_part(call, None, None));
        sent.push(SentCall {
            call,
            has_wire_id: false,
        });
    }

    // The API checks the first call of every model step for a signature.
    // Later calls of a step never carry one.
    if sign_calls
        && let Some(first) = parts.iter_mut().find(|part| part.is_call())
        && first.thought_signature.is_none()
    {
        first.thought_signature = Some(UNSIGNED_CALL.to_owned());
    }
    (parts, sent)
}

fn call_part(call: &ToolCall, id: Option<String>, signature: Option<String>) -> Part {
    // `args` is an object on the wire. Arguments that are no JSON object
    // (a call another provider cut off at its output limit) cannot be said
    // in this API, and the result that follows tells the model the call
    // failed.
    let args = match call.parsed_arguments() {
        Ok(Value::Object(args)) => args,
        _ => Map::new(),
    };
    Part {
        data: PartData::FunctionCall(FunctionCall {
            id,
            name: call.name.clone(),
            args,
        }),
        thought_signature: signature,
    }
}

fn result_parts(results: &[&Message], asked: &[SentCall<'_>]) -> Result<Vec<Part>, AiError> {
    let mut answers = Vec::with_capacity(results.len());
    for result in results {
        if result.content.images().next().is_some() {
            return Err(AiError::unsupported(PROVIDER, "an image in a tool result"));
        }
        let position = result
            .tool_call_id
            .as_deref()
            .and_then(|id| asked.iter().position(|sent| sent.call.id == id));
        let sent = position.map(|at| &asked[at]);
        // Gemini addresses a result by the name of its function.
        let name = sent
            .map(|sent| sent.call.name.as_str())
            .or(result.name.as_deref())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| AiError::unsupported(PROVIDER, "a tool result that names no tool"))?;
        let key = if result.is_error { "error" } else { "output" };
        let part = Part {
            data: PartData::FunctionResponse(FunctionResponse {
                id: sent
                    .filter(|sent| sent.has_wire_id)
                    .map(|sent| sent.call.id.clone()),
                name: name.to_owned(),
                response: Map::from_iter([(
                    key.to_owned(),
                    Value::String(result.text().into_owned()),
                )]),
            }),
            thought_signature: None,
        };
        answers.push((position.unwrap_or(usize::MAX), part));
    }
    // In the order of the calls; a result that answers none of them keeps
    // its place after those that do.
    answers.sort_by_key(|(position, _)| *position);
    Ok(answers.into_iter().map(|(_, part)| part).collect())
}

fn tools(tools: &[ToolDef]) -> Vec<Tool> {
    if tools.is_empty() {
        return Vec::new();
    }
    let function_declarations = tools
        .iter()
        .map(|tool| FunctionDeclaration {
            name: tool.name.clone(),
            // Documented as required, and an MCP server may register a tool
            // without one.
            description: if tool.description.is_empty() {
                tool.name.clone()
            } else {
                tool.description.clone()
            },
            parameters_json_schema: tool.parameters.clone(),
        })
        .collect();
    vec![Tool {
        function_declarations,
    }]
}

fn generation_config(request: &ChatRequest, model: Model<'_>) -> Option<GenerationConfig> {
    let thinking = model.thinking(request.effort);
    let reserve = thinking.map_or(0, |thinking| thinking.reserve);
    let config = GenerationConfig {
        max_output_tokens: request
            .max_tokens
            .map(|visible| model.output_cap(visible, reserve)),
        temperature: request
            .temperature
            .filter(|temperature| temperature.is_finite() && model.takes_temperature()),
        // JSON mode and function declarations do not go together on every
        // model. A request with tools keeps its tools; the caller reads the
        // reply leniently either way.
        response_mime_type: (request.json && request.tools.is_empty())
            .then_some("application/json"),
        thinking_config: thinking.map(|thinking| ThinkingConfig {
            thinking_level: thinking.level.map(Level::as_str),
            thinking_budget: thinking.budget,
            include_thoughts: true,
        }),
    };
    (config != GenerationConfig::default()).then_some(config)
}
