//! `imagine`, `s2t` and `t2s` against stand-ins for OpenAI's endpoints:
//! the HTTP ones served by a mock server, the Realtime API by a WebSocket
//! server of the test's own, and the microphone by a script that writes
//! silence the way a recorder writes audio.

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::{self, Message};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::support::{Finished, Sandbox, finish};

const KEY: &str = "sk-test-0123456789abcdefghij";

async fn run_blocking(mut command: assert_cmd::Command) -> Finished {
    tokio::task::spawn_blocking(move || finish(&mut command))
        .await
        .expect("the run does not panic")
}

/// The binary with `args` after the global options that point it at
/// `base_url`.
fn against(sandbox: &Sandbox, base_url: &str, args: &[&str]) -> assert_cmd::Command {
    let mut all = vec!["--api-base-url", base_url, "--api-key", KEY];
    all.extend_from_slice(args);
    sandbox.run(&all)
}

fn workdir(sandbox: &Sandbox) -> PathBuf {
    sandbox
        .config_dir()
        .parent()
        .expect("the state directory is inside the sandbox")
        .to_path_buf()
}

fn usage(sandbox: &Sandbox) -> Value {
    let text = std::fs::read_to_string(sandbox.config_dir().join("usage.json"))
        .expect("usage.json is written");
    serde_json::from_str(&text).expect("usage.json is JSON")
}

fn json_body(request: &wiremock::Request) -> Value {
    serde_json::from_slice(&request.body).expect("a JSON body")
}

fn image_answer(images: &[(&[u8], Option<&str>)]) -> ResponseTemplate {
    let data: Vec<Value> = images
        .iter()
        .map(|(bytes, revised)| match revised {
            Some(revised) => json!({"b64_json": BASE64.encode(bytes), "revised_prompt": revised}),
            None => json!({"b64_json": BASE64.encode(bytes)}),
        })
        .collect();
    ResponseTemplate::new(200).set_body_json(json!({
        "created": 1,
        "data": data,
        "usage": {"input_tokens": 50, "output_tokens": 4000, "total_tokens": 4050},
    }))
}

#[tokio::test(flavor = "multi_thread")]
async fn imagine_uses_the_image_settings_and_never_replaces_an_image() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .respond_with(image_answer(&[(b"first png", None)]))
        .mount(&server)
        .await;
    let sandbox = Sandbox::new();
    sandbox.write_config("image_model: gpt-image-2.5-sunburst\nimage_size: 1536x1024\n");
    let base = format!("{}/v1", server.uri());

    let first = run_blocking(against(&sandbox, &base, &["imagine", "a", "lighthouse"])).await;
    assert_eq!(first.code, Some(0), "{}", first.stderr);
    assert_eq!(first.stdout, "Saved: image.png\n");
    let second = run_blocking(against(&sandbox, &base, &["imagine", "a lighthouse"])).await;
    assert_eq!(second.code, Some(0), "{}", second.stderr);
    assert_eq!(second.stdout, "Saved: image_1.png\n");

    let dir = workdir(&sandbox);
    assert_eq!(std::fs::read(dir.join("image.png")).unwrap(), b"first png");
    assert_eq!(
        std::fs::read(dir.join("image_1.png")).unwrap(),
        b"first png"
    );

    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].headers.get("authorization").unwrap(),
        &format!("Bearer {KEY}")
    );
    assert_eq!(
        json_body(&requests[0]),
        json!({
            "model": "gpt-image-2.5-sunburst",
            "prompt": "a lighthouse",
            "n": 1,
            "size": "1536x1024",
            "output_format": "png",
        })
    );

    let usage = usage(&sandbox);
    assert_eq!(usage["images_generated"], 2);
    assert_eq!(usage["command_usage"]["imagine"]["count"], 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn several_images_are_numbered_in_the_output_directory_with_their_prompts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .respond_with(image_answer(&[
            (b"one", Some("A lighthouse at dusk, in watercolour.")),
            (b"two", None),
        ]))
        .mount(&server)
        .await;
    let sandbox = Sandbox::new();
    let base = format!("{}/v1", server.uri());

    let run = run_blocking(against(
        &sandbox,
        &base,
        &[
            "imagine",
            "--n",
            "2",
            "--model",
            "dall-e-3",
            "--size",
            "1024x1792",
            "--output",
            "art/dusk",
            "lighthouse",
        ],
    ))
    .await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    // The directory as it was given, with the file name joined the way the
    // system joins it.
    let art = Path::new("art/dusk");
    assert_eq!(
        run.stdout,
        format!(
            "Saved: {}\nRevised prompt: A lighthouse at dusk, in watercolour.\nSaved: {}\n",
            art.join("image_1.png").display(),
            art.join("image_2.png").display()
        )
    );
    let dir = workdir(&sandbox).join(art);
    assert_eq!(std::fs::read(dir.join("image_2.png")).unwrap(), b"two");

    let requests = server.received_requests().await.expect("requests");
    let body = json_body(&requests[0]);
    assert_eq!(body["model"], "dall-e-3");
    assert_eq!(body["size"], "1024x1792");
    assert_eq!(body["n"], 2);
    // Models before GPT Image answer with a link unless asked for the data.
    assert_eq!(body["response_format"], "b64_json");
}

#[tokio::test(flavor = "multi_thread")]
async fn more_images_than_one_request_may_make_is_a_usage_error() {
    let server = MockServer::start().await;
    let sandbox = Sandbox::new();
    let run = run_blocking(against(
        &sandbox,
        &format!("{}/v1", server.uri()),
        &["imagine", "--n", "11", "a", "cat"],
    ))
    .await;
    assert_eq!(run.code, Some(2));
    assert!(run.stderr.contains("the most is 10"), "{}", run.stderr);
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// A recording in the sandbox, under a directory whose name must not reach
/// the endpoint.
fn recording(sandbox: &Sandbox) -> PathBuf {
    let dir = workdir(sandbox).join("private-recordings");
    std::fs::create_dir_all(&dir).expect("directory");
    let file = dir.join("meeting.mp3");
    std::fs::write(&file, b"ID3 not really audio").expect("write");
    file
}

fn body_text(request: &wiremock::Request) -> String {
    String::from_utf8_lossy(&request.body).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn s2t_prints_only_the_transcript_and_sends_only_the_file_name() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "text": "  Hello there.  ",
            "usage": {"type": "tokens", "input_tokens": 30, "output_tokens": 4},
        })))
        .mount(&server)
        .await;
    let sandbox = Sandbox::new();
    let file = recording(&sandbox);

    let run = run_blocking(against(
        &sandbox,
        &format!("{}/v1", server.uri()),
        &["s2t", file.to_str().unwrap(), "--language", "en"],
    ))
    .await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, "Hello there.\n");
    assert!(!run.stderr.contains('\u{1b}'));

    let requests = server.received_requests().await.expect("requests");
    let body = body_text(&requests[0]);
    assert!(body.contains("filename=\"meeting.mp3\""), "{body}");
    assert!(!body.contains("private-recordings"));
    assert!(body.contains("gpt-transcribe"));
    assert!(body.contains("name=\"languages[]\""));
    assert_eq!(
        usage(&sandbox)["model_usage"]["gpt-transcribe"]["input_tokens"],
        30
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_transcript_is_not_printed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "Saved words."})))
        .mount(&server)
        .await;
    let sandbox = Sandbox::new();
    let file = recording(&sandbox);
    let output = Path::new("notes").join("meeting.txt");

    let run = run_blocking(against(
        &sandbox,
        &format!("{}/v1", server.uri()),
        &[
            "s2t",
            file.to_str().unwrap(),
            "--format",
            "JSON",
            "--output",
            output.to_str().unwrap(),
        ],
    ))
    .await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, format!("Saved: {}\n", output.display()));
    assert_eq!(
        std::fs::read_to_string(workdir(&sandbox).join(&output)).unwrap(),
        "{\n  \"text\": \"Saved words.\"\n}\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_json_transcript_on_stdout_is_json_whatever_it_holds() {
    // DEL, a line separator and a right-to-left override: serde_json
    // writes them as they are, and the terminal printer respells them.
    let spoken = "abc\u{202e}def\u{2028}ghi\u{7f}";
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": spoken})))
        .mount(&server)
        .await;
    let sandbox = Sandbox::new();
    let file = recording(&sandbox);

    let run = run_blocking(against(
        &sandbox,
        &format!("{}/v1", server.uri()),
        &["s2t", "--format", "json", file.to_str().unwrap()],
    ))
    .await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let printed: Value = serde_json::from_str(&run.stdout).expect("stdout is JSON");
    assert_eq!(printed, json!({"text": spoken}));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_output_that_cannot_be_written_is_found_out_before_anything_is_paid_for() {
    let server = MockServer::start().await;
    let sandbox = Sandbox::new();
    let file = recording(&sandbox);
    std::fs::create_dir_all(workdir(&sandbox).join("taken.mp3")).expect("directory");
    let base = format!("{}/v1", server.uri());

    for args in [
        &["s2t", file.to_str().unwrap(), "--output", "taken.mp3"][..],
        &["t2s", "--output", "taken.mp3", "hello"],
    ] {
        let run = run_blocking(against(&sandbox, &base, args)).await;
        assert_eq!(run.code, Some(1), "{}", run.stderr);
        assert!(
            run.stderr.contains("taken.mp3 is a directory"),
            "{}",
            run.stderr
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[test]
fn realtime_speech_is_not_saved_under_the_name_of_another_format() {
    let sandbox = Sandbox::new();
    // Nothing listens there: a refusal that came after connecting would be
    // a connection error.
    let run = finish(&mut against(
        &sandbox,
        "http://127.0.0.1:9/v1",
        &[
            "t2s",
            "--model",
            "gpt-realtime-2.1-mini",
            "--output",
            "hello.mp3",
            "hi",
        ],
    ));
    assert_eq!(run.code, Some(1));
    assert!(
        run.stderr
            .contains("hello.mp3 is named for MP3 audio, and gpt-realtime-2.1-mini writes WAV"),
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains("name the file hello.wav"));
    assert!(!workdir(&sandbox).join("hello.mp3").exists());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_device_is_refused_as_audio_before_it_is_read() {
    let server = MockServer::start().await;
    let sandbox = Sandbox::new();
    let run = run_blocking(against(
        &sandbox,
        &format!("{}/v1", server.uri()),
        &["s2t", "/dev/zero"],
    ))
    .await;
    assert_eq!(run.code, Some(1));
    assert!(
        run.stderr.contains("/dev/zero is not a regular file"),
        "{}",
        run.stderr
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn imagine_finds_out_that_its_directory_takes_no_files_before_the_request() {
    use std::os::unix::fs::PermissionsExt as _;

    let server = MockServer::start().await;
    let sandbox = Sandbox::new();
    let locked = workdir(&sandbox).join("locked");
    std::fs::create_dir_all(&locked).expect("directory");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).expect("chmod");
    // Permissions do not stop the superuser; there is nothing to see then.
    let unlocked = std::fs::write(locked.join("probe"), "").is_ok();
    let run = if unlocked {
        None
    } else {
        Some(
            run_blocking(against(
                &sandbox,
                &format!("{}/v1", server.uri()),
                &["imagine", "--output", "locked", "--n", "2", "a lighthouse"],
            ))
            .await,
        )
    };
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let Some(run) = run else {
        return;
    };
    assert_eq!(run.code, Some(1));
    assert!(
        run.stderr
            .contains("cannot write into the directory locked"),
        "{}",
        run.stderr
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

fn chat_answer(text: &str) -> ResponseTemplate {
    let chunk =
        json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]});
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(format!("data: {chunk}\n\ndata: [DONE]\n\n"))
}

#[tokio::test(flavor = "multi_thread")]
async fn translation_without_a_whisper_model_goes_through_the_chat_model() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "Bonjour à tous."})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(chat_answer("Good morning, everyone."))
        .mount(&server)
        .await;
    let sandbox = Sandbox::new();
    let file = recording(&sandbox);

    let run = run_blocking(against(
        &sandbox,
        &format!("{}/v1", server.uri()),
        &["s2t", "--translate", file.to_str().unwrap()],
    ))
    .await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, "Good morning, everyone.\n");

    let requests = server.received_requests().await.expect("requests");
    let paths: Vec<&str> = requests.iter().map(|request| request.url.path()).collect();
    assert_eq!(paths, ["/v1/audio/transcriptions", "/v1/chat/completions"]);
    let chat = json_body(&requests[1]);
    let sent = chat["messages"].to_string();
    assert!(
        sent.contains("<transcript>\\nBonjour à tous.\\n</transcript>"),
        "{sent}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn translation_with_whisper_uses_the_translation_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/translations"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("1\n00:00:00,000 --> 00:00:01,000\nGood morning.\n\n"),
        )
        .mount(&server)
        .await;
    let sandbox = Sandbox::new();
    let file = recording(&sandbox);

    let run = run_blocking(against(
        &sandbox,
        &format!("{}/v1", server.uri()),
        &[
            "s2t",
            "--translate",
            "--format",
            "srt",
            "--model",
            "whisper-1",
            file.to_str().unwrap(),
        ],
    ))
    .await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "1\n00:00:00,000 --> 00:00:01,000\nGood morning.\n\n\n"
    );
    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 1);
    let body = body_text(&requests[0]);
    assert!(body.contains("whisper-1") && body.contains("srt"), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_cannot_translate_subtitles_fails_before_anything_is_sent() {
    let server = MockServer::start().await;
    let sandbox = Sandbox::new();
    let file = recording(&sandbox);
    let run = run_blocking(against(
        &sandbox,
        &format!("{}/v1", server.uri()),
        &[
            "s2t",
            "--translate",
            "--format",
            "vtt",
            "--model",
            "gpt-transcribe",
            file.to_str().unwrap(),
        ],
    ))
    .await;
    assert_eq!(run.code, Some(1));
    assert!(
        run.stderr
            .contains("gpt-transcribe cannot translate speech into vtt"),
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains("--model whisper-1"));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn t2s_writes_the_speech_endpoints_audio_whatever_the_chat_provider() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/speech"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"mp3 frames".to_vec()))
        .mount(&server)
        .await;
    let sandbox = Sandbox::new();
    // 3.x refused speech unless the chat provider was OpenAI.
    sandbox.write_config("provider: anthropic\nt2s_voice: cedar\n");

    let run = run_blocking(against(
        &sandbox,
        &format!("{}/v1", server.uri()),
        &["t2s", "--speed", "1.25", "The", "build", "finished."],
    ))
    .await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, "Saved: speech.mp3\n");
    assert_eq!(
        std::fs::read(workdir(&sandbox).join("speech.mp3")).unwrap(),
        b"mp3 frames"
    );
    let requests = server.received_requests().await.expect("requests");
    assert_eq!(
        json_body(&requests[0]),
        json!({
            "model": "gpt-4o-mini-tts",
            "input": "The build finished.",
            "voice": "cedar",
            "response_format": "mp3",
            "speed": 1.25,
        })
    );
}

/// What a stand-in Realtime API saw of one connection.
#[derive(Default)]
struct Session {
    /// The path and query of the WebSocket request.
    target: String,
    received: Vec<Value>,
}

/// A WebSocket server for one connection that answers each event the
/// client sends with the events `answer` returns.
struct RealtimeServer {
    address: String,
    thread: JoinHandle<Session>,
}

impl RealtimeServer {
    fn start(mut answer: impl FnMut(&Value) -> Vec<Value> + Send + 'static) -> RealtimeServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address").to_string();
        let thread = std::thread::spawn(move || {
            let mut session = Session::default();
            let Ok((stream, _)) = listener.accept() else {
                return session;
            };
            let mut target = String::new();
            let handshake = tungstenite::accept_hdr(
                stream,
                |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
                    target = request.uri().to_string();
                    Ok(response)
                },
            );
            let Ok(mut socket) = handshake else {
                return session;
            };
            session.target = target;
            loop {
                match socket.read() {
                    Ok(Message::Text(text)) => {
                        let event: Value = serde_json::from_str(text.as_str()).expect("JSON event");
                        for reply in answer(&event) {
                            if socket.send(Message::text(reply.to_string())).is_err() {
                                break;
                            }
                        }
                        session.received.push(event);
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            session
        });
        RealtimeServer { address, thread }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.address)
    }

    /// What the server saw. Called once the binary has exited: a server
    /// still waiting for its connection is given an empty one.
    fn finish(self) -> Session {
        let _ = TcpStream::connect(&self.address);
        self.thread.join().expect("the server does not panic")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn realtime_models_read_aloud_over_the_realtime_api_into_a_wav_file() {
    let pcm: Vec<u8> = (0..9_600u32).map(|n| (n % 251) as u8).collect();
    let audio = BASE64.encode(&pcm);
    let server = RealtimeServer::start(move |event| match event["type"].as_str() {
        Some("response.create") => vec![
            json!({"type": "response.output_audio.delta", "delta": audio}),
            json!({"type": "response.done", "response": {
                "status": "completed",
                "usage": {
                    "input_tokens": 120, "output_tokens": 400,
                    "input_token_details": {"audio_tokens": 0},
                    "output_token_details": {"audio_tokens": 390},
                },
            }}),
        ],
        _ => vec![],
    });
    let sandbox = Sandbox::new();

    let run = run_blocking(against(
        &sandbox,
        &server.base_url(),
        &["t2s", "--model", "gpt-realtime-2.1-mini", "hello", "there"],
    ))
    .await;
    let session = server.finish();
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, "Saved: speech.wav\n");
    assert!(run.stderr.contains("writing WAV"), "{}", run.stderr);

    let file = std::fs::read(workdir(&sandbox).join("speech.wav")).expect("speech.wav");
    assert_eq!(&file[..4], b"RIFF");
    assert_eq!(&file[44..], &pcm[..]);

    assert!(
        session.target.contains("model=gpt-realtime-2.1-mini"),
        "{}",
        session.target
    );
    let kinds: Vec<&str> = session
        .received
        .iter()
        .map(|event| event["type"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        kinds,
        [
            "session.update",
            "conversation.item.create",
            "response.create"
        ]
    );
    assert_eq!(
        session.received[0]["session"]["audio"]["output"]["voice"],
        "marin"
    );
    assert_eq!(
        session.received[1]["item"]["content"][0]["text"],
        "hello there"
    );
    assert_eq!(
        usage(&sandbox)["model_usage"]["gpt-realtime-2.1-mini"]["output_tokens"],
        400
    );
}

#[test]
fn live_transcription_writes_plain_text_only() {
    let sandbox = Sandbox::new();
    let run = finish(&mut against(
        &sandbox,
        "http://127.0.0.1:9/v1",
        &["s2t", "--mic", "--format", "srt"],
    ));
    assert_eq!(run.code, Some(2));
    assert!(
        run.stderr
            .contains("live transcription writes plain text only")
    );
}

#[cfg(unix)]
mod microphone {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;

    use gpterminal_exec::Program;
    use tokio::sync::oneshot;

    use super::*;

    /// A directory holding only a `sox` that runs `script`, to stand first
    /// on PATH.
    fn recorder(sandbox: &Sandbox, script: &str) -> String {
        let dir = workdir(sandbox).join("recorder");
        std::fs::create_dir_all(&dir).expect("directory");
        let sox = dir.join("sox");
        std::fs::write(&sox, format!("#!/bin/sh\n{script}\n")).expect("write");
        std::fs::set_permissions(&sox, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        format!("{}:/bin:/usr/bin", dir.display())
    }

    /// The service's side of one turn: taken when the client commits it.
    fn transcribe_on_commit(event: &Value) -> Vec<Value> {
        match event["type"].as_str() {
            Some("session.update") => vec![json!({"type": "session.updated"})],
            Some("input_audio_buffer.commit") => vec![
                json!({"type": "input_audio_buffer.committed", "item_id": "item_1"}),
                json!({"type": "conversation.item.input_audio_transcription.delta",
                       "item_id": "item_1", "delta": "Hello from"}),
                json!({"type": "conversation.item.input_audio_transcription.completed",
                       "item_id": "item_1", "transcript": "Hello from the microphone."}),
            ],
            _ => vec![],
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_recording_is_transcribed_after_the_recorder_ends() {
        let server = RealtimeServer::start(transcribe_on_commit);
        let sandbox = Sandbox::new();
        let path = recorder(&sandbox, "head -c 48000 /dev/zero");

        // No key: a server that is not OpenAI's needs none, live as well.
        let mut command = sandbox.run(&[
            "--api-base-url",
            &server.base_url(),
            "s2t",
            "--mic",
            "--recorder",
            "sox",
            "--output",
            "notes.txt",
        ]);
        command.env("PATH", path);
        let run = run_blocking(command).await;
        let session = server.finish();

        assert_eq!(run.code, Some(0), "{}", run.stderr);
        assert_eq!(run.stdout, "Hello from the microphone.\nSaved: notes.txt\n");
        assert!(
            run.stderr.contains("transcribed 1 turn from 1.0s of audio"),
            "{}",
            run.stderr
        );
        assert_eq!(
            std::fs::read_to_string(workdir(&sandbox).join("notes.txt")).unwrap(),
            "Hello from the microphone.\n"
        );

        assert!(
            session.target.contains("intent=transcription"),
            "{}",
            session.target
        );
        assert_eq!(
            session.received[0]["session"]["audio"]["input"]["transcription"]["model"],
            "gpt-live-transcribe"
        );
        let sent: usize = session
            .received
            .iter()
            .filter(|event| event["type"] == "input_audio_buffer.append")
            .map(|event| {
                BASE64
                    .decode(event["audio"].as_str().unwrap())
                    .unwrap()
                    .len()
            })
            .sum();
        assert_eq!(sent, 48_000);
        assert_eq!(usage(&sandbox)["audio_seconds"], 1.0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ctrl_c_stops_the_recording_and_keeps_what_was_said() {
        let (heard, audio_arrived) = oneshot::channel();
        let mut heard = Some(heard);
        let server = RealtimeServer::start(move |event| {
            if event["type"] == "input_audio_buffer.append"
                && let Some(heard) = heard.take()
            {
                let _ = heard.send(());
            }
            transcribe_on_commit(event)
        });
        let sandbox = Sandbox::new();
        let path = recorder(
            &sandbox,
            "while :; do head -c 4800 /dev/zero || exit 1; sleep 0.1; done",
        );
        let (set, removed) = sandbox.environment();
        let mut program = Program::new(env!("CARGO_BIN_EXE_gpterminal"))
            .args(["--api-base-url", &server.base_url(), "--api-key", KEY])
            .args(["s2t", "--mic", "--recorder", "sox"])
            .current_dir(workdir(&sandbox))
            .envs(set)
            .env("PATH", path);
        for name in removed {
            program = program.env_remove(name);
        }
        let mut child = program.spawn_piped().expect("start the binary");
        let mut stdout = child.stdout.take().expect("stdout");

        audio_arrived.await.expect("audio reaches the service");
        let pid = child.id().expect("running").to_string();
        let sent = Program::new("kill")
            .args(["-INT", &pid])
            .output()
            .await
            .expect("send the signal");
        assert!(sent.success(), "kill failed: {}", sent.stderr_text());

        let exit = tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await
            .expect("the binary ends after the transcript")
            .expect("wait");
        let mut printed = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut printed)
            .await
            .expect("read stdout");
        let session = server.finish();

        assert_eq!(exit.code, Some(0));
        assert_eq!(printed, "Hello from the microphone.\n");
        let last = session.received.last().expect("events");
        assert_eq!(last["type"], "input_audio_buffer.commit");
    }

    /// 3.x kept recording and saying "Listening" after the service had
    /// ended the session, until Ctrl-C.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_error_of_the_service_stops_the_recording_at_once() {
        let server = RealtimeServer::start(|event| match event["type"].as_str() {
            Some("session.update") => vec![json!({"type": "session.updated"})],
            Some("input_audio_buffer.append") => vec![json!({"type": "error", "error": {
                "type": "invalid_request_error",
                "code": "insufficient_quota",
                "message": "You exceeded your current quota.",
            }})],
            _ => vec![],
        });
        let sandbox = Sandbox::new();
        let path = recorder(
            &sandbox,
            "while :; do head -c 4800 /dev/zero || exit 1; sleep 0.1; done",
        );
        let mut command = against(
            &sandbox,
            &server.base_url(),
            &["s2t", "--mic", "--recorder", "sox"],
        );
        command.env("PATH", path);

        let run = tokio::time::timeout(Duration::from_secs(60), run_blocking(command))
            .await
            .expect("the command ends without a Ctrl-C");
        server.finish();
        assert_eq!(run.code, Some(1));
        assert!(
            run.stderr.contains("You exceeded your current quota."),
            "{}",
            run.stderr
        );
        assert_eq!(run.stdout, "");
    }

    /// The wait for the last words is bounded, and running out of it keeps
    /// what came rather than failing the session.
    #[tokio::test(flavor = "multi_thread")]
    async fn last_words_that_never_finish_leave_what_came_of_them() {
        let server = RealtimeServer::start(|event| match event["type"].as_str() {
            Some("session.update") => vec![json!({"type": "session.updated"})],
            Some("input_audio_buffer.commit") => vec![
                json!({"type": "input_audio_buffer.committed", "item_id": "item_1"}),
                json!({"type": "conversation.item.input_audio_transcription.delta",
                       "item_id": "item_1", "delta": "Hello from"}),
            ],
            _ => vec![],
        });
        let sandbox = Sandbox::new();
        let path = recorder(&sandbox, "head -c 48000 /dev/zero");
        let mut command = sandbox.run(&[
            "--api-base-url",
            &server.base_url(),
            "s2t",
            "--mic",
            "--recorder",
            "sox",
            "--output",
            "notes.txt",
        ]);
        command.env("PATH", path);

        // The wait for the transcript lasts ten seconds.
        let run = tokio::time::timeout(Duration::from_secs(60), run_blocking(command))
            .await
            .expect("the wait for the last words is bounded");
        server.finish();
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        assert_eq!(run.stdout, "Hello from\nSaved: notes.txt\n");
        assert!(
            run.stderr.contains(
                "the transcript of the end of the recording did not finish in time; the words \
                 that came are kept"
            ),
            "{}",
            run.stderr
        );
        assert!(
            run.stderr.contains("transcribed 1 turn from 1.0s of audio"),
            "{}",
            run.stderr
        );
        assert_eq!(
            std::fs::read_to_string(workdir(&sandbox).join("notes.txt")).unwrap(),
            "Hello from\n"
        );
    }

    #[test]
    fn an_output_that_is_a_directory_is_found_out_before_recording() {
        let sandbox = Sandbox::new();
        let path = recorder(&sandbox, "head -c 48000 /dev/zero");
        std::fs::create_dir_all(workdir(&sandbox).join("notes.txt")).expect("directory");
        // Nothing listens there: a refusal that came after connecting would
        // be a connection error.
        let mut command = against(
            &sandbox,
            "http://127.0.0.1:9/v1",
            &["s2t", "--mic", "--recorder", "SOX", "--output", "notes.txt"],
        );
        command.env("PATH", path);
        let run = finish(&mut command);
        assert_eq!(run.code, Some(1));
        assert!(
            run.stderr.contains("notes.txt is a directory"),
            "{}",
            run.stderr
        );
        assert_eq!(run.stdout, "");
    }

    #[test]
    fn a_missing_recorder_is_found_out_before_anything_starts() {
        let sandbox = Sandbox::new();
        let empty = workdir(&sandbox).join("empty");
        std::fs::create_dir_all(&empty).expect("directory");
        std::fs::write(workdir(&sandbox).join("notes.txt"), "earlier notes\n").expect("write");

        let mut command = against(
            &sandbox,
            "http://127.0.0.1:9/v1",
            &["s2t", "--mic", "--recorder", "sox", "--output", "notes.txt"],
        );
        command.env("PATH", &empty);
        let run = finish(&mut command);
        assert_eq!(run.code, Some(1));
        assert!(
            run.stderr.contains("sox is not installed or not on PATH"),
            "{}",
            run.stderr
        );
        assert_eq!(
            std::fs::read_to_string(workdir(&sandbox).join("notes.txt")).unwrap(),
            "earlier notes\n"
        );
    }
}
