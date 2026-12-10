//! A [`ChatRequest`] as the body of `POST /v1/messages`.
//!
//! What the API insists on, and this module therefore does:
//!
//! - The system prompt is a top-level field, not a message.
//! - Turns alternate, and there is at least one. The results of all tool
//!   calls of one assistant turn go into one user message, before any text
//!   of that message.
//! - No text block is blank, and a failed tool result says something.
//! - `max_tokens` is required and also counts thinking (see
//!   [`ModelProfile::max_tokens`]).
//! - No sampling parameters: API version 2026-10-21 rejects `temperature`
//!   on every model, so a configured temperature is not sent.
//! - There is no JSON mode without a schema, so [`ChatRequest::json`] has
//!   nothing to switch on; callers parse the reply leniently anyway.
//! - An assistant turn comes back the way it was produced: thinking blocks
//!   unchanged and in place, tool input with its keys in order.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use gpterminal_core::settings::ProviderKind;
use serde::Serialize;
use serde_json::{Value, json};

use super::model::ModelProfile;
use super::ordered::OrderedJson;
use super::state::{StateBlock, TurnState};
use crate::error::AiError;
use crate::types::{ChatRequest, Content, Image, ImageSource, Message, MessageRole, Part, ToolDef};

#[cfg(test)]
mod tests;

/// The image formats the API reads.
const IMAGE_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

/// What the model reads about a tool that failed without a word. The API
/// takes a result that has no content, but not a failure that has none.
const SILENT_FAILURE: &str = "The tool failed without an error message.";

#[derive(Debug, Clone, Copy)]
pub(super) struct Options {
    /// The request goes to Anthropic itself. A gateway in front of the API
    /// may reject fields it does not know, so the optional ones are left
    /// out for it.
    pub vendor_endpoint: bool,
    /// Send stored thinking blocks back. Off for the one retry after the
    /// API refused them.
    pub replay_thinking: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct Body<'a> {
    model: &'a str,
    max_tokens: u32,
    stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    system: Vec<Block<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Tool<'a>>,
    messages: Vec<WireMessage<'a>>,
}

impl Body<'_> {
    /// Whether any thinking block is sent back with this request.
    pub(super) fn replays_thinking(&self) -> bool {
        self.messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| {
                matches!(
                    block,
                    Block::Thinking { .. } | Block::RedactedThinking { .. }
                )
            })
    }
}

#[derive(Debug, Serialize)]
struct ThinkingConfig {
    #[serde(rename = "type")]
    kind: &'static str,
    display: &'static str,
}

#[derive(Debug, Serialize)]
struct OutputConfig {
    effort: &'static str,
}

#[derive(Debug, Clone, Copy, Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
}

const EPHEMERAL: CacheControl = CacheControl { kind: "ephemeral" };

#[derive(Debug, Serialize)]
struct Tool<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    description: &'a str,
    input_schema: Cow<'a, Value>,
    #[serde(skip_serializing_if = "is_false")]
    eager_input_streaming: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Debug, Serialize)]
struct WireMessage<'a> {
    role: &'static str,
    content: Vec<Block<'a>>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block<'a> {
    Text {
        text: Cow<'a, str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Image {
        source: WireImage<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolUse {
        id: String,
        name: &'a str,
        input: OrderedJson,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolResult {
        tool_use_id: String,
        #[serde(skip_serializing_if = "ToolResultContent::is_empty")]
        content: ToolResultContent<'a>,
        #[serde(skip_serializing_if = "is_false")]
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireImage<'a> {
    Base64 {
        media_type: &'static str,
        data: &'a str,
    },
    Url {
        url: &'a str,
    },
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ToolResultContent<'a> {
    Text(Cow<'a, str>),
    Blocks(Vec<Block<'a>>),
}

impl ToolResultContent<'_> {
    fn is_empty(&self) -> bool {
        match self {
            ToolResultContent::Text(text) => text.is_empty(),
            ToolResultContent::Blocks(blocks) => blocks.is_empty(),
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Block<'_> {
    fn text(text: Cow<'_, str>) -> Block<'_> {
        Block::Text {
            text,
            cache_control: None,
        }
    }

    /// Ends a cached prefix at this block. Thinking blocks cannot carry the
    /// marker; the caller then tries the block before.
    fn end_cached_prefix(&mut self) -> bool {
        match self {
            Block::Text { cache_control, .. }
            | Block::Image { cache_control, .. }
            | Block::ToolUse { cache_control, .. }
            | Block::ToolResult { cache_control, .. } => {
                *cache_control = Some(EPHEMERAL);
                true
            }
            Block::Thinking { .. } | Block::RedactedThinking { .. } => false,
        }
    }
}

pub(super) fn build(request: &ChatRequest, options: Options) -> Result<Body<'_>, AiError> {
    let profile = ModelProfile::of(&request.model);
    let messages = wire_messages(&request.messages, options)?;
    if messages.is_empty() {
        return Err(AiError::Unsupported {
            provider: ProviderKind::Anthropic,
            feature: "a request without a message to answer".to_owned(),
            hint: Some("send some text or an image".to_owned()),
        });
    }
    let mut body = Body {
        model: &request.model,
        max_tokens: profile.max_tokens(request.max_tokens, request.effort),
        stream: true,
        system: request
            .system_text()
            .filter(|text| !is_blank(text))
            .map(|text| Block::text(Cow::Owned(text)))
            .into_iter()
            .collect(),
        thinking: profile
            .sends_thinking(request.effort)
            .then_some(ThinkingConfig {
                kind: "adaptive",
                display: "summarized",
            }),
        output_config: profile
            .effort(request.effort)
            .map(|effort| OutputConfig { effort }),
        tools: request
            .tools
            .iter()
            .map(|tool| wire_tool(tool, options))
            .collect(),
        messages,
    };
    if is_multi_round(request) {
        cache_prefixes(&mut body);
    }
    Ok(body)
}

fn wire_tool(tool: &ToolDef, options: Options) -> Tool<'_> {
    // The API requires a schema of type `object`. A tool that declares no
    // arguments at all (some MCP servers send null or `{}`) gets the empty
    // one; every other schema goes through untouched.
    let declares_nothing = match &tool.parameters {
        Value::Object(schema) => schema.is_empty(),
        _ => true,
    };
    Tool {
        name: &tool.name,
        description: &tool.description,
        input_schema: if declares_nothing {
            Cow::Owned(json!({"type": "object", "properties": {}}))
        } else {
            Cow::Borrowed(&tool.parameters)
        },
        // Without it the API holds back a parameter until it is complete,
        // and a tool that takes a file body shows nothing for minutes.
        eager_input_streaming: options.vendor_endpoint,
        cache_control: None,
    }
}

fn wire_messages(messages: &[Message], options: Options) -> Result<Vec<WireMessage<'_>>, AiError> {
    let mut wire: Vec<WireMessage<'_>> = Vec::new();
    let mut ids = ToolIds::default();
    for message in messages {
        let (role, blocks) = match message.role {
            MessageRole::System => continue,
            MessageRole::User => ("user", content_blocks(&message.content)?),
            MessageRole::Assistant => ("assistant", assistant_blocks(message, &mut ids, options)),
            MessageRole::Tool => ("user", vec![tool_result(message, &ids)?]),
        };
        if blocks.is_empty() {
            continue;
        }
        match wire.last_mut() {
            Some(last) if last.role == role => last.content.extend(blocks),
            _ => wire.push(WireMessage {
                role,
                content: blocks,
            }),
        }
    }
    for message in wire.iter_mut().filter(|message| message.role == "user") {
        // Results come before anything else in their message. The sort is
        // stable: results keep the order of their calls, the rest its own.
        message
            .content
            .sort_by_key(|block| !matches!(block, Block::ToolResult { .. }));
    }
    Ok(wire)
}

/// The blocks of a user message or of a tool result, in the order of its
/// parts, with one exception: text followed by its images is sent images
/// first, which is where the API recommends putting an image that a question
/// is about. Any other arrangement was made on purpose (a label ahead of
/// each of several images) and stays as it is.
fn content_blocks(content: &Content) -> Result<Vec<Block<'_>>, AiError> {
    let parts = match content {
        Content::Text(text) if is_blank(text) => return Ok(Vec::new()),
        Content::Text(text) => return Ok(vec![Block::text(Cow::Borrowed(text))]),
        Content::Parts(parts) => parts,
    };
    let mut blocks = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            Part::Text(text) if is_blank(text) => {}
            Part::Text(text) => blocks.push(Block::text(Cow::Borrowed(text))),
            Part::Image(image) => blocks.push(Block::Image {
                source: wire_image(image)?,
                cache_control: None,
            }),
        }
    }
    let is_image = |block: &Block<'_>| matches!(block, Block::Image { .. });
    if let Some(first_image) = blocks.iter().position(is_image)
        && blocks[first_image..].iter().all(is_image)
    {
        blocks.rotate_left(first_image);
    }
    Ok(blocks)
}

/// The API rejects a text block that holds nothing but whitespace, so such
/// a block is left out wherever it would go: a blank system prompt or user
/// message, a tool result that printed only a line break, or the line break
/// a turn can hold between its thinking and a tool call.
fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

fn wire_image(image: &Image) -> Result<WireImage<'_>, AiError> {
    match &image.source {
        ImageSource::Url(url) => Ok(WireImage::Url { url }),
        ImageSource::Base64 { media_type, data } => {
            let named = media_type.trim().to_ascii_lowercase();
            let named = if named == "image/jpg" {
                "image/jpeg"
            } else {
                named.as_str()
            };
            match IMAGE_TYPES.into_iter().find(|known| *known == named) {
                Some(media_type) => Ok(WireImage::Base64 { media_type, data }),
                None => Err(AiError::Unsupported {
                    provider: ProviderKind::Anthropic,
                    feature: format!("an image of type `{media_type}`"),
                    hint: Some("convert the image to PNG, JPEG, GIF or WebP".to_owned()),
                }),
            }
        }
    }
}

fn tool_result<'a>(message: &'a Message, ids: &ToolIds<'_>) -> Result<Block<'a>, AiError> {
    let content = if message.content.images().next().is_some() {
        ToolResultContent::Blocks(content_blocks(&message.content)?)
    } else {
        let text = message.text();
        ToolResultContent::Text(match (is_blank(&text), message.is_error) {
            (false, _) => text,
            (true, true) => Cow::Borrowed(SILENT_FAILURE),
            (true, false) => Cow::Borrowed(""),
        })
    };
    Ok(Block::ToolResult {
        tool_use_id: ids.answering(message.tool_call_id.as_deref().unwrap_or_default()),
        content,
        is_error: message.is_error,
        cache_control: None,
    })
}

/// An assistant turn, block for block as the API sent it when the layout
/// was stored with the message, and otherwise as its text followed by its
/// tool calls. A turn that has neither text nor a tool call is left out: the
/// API accepts no assistant message without content.
fn assistant_blocks<'a>(
    message: &'a Message,
    ids: &mut ToolIds<'a>,
    options: Options,
) -> Vec<Block<'a>> {
    let text = message.text();
    let mut calls = message.tool_calls.iter().map(|call| Block::ToolUse {
        id: ids.assign(&call.id),
        name: &call.name,
        input: OrderedJson::object_from(&call.arguments),
        cache_control: None,
    });
    let mut blocks = Vec::new();
    let state = TurnState::of(message).unwrap_or_default();
    let spans = state.split_text(&text);
    let mut text_spans = spans.blocks.into_iter();
    for block in state.blocks {
        match block {
            StateBlock::Thinking {
                thinking,
                signature,
            } if options.replay_thinking => blocks.push(Block::Thinking {
                thinking,
                signature,
            }),
            StateBlock::RedactedThinking { data } if options.replay_thinking => {
                blocks.push(Block::RedactedThinking { data });
            }
            StateBlock::Thinking { .. } | StateBlock::RedactedThinking { .. } => {}
            StateBlock::Text { .. } => {
                blocks.extend(text_spans.next().and_then(|span| text_block(&text, span)));
            }
            // A stopped turn is stored without the calls that did not run.
            StateBlock::ToolUse => blocks.extend(calls.next()),
        }
    }
    blocks.extend(text_block(&text, spans.rest));
    blocks.extend(calls);
    let says_something = blocks
        .iter()
        .any(|block| matches!(block, Block::Text { .. } | Block::ToolUse { .. }));
    if says_something { blocks } else { Vec::new() }
}

fn text_block<'a>(text: &Cow<'a, str>, span: Range<usize>) -> Option<Block<'a>> {
    if is_blank(&text[span.clone()]) {
        return None;
    }
    Some(Block::text(match text {
        Cow::Borrowed(text) => Cow::Borrowed(&text[span]),
        Cow::Owned(text) => Cow::Owned(text[span].to_owned()),
    }))
}

/// The ids tool calls are sent under.
///
/// The API wants ids of letters, digits, `_` and `-` that are unique in the
/// request. A session started with another provider may hold ids outside
/// that alphabet, and 3.x gave Gemini's calls the same ids (`call_0`) in
/// every turn.
#[derive(Default)]
struct ToolIds<'a> {
    sent: HashSet<String>,
    /// The id each call of the history was last sent under. A result follows
    /// the turn of its call, so the latest call with its id is its own.
    latest: HashMap<&'a str, String>,
}

impl<'a> ToolIds<'a> {
    fn assign(&mut self, id: &'a str) -> String {
        let base = wire_id(id);
        let mut sent = base.clone();
        let mut copy = 1;
        while !self.sent.insert(sent.clone()) {
            copy += 1;
            sent = format!("{base}_{copy}");
        }
        self.latest.insert(id, sent.clone());
        sent
    }

    fn answering(&self, id: &str) -> String {
        self.latest.get(id).cloned().unwrap_or_else(|| wire_id(id))
    }
}

fn wire_id(id: &str) -> String {
    if id.is_empty() {
        return "call".to_owned();
    }
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Whether the same prefix will be sent again: a tool loop sends the whole
/// conversation once per round, a chat once per turn. A single question is
/// not cached, because a cache write costs more than plain input and nothing
/// would read it.
fn is_multi_round(request: &ChatRequest) -> bool {
    !request.tools.is_empty()
        || request
            .messages
            .iter()
            .any(|message| message.role == MessageRole::Assistant)
}

/// Marks two cache breakpoints: the end of what never changes within a
/// conversation (tools and system prompt, which the API renders in that
/// order), and the end of the conversation so far, which the next request
/// extends.
fn cache_prefixes(body: &mut Body<'_>) {
    match (body.system.last_mut(), body.tools.last_mut()) {
        (Some(system), _) => {
            system.end_cached_prefix();
        }
        (None, Some(tool)) => tool.cache_control = Some(EPHEMERAL),
        (None, None) => {}
    }
    if let Some(last) = body.messages.last_mut() {
        for block in last.content.iter_mut().rev() {
            if block.end_cached_prefix() {
                break;
            }
        }
    }
}
