//! Speech synthesis sessions.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::types::StopReason;

const MODEL: &str = "gpt-realtime-2.1-mini";

fn request(text: &str) -> SpeechRequest<'_> {
    SpeechRequest {
        model: MODEL,
        text,
        voice: "marin",
        speed: 1.0,
        instructions: None,
    }
}

/// Reads the three events that start a reading: the session configuration,
/// the script and the request for a response.
async fn accept_script(peer: &mut Peer) -> [Value; 3] {
    peer.send(json!({"type": "session.created", "session": {"type": "realtime"}}))
        .await;
    let update = peer.receive().await;
    peer.send(json!({"type": "session.updated", "session": {"type": "realtime"}}))
        .await;
    [update, peer.receive().await, peer.receive().await]
}

fn audio(pcm: &[u8]) -> Value {
    json!({
        "type": "response.output_audio.delta",
        "response_id": "resp_1",
        "item_id": "item_1",
        "output_index": 0,
        "content_index": 0,
        "delta": BASE64.encode(pcm),
    })
}

fn done(response: Value) -> Value {
    json!({"type": "response.done", "response": response})
}

/// Asks for `text` to be read by a service that answers with `events`.
async fn speak_to(events: Vec<Value>) -> Result<Speech, AiError> {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_script(&mut peer).await;
        for event in events {
            peer.send(event).await;
        }
        peer.receive_until_close().await;
    });
    let outcome = within(client.speak(&request("Hello."), CancellationToken::new())).await;
    within(service).await.unwrap();
    outcome
}

#[tokio::test]
async fn the_model_is_told_to_read_the_text_and_its_audio_is_collected() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        let sent = accept_script(&mut peer).await;
        peer.send(json!({"type": "response.created", "response": {"id": "resp_1"}}))
            .await;
        peer.send(audio(&[1, 0, 2, 0])).await;
        peer.send(json!({"type": "response.output_audio_transcript.delta", "delta": "What is"}))
            .await;
        peer.send(audio(&[3, 0, 4, 0, 5, 0])).await;
        peer.send(json!({"type": "response.output_audio.done", "response_id": "resp_1"}))
            .await;
        peer.send(done(json!({
            "id": "resp_1",
            "status": "completed",
            "usage": {
                "total_tokens": 275,
                "input_tokens": 127,
                "output_tokens": 148,
                "input_token_details": {"cached_tokens": 0, "text_tokens": 127, "audio_tokens": 0},
                "output_token_details": {"text_tokens": 36, "audio_tokens": 112},
            },
        })))
        .await;
        let (after, close) = peer.receive_until_close().await;
        (
            peer.target.clone(),
            peer.headers.clone(),
            sent,
            after,
            close,
        )
    });

    let question = SpeechRequest {
        instructions: Some(" calm and slow "),
        speed: 1.25,
        ..request("What is the capital of France?")
    };
    let speech = within(client.speak(&question, CancellationToken::new()))
        .await
        .unwrap();
    assert_eq!(speech.pcm, [1, 0, 2, 0, 3, 0, 4, 0, 5, 0]);
    assert_eq!(
        speech.usage,
        Some(RealtimeUsage {
            text: Usage {
                input: 127,
                output: 36,
                ..Usage::default()
            },
            audio: Usage {
                output: 112,
                ..Usage::default()
            },
        })
    );

    let (target, headers, [update, script, respond], after, close) = within(service).await.unwrap();
    assert_eq!(target, "/v1/realtime?model=gpt-realtime-2.1-mini");
    assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
    assert!(!headers.contains_key("openai-beta"));

    let instructions = update["session"]["instructions"].as_str().unwrap();
    assert!(
        instructions.contains("read it aloud exactly as written"),
        "{instructions}"
    );
    assert!(instructions.contains("Do not answer it"), "{instructions}");
    assert!(
        instructions.ends_with("\n\nSpeaking style: calm and slow"),
        "{instructions}"
    );
    assert_eq!(
        update,
        json!({
            "type": "session.update",
            "session": {
                "type": "realtime",
                "output_modalities": ["audio"],
                "instructions": instructions,
                "audio": {
                    "output": {
                        "format": {"type": "audio/pcm", "rate": 24000},
                        "voice": "marin",
                        "speed": 1.25,
                    },
                },
            },
        })
    );
    // The text is the whole user message: anything added to it would be read aloud.
    assert_eq!(
        script,
        json!({
            "type": "conversation.item.create",
            "item": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "What is the capital of France?"}],
            },
        })
    );
    assert_eq!(respond, json!({"type": "response.create"}));
    assert_eq!(after, Vec::<Value>::new());
    assert_eq!(close.map(|frame| frame.code), Some(CloseCode::Normal));
}

#[tokio::test]
async fn without_a_style_the_instructions_are_the_reading_rule_alone() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        let [update, ..] = accept_script(&mut peer).await;
        peer.send(audio(&[7, 0])).await;
        peer.send(done(json!({"status": "completed"}))).await;
        peer.receive_until_close().await;
        update
    });
    let speech = within(client.speak(&request("Hi."), CancellationToken::new()))
        .await
        .unwrap();
    assert_eq!(speech.pcm, [7, 0]);
    assert_eq!(speech.usage, None);
    let update = within(service).await.unwrap();
    let instructions = update["session"]["instructions"].as_str().unwrap();
    assert!(instructions.starts_with("You are a text-to-speech voice."));
    assert!(!instructions.contains("Speaking style"));
}

#[tokio::test]
async fn an_error_event_fails_the_reading() {
    let error = speak_to(vec![json!({
        "type": "error",
        "event_id": "event_890",
        "error": {
            "type": "invalid_request_error",
            "code": "invalid_value",
            "message": "Invalid value: 'marin'. Supported voices are listed in the documentation.",
            "param": "session.audio.output.voice",
        },
    })])
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "openai API error: Invalid value: 'marin'. Supported voices are listed in the documentation."
    );
}

#[tokio::test]
async fn a_response_that_did_not_complete_is_not_returned_as_speech() {
    let failed = speak_to(vec![
        audio(&[1, 0]),
        done(json!({
            "status": "failed",
            "status_details": {"type": "failed", "error": {"type": "server_error", "code": "server_error", "message": "The server had an error."}},
        })),
    ])
    .await
    .unwrap_err();
    assert_eq!(
        failed.to_string(),
        "openai API error: The server had an error."
    );

    let cut = speak_to(vec![
        audio(&[1, 0]),
        done(json!({
            "status": "incomplete",
            "status_details": {"type": "incomplete", "reason": "max_output_tokens"},
        })),
    ])
    .await
    .unwrap_err();
    assert_eq!(
        cut.to_string(),
        "reading a text this long in one piece with gpt-realtime-2.1-mini is not supported with openai"
    );
    // Not the advice to raise `max_tokens`: no such limit is sent.
    assert_eq!(
        cut.hint().as_deref(),
        Some("shorten the text, or split it and read the parts one by one")
    );

    let filtered = speak_to(vec![
        audio(&[1, 0]),
        done(json!({
            "status": "incomplete",
            "status_details": {"type": "incomplete", "reason": "content_filter"},
        })),
    ])
    .await
    .unwrap_err();
    assert_eq!(
        filtered,
        AiError::Incomplete {
            reason: StopReason::Filtered,
            detail: Some("content_filter".into()),
        }
    );

    let silent = speak_to(vec![done(json!({"status": "completed"}))])
        .await
        .unwrap_err();
    assert_eq!(silent, AiError::EmptyResponse);

    let garbled = speak_to(vec![
        json!({"type": "response.output_audio.delta", "delta": "not base64!"}),
    ])
    .await
    .unwrap_err();
    assert_eq!(garbled.kind(), "decode");
}

#[tokio::test]
async fn a_connection_lost_before_the_end_fails_the_reading() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_script(&mut peer).await;
        peer.send(audio(&[1, 0])).await;
    });
    let error = within(client.speak(&request("Hello."), CancellationToken::new()))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "network");
    within(service).await.unwrap();
}

#[tokio::test]
async fn cancelling_stops_a_reading_under_way() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_script(&mut peer).await;
        peer.send(audio(&[1, 0])).await;
        stop.cancel();
        peer.receive_until_close().await.1
    });
    let outcome = within(client.speak(&request("A long story."), cancel)).await;
    assert_eq!(outcome, Err(AiError::Cancelled));
    let close = within(service).await.unwrap();
    assert_eq!(close.map(|frame| frame.code), Some(CloseCode::Normal));
}

#[tokio::test]
async fn secrets_in_the_text_and_the_style_are_masked_before_they_are_sent() {
    let secret = "wintergreen-harbour-42";
    let redactor = || Redactor::new().with_secrets([secret]);
    let said = format!("The password is {secret}.");
    let style = format!("calm, as if reading {secret}");
    // Redaction is on unless the environment switched it off.
    for (switch, masked) in [(None, true), (Some("0"), false)] {
        let listener = Listener::bind().await;
        let dir = tempfile::tempdir().unwrap();
        let yaml = format!(
            "api_base_url: {}/v1\napi_key: {KEY}\n",
            listener.url("http")
        );
        std::fs::write(dir.path().join("config.yaml"), yaml).unwrap();
        let env: MapEnv = switch
            .map(|value| (gpterminal_core::settings::REDACT_VAR, value))
            .into_iter()
            .collect();
        let settings = Settings::load(&Paths::at(dir.path()), &env, &Overrides::default()).unwrap();
        let client = Realtime::from_settings(&settings, redactor());
        let service = tokio::spawn(async move {
            let mut peer = listener.accept().await;
            let frames = accept_script(&mut peer).await;
            peer.send(audio(&[9, 0])).await;
            peer.send(done(json!({"status": "completed"}))).await;
            peer.receive_until_close().await;
            frames
        });
        let request = SpeechRequest {
            instructions: Some(&style),
            ..request(&said)
        };

        within(client.speak(&request, CancellationToken::new()))
            .await
            .unwrap();

        let [update, script, _] = within(service).await.unwrap();
        let sent = if masked { MASK } else { secret };
        assert_eq!(
            script["item"]["content"][0]["text"],
            format!("The password is {sent}.")
        );
        let instructions = update["session"]["instructions"].as_str().unwrap();
        assert!(
            instructions.ends_with(&format!("Speaking style: calm, as if reading {sent}")),
            "{instructions}"
        );
    }
}

#[tokio::test]
async fn speech_uses_the_endpoint_of_the_speech_setting() {
    let listener = Listener::bind().await;
    let yaml = format!(
        "api_key: {KEY}\nrealtime_url: wss://elsewhere.invalid/realtime\nt2s_base_url: {}/tts/v1/\n",
        listener.url("http")
    );
    let client = Realtime::from_settings(&settings(&yaml), Redactor::new());
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_script(&mut peer).await;
        peer.send(audio(&[9, 0])).await;
        peer.send(done(json!({"status": "completed"}))).await;
        peer.receive_until_close().await;
        peer.target.clone()
    });
    let speech = within(client.speak(&request("Hi."), CancellationToken::new()))
        .await
        .unwrap();
    assert_eq!(speech.pcm, [9, 0]);
    assert_eq!(
        within(service).await.unwrap(),
        "/tts/v1/realtime?model=gpt-realtime-2.1-mini"
    );
}

#[tokio::test]
async fn a_text_to_read_is_not_sent_to_the_live_transcription_address() {
    let listener = Listener::bind().await;
    // Only the live address is set apart: speech stays with `api_base_url`.
    let yaml = format!(
        "api_key: {KEY}\napi_base_url: {}/v1\nrealtime_url: wss://elsewhere.invalid/realtime\n",
        listener.url("http")
    );
    let client = Realtime::from_settings(&settings(&yaml), Redactor::new());
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_script(&mut peer).await;
        peer.send(audio(&[9, 0])).await;
        peer.send(done(json!({"status": "completed"}))).await;
        peer.receive_until_close().await;
        peer.target.clone()
    });
    let speech = within(client.speak(&request("Hi."), CancellationToken::new()))
        .await
        .unwrap();
    assert_eq!(speech.pcm, [9, 0]);
    assert_eq!(
        within(service).await.unwrap(),
        "/v1/realtime?model=gpt-realtime-2.1-mini"
    );
}

#[tokio::test]
async fn a_speed_or_a_voice_the_realtime_models_lack_is_refused_before_connecting() {
    let client = Realtime::from_settings(&settings("api_key: sk-x\n"), Redactor::new());

    for speed in [0.2, 1.6, 4.0, f64::NAN] {
        let fast = SpeechRequest {
            speed,
            ..request("Hi.")
        };
        let error = within(client.speak(&fast, CancellationToken::new()))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), "unsupported", "{speed}");
        assert_eq!(
            error.hint().as_deref(),
            Some("use a speed between 0.25 and 1.5")
        );
    }

    let onyx = SpeechRequest {
        voice: "Onyx",
        ..request("Hi.")
    };
    let error = within(client.speak(&onyx, CancellationToken::new()))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "the voice onyx with gpt-realtime-2.1-mini is not supported with openai"
    );
    assert_eq!(
        error.hint().as_deref(),
        Some("use one of: alloy, ash, ballad, coral, echo, sage, shimmer, verse, marin, cedar")
    );
}
