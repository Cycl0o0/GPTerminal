//! Both kinds of session against a scripted service on a local port. The
//! events are the ones of OpenAI's Realtime API reference.

use gpterminal_core::env::MapEnv;
use gpterminal_core::paths::Paths;
use gpterminal_core::redact::MASK;
use gpterminal_core::settings::Overrides;
use serde_json::json;

use super::*;
use crate::websocket::testing::{Listener, Peer, within};

mod speaking;
mod transcribing;

const KEY: &str = "sk-test-key-for-realtime";

/// Settings read from a `config.yaml` with the given content.
fn settings(yaml: &str) -> Settings {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.yaml"), yaml).unwrap();
    Settings::load(
        &Paths::at(dir.path()),
        &MapEnv::new(),
        &Overrides::default(),
    )
    .unwrap()
}

/// A client whose OpenAI base URL is the listener.
fn client(listener: &Listener) -> Realtime {
    let yaml = format!(
        "api_base_url: {}/v1\napi_key: {KEY}\n",
        listener.url("http")
    );
    Realtime::from_settings(&settings(&yaml), Redactor::new())
}

/// An upgrade answered with an API error instead.
fn http_error(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn a_session_address_keeps_foreign_parameters_and_replaces_the_session_kind() {
    for (endpoint, expected) in [
        (
            "wss://api.openai.com/v1/realtime",
            "wss://api.openai.com/v1/realtime?intent=transcription",
        ),
        (
            "https://gw.example/openai/realtime",
            "wss://gw.example/openai/realtime?intent=transcription",
        ),
        // 3.x appended `?intent=transcription` to whatever was stored.
        (
            "wss://host/realtime?api-version=1",
            "wss://host/realtime?api-version=1&intent=transcription",
        ),
        (
            "ws://host/realtime?model=gpt-realtime&deployment=live&intent=other",
            "ws://host/realtime?deployment=live&intent=transcription",
        ),
    ] {
        let url = session_url(endpoint, ("intent", "transcription")).unwrap();
        assert_eq!(url.as_str(), expected, "{endpoint}");
    }
    assert_eq!(
        session_url(
            "wss://host/realtime?intent=transcription",
            ("model", "gpt-realtime-2.1-mini")
        )
        .unwrap()
        .as_str(),
        "wss://host/realtime?model=gpt-realtime-2.1-mini"
    );
    assert_eq!(
        session_url("mailto:someone", ("intent", "transcription"))
            .unwrap_err()
            .kind(),
        "config"
    );
}

#[test]
fn token_counts_are_split_into_the_classes_that_are_billed_apart() {
    // A reading by gpt-realtime-2.1-mini, whose audio output costs more
    // than eight times its text output. One count for both, as it once
    // was, could only be priced as text.
    let reading = json!({
        "total_tokens": 275,
        "input_tokens": 127,
        "output_tokens": 148,
        "input_token_details": {
            "cached_tokens": 100,
            "text_tokens": 119,
            "audio_tokens": 8,
            "cached_tokens_details": {"text_tokens": 96, "audio_tokens": 4},
        },
        "output_token_details": {"text_tokens": 36, "audio_tokens": 112},
    });
    let usage = token_usage(&reading).unwrap();
    assert_eq!(
        usage,
        RealtimeUsage {
            text: Usage {
                input: 23,
                cached_input: 96,
                output: 36,
                ..Usage::default()
            },
            audio: Usage {
                input: 4,
                cached_input: 4,
                output: 112,
                ..Usage::default()
            },
        }
    );
    // Nothing the service counted is lost or counted twice.
    assert_eq!(
        usage.text.prompt_tokens() + usage.audio.prompt_tokens(),
        127
    );
    assert_eq!(usage.text.output + usage.audio.output, 148);

    // A transcript: audio in, text out.
    let transcript = json!({
        "type": "tokens",
        "total_tokens": 46,
        "input_tokens": 40,
        "input_token_details": {"text_tokens": 10, "audio_tokens": 30},
        "output_tokens": 6,
    });
    assert_eq!(
        token_usage(&transcript),
        Some(RealtimeUsage {
            text: Usage {
                input: 10,
                output: 6,
                ..Usage::default()
            },
            audio: Usage {
                input: 30,
                ..Usage::default()
            },
        })
    );
}

#[test]
fn token_counts_without_details_or_with_impossible_ones_still_add_up() {
    // A compatible server that reports totals only: all of it is text.
    let totals = json!({"input_tokens": 12, "output_tokens": 30});
    assert_eq!(
        token_usage(&totals),
        Some(RealtimeUsage {
            text: Usage {
                input: 12,
                output: 30,
                ..Usage::default()
            },
            audio: Usage::default(),
        })
    );

    let impossible = json!({
        "input_tokens": 10,
        "output_tokens": 5,
        "input_token_details": {
            "cached_tokens": 50,
            "audio_tokens": 40,
            "cached_tokens_details": {"audio_tokens": 45},
        },
        "output_token_details": {"audio_tokens": 9},
    });
    let usage = token_usage(&impossible).unwrap();
    assert_eq!(usage.text.prompt_tokens() + usage.audio.prompt_tokens(), 10);
    assert_eq!(usage.text.output + usage.audio.output, 5);

    // A transcription model billed by the minute reports no tokens.
    assert_eq!(
        token_usage(&json!({"type": "duration", "seconds": 12.3})),
        None
    );
    assert_eq!(token_usage(&Value::Null), None);
}

#[test]
fn speech_goes_where_the_speech_settings_point_and_never_to_the_live_address() {
    let address = |client: &Realtime| {
        session_url(&client.speech_endpoint, ("model", "m"))
            .unwrap()
            .to_string()
    };

    let defaults = Realtime::from_settings(&settings("api_key: sk-x\n"), Redactor::new());
    assert_eq!(
        defaults.transcription_endpoint,
        "wss://api.openai.com/v1/realtime"
    );
    assert_eq!(
        address(&defaults),
        "wss://api.openai.com/v1/realtime?model=m"
    );

    let custom = Realtime::from_settings(
        &settings(
            "realtime_url: wss://live.example/realtime\nt2s_base_url: https://tts.example/v1/\n",
        ),
        Redactor::new(),
    );
    assert_eq!(custom.transcription_endpoint, "wss://live.example/realtime");
    assert_eq!(address(&custom), "wss://tts.example/v1/realtime?model=m");

    // `realtime_url` is the address for live transcription. With only that
    // set, 3.3 sent speech requests to `api_base_url`, and a text to read
    // aloud, with the OpenAI key beside it, still goes nowhere else.
    let live_only = Realtime::from_settings(
        &settings("realtime_url: wss://live.example/realtime\n"),
        Redactor::new(),
    );
    assert_eq!(
        live_only.transcription_endpoint,
        "wss://live.example/realtime"
    );
    assert_eq!(
        address(&live_only),
        "wss://api.openai.com/v1/realtime?model=m"
    );

    let own_base = Realtime::from_settings(
        &settings(
            "api_base_url: http://localhost:8080/v1/\nrealtime_url: wss://live.example/realtime\n",
        ),
        Redactor::new(),
    );
    assert_eq!(
        address(&own_base),
        "ws://localhost:8080/v1/realtime?model=m"
    );

    let already_realtime = Realtime::from_settings(
        &settings("t2s_base_url: https://tts.example/v1/realtime\n"),
        Redactor::new(),
    );
    assert_eq!(
        address(&already_realtime),
        "wss://tts.example/v1/realtime?model=m"
    );
}
