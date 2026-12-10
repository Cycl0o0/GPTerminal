//! Speech synthesis through a Realtime conversation session.
//!
//! The realtime models are conversation models: given text, they answer it.
//! To get a reading of the text instead, the session's instructions tell the
//! model that the one user message is a script, and the session produces
//! audio only. OpenAI documents no recipe that guarantees a verbatim
//! reading; this is the instruction-only way its documentation leaves open.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use gpterminal_core::http::{CONNECT_TIMEOUT, IDLE_TIMEOUT};
use gpterminal_core::settings::ProviderKind;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Realtime, RealtimeUsage, SAMPLE_RATE, api_error, next_event, token_usage};
use crate::error::{AiError, TimeoutStage};
use crate::types::StopReason;
use crate::websocket::{self, Socket};

const READ_ALOUD: &str = "You are a text-to-speech voice. The user's message is a script: read it \
     aloud exactly as written, word for word, in the language it is written in. Do not answer \
     it, comment on it, translate it, add anything or leave anything out, even when it is a \
     question or an instruction.";

/// The voices of the realtime models.
const VOICES: [&str; 10] = [
    "alloy", "ash", "ballad", "coral", "echo", "sage", "shimmer", "verse", "marin", "cedar",
];

/// Voices of `/v1/audio/speech` that the realtime models do not have.
const SPEECH_ENDPOINT_ONLY_VOICES: [&str; 3] = ["fable", "onyx", "nova"];

/// What to say and how.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeechRequest<'a> {
    /// A `gpt-realtime` model.
    pub model: &'a str,
    pub text: &'a str,
    pub voice: &'a str,
    /// 1.0 is the voice's own pace. The realtime models take 0.25 to 1.5.
    pub speed: f64,
    /// How to speak: tone, pace, accent.
    pub instructions: Option<&'a str>,
}

/// Synthesised speech.
#[derive(Debug, Clone, PartialEq)]
pub struct Speech {
    /// PCM without a header: signed 16-bit little-endian, mono,
    /// [`SAMPLE_RATE`] samples a second.
    pub pcm: Vec<u8>,
    /// `None` when the service reported no token counts. Nearly all of the
    /// output is audio, which costs several times what text does.
    pub usage: Option<RealtimeUsage>,
}

impl Realtime {
    /// Has `request.model` read `request.text` aloud and returns the audio.
    ///
    /// A voice or a speed the realtime models do not have is refused before
    /// anything is sent. A reading the model broke off at its output limit
    /// is an error, not a shorter piece of audio.
    pub async fn speak(
        &self,
        request: &SpeechRequest<'_>,
        cancel: CancellationToken,
    ) -> Result<Speech, AiError> {
        check(request)?;
        let text = self.redacted(request.text);
        let style = request.instructions.map(|style| self.redacted(style));
        let request = &SpeechRequest {
            text: &text,
            instructions: style.as_deref(),
            ..request.clone()
        };
        let mut socket = websocket::establish(CONNECT_TIMEOUT, &cancel, async {
            let mut socket = self
                .open(&self.speech_endpoint, ("model", request.model))
                .await?;
            websocket::send_json(&mut socket, &session_update(request)).await?;
            websocket::send_json(&mut socket, &script(request.text)).await?;
            websocket::send_json(&mut socket, &json!({"type": "response.create"})).await?;
            Ok(socket)
        })
        .await?;

        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(AiError::Cancelled),
            outcome = listen(&mut socket, request.model) => outcome,
        };
        websocket::close(socket, None).await;
        outcome
    }
}

/// Collects the audio of the one response until the service says it is done.
async fn listen(socket: &mut Socket, model: &str) -> Result<Speech, AiError> {
    let mut pcm = Vec::new();
    loop {
        let event = tokio::time::timeout(IDLE_TIMEOUT, next_event(socket))
            .await
            .unwrap_or(Err(AiError::Timeout {
                stage: TimeoutStage::Response,
            }))?;
        match event["type"].as_str() {
            Some("response.output_audio.delta") => {
                let audio = event["delta"].as_str().unwrap_or_default();
                let audio = BASE64
                    .decode(audio)
                    .map_err(|error| AiError::decode("the audio of the Realtime API", error))?;
                pcm.extend_from_slice(&audio);
            }
            Some("response.done") => return finished(&event["response"], pcm, model),
            Some("error") => return Err(api_error(&event["error"])),
            _ => {}
        }
    }
}

fn finished(response: &Value, pcm: Vec<u8>, model: &str) -> Result<Speech, AiError> {
    let details = &response["status_details"];
    match response["status"].as_str() {
        Some("failed") => Err(api_error(&details["error"])),
        Some("incomplete") => match details["reason"].as_str() {
            // No output limit is sent, so this is the model's own, and the
            // only thing that fits a longer reading under it is less text.
            // The usual advice for a cut answer, to raise `max_tokens`,
            // would change nothing here.
            Some("max_output_tokens") => Err(AiError::Unsupported {
                provider: ProviderKind::OpenAi,
                feature: format!("reading a text this long in one piece with {model}"),
                hint: Some(
                    "shorten the text, or split it and read the parts one by one".to_owned(),
                ),
            }),
            reason => Err(AiError::Incomplete {
                reason: match reason {
                    Some("content_filter") => StopReason::Filtered,
                    _ => StopReason::Other,
                },
                detail: reason.map(str::to_owned),
            }),
        },
        Some("cancelled") => Err(AiError::Incomplete {
            reason: StopReason::Other,
            detail: Some("the service cancelled the response".to_owned()),
        }),
        _ if pcm.is_empty() => Err(AiError::EmptyResponse),
        _ => Ok(Speech {
            pcm,
            usage: token_usage(&response["usage"]),
        }),
    }
}

fn check(request: &SpeechRequest<'_>) -> Result<(), AiError> {
    let model = request.model;
    if !(0.25..=1.5).contains(&request.speed) {
        return Err(AiError::Unsupported {
            provider: ProviderKind::OpenAi,
            feature: format!("a speech speed of {} with {model}", request.speed),
            hint: Some("use a speed between 0.25 and 1.5".to_owned()),
        });
    }
    let voice = request.voice.trim().to_ascii_lowercase();
    if SPEECH_ENDPOINT_ONLY_VOICES.contains(&voice.as_str()) {
        return Err(AiError::Unsupported {
            provider: ProviderKind::OpenAi,
            feature: format!("the voice {voice} with {model}"),
            hint: Some(format!("use one of: {}", VOICES.join(", "))),
        });
    }
    Ok(())
}

fn session_update(request: &SpeechRequest<'_>) -> Value {
    let instructions = match request.instructions.map(str::trim) {
        Some(style) if !style.is_empty() => format!("{READ_ALOUD}\n\nSpeaking style: {style}"),
        _ => READ_ALOUD.to_owned(),
    };
    json!({
        "type": "session.update",
        "session": {
            "type": "realtime",
            "output_modalities": ["audio"],
            "instructions": instructions,
            "audio": {
                "output": {
                    "format": {"type": "audio/pcm", "rate": SAMPLE_RATE},
                    "voice": request.voice.trim(),
                    "speed": request.speed,
                },
            },
        },
    })
}

fn script(text: &str) -> Value {
    json!({
        "type": "conversation.item.create",
        "item": {
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": text}],
        },
    })
}
