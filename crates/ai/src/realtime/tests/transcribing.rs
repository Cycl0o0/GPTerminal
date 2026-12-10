//! Live transcription sessions.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::error::TimeoutStage;

const ITEM: &str = "conversation.item.input_audio_transcription";

fn options(model: &str) -> TranscriptionOptions {
    TranscriptionOptions {
        model: model.to_owned(),
        ..TranscriptionOptions::default()
    }
}

/// `millis` of a square wave, far above the level that counts as speech.
fn speech(millis: usize) -> Bytes {
    let samples = SAMPLE_RATE as usize * millis / 1000;
    (0..samples)
        .flat_map(|index| {
            let sample: i16 = if index % 2 == 0 { 8000 } else { -8000 };
            sample.to_le_bytes()
        })
        .collect()
}

fn silence(millis: usize) -> Bytes {
    Bytes::from(vec![0u8; SAMPLE_RATE as usize * 2 * millis / 1000])
}

/// Audio that the test feeds by hand; dropping the sender ends it.
fn microphone() -> (
    mpsc::UnboundedSender<Bytes>,
    impl Stream<Item = Bytes> + Send + 'static,
) {
    let (feed, chunks) = mpsc::unbounded_channel();
    let audio = stream::unfold(chunks, |mut chunks| async move {
        chunks.recv().await.map(|chunk| (chunk, chunks))
    });
    (feed, audio)
}

/// Plays the service's part of opening a session and returns the
/// `session.update` the client sent.
async fn accept_session(peer: &mut Peer) -> Value {
    let update = peer.receive().await;
    peer.send(json!({"type": "session.updated", "event_id": "event_1", "session": {"type": "transcription"}}))
        .await;
    update
}

/// The audio of the next `input_audio_buffer.append`.
async fn appended(peer: &mut Peer) -> Vec<u8> {
    let event = peer.receive().await;
    assert_eq!(event["type"], "input_audio_buffer.append", "{event}");
    BASE64.decode(event["audio"].as_str().unwrap()).unwrap()
}

fn committed(item: &str) -> Value {
    json!({"type": "input_audio_buffer.committed", "event_id": "event_2", "previous_item_id": null, "item_id": item})
}

fn delta(item: &str, text: &str) -> Value {
    json!({"type": format!("{ITEM}.delta"), "item_id": item, "content_index": 0, "delta": text})
}

fn completed(item: &str, transcript: &str) -> Value {
    json!({"type": format!("{ITEM}.completed"), "item_id": item, "content_index": 0, "transcript": transcript})
}

async fn collect(mut events: TranscriptStream) -> (Vec<TranscriptEvent>, Option<AiError>) {
    let mut seen = Vec::new();
    while let Some(item) = within(events.next()).await {
        match item {
            Ok(event) => seen.push(event),
            Err(error) => {
                assert!(
                    within(events.next()).await.is_none(),
                    "an error ends the session"
                );
                return (seen, Some(error));
            }
        }
    }
    (seen, None)
}

/// The error of a session that must not get as far as its events.
async fn refusal(client: &Realtime, options: &TranscriptionOptions) -> AiError {
    let attempt = client.transcribe(options, stream::empty(), CancellationToken::new());
    match within(attempt).await {
        Ok(_) => panic!("the session opened"),
        Err(error) => error,
    }
}

#[tokio::test]
async fn audio_goes_up_in_turns_and_transcripts_come_back() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    // The recorder runs a moment before anyone speaks: that is the room.
    let room = silence(100);
    let first = speech(300);
    let pause = silence(600);
    let second = speech(200);
    let chunks = vec![
        room.clone(),
        first.clone(),
        pause.clone(),
        Bytes::new(),
        second.clone(),
    ];

    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        let update = accept_session(&mut peer).await;
        assert_eq!(appended(&mut peer).await, room);
        assert_eq!(appended(&mut peer).await, first);
        assert_eq!(appended(&mut peer).await, pause);
        // Speech, then half a second of quiet: the client ends the turn.
        assert_eq!(
            peer.receive().await,
            json!({"type": "input_audio_buffer.commit"})
        );
        peer.send(committed("item_1")).await;
        peer.send(delta("item_1", "Hello,")).await;
        peer.send(delta("item_1", " world")).await;
        let mut done = completed("item_1", "Hello, world");
        done["usage"] = json!({
            "type": "tokens",
            "total_tokens": 46,
            "input_tokens": 40,
            "input_token_details": {"text_tokens": 10, "audio_tokens": 30},
            "output_tokens": 6,
        });
        peer.send(done).await;
        assert_eq!(appended(&mut peer).await, second);
        // The audio is over: what is left is the last turn.
        assert_eq!(
            peer.receive().await,
            json!({"type": "input_audio_buffer.commit"})
        );
        peer.send(committed("item_2")).await;
        // 3.x closed 1.5 seconds after the recording stopped, ready or not.
        peer.send(completed("item_2", "Bye.")).await;
        let (after, close) = peer.receive_until_close().await;
        (
            peer.target.clone(),
            peer.headers.clone(),
            update,
            after,
            close,
        )
    });

    let mut request = options("gpt-live-transcribe");
    request.language = Some(" fr ".to_owned());
    request.prompt = Some("terminal".to_owned());
    let events = client
        .transcribe(&request, stream::iter(chunks), CancellationToken::new())
        .await
        .unwrap();
    let (events, error) = collect(events).await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            TranscriptEvent::Delta {
                item: "item_1".into(),
                text: "Hello,".into()
            },
            TranscriptEvent::Delta {
                item: "item_1".into(),
                text: " world".into()
            },
            TranscriptEvent::Completed {
                item: "item_1".into(),
                text: "Hello, world".into(),
                usage: Some(RealtimeUsage {
                    text: Usage {
                        input: 10,
                        output: 6,
                        ..Usage::default()
                    },
                    audio: Usage {
                        input: 30,
                        ..Usage::default()
                    },
                }),
            },
            TranscriptEvent::Completed {
                item: "item_2".into(),
                text: "Bye.".into(),
                usage: None,
            },
        ]
    );

    let (target, headers, update, after, close) = within(service).await.unwrap();
    assert_eq!(target, "/v1/realtime?intent=transcription");
    assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
    assert!(!headers.contains_key("openai-beta"));
    assert_eq!(
        update,
        json!({
            "type": "session.update",
            "session": {
                "type": "transcription",
                "audio": {
                    "input": {
                        "format": {"type": "audio/pcm", "rate": 24000},
                        "noise_reduction": {"type": "near_field"},
                        "transcription": {
                            "model": "gpt-live-transcribe",
                            "languages": ["fr"],
                            "prompt": "terminal",
                        },
                        "turn_detection": null,
                    },
                },
            },
        })
    );
    assert_eq!(after, Vec::<Value>::new());
    assert_eq!(close.map(|frame| frame.code), Some(CloseCode::Normal));
}

#[tokio::test]
async fn a_turn_the_service_ended_itself_is_not_committed_again() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        let update = accept_session(&mut peer).await;
        appended(&mut peer).await;
        appended(&mut peer).await;
        peer.send(json!({"type": "input_audio_buffer.speech_started", "item_id": "item_1"}))
            .await;
        peer.send(json!({"type": "input_audio_buffer.speech_stopped", "item_id": "item_1"}))
            .await;
        peer.send(committed("item_1")).await;
        peer.send(completed("item_1", "Server side turn.")).await;
        let (after, _) = peer.receive_until_close().await;
        (update, after)
    });

    let (feed, audio) = microphone();
    let mut events = client
        .transcribe(
            &options("gpt-4o-mini-transcribe"),
            audio,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    feed.send(speech(300)).unwrap();
    feed.send(silence(600)).unwrap();
    assert_eq!(
        within(events.next()).await,
        Some(Ok(TranscriptEvent::Completed {
            item: "item_1".into(),
            text: "Server side turn.".into(),
            usage: None,
        }))
    );
    // Stopping right after the service took the turn: 3.x committed anyway,
    // got "buffer empty" back and stopped listening.
    drop(feed);
    assert_eq!(within(events.next()).await, None);

    let (update, after) = within(service).await.unwrap();
    assert_eq!(
        update["session"]["audio"]["input"]["turn_detection"],
        json!({"type": "server_vad", "threshold": 0.5, "prefix_padding_ms": 300, "silence_duration_ms": 500})
    );
    assert_eq!(after, Vec::<Value>::new(), "no commit of an empty buffer");
}

#[tokio::test]
async fn an_empty_commit_is_not_the_end_of_the_session() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_session(&mut peer).await;
        appended(&mut peer).await;
        assert_eq!(
            peer.receive().await,
            json!({"type": "input_audio_buffer.commit"})
        );
        // The service had taken the turn a moment before the commit came.
        peer.send(committed("item_1")).await;
        peer.send(json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "code": "input_audio_buffer_commit_empty",
                "message": "Error committing input audio buffer: buffer too small.",
            },
        }))
        .await;
        peer.send(completed("item_1", "Kept.")).await;
        peer.receive_until_close().await;
    });
    let events = client
        .transcribe(
            &options("gpt-4o-transcribe"),
            stream::iter([speech(200)]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let (events, error) = collect(events).await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [TranscriptEvent::Completed {
            item: "item_1".into(),
            text: "Kept.".into(),
            usage: None,
        }]
    );
    within(service).await.unwrap();
}

#[tokio::test]
async fn a_configuration_the_service_rejects_fails_before_recording_starts() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        peer.send(json!({"type": "session.created", "session": {}}))
            .await;
        peer.receive().await;
        peer.send(json!({
            "type": "error",
            "event_id": "event_890",
            "error": {
                "type": "invalid_request_error",
                "code": "model_not_found",
                "message": "The model `gpt-nope-transcribe` does not exist.",
                "param": null,
            },
        }))
        .await;
        peer.receive_until_close().await;
    });
    // 3.x kept recording and showed this only after Ctrl+C.
    let error = refusal(&client, &options("gpt-nope-transcribe")).await;
    assert_eq!(
        error.to_string(),
        "openai API error: The model `gpt-nope-transcribe` does not exist."
    );
    assert!(!error.is_retryable());
    within(service).await.unwrap();
}

#[tokio::test]
async fn a_service_that_does_not_confirm_the_session_is_not_a_connection_that_failed() {
    let listener = Listener::bind().await;
    let mut client = client(&listener);
    client.confirm_limit = Duration::from_millis(150);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        peer.send(json!({"type": "session.created", "session": {}}))
            .await;
        let update = peer.receive().await;
        assert_eq!(update["type"], "session.update");
        // Connected, configured, and then nothing that says so.
        peer.send(json!({"type": "rate_limits.updated", "rate_limits": []}))
            .await;
        peer.receive_until_close().await;
    });
    let error = refusal(&client, &options("gpt-live-transcribe")).await;
    // Once "timed out connecting to the provider", with the advice to try
    // again, about a connection that was up.
    assert_eq!(
        error.to_string(),
        "the realtime service did not confirm the transcription session"
    );
    assert_eq!(error.kind(), "config");
    assert!(!error.is_retryable());
    assert_eq!(
        error.hint().as_deref(),
        Some(
            "check that realtime_url speaks the Realtime API and that it knows the transcription model"
        )
    );
    within(service).await.unwrap();
}

#[tokio::test]
async fn a_server_that_confirms_under_the_older_name_is_understood() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        peer.receive().await;
        peer.send(json!({"type": "transcription_session.updated", "session": {}}))
            .await;
        appended(&mut peer).await;
        peer.receive().await;
        peer.send(committed("item_1")).await;
        peer.send(completed("item_1", "Heard.")).await;
        peer.receive_until_close().await;
    });
    let events = client
        .transcribe(
            &options("gpt-live-transcribe"),
            stream::iter([speech(200)]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let (events, error) = collect(events).await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [TranscriptEvent::Completed {
            item: "item_1".into(),
            text: "Heard.".into(),
            usage: None,
        }]
    );
    within(service).await.unwrap();
}

/// A service that confirms the session and then reads nothing more, as a
/// dead link or a stalled server looks from here. It lets go of the
/// connection when the returned sender is used.
fn deaf_service(listener: Listener) -> (oneshot::Sender<()>, JoinHandle<()>) {
    let (finished, wait) = oneshot::channel::<()>();
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_session(&mut peer).await;
        let _ = wait.await;
        drop(peer);
    });
    (finished, service)
}

/// 20 seconds of audio in one chunk: a megabyte, of which a few fill every
/// buffer between the two ends of a local connection.
fn long_take() -> Bytes {
    speech(20_000)
}

#[tokio::test]
async fn a_service_that_stops_taking_audio_ends_the_session() {
    let listener = Listener::bind().await;
    let mut client = client(&listener);
    client.write_limit = Duration::from_millis(200);
    let (finished, service) = deaf_service(listener);
    let mut events = client
        .transcribe(
            &options("gpt-4o-transcribe"),
            stream::repeat(long_take()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    // The audio never ends and the service says nothing, so only the write
    // that is stuck can end this session.
    assert_eq!(
        within(events.next()).await,
        Some(Err(AiError::Timeout {
            stage: TimeoutStage::Response
        }))
    );
    finished.send(()).unwrap();
    assert_eq!(within(events.next()).await, None);
    within(service).await.unwrap();
}

#[tokio::test]
async fn a_session_stuck_in_a_write_can_still_be_cancelled() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let cancel = CancellationToken::new();
    let (finished, service) = deaf_service(listener);
    let (feed, chunks) = mpsc::channel::<Bytes>(1);
    let audio = stream::unfold(chunks, |mut chunks| async move {
        chunks.recv().await.map(|chunk| (chunk, chunks))
    });
    let mut events = client
        .transcribe(&options("gpt-4o-transcribe"), audio, cancel.clone())
        .await
        .unwrap();

    let take = long_take();
    let feeding = async {
        // The session takes a chunk only when the one before is written.
        // Once it takes no more, it is stuck in a write, where a cancelled
        // session used to stay: the write deadline is ten seconds away.
        let patience = Duration::from_millis(250);
        while let Ok(Ok(())) = tokio::time::timeout(patience, feed.send(take.clone())).await {}
        cancel.cancel();
    };
    let (first, ()) = within(async { tokio::join!(events.next(), feeding) }).await;
    assert_eq!(first, Some(Err(AiError::Cancelled)));
    finished.send(()).unwrap();
    assert_eq!(within(events.next()).await, None);
    within(service).await.unwrap();
}

#[tokio::test]
async fn a_fatal_event_ends_the_session_while_audio_is_still_coming() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_session(&mut peer).await;
        appended(&mut peer).await;
        peer.send(json!({
            "type": "error",
            "error": {"type": "server_error", "code": "session_expired", "message": "Your session hit the maximum duration."},
        }))
        .await;
        peer.receive_until_close().await.1
    });
    let (feed, audio) = microphone();
    let events = client
        .transcribe(
            &options("gpt-live-transcribe"),
            audio,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    feed.send(speech(100)).unwrap();
    let (events, error) = collect(events).await;
    assert_eq!(events, []);
    assert_eq!(
        error.unwrap().to_string(),
        "openai API error: Your session hit the maximum duration."
    );
    let close = within(service).await.unwrap();
    assert_eq!(close.map(|frame| frame.code), Some(CloseCode::Normal));
    // Only now does the microphone stop: the session did not wait for it.
    drop(feed);
}

#[tokio::test]
async fn a_segment_that_fails_is_reported_and_the_session_goes_on() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_session(&mut peer).await;
        appended(&mut peer).await;
        peer.receive().await;
        peer.send(committed("item_1")).await;
        peer.send(json!({
            "type": format!("{ITEM}.failed"),
            "item_id": "item_1",
            "content_index": 0,
            "error": {
                "type": "transcription_error",
                "code": "audio_unintelligible",
                "message": "The audio could not be transcribed.",
                "param": null,
            },
        }))
        .await;
        peer.receive_until_close().await;
    });
    let events = client
        .transcribe(
            &options("gpt-live-transcribe"),
            stream::iter([speech(200)]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let (events, error) = collect(events).await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [TranscriptEvent::Failed {
            item: "item_1".into(),
            message: "The audio could not be transcribed.".into(),
        }]
    );
    within(service).await.unwrap();
}

#[tokio::test]
async fn a_transcript_that_never_comes_is_given_up_after_the_limit() {
    let listener = Listener::bind().await;
    let mut client = client(&listener);
    client.drain_limit = Duration::from_millis(150);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_session(&mut peer).await;
        appended(&mut peer).await;
        peer.receive().await;
        peer.send(committed("item_1")).await;
        peer.send(delta("item_1", "Almost")).await;
        peer.receive_until_close().await;
    });
    let events = client
        .transcribe(
            &options("gpt-live-transcribe"),
            stream::iter([speech(200)]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let (events, error) = collect(events).await;
    assert_eq!(
        events,
        [TranscriptEvent::Delta {
            item: "item_1".into(),
            text: "Almost".into()
        }]
    );
    assert_eq!(
        error,
        Some(AiError::Timeout {
            stage: TimeoutStage::Response
        })
    );
    within(service).await.unwrap();
}

#[tokio::test]
async fn too_little_audio_for_a_turn_is_not_committed() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_session(&mut peer).await;
        appended(&mut peer).await;
        peer.receive_until_close().await.0
    });
    // 50 ms: the service answers a commit of less than 100 ms with an error.
    let events = client
        .transcribe(
            &options("gpt-live-transcribe"),
            stream::iter([speech(50)]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(collect(events).await, (vec![], None));
    assert_eq!(within(service).await.unwrap(), Vec::<Value>::new());
}

#[tokio::test]
async fn a_stored_url_keeps_its_query_and_a_custom_endpoint_needs_no_key() {
    let listener = Listener::bind().await;
    let yaml = format!(
        "realtime_url: {}/custom/realtime?api-version=1\n",
        listener.url("http")
    );
    let client = Realtime::from_settings(&settings(&yaml), Redactor::new());
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_session(&mut peer).await;
        peer.receive_until_close().await;
        (peer.target.clone(), peer.headers.clone())
    });
    let events = client
        .transcribe(
            &options("gpt-live-transcribe"),
            stream::empty(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(collect(events).await, (vec![], None));
    let (target, headers) = within(service).await.unwrap();
    assert_eq!(
        target,
        "/custom/realtime?api-version=1&intent=transcription"
    );
    assert!(!headers.contains_key("authorization"));
}

#[tokio::test]
async fn openai_itself_is_not_called_without_a_key() {
    let client = Realtime::from_settings(&settings(""), Redactor::new());
    let error = refusal(&client, &options("gpt-live-transcribe")).await;
    assert_eq!(error, AiError::missing_credential(ProviderKind::OpenAi));
}

#[tokio::test]
async fn a_refused_upgrade_reports_the_status_and_the_services_message() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        listener
            .refuse(&http_error(
                "401 Unauthorized",
                r#"{"error":{"message":"Incorrect API key provided.","type":"invalid_request_error","param":null,"code":"invalid_api_key"}}"#,
            ))
            .await;
    });
    // 3.x: "connect realtime websocket: ... bad status".
    let error = refusal(&client, &options("gpt-live-transcribe")).await;
    assert_eq!(
        error.to_string(),
        "openai API error 401: Incorrect API key provided."
    );
    assert_eq!(error.kind(), "auth");
    assert!(error.hint().unwrap().contains("api_key"));
    within(service).await.unwrap();
}

#[tokio::test]
async fn an_exhausted_quota_is_not_tried_again_and_a_rate_limit_is() {
    for (code, retryable) in [("insufficient_quota", false), ("rate_limit_exceeded", true)] {
        let listener = Listener::bind().await;
        let client = client(&listener);
        let service = tokio::spawn(async move {
            let body = json!({"error": {"message": "Slow down.", "code": code}}).to_string();
            listener
                .refuse(&http_error("429 Too Many Requests", &body))
                .await;
        });
        let error = refusal(&client, &options("gpt-live-transcribe")).await;
        assert_eq!(error.status(), Some(429));
        assert_eq!(error.is_retryable(), retryable, "{code}");
        within(service).await.unwrap();
    }
}

#[tokio::test]
async fn the_service_closing_the_session_is_an_error_with_its_reason() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_session(&mut peer).await;
        appended(&mut peer).await;
        peer.close("policy violation").await;
    });
    let (feed, audio) = microphone();
    let events = client
        .transcribe(
            &options("gpt-live-transcribe"),
            audio,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    feed.send(speech(100)).unwrap();
    let (events, error) = collect(events).await;
    assert_eq!(events, []);
    // 3.x reported the failed write of the next audio chunk instead.
    assert_eq!(
        error.unwrap().to_string(),
        "network error: the Realtime API closed the connection: policy violation"
    );
    within(service).await.unwrap();
}

#[tokio::test]
async fn a_secret_in_the_prompt_is_masked_before_it_is_sent() {
    let listener = Listener::bind().await;
    let yaml = format!(
        "api_base_url: {}/v1\napi_key: {KEY}\n",
        listener.url("http")
    );
    let redactor = Redactor::new().with_secrets(["wintergreen-harbour-42"]);
    let client = Realtime::from_settings(&settings(&yaml), redactor);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        let update = accept_session(&mut peer).await;
        peer.receive_until_close().await;
        update
    });
    let mut request = options("gpt-live-transcribe");
    request.prompt = Some("the host is wintergreen-harbour-42".to_owned());

    let events = client
        .transcribe(
            &request,
            stream::iter(Vec::<Bytes>::new()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(collect(events).await, (vec![], None));

    let update = within(service).await.unwrap();
    assert_eq!(
        update["session"]["audio"]["input"]["transcription"]["prompt"],
        format!("the host is {MASK}")
    );
}

#[tokio::test]
async fn cancelling_closes_the_session_at_once() {
    let listener = Listener::bind().await;
    let client = client(&listener);
    let service = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        accept_session(&mut peer).await;
        appended(&mut peer).await;
        peer.send(delta("item_1", "Half a sen")).await;
        peer.receive_until_close().await
    });
    let cancel = CancellationToken::new();
    let (feed, audio) = microphone();
    let mut events = client
        .transcribe(&options("gpt-live-transcribe"), audio, cancel.clone())
        .await
        .unwrap();
    feed.send(speech(300)).unwrap();
    assert_eq!(
        within(events.next()).await,
        Some(Ok(TranscriptEvent::Delta {
            item: "item_1".into(),
            text: "Half a sen".into()
        }))
    );
    cancel.cancel();
    assert_eq!(within(events.next()).await, Some(Err(AiError::Cancelled)));
    assert_eq!(within(events.next()).await, None);
    let (after, close) = within(service).await.unwrap();
    // No commit: a cancelled session does not ask for more transcripts.
    assert_eq!(after, Vec::<Value>::new());
    assert_eq!(close.map(|frame| frame.code), Some(CloseCode::Normal));
}

#[tokio::test]
async fn models_that_cannot_do_what_is_asked_are_refused_before_connecting() {
    let client = Realtime::from_settings(&settings("api_key: sk-x\n"), Redactor::new());

    // The value 3.x stored as `realtime_model`: a conversation model.
    let conversation_model = refusal(&client, &options("gpt-realtime")).await;
    assert_eq!(
        conversation_model.to_string(),
        "live transcription with the conversation model gpt-realtime is not supported with openai"
    );
    assert_eq!(
        conversation_model.hint().as_deref(),
        Some("use a transcription model such as gpt-live-transcribe")
    );

    let mut prompted = options("gpt-realtime-whisper");
    prompted.prompt = Some("names of plants".to_owned());
    let with_prompt = refusal(&client, &prompted).await;
    assert_eq!(
        with_prompt.to_string(),
        "a transcription prompt with gpt-realtime-whisper is not supported with openai"
    );
}
