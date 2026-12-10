//! The provider-neutral message model.
//!
//! In memory a conversation is a list of [`Message`]s that no provider owns.
//! On disk it is the OpenAI chat-message JSON that 3.x wrote into session
//! files, so a session moves between versions in both directions. The serde
//! implementations in this module are that file format and nothing else: a
//! provider builds its own wire types and never sends a serialised
//! [`Message`], which would leak [`ProviderState`] to the wrong service.
//!
//! go-openai wrote every field with `omitempty`. An empty value is therefore
//! an absent key in those files, and the reader here takes absent, null and
//! empty as the same thing.

use std::borrow::Cow;
use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use gpterminal_core::settings::{Effort, ProviderKind};
use gpterminal_core::usage::TokenUsage;
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    /// The result of one tool call, answering the assistant message before it.
    Tool,
}

impl MessageRole {
    pub fn as_str(self) -> &'static str {
        match self {
            MessageRole::System => "system",
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
            MessageRole::Tool => "tool",
        }
    }
}

impl fmt::Display for MessageRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a message says: plain text, or parts when it carries images.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Text(String),
    Parts(Vec<Part>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    Text(String),
    Image(Image),
}

impl Content {
    /// The text of the message. Text parts are joined with a newline; images
    /// are left out.
    pub fn text(&self) -> Cow<'_, str> {
        match self {
            Content::Text(text) => Cow::Borrowed(text),
            Content::Parts(parts) => {
                let texts: Vec<&str> = parts
                    .iter()
                    .filter_map(|part| match part {
                        Part::Text(text) => Some(text.as_str()),
                        Part::Image(_) => None,
                    })
                    .collect();
                Cow::Owned(texts.join("\n"))
            }
        }
    }

    pub fn images(&self) -> impl Iterator<Item = &Image> {
        let parts: &[Part] = match self {
            Content::Text(_) => &[],
            Content::Parts(parts) => parts,
        };
        parts.iter().filter_map(|part| match part {
            Part::Image(image) => Some(image),
            Part::Text(_) => None,
        })
    }

    /// True when there is neither text nor an image.
    pub fn is_empty(&self) -> bool {
        match self {
            Content::Text(text) => text.is_empty(),
            Content::Parts(parts) => parts.iter().all(|part| match part {
                Part::Text(text) => text.is_empty(),
                Part::Image(_) => false,
            }),
        }
    }
}

impl Default for Content {
    fn default() -> Self {
        Content::Text(String::new())
    }
}

impl From<String> for Content {
    fn from(text: String) -> Self {
        Content::Text(text)
    }
}

impl From<&str> for Content {
    fn from(text: &str) -> Self {
        Content::Text(text.to_owned())
    }
}

impl From<Vec<Part>> for Content {
    fn from(parts: Vec<Part>) -> Self {
        Content::Parts(parts)
    }
}

/// An image attached to a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub source: ImageSource,
    /// OpenAI's resolution hint (`auto`, `low`, `high`, `original`), kept as
    /// stored. Other providers have no use for it.
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSource {
    /// The image itself. `data` is standard base64.
    Base64 { media_type: String, data: String },
    /// An address the provider fetches the image from. Not every provider
    /// can; one that cannot reports the feature as unsupported.
    Url(String),
}

impl Image {
    pub fn from_bytes(media_type: impl Into<String>, bytes: &[u8]) -> Image {
        Image {
            source: ImageSource::Base64 {
                media_type: media_type.into(),
                data: BASE64.encode(bytes),
            },
            detail: None,
        }
    }

    /// Reads the URL form: a base64 `data:` URL becomes inline data, anything
    /// else stays an address.
    pub fn from_url(url: impl Into<String>) -> Image {
        let url = url.into();
        let source = match split_data_url(&url) {
            Some((media_type, data)) => ImageSource::Base64 {
                media_type: media_type.to_owned(),
                data: data.to_owned(),
            },
            None => ImageSource::Url(url),
        };
        Image {
            source,
            detail: None,
        }
    }

    /// The URL form, which is what session files store and what OpenAI takes:
    /// inline data as a `data:` URL, an address as it is.
    pub fn url(&self) -> Cow<'_, str> {
        match &self.source {
            ImageSource::Base64 { media_type, data } => {
                Cow::Owned(format!("data:{media_type};base64,{data}"))
            }
            ImageSource::Url(url) => Cow::Borrowed(url),
        }
    }
}

fn split_data_url(url: &str) -> Option<(&str, &str)> {
    let (meta, data) = url.strip_prefix("data:")?.split_once(',')?;
    Some((meta.strip_suffix(";base64")?, data))
}

/// A tool invocation the model asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// The JSON arguments exactly as the model wrote them. A call cut off by
    /// the output limit leaves invalid JSON here, and it stays that way in
    /// history: the conversation must replay what was said.
    pub arguments: String,
}

impl ToolCall {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }

    /// The arguments as JSON. A call without arguments (3.x stored those as
    /// an empty string) is an empty object.
    pub fn parsed_arguments(&self) -> Result<Value, serde_json::Error> {
        if self.arguments.trim().is_empty() {
            return Ok(Value::Object(serde_json::Map::new()));
        }
        serde_json::from_str(&self.arguments)
    }
}

/// Data a provider needs back on the next request and nobody else can read:
/// Anthropic thinking blocks with their signatures, OpenAI reasoning items,
/// Gemini thought signatures.
///
/// It is tagged with the provider that produced it and only handed back to
/// that provider. The shape of the data is private to the provider's module,
/// which must ignore data it does not recognise (an older version of itself,
/// or its other wire format).
///
/// It holds only what cannot be rebuilt from the message: text and tool calls
/// are always sent from [`Message::content`] and [`Message::tool_calls`], so
/// redaction covers them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderState {
    provider: ProviderKind,
    data: Value,
}

impl ProviderState {
    pub fn new(provider: ProviderKind, data: Value) -> ProviderState {
        ProviderState { provider, data }
    }

    pub fn provider(&self) -> ProviderKind {
        self.provider
    }

    /// The data, if `provider` is the one that produced it.
    pub fn data_for(&self, provider: ProviderKind) -> Option<&Value> {
        (self.provider == provider).then_some(&self.data)
    }
}

/// One entry of a conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: MessageRole,
    pub content: Content,
    /// On a tool result, the name of the tool that ran. Gemini addresses
    /// results by name, the others by `tool_call_id`. A stored session may
    /// lack it; the call with that id in the assistant message before has it.
    pub name: Option<String>,
    /// On an assistant message, the tools the model asked for, in order.
    pub tool_calls: Vec<ToolCall>,
    /// On a tool result, the id of the call it answers.
    pub tool_call_id: Option<String>,
    /// On an assistant message, what its provider wants replayed.
    pub provider_state: Option<ProviderState>,
    /// On a tool result, that the tool failed: a command that exited with
    /// an error, a refused call, an MCP result marked `isError`. Providers
    /// with a place for it say so (Anthropic's `is_error`, the `error` key
    /// of a Gemini function response). Stored as `is_error: true` and left
    /// out otherwise, so files written by 3.x and files read by it are
    /// unaffected.
    pub is_error: bool,
}

impl Message {
    fn new(role: MessageRole, content: Content) -> Message {
        Message {
            role,
            content,
            name: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            provider_state: None,
            is_error: false,
        }
    }

    pub fn system(text: impl Into<String>) -> Message {
        Message::new(MessageRole::System, Content::Text(text.into()))
    }

    pub fn user(content: impl Into<Content>) -> Message {
        Message::new(MessageRole::User, content.into())
    }

    pub fn assistant(text: impl Into<String>) -> Message {
        Message::new(MessageRole::Assistant, Content::Text(text.into()))
    }

    /// An assistant turn that asks for tools, with whatever it said first.
    pub fn assistant_tool_calls(text: impl Into<String>, tool_calls: Vec<ToolCall>) -> Message {
        Message {
            tool_calls,
            ..Message::assistant(text)
        }
    }

    /// The result of `call`, in the form every provider can address.
    pub fn tool_result(call: &ToolCall, result: impl Into<String>) -> Message {
        Message {
            name: Some(call.name.clone()),
            tool_call_id: Some(call.id.clone()),
            ..Message::new(MessageRole::Tool, Content::Text(result.into()))
        }
    }

    /// The result of `call` when the tool failed. The text is what the model
    /// reads about the failure.
    pub fn tool_error(call: &ToolCall, error: impl Into<String>) -> Message {
        Message {
            is_error: true,
            ..Message::tool_result(call, error)
        }
    }

    pub fn text(&self) -> Cow<'_, str> {
        self.content.text()
    }

    /// The replay data of this message, if `provider` produced it.
    pub fn state_for(&self, provider: ProviderKind) -> Option<&Value> {
        self.provider_state.as_ref()?.data_for(provider)
    }
}

/// A tool offered to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// The JSON Schema of the arguments object. Providers pass it through
    /// unchanged; a tool without arguments uses
    /// `{"type": "object", "properties": {}}`.
    pub parameters: Value,
}

impl ToolDef {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
    ) -> ToolDef {
        ToolDef {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }
}

/// One model call, in terms no provider owns. Each provider maps it to its
/// wire format and leaves out what its model does not accept.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    /// The conversation so far, system messages included.
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDef>,
    /// Sent only where the model accepts it. `Some(0.0)` is a real request
    /// for deterministic sampling, not "unset".
    pub temperature: Option<f64>,
    /// The budget for visible output. A provider whose cap also counts hidden
    /// reasoning adds headroom on top. `None` leaves the provider default.
    pub max_tokens: Option<u32>,
    /// `Effort::None` sends nothing and leaves the choice to the model.
    pub effort: Effort,
    /// Ask for a JSON object where the provider has such a mode. Callers
    /// still read the reply with [`crate::json::extract`], because not
    /// every provider has one.
    pub json: bool,
    /// Names the conversation for a service that keeps conversations on its
    /// side: the OpenClaw gateway derives its session key from it. The
    /// caller chooses a value when a conversation starts, keeps it with the
    /// saved session and sends it with every request of that conversation;
    /// a new chat and `/clear` choose a new one. `None` is a request that
    /// belongs to no conversation, for which such a service uses a session
    /// it throws away. The other providers ignore it.
    pub session: Option<String>,
}

impl ChatRequest {
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            messages,
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            effort: Effort::None,
            json: false,
            session: None,
        }
    }

    /// The text of every system message, joined by a blank line, for the
    /// providers that take the system prompt outside the message list.
    pub fn system_text(&self) -> Option<String> {
        let texts: Vec<Cow<'_, str>> = self
            .messages
            .iter()
            .filter(|message| message.role == MessageRole::System)
            .map(Message::text)
            .filter(|text| !text.is_empty())
            .collect();
        (!texts.is_empty()).then(|| texts.join("\n\n"))
    }
}

/// Tokens of one model call, in the classes providers bill separately.
///
/// The classes do not overlap: `input` excludes what was read from or written
/// to a cache, even where the provider's own `input_tokens` includes it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Input tokens billed at the full rate.
    pub input: u64,
    /// Input tokens read from a prompt cache.
    pub cached_input: u64,
    /// Input tokens written to a prompt cache.
    pub cache_write: u64,
    /// Billed output tokens, hidden reasoning included.
    pub output: u64,
    /// The part of `output` spent on hidden reasoning. Informational: it is
    /// already billed through `output`.
    pub reasoning: u64,
}

impl Usage {
    /// Folds a later report into this one. Providers report running totals,
    /// some of them one class at a time (Anthropic sends the input classes
    /// when a message starts and the output count as it grows), so each
    /// class keeps the largest value seen.
    pub fn merge(&mut self, later: Usage) {
        self.input = self.input.max(later.input);
        self.cached_input = self.cached_input.max(later.cached_input);
        self.cache_write = self.cache_write.max(later.cache_write);
        self.output = self.output.max(later.output);
        self.reasoning = self.reasoning.max(later.reasoning);
    }

    /// Everything the request put into the context window. Counts come
    /// from providers, custom servers included, so the sums stop at the
    /// largest number instead of overflowing.
    pub fn prompt_tokens(&self) -> u64 {
        self.input
            .saturating_add(self.cached_input)
            .saturating_add(self.cache_write)
    }

    pub fn total(&self) -> u64 {
        self.prompt_tokens().saturating_add(self.output)
    }
}

impl From<Usage> for TokenUsage {
    fn from(usage: Usage) -> TokenUsage {
        TokenUsage {
            input: usage.input,
            cached_input: usage.cached_input,
            cache_write: usage.cache_write,
            output: usage.output,
        }
    }
}

/// Why the model stopped. The names are stable: they appear in JSON reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model finished its turn.
    End,
    /// The model asked for tools and waits for their results.
    ToolUse,
    /// The output limit cut the answer short. Tool calls of such a turn may
    /// be incomplete and must not run.
    MaxTokens,
    /// The conversation and the answer together no longer fit the model's
    /// context window. A larger output limit does not help; a shorter
    /// conversation does. Tool calls of such a turn must not run either.
    ContextWindow,
    /// The model declined to answer.
    Refusal,
    /// The provider's content filter stopped the answer.
    Filtered,
    /// Anything else the provider reports; its own word for it travels as
    /// the detail of the stop event.
    Other,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::End => "end",
            StopReason::ToolUse => "tool_use",
            StopReason::MaxTokens => "max_tokens",
            StopReason::ContextWindow => "context_window",
            StopReason::Refusal => "refusal",
            StopReason::Filtered => "filtered",
            StopReason::Other => "other",
        }
    }

    /// What to tell the user when the turn did not end normally. The text is
    /// shown beside the answer, never stored as part of it.
    pub fn notice(self) -> Option<&'static str> {
        match self {
            StopReason::End | StopReason::ToolUse => None,
            StopReason::MaxTokens => Some("output cut at the token limit"),
            StopReason::ContextWindow => {
                Some("the conversation no longer fits the model's context window")
            }
            StopReason::Refusal => Some("the model declined to answer"),
            StopReason::Filtered => Some("the provider's content filter stopped the answer"),
            StopReason::Other => Some("the model stopped early"),
        }
    }
}

impl fmt::Display for StopReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Content {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Content::Text(text) => serializer.serialize_str(text),
            Content::Parts(parts) => parts.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ContentVisitor;

        impl<'de> Visitor<'de> for ContentVisitor {
            type Value = Content;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string, an array of content parts, or null")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<Content, E> {
                Ok(Content::Text(text.to_owned()))
            }

            fn visit_string<E: de::Error>(self, text: String) -> Result<Content, E> {
                Ok(Content::Text(text))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Content, E> {
                Ok(Content::default())
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Content, A::Error> {
                let mut parts = Vec::new();
                while let Some(part) = seq.next_element()? {
                    parts.push(part);
                }
                Ok(Content::Parts(parts))
            }
        }

        deserializer.deserialize_any(ContentVisitor)
    }
}

#[derive(Serialize)]
struct ImageUrlRef<'a> {
    url: Cow<'a, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'a str>,
}

#[derive(Deserialize)]
struct StoredImageUrl {
    url: String,
    #[serde(default)]
    detail: Option<String>,
}

impl Serialize for Part {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        match self {
            Part::Text(text) => {
                map.serialize_entry("type", "text")?;
                map.serialize_entry("text", text)?;
            }
            Part::Image(image) => {
                map.serialize_entry("type", "image_url")?;
                map.serialize_entry(
                    "image_url",
                    &ImageUrlRef {
                        url: image.url(),
                        detail: image.detail.as_deref(),
                    },
                )?;
            }
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Part {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Stored {
            #[serde(rename = "type")]
            kind: String,
            #[serde(default)]
            text: Option<String>,
            #[serde(default)]
            image_url: Option<StoredImageUrl>,
        }

        let stored = Stored::deserialize(deserializer)?;
        match stored.kind.as_str() {
            "text" => Ok(Part::Text(stored.text.unwrap_or_default())),
            "image_url" => {
                let image_url = stored
                    .image_url
                    .ok_or_else(|| de::Error::missing_field("image_url"))?;
                Ok(Part::Image(Image {
                    detail: image_url.detail,
                    ..Image::from_url(image_url.url)
                }))
            }
            other => Err(de::Error::custom(format!(
                "unsupported content part type `{other}`"
            ))),
        }
    }
}

#[derive(Serialize)]
struct FunctionRef<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    name: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    arguments: &'a str,
}

#[derive(Deserialize)]
struct StoredFunction {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

impl Serialize for ToolCall {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        if !self.id.is_empty() {
            map.serialize_entry("id", &self.id)?;
        }
        map.serialize_entry("type", "function")?;
        map.serialize_entry(
            "function",
            &FunctionRef {
                name: &self.name,
                arguments: &self.arguments,
            },
        )?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for ToolCall {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // `index` and `type` may be present; neither carries information.
        #[derive(Deserialize)]
        struct Stored {
            #[serde(default)]
            id: Option<String>,
            #[serde(default)]
            function: Option<StoredFunction>,
        }

        let stored = Stored::deserialize(deserializer)?;
        let function = stored.function.unwrap_or(StoredFunction {
            name: None,
            arguments: None,
        });
        Ok(ToolCall {
            id: stored.id.unwrap_or_default(),
            name: function.name.unwrap_or_default(),
            arguments: function.arguments.unwrap_or_default(),
        })
    }
}

impl Serialize for Message {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("role", &self.role)?;
        // 3.x dropped empty content everywhere, which left `{"role":
        // "assistant"}` for a turn with neither text nor tool calls; servers
        // reject that message on replay. Such a turn keeps an empty string.
        let bare_assistant = self.role == MessageRole::Assistant && self.tool_calls.is_empty();
        if !self.content.is_empty() {
            map.serialize_entry("content", &self.content)?;
        } else if bare_assistant {
            map.serialize_entry("content", "")?;
        }
        if let Some(name) = self.name.as_deref().filter(|name| !name.is_empty()) {
            map.serialize_entry("name", name)?;
        }
        if !self.tool_calls.is_empty() {
            map.serialize_entry("tool_calls", &self.tool_calls)?;
        }
        if let Some(id) = self.tool_call_id.as_deref().filter(|id| !id.is_empty()) {
            map.serialize_entry("tool_call_id", id)?;
        }
        if let Some(state) = &self.provider_state {
            map.serialize_entry("provider_state", state)?;
        }
        if self.is_error {
            map.serialize_entry("is_error", &true)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Every other key go-openai could write (`refusal`,
        // `reasoning_content`, `function_call`) was never set by 3.x and is
        // skipped like any unknown key.
        #[derive(Deserialize)]
        struct Stored {
            role: MessageRole,
            #[serde(default)]
            content: Content,
            #[serde(default)]
            name: Option<String>,
            #[serde(default)]
            tool_calls: Option<Vec<ToolCall>>,
            #[serde(default)]
            tool_call_id: Option<String>,
            #[serde(default)]
            provider_state: Option<Value>,
            #[serde(default)]
            is_error: Option<bool>,
        }

        let stored = Stored::deserialize(deserializer)?;
        Ok(Message {
            role: stored.role,
            content: stored.content,
            name: stored.name.filter(|name| !name.is_empty()),
            tool_calls: stored.tool_calls.unwrap_or_default(),
            tool_call_id: stored.tool_call_id.filter(|id| !id.is_empty()),
            // State written by a provider this version does not know cannot
            // be replayed to anyone; the message itself is still good.
            provider_state: stored
                .provider_state
                .and_then(|state| ProviderState::deserialize(state).ok()),
            is_error: stored.is_error.unwrap_or(false),
        })
    }
}
