//! Images and speech over OpenAI's HTTP endpoints, or a compatible server's.
//!
//! None of this depends on the chat provider. Each feature goes to its own
//! base URL when one is set (`image_base_url`, `s2t_base_url`,
//! `t2s_base_url`) and to `api_base_url` otherwise, with `api_key` as the
//! credential; a server other than OpenAI's needs none. Every call passes
//! the budget gate, the retry policy and the redactor like a chat request
//! does, and is recorded with the usage the endpoint reported.
//!
//! That usage is tokens, the one unit the usage sink takes. A transcription
//! the endpoint bills by the minute (`whisper-1`) comes back with the length
//! it charged for ([`Transcript::billed_audio`]) and is recorded by the
//! caller, with the usage tracker's own method for audio. Speech, whose
//! endpoint reports nothing, and a transcript in a format that carries no
//! usage (subtitles) are recorded as a call without tokens, which does not
//! count toward `cost_limit`.
//!
//! OpenAI is retiring much of what these endpoints serve: every model of
//! `/v1/audio/speech` on 2027-01-06, the older transcription models and the
//! translation endpoint on 2027-02-26, the image models before GPT Image 2.5
//! already. When the API answers that a model or an endpoint is gone, the
//! error names the documented successor ([`MediaError::Refused`]).

#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use gpterminal_core::error::{Explain, exit};
use gpterminal_core::redact::Redactor;
use gpterminal_core::settings::{EndpointKind, ProviderKind, Secret, Settings, Source};
use gpterminal_core::usage::{TokenUsage, UsageSink};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::client::{RetryObserver, RetryPolicy};
use crate::error::{AiError, ApiError};
use crate::openai::wire;

/// "Files can be up to 25 MB." The limit is OpenAI's, and an upload its
/// endpoint would refuse is refused before it is sent. Another server takes
/// what it takes.
const MAX_AUDIO_BYTES: usize = 25 * 1024 * 1024;

/// The most that is read of an answer, in MiB. Ten images of the largest
/// size are about 350 MB as base64, and three hours of uncompressed speech
/// are as much; a server that sends more is not answering the request.
const MAX_ANSWER_MIB: usize = 512;

/// The upload formats OpenAI documents, with the content type each is sent
/// under.
const AUDIO_TYPES: [(&str, &str); 9] = [
    ("flac", "audio/flac"),
    ("m4a", "audio/mp4"),
    ("mp3", "audio/mpeg"),
    ("mp4", "audio/mp4"),
    ("mpeg", "audio/mpeg"),
    ("mpga", "audio/mpeg"),
    ("ogg", "audio/ogg"),
    ("wav", "audio/wav"),
    ("webm", "audio/webm"),
];

/// "The maximum length is 4096 characters."
const MAX_SPEECH_CHARS: usize = 4096;

/// The one model the translation endpoint accepts, and the one that writes
/// subtitles and timestamps.
const WHISPER: &str = "whisper-1";

/// The voices of `tts-1` and `tts-1-hd`; the later ones exist only for the
/// models after them.
const TTS_1_VOICES: [&str; 9] = [
    "alloy", "ash", "coral", "echo", "fable", "onyx", "nova", "sage", "shimmer",
];

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum MediaError {
    /// The request failed the way any model call can.
    #[error(transparent)]
    Ai(#[from] AiError),

    /// The API refused, and the next step is known: the model or endpoint
    /// was shut down and has a documented successor, or the prompt was
    /// blocked.
    #[error("{error}")]
    Refused { error: ApiError, hint: String },

    /// The model cannot do what was asked. Nothing was sent.
    #[error("{message}")]
    Unsupported { message: String, hint: String },

    /// The input cannot be sent as it is. Nothing was sent.
    #[error("{message}")]
    Invalid { message: String },
}

impl Explain for MediaError {
    fn hint(&self) -> Option<String> {
        match self {
            MediaError::Ai(error) => error.hint(),
            MediaError::Refused { hint, .. } | MediaError::Unsupported { hint, .. } => {
                Some(hint.clone())
            }
            MediaError::Invalid { .. } => None,
        }
    }

    fn exit_code(&self) -> u8 {
        match self {
            MediaError::Ai(error) => Explain::exit_code(error),
            _ => exit::FAILURE,
        }
    }
}

fn invalid(message: impl Into<String>) -> MediaError {
    MediaError::Invalid {
        message: message.into(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRequest {
    pub prompt: String,
    /// `None` uses the `image_model` setting.
    pub model: Option<String>,
    /// `WIDTHxHEIGHT` or `auto`. `None` uses the `image_size` setting.
    pub size: Option<String>,
    /// How many images to make, 1 to 10.
    pub count: u32,
}

/// The encoding of a generated image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageFormat {
    #[default]
    Png,
    Webp,
    Jpeg,
    Gif,
    Svg,
}

impl ImageFormat {
    /// The name of the format, which is also its file extension.
    pub fn as_str(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Webp => "webp",
            ImageFormat::Jpeg => "jpeg",
            ImageFormat::Gif => "gif",
            ImageFormat::Svg => "svg",
        }
    }

    /// Reads the `output_format` of an answer. The name ends up in a file
    /// name, so nothing but the formats the API documents is taken from a
    /// server; an answer that names another, or none, is taken for the PNG
    /// that was asked for.
    fn reported(name: Option<&str>) -> ImageFormat {
        match name.unwrap_or_default().to_ascii_lowercase().as_str() {
            "webp" => ImageFormat::Webp,
            "jpeg" | "jpg" => ImageFormat::Jpeg,
            "gif" => ImageFormat::Gif,
            "svg" => ImageFormat::Svg,
            _ => ImageFormat::Png,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedImage {
    pub data: Vec<u8>,
    /// The encoding the server reported; PNG unless it names another.
    pub format: ImageFormat,
    /// The prompt as the model rewrote it. GPT image models do not rewrite
    /// prompts; compatible servers may.
    pub revised_prompt: Option<String>,
}

/// What a transcript is returned as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TranscriptFormat {
    /// The words alone.
    #[default]
    Text,
    /// The server's JSON answer.
    Json,
    /// The server's JSON answer with segments and timestamps.
    VerboseJson,
    Srt,
    Vtt,
}

impl TranscriptFormat {
    pub const ALL: [TranscriptFormat; 5] = [
        TranscriptFormat::Text,
        TranscriptFormat::Json,
        TranscriptFormat::VerboseJson,
        TranscriptFormat::Srt,
        TranscriptFormat::Vtt,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            TranscriptFormat::Text => "text",
            TranscriptFormat::Json => "json",
            TranscriptFormat::VerboseJson => "verbose_json",
            TranscriptFormat::Srt => "srt",
            TranscriptFormat::Vtt => "vtt",
        }
    }

    /// Reads a format name, ignoring case and surrounding space. An empty
    /// name is `text`, as in 3.x.
    pub fn parse(name: &str) -> Option<TranscriptFormat> {
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() {
            return Some(TranscriptFormat::Text);
        }
        TranscriptFormat::ALL
            .into_iter()
            .find(|format| format.as_str() == name)
    }

    /// The `response_format` to request. Plain text is taken out of the
    /// JSON answer: JSON is the one format every model returns, and the
    /// only one that carries the usage.
    fn on_the_wire(self) -> &'static str {
        match self {
            TranscriptFormat::Text | TranscriptFormat::Json => "json",
            other => other.as_str(),
        }
    }

    /// Formats that only `whisper-1` writes.
    fn needs_whisper(self) -> bool {
        matches!(
            self,
            TranscriptFormat::VerboseJson | TranscriptFormat::Srt | TranscriptFormat::Vtt
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptionRequest {
    /// The audio file's bytes.
    pub audio: Bytes,
    /// The name of the audio file. Only its last component is sent, so no
    /// local directory name leaves the machine; its extension tells the
    /// server the format.
    pub file_name: String,
    /// `None` uses the `s2t_model` setting, and where that setting was left
    /// at its default and cannot do what is asked, the model that can.
    pub model: Option<String>,
    /// The language spoken, as an ISO-639-1 code. Ignored when translating.
    pub language: Option<String>,
    /// Text that guides the transcription: names, spellings, context.
    pub prompt: Option<String>,
    pub format: TranscriptFormat,
    /// Translate the speech to English instead of transcribing it.
    pub translate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    /// Ready to print or save in the format that was asked for: the words,
    /// the server's JSON indented by two spaces, or the subtitle file.
    pub content: String,
    /// The length of audio the endpoint says it charges for, when it bills
    /// by the minute and not by the token (`whisper-1`). Such a call is not
    /// reported to the usage sink, which takes tokens only: the caller
    /// records it with `UsageTracker::record_audio`.
    pub billed_audio: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpeechFormat {
    #[default]
    Mp3,
    Opus,
    Aac,
    Flac,
    Wav,
    /// 24 kHz, 16-bit signed, little-endian, mono, without a header.
    Pcm,
}

impl SpeechFormat {
    pub const ALL: [SpeechFormat; 6] = [
        SpeechFormat::Mp3,
        SpeechFormat::Opus,
        SpeechFormat::Aac,
        SpeechFormat::Flac,
        SpeechFormat::Wav,
        SpeechFormat::Pcm,
    ];

    /// The name of the format, which is also its file extension.
    pub fn as_str(self) -> &'static str {
        match self {
            SpeechFormat::Mp3 => "mp3",
            SpeechFormat::Opus => "opus",
            SpeechFormat::Aac => "aac",
            SpeechFormat::Flac => "flac",
            SpeechFormat::Wav => "wav",
            SpeechFormat::Pcm => "pcm",
        }
    }

    /// Reads a format name, ignoring case and surrounding space. An empty
    /// name is `mp3`, as in 3.x.
    pub fn parse(name: &str) -> Option<SpeechFormat> {
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() {
            return Some(SpeechFormat::Mp3);
        }
        SpeechFormat::ALL
            .into_iter()
            .find(|format| format.as_str() == name)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpeechRequest {
    /// The text to speak.
    pub input: String,
    /// `None` uses the `t2s_model` setting.
    pub model: Option<String>,
    /// `None` uses the `t2s_voice` setting.
    pub voice: Option<String>,
    /// How to speak: tone, pace, accent.
    pub instructions: Option<String>,
    pub format: SpeechFormat,
    /// 0.25 to 4.0; 1.0 is the voice's own pace.
    pub speed: f64,
}

/// Where one feature's requests go.
#[derive(Debug, Clone)]
struct Endpoint {
    /// Without a trailing slash, version segment included.
    base_url: String,
    /// At OpenAI's own server its limits apply, its retirements are known
    /// and its prices are the listed ones.
    kind: EndpointKind,
}

impl Endpoint {
    fn url(&self, path: &str) -> String {
        format!("{}/{path}", self.base_url)
    }
}

pub struct Media {
    http: reqwest::Client,
    api_key: Option<Secret>,
    images: Endpoint,
    transcription: Endpoint,
    speech: Endpoint,
    settings: Settings,
    usage: Arc<dyn UsageSink>,
    /// `None` when `GPTERMINAL_REDACT` turned redaction off.
    redactor: Option<Redactor>,
    observer: Option<RetryObserver>,
    policy: RetryPolicy,
    /// How many bytes of an answer are read.
    answer_limit: usize,
}

impl Media {
    /// Never fails: whether a feature can be used is known when it is used,
    /// because each has its own endpoint and only OpenAI's needs a key.
    ///
    /// `http` is the client of [`gpterminal_core::http::client`]. `redactor`
    /// is the one built for the process with [`Redactor::for_session`]; it
    /// masks prompts and texts to speak, unless the settings turned
    /// redaction off.
    pub fn from_settings(
        settings: &Settings,
        http: reqwest::Client,
        redactor: Redactor,
        usage: Arc<dyn UsageSink>,
    ) -> Media {
        Media {
            http,
            api_key: settings.api_key().cloned(),
            images: Endpoint {
                base_url: settings.image_endpoint(),
                kind: settings.image_endpoint_kind(),
            },
            transcription: Endpoint {
                base_url: settings.s2t_endpoint(),
                kind: settings.s2t_endpoint_kind(),
            },
            speech: Endpoint {
                base_url: settings.t2s_endpoint(),
                kind: settings.t2s_endpoint_kind(),
            },
            redactor: settings.redact_requests().then_some(redactor),
            settings: settings.clone(),
            usage,
            observer: None,
            policy: RetryPolicy::STANDARD,
            answer_limit: MAX_ANSWER_MIB * 1024 * 1024,
        }
    }

    /// Reports every retry to `observer`, so a front end can show that the
    /// wait is a retry and not a hang.
    pub fn with_retry_observer(mut self, observer: RetryObserver) -> Media {
        self.observer = Some(observer);
        self
    }

    /// Generates `request.count` images and returns them decoded.
    pub async fn generate_images(
        &self,
        request: &ImageRequest,
        cancel: &CancellationToken,
    ) -> Result<Vec<GeneratedImage>, MediaError> {
        if request.prompt.trim().is_empty() {
            return Err(invalid("the image prompt is empty"));
        }
        if !(1..=10).contains(&request.count) {
            return Err(invalid(format!(
                "cannot generate {} images: the number must be between 1 and 10",
                request.count
            )));
        }
        let model = chosen(&request.model).unwrap_or(self.settings.image_model());
        let prompt = self.redacted(&request.prompt);
        // GPT image models always answer in base64 and reject the parameter
        // that asks for it; the models before them, which compatible
        // servers still imitate, answer with a link unless it is sent.
        let gpt_image = model.starts_with("gpt-image");
        let body = ImageBody {
            model,
            prompt: &prompt,
            n: request.count,
            size: chosen(&request.size).unwrap_or(self.settings.image_size()),
            output_format: gpt_image.then_some("png"),
            response_format: (!gpt_image).then_some("b64_json"),
        };

        let url = self.images.url("images/generations");
        let answer = self
            .send(&self.images, cancel, "the image response", || {
                self.http.post(&url).json(&body)
            })
            .await
            .map_err(|error| match error {
                AiError::Api(error) if error.code.as_deref() == Some("moderation_blocked") => {
                    MediaError::Refused {
                        error,
                        hint: "rephrase the prompt: OpenAI's moderation blocked it".to_owned(),
                    }
                }
                error => self.images.explain(
                    error,
                    is_retired_image_model(model).then_some(
                        "run `gpterminal config set image_model gpt-image-2.6-flare`: OpenAI has \
                         shut down its image models older than GPT Image 2.5",
                    ),
                ),
            })?;

        let answer: ImageAnswer = serde_json::from_slice(&answer)
            .map_err(|error| AiError::decode("the image response", error))?;
        let usage = answer.usage.unwrap_or_default();
        self.usage.record(
            model,
            TokenUsage {
                input: usage.input_tokens.unwrap_or(0),
                output: usage.output_tokens.unwrap_or(0),
                ..TokenUsage::default()
            },
            self.images.kind,
        );
        if answer.data.is_empty() {
            return Err(AiError::decode("the image response", "it holds no image").into());
        }
        let format = ImageFormat::reported(answer.output_format.as_deref());
        answer
            .data
            .into_iter()
            .map(|image| {
                let encoded = image
                    .b64_json
                    .filter(|data| !data.is_empty())
                    .ok_or_else(|| {
                        let found = match image.url {
                            Some(_) => "the server sent a link instead of the image",
                            None => "an image has no data",
                        };
                        AiError::decode("the image response", found)
                    })?;
                let data = BASE64
                    .decode(encoded.trim())
                    .map_err(|error| AiError::decode("the image data", error))?;
                Ok(GeneratedImage {
                    data,
                    format,
                    revised_prompt: image.revised_prompt.filter(|prompt| !prompt.is_empty()),
                })
            })
            .collect()
    }

    /// Transcribes an audio file, or translates its speech to English.
    pub async fn transcribe(
        &self,
        request: &TranscriptionRequest,
        cancel: &CancellationToken,
    ) -> Result<Transcript, MediaError> {
        let endpoint = &self.transcription;
        let model = self.transcription_model(request)?;
        let file_name = Path::new(&request.file_name)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "audio".to_owned());
        let extension = Path::new(&file_name)
            .extension()
            .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let content_type = AUDIO_TYPES
            .iter()
            .find(|(known, _)| *known == extension)
            .map(|(_, content_type)| *content_type);
        if endpoint.kind.is_vendor() && request.audio.len() > MAX_AUDIO_BYTES {
            return Err(invalid(format!(
                "audio file exceeds the 25 MB upload limit: {:.1} MB",
                request.audio.len() as f64 / (1024.0 * 1024.0)
            )));
        }
        // The list of formats is OpenAI's; another server reads what it
        // reads, and is sent whatever the file is.
        if endpoint.kind.is_vendor() && content_type.is_none() {
            let supported: Vec<String> = AUDIO_TYPES
                .iter()
                .map(|(extension, _)| format!(".{extension}"))
                .collect();
            let supported = supported.join(", ");
            return Err(invalid(if extension.is_empty() {
                format!("the audio file has no extension; OpenAI accepts {supported}")
            } else {
                format!("unsupported audio format \".{extension}\" (supported: {supported})")
            }));
        }
        let content_type = content_type.unwrap_or("application/octet-stream");
        let prompt = chosen(&request.prompt).map(|prompt| self.redacted(prompt).into_owned());
        let language = chosen(&request.language).filter(|_| !request.translate);
        // `gpt-transcribe` takes a list of languages in place of the single
        // one the older models take, and rejects a request with both.
        let language_field = if model.starts_with("gpt-transcribe") {
            "languages[]"
        } else {
            "language"
        };
        let wire_format = request.format.on_the_wire();

        let path = if request.translate {
            "audio/translations"
        } else {
            "audio/transcriptions"
        };
        let url = endpoint.url(path);
        let form = || {
            // Set as a header because the typed setter is fallible, and
            // these are constants.
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
            let audio = Part::stream_with_length(request.audio.clone(), request.audio.len() as u64)
                .file_name(file_name.clone())
                .headers(headers);
            let mut form = Form::new().part("file", audio).text("model", model.clone());
            if let Some(prompt) = &prompt {
                form = form.text("prompt", prompt.clone());
            }
            form = form.text("response_format", wire_format);
            if let Some(language) = language {
                form = form.text(language_field, language.to_owned());
            }
            form
        };
        let answer = self
            .send(endpoint, cancel, "the transcription", || {
                self.http.post(&url).multipart(form())
            })
            .await
            .map_err(|error| endpoint.explain(error, transcription_successor(&model, request)))?;

        let mut usage = TokenUsage::default();
        let mut billed_audio = None;
        let content = match request.format {
            TranscriptFormat::Srt | TranscriptFormat::Vtt => {
                String::from_utf8_lossy(&answer).into_owned()
            }
            format => {
                let answer: Value = serde_json::from_slice(&answer)
                    .map_err(|error| AiError::decode("the transcription", error))?;
                if answer["usage"]["type"] == "tokens" {
                    usage.input = answer["usage"]["input_tokens"].as_u64().unwrap_or(0);
                    usage.output = answer["usage"]["output_tokens"].as_u64().unwrap_or(0);
                } else if answer["usage"]["type"] == "duration" {
                    billed_audio = answer["usage"]["seconds"]
                        .as_f64()
                        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
                }
                if format == TranscriptFormat::Text {
                    let text = answer["text"].as_str().ok_or_else(|| {
                        AiError::decode("the transcription", "the answer has no `text`")
                    })?;
                    text.trim().to_owned()
                } else {
                    serde_json::to_string_pretty(&answer)
                        .map_err(|error| AiError::decode("the transcription", error))?
                }
            }
        };
        // One call is one record: by the minute it is the caller's to make.
        if billed_audio.is_none() {
            self.usage.record(&model, usage, endpoint.kind);
        }
        Ok(Transcript {
            content,
            billed_audio,
        })
    }

    /// The model for `request`, after checking that it can do what is
    /// asked. OpenAI's translation endpoint accepts `whisper-1` alone, and
    /// only that model writes subtitles and timestamps; its `gpt-`
    /// transcription models answer with text or JSON. A model this code
    /// does not know (a compatible server's) is taken at its word.
    fn transcription_model(&self, request: &TranscriptionRequest) -> Result<String, MediaError> {
        let asked_for = chosen(&request.model);
        let model = asked_for.unwrap_or(self.settings.s2t_model());
        let text_only = model.starts_with("gpt-") && model.contains("transcribe");
        if !text_only || !(request.translate || request.format.needs_whisper()) {
            return Ok(model.to_owned());
        }
        let left_at_default = asked_for.is_none()
            && self
                .settings
                .entry("s2t_model")
                .is_ok_and(|entry| entry.source == Source::Default);
        if left_at_default {
            return Ok(WHISPER.to_owned());
        }
        Err(if request.translate {
            MediaError::Unsupported {
                message: format!("{model} cannot translate speech"),
                hint: format!(
                    "use `--model {WHISPER}`: OpenAI's translation endpoint accepts no other model"
                ),
            }
        } else {
            MediaError::Unsupported {
                message: format!("{model} cannot write {}", request.format.as_str()),
                hint: format!(
                    "use `--model {WHISPER}` until OpenAI retires it on 2027-02-26, or ask for \
                     `text` or `json`"
                ),
            }
        })
    }

    /// Speaks `request.input` and returns the audio in the requested format.
    ///
    /// This is OpenAI's speech endpoint or a compatible server's. OpenAI's
    /// Realtime models, the successors of that endpoint's models, speak
    /// over the Realtime API and are refused here.
    pub async fn synthesize(
        &self,
        request: &SpeechRequest,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, MediaError> {
        let endpoint = &self.speech;
        if request.input.trim().is_empty() {
            return Err(invalid("input text cannot be empty"));
        }
        if !(0.25..=4.0).contains(&request.speed) {
            return Err(invalid(format!(
                "speed {} is out of range: it must be between 0.25 and 4.0",
                request.speed
            )));
        }
        let model = chosen(&request.model).unwrap_or(self.settings.t2s_model());
        let voice = chosen(&request.voice).unwrap_or(self.settings.t2s_voice());
        let instructions = chosen(&request.instructions);
        if instructions.is_some() && model.starts_with("tts-1") {
            return Err(MediaError::Unsupported {
                message: format!("{model} does not take speaking instructions"),
                hint: "use `--model gpt-4o-mini-tts`, or leave the instructions out".to_owned(),
            });
        }
        // What OpenAI's endpoint would only reject. Another server may give
        // these names a meaning of its own.
        if endpoint.kind.is_vendor() && model.starts_with("gpt-realtime") {
            return Err(MediaError::Unsupported {
                message: format!("{model} is not a model of OpenAI's speech endpoint"),
                hint: "Realtime models speak over the Realtime API; this endpoint serves \
                       `gpt-4o-mini-tts`, `tts-1` and `tts-1-hd` until OpenAI shuts it down on \
                       2027-01-06"
                    .to_owned(),
            });
        }
        if endpoint.kind.is_vendor() && model.starts_with("tts-1") && !TTS_1_VOICES.contains(&voice)
        {
            return Err(MediaError::Unsupported {
                message: format!("{model} has no voice \"{voice}\""),
                hint: format!(
                    "use `--voice alloy`; the voices of {model} are {}",
                    TTS_1_VOICES.join(", ")
                ),
            });
        }
        let input = self.redacted(&request.input);
        let length = input.chars().count();
        if endpoint.kind.is_vendor() && length > MAX_SPEECH_CHARS {
            return Err(invalid(format!(
                "the text is {length} characters long; OpenAI's speech endpoint takes at most \
                 {MAX_SPEECH_CHARS}"
            )));
        }
        let instructions = instructions.map(|instructions| self.redacted(instructions));
        let body = SpeechBody {
            model,
            input: &input,
            voice,
            instructions: instructions.as_deref(),
            response_format: request.format.as_str(),
            speed: request.speed,
        };

        let url = endpoint.url("audio/speech");
        let audio = self
            .send(endpoint, cancel, "the speech response", || {
                self.http.post(&url).json(&body)
            })
            .await
            .map_err(|error| {
                let retiring = model.starts_with("tts-1") || model.starts_with("gpt-4o-mini-tts");
                endpoint.explain(
                    error,
                    retiring.then_some(
                        "run `gpterminal config set t2s_model gpt-realtime-2.1-mini`: OpenAI \
                         retires every model of its speech endpoint on 2027-01-06 in favour of \
                         the Realtime API",
                    ),
                )
            })?;
        // The endpoint reports no usage with the audio; the call is counted.
        self.usage
            .record(model, TokenUsage::default(), endpoint.kind);
        if audio.is_empty() {
            return Err(AiError::decode("the speech response", "it holds no audio").into());
        }
        Ok(audio)
    }

    /// Sends one request under the budget gate and the retry policy and
    /// returns the body of the successful answer, which `what` names in an
    /// error. `build` is called once per attempt.
    async fn send(
        &self,
        endpoint: &Endpoint,
        cancel: &CancellationToken,
        what: &str,
        build: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<Vec<u8>, AiError> {
        if endpoint.kind.is_vendor() && self.api_key.is_none() {
            return Err(AiError::missing_credential(ProviderKind::OpenAi));
        }
        self.usage.check_budget()?;
        let mut response = self
            .policy
            .run(cancel, self.observer.as_ref(), || {
                let request = wire::authorized(build(), self.api_key.as_ref());
                async move {
                    let response = request.send().await?;
                    if response.status().is_success() {
                        Ok(response)
                    } else {
                        Err(wire::rejection(response).await.error.into())
                    }
                }
            })
            .await?;
        // Past this point the request is not sent again: the answer has
        // started, and for an image it has been paid for.
        let (body, whole) = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(AiError::Cancelled),
            body = wire::body_within(&mut response, self.answer_limit) => body?,
        };
        if !whole {
            let limit = self.answer_limit / (1024 * 1024);
            return Err(AiError::decode(
                what,
                format!("it is larger than {limit} MiB"),
            ));
        }
        Ok(body)
    }

    fn redacted<'a>(&self, text: &'a str) -> Cow<'a, str> {
        match &self.redactor {
            Some(redactor) => redactor.redact(text),
            None => Cow::Borrowed(text),
        }
    }
}

impl Endpoint {
    /// Turns "this model or endpoint is gone" from OpenAI's own server into
    /// an error that says what to use instead. `successor` is `None` unless
    /// the model asked for is one OpenAI has announced the end of: a current
    /// model and a misspelt name get the same 404, and neither has a
    /// successor to be sent to. Another server's 404 means what it says.
    fn explain(&self, error: AiError, successor: Option<impl Into<String>>) -> MediaError {
        match (error, successor) {
            (AiError::Api(error), Some(hint)) if self.kind.is_vendor() && is_gone(&error) => {
                MediaError::Refused {
                    error,
                    hint: hint.into(),
                }
            }
            (error, _) => MediaError::Ai(error),
        }
    }
}

/// The image models OpenAI has shut down, and `gpt-image-2`, which follows
/// them on 2027-02-10.
fn is_retired_image_model(model: &str) -> bool {
    model.starts_with("dall-e-")
        || model.starts_with("gpt-image-1")
        || model == "gpt-image-2"
        || model.starts_with("gpt-image-2-")
        || model == "chatgpt-image-latest"
}

/// What to do instead when OpenAI answers that the transcription `model`,
/// or the translation endpoint, is gone. `None` when the model is not one of
/// those OpenAI retires on 2027-02-26.
fn transcription_successor(model: &str, request: &TranscriptionRequest) -> Option<String> {
    let retiring =
        model == WHISPER || (model.starts_with("gpt-4o-") && model.contains("transcribe"));
    if !retiring {
        return None;
    }
    Some(if request.translate {
        "transcribe the file with `gpterminal s2t` and pass the text to `gpterminal translate`: \
         OpenAI retires audio translation on 2027-02-26 and names no file-based successor"
            .to_owned()
    } else if request.format.needs_whisper() {
        // Setting `gpt-transcribe` would be no way out: it does not write
        // these formats, which is why whisper-1 was asked.
        format!(
            "ask for `text` or `json`, or point `s2t_base_url` at a compatible server: OpenAI \
             retires {WHISPER} on 2027-02-26, and no other model of its writes {}",
            request.format.as_str()
        )
    } else {
        "run `gpterminal config set s2t_model gpt-transcribe`: OpenAI retires whisper-1 and the \
         gpt-4o transcription models on 2027-02-26"
            .to_owned()
    })
}

/// Whether the API said that what was asked for does not exist (any more).
/// OpenAI answers a retired model like one that never existed, with a 404
/// and `model_not_found`; a deprecation notice in another 4xx is read the
/// same way.
fn is_gone(error: &ApiError) -> bool {
    let Some(status @ 400..=499) = error.status else {
        return false;
    };
    let code = error.code.as_deref().unwrap_or_default();
    let message = error.message.to_ascii_lowercase();
    matches!(status, 404 | 410)
        || code == "model_not_found"
        || code.contains("deprecat")
        || ["deprecated", "shut down", "no longer"]
            .iter()
            .any(|notice| message.contains(notice))
}

/// An optional choice of the caller's, with blank taken for none.
fn chosen(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

#[derive(Serialize)]
struct ImageBody<'a> {
    model: &'a str,
    prompt: &'a str,
    n: u32,
    size: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_format: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<&'static str>,
}

#[derive(Deserialize)]
struct ImageAnswer {
    #[serde(default)]
    data: Vec<ImageData>,
    #[serde(default)]
    output_format: Option<String>,
    #[serde(default)]
    usage: Option<ImageUsage>,
}

#[derive(Deserialize)]
struct ImageData {
    #[serde(default)]
    b64_json: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    revised_prompt: Option<String>,
}

#[derive(Deserialize, Default)]
struct ImageUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
}

#[derive(Serialize)]
struct SpeechBody<'a> {
    model: &'a str,
    input: &'a str,
    voice: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
    response_format: &'static str,
    speed: f64,
}
