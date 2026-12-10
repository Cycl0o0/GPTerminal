//! The media endpoints against a local server that answers with the bodies
//! the API reference documents.

use std::sync::Mutex;
use std::time::Duration;

use gpterminal_core::redact::MASK;
use gpterminal_core::settings::Overrides;
use gpterminal_core::usage::BudgetExceeded;
use gpterminal_core::{MapEnv, Paths};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::client::RetryNotice;

/// A token in a vendor format the redactor knows by shape.
const KEY: &str = "sk-abcdefghij1234567890ABCD";

#[derive(Default)]
struct Ledger {
    records: Mutex<Vec<(String, TokenUsage)>>,
    /// Where each recorded call was said to have gone.
    endpoints: Mutex<Vec<EndpointKind>>,
    over_budget: Option<BudgetExceeded>,
}

impl Ledger {
    fn records(&self) -> Vec<(String, TokenUsage)> {
        self.records.lock().unwrap().clone()
    }

    fn endpoints(&self) -> Vec<EndpointKind> {
        self.endpoints.lock().unwrap().clone()
    }
}

impl UsageSink for Ledger {
    fn check_budget(&self) -> Result<(), BudgetExceeded> {
        self.over_budget.map_or(Ok(()), Err)
    }

    fn record(&self, model: &str, usage: TokenUsage, endpoint: EndpointKind) {
        self.records.lock().unwrap().push((model.to_owned(), usage));
        self.endpoints.lock().unwrap().push(endpoint);
    }
}

fn settings_from(yaml: &str) -> Settings {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.yaml"), yaml).unwrap();
    Settings::load(
        &Paths::at(dir.path()),
        &MapEnv::new(),
        &Overrides::default(),
    )
    .unwrap()
}

fn media_with(settings: &Settings) -> (Media, Arc<Ledger>) {
    let ledger = Arc::new(Ledger::default());
    let http = gpterminal_core::http::client_without_proxy().unwrap();
    let redactor = Redactor::for_session(&MapEnv::new(), settings);
    let mut media = Media::from_settings(settings, http, redactor, ledger.clone());
    media.policy.first_delay = Duration::from_millis(1);
    (media, ledger)
}

/// Media whose three features all go to `server`, with `extra` settings.
fn media_at(server: &MockServer, extra: &str) -> (Media, Arc<Ledger>) {
    let yaml = format!(
        "api_key: sk-test-key\napi_base_url: {}/v1\n{extra}",
        server.uri()
    );
    media_with(&settings_from(&yaml))
}

async fn serve(route: &str, response: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(response)
        .mount(&server)
        .await;
    server
}

async fn sent_json(server: &MockServer) -> Value {
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "expected exactly one request");
    requests[0].body_json().unwrap()
}

/// The multipart body of the one request the server received.
async fn sent_form(server: &MockServer) -> String {
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "expected exactly one request");
    String::from_utf8_lossy(&requests[0].body).into_owned()
}

/// The value of a text field of a multipart body.
fn field(form: &str, name: &str) -> Option<String> {
    let (_, after) = form.split_once(&format!("name=\"{name}\"\r\n\r\n"))?;
    let (value, _) = after.split_once("\r\n--")?;
    Some(value.to_owned())
}

fn not_found(model: &str) -> ResponseTemplate {
    ResponseTemplate::new(404).set_body_json(json!({
        "error": {
            "message": format!("The model `{model}` does not exist or you do not have access to it."),
            "type": "invalid_request_error", "param": null, "code": "model_not_found"
        }
    }))
}

fn picture(prompt: &str) -> ImageRequest {
    ImageRequest {
        prompt: prompt.to_owned(),
        model: None,
        size: None,
        count: 1,
    }
}

fn recording(name: &str) -> TranscriptionRequest {
    TranscriptionRequest {
        audio: Bytes::from_static(b"RIFF....WAVEfmt "),
        file_name: name.to_owned(),
        model: None,
        language: None,
        prompt: None,
        format: TranscriptFormat::Text,
        translate: false,
    }
}

fn sentence(input: &str) -> SpeechRequest {
    SpeechRequest {
        input: input.to_owned(),
        model: None,
        voice: None,
        instructions: None,
        format: SpeechFormat::Mp3,
        speed: 1.0,
    }
}

fn transcript_json() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "text": " Deploy completed successfully.\n",
        "languages": [{"code": "en"}],
        "usage": {"type": "tokens", "input_tokens": 140, "output_tokens": 12, "total_tokens": 152,
                  "input_token_details": {"audio_tokens": 130, "text_tokens": 10}}
    }))
}

#[tokio::test]
async fn an_image_is_generated_with_the_configured_model_and_size() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .and(header("authorization", "Bearer sk-test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created": 1713833628,
            "data": [{"b64_json": "iVBORw0KGgo="}, {"b64_json": "/9j/4AAQ"}],
            "output_format": "webp",
            "usage": {"total_tokens": 100, "input_tokens": 50, "output_tokens": 50,
                      "input_tokens_details": {"text_tokens": 10, "image_tokens": 40}}
        })))
        .mount(&server)
        .await;
    let (media, ledger) = media_at(
        &server,
        "image_model: gpt-image-2.6-sunburst\nimage_size: 1536x1024\n",
    );
    let request = ImageRequest {
        count: 2,
        ..picture("a lighthouse at dusk")
    };

    let images = media
        .generate_images(&request, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(
        sent_json(&server).await,
        json!({
            "model": "gpt-image-2.6-sunburst",
            "prompt": "a lighthouse at dusk",
            "n": 2,
            "size": "1536x1024",
            "output_format": "png"
        })
    );
    assert_eq!(
        images,
        [
            GeneratedImage {
                data: vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
                format: ImageFormat::Webp,
                revised_prompt: None,
            },
            GeneratedImage {
                data: vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10],
                format: ImageFormat::Webp,
                revised_prompt: None,
            },
        ]
    );
    assert_eq!(
        ledger.records(),
        vec![(
            "gpt-image-2.6-sunburst".to_owned(),
            TokenUsage {
                input: 50,
                output: 50,
                ..TokenUsage::default()
            }
        )]
    );
}

#[tokio::test]
async fn an_older_style_image_model_is_asked_for_base64_and_may_revise_the_prompt() {
    let server = serve(
        "/v1/images/generations",
        ResponseTemplate::new(200).set_body_json(json!({
            "created": 1713833628,
            "data": [{"b64_json": "iVBORw0KGgo=", "revised_prompt": "A tall lighthouse."}]
        })),
    )
    .await;
    let (media, _) = media_at(&server, "");
    let request = ImageRequest {
        model: Some("stable-diffusion-xl".to_owned()),
        size: Some("512x512".to_owned()),
        ..picture(&format!("a lighthouse, watermark {KEY}"))
    };

    let images = media
        .generate_images(&request, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(
        sent_json(&server).await,
        json!({
            "model": "stable-diffusion-xl",
            "prompt": format!("a lighthouse, watermark {MASK}"),
            "n": 1,
            "size": "512x512",
            "response_format": "b64_json"
        })
    );
    assert_eq!(images[0].format, ImageFormat::Png);
    assert_eq!(
        images[0].revised_prompt.as_deref(),
        Some("A tall lighthouse.")
    );
}

#[tokio::test]
async fn the_image_format_a_server_names_never_becomes_part_of_a_path() {
    let named = [
        (json!("jpeg"), "jpeg"),
        (json!("JPG"), "jpeg"),
        (json!("gif"), "gif"),
        (json!("svg"), "svg"),
        (json!("png/../../../../x"), "png"),
        (json!("png\\..\\..\\x"), "png"),
        (json!("exe"), "png"),
        (json!(null), "png"),
    ];
    for (output_format, extension) in named {
        let server = serve(
            "/v1/images/generations",
            ResponseTemplate::new(200).set_body_json(json!({
                "output_format": output_format,
                "data": [{"b64_json": "aGk="}]
            })),
        )
        .await;
        let (media, _) = media_at(&server, "");

        let images = media
            .generate_images(&picture("a lighthouse"), &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(images[0].format.as_str(), extension, "{output_format}");
    }
}

#[tokio::test]
async fn an_answer_larger_than_the_limit_is_refused_not_buffered() {
    let server = serve(
        "/v1/audio/speech",
        ResponseTemplate::new(200).set_body_bytes(vec![0u8; 1024 * 1024 + 1]),
    )
    .await;
    let (mut media, ledger) = media_at(&server, "");
    media.answer_limit = 1024 * 1024;

    let error = media
        .synthesize(&sentence("Hello."), &CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "cannot read the speech response: it is larger than 1 MiB"
    );
    assert_eq!(ledger.records(), vec![]);

    // Up to the limit an answer is taken whole.
    let server = serve(
        "/v1/audio/speech",
        ResponseTemplate::new(200).set_body_bytes(vec![7u8; 1024 * 1024]),
    )
    .await;
    let (mut media, _) = media_at(&server, "");
    media.answer_limit = 1024 * 1024;
    let audio = media
        .synthesize(&sentence("Hello."), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(audio.len(), 1024 * 1024);
}

#[tokio::test]
async fn images_do_not_depend_on_the_chat_provider_or_on_a_key() {
    let server = serve(
        "/images/generations",
        ResponseTemplate::new(200).set_body_json(json!({"data": [{"b64_json": "iVBORw0KGgo="}]})),
    )
    .await;
    let settings = settings_from(&format!(
        "provider: anthropic\nimage_base_url: {}/\n",
        server.uri()
    ));
    let (media, _) = media_with(&settings);

    let images = media
        .generate_images(&picture("a lighthouse"), &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(images.len(), 1);
    let requests = server.received_requests().await.unwrap();
    assert!(!requests[0].headers.contains_key("authorization"));

    // The other features still go to OpenAI, which does need a key.
    let error = media
        .synthesize(&sentence("Hello."), &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "no API key configured for openai");
    assert_eq!(
        error.hint().as_deref(),
        Some("run `gpterminal setup` or set OPENAI_API_KEY")
    );
}

#[tokio::test]
async fn a_prompt_and_the_key_do_not_follow_a_redirect() {
    let elsewhere = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": [{"b64_json": "iVBORw0KGgo="}]})),
        )
        .mount(&elsewhere)
        .await;
    let server = serve(
        "/v1/images/generations",
        ResponseTemplate::new(307).insert_header(
            "location",
            format!("{}/v1/images/generations", elsewhere.uri()),
        ),
    )
    .await;
    let (media, ledger) = media_at(&server, "");

    let error = media
        .generate_images(&picture("a lighthouse"), &CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(error.to_string(), "openai API error 307");
    assert!(error.hint().unwrap().starts_with("the endpoint redirects"));
    assert!(elsewhere.received_requests().await.unwrap().is_empty());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert!(ledger.records().is_empty());
}

#[tokio::test]
async fn an_image_request_that_cannot_work_is_not_sent() {
    let server = MockServer::start().await;
    let (media, ledger) = media_at(&server, "");
    let cancel = CancellationToken::new();

    for count in [0, 11] {
        let request = ImageRequest {
            count,
            ..picture("a lighthouse")
        };
        let error = media.generate_images(&request, &cancel).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("cannot generate {count} images: the number must be between 1 and 10")
        );
    }
    let error = media
        .generate_images(&picture("  "), &cancel)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "the image prompt is empty");

    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    assert_eq!(ledger.records(), vec![]);
}

#[tokio::test]
async fn an_answer_without_image_data_is_an_error_not_an_empty_file() {
    let answers = [
        (
            json!({"data": [{"url": "https://example.com/image.png"}]}),
            "cannot read the image response: the server sent a link instead of the image",
        ),
        (
            json!({"data": [{"b64_json": ""}]}),
            "cannot read the image response: an image has no data",
        ),
        (
            json!({"data": []}),
            "cannot read the image response: it holds no image",
        ),
    ];
    for (answer, message) in answers {
        let server = serve(
            "/v1/images/generations",
            ResponseTemplate::new(200).set_body_json(answer),
        )
        .await;
        let (media, _) = media_at(&server, "");

        let error = media
            .generate_images(&picture("a lighthouse"), &CancellationToken::new())
            .await
            .unwrap_err();

        assert_eq!(error.to_string(), message);
    }
}

#[tokio::test]
async fn a_blocked_prompt_says_what_to_do() {
    let server = serve(
        "/v1/images/generations",
        ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "type": "image_generation_user_error",
                "code": "moderation_blocked",
                "moderation_details": {"moderation_stage": "input", "categories": ["harassment"]}
            }
        })),
    )
    .await;
    let (media, _) = media_at(&server, "");

    let error = media
        .generate_images(&picture("something unkind"), &CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "openai API error 400 (moderation_blocked)"
    );
    assert_eq!(
        error.hint().as_deref(),
        Some("rephrase the prompt: OpenAI's moderation blocked it")
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_retired_model_or_endpoint_names_its_successor() {
    let cancel = CancellationToken::new();

    let server = serve("/v1/images/generations", not_found("gpt-image-1")).await;
    let (mut images, _) = media_at(&server, "image_model: gpt-image-1\n");
    images.images.kind = EndpointKind::Vendor;
    let error = images
        .generate_images(&picture("a lighthouse"), &cancel)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "openai API error 404: The model `gpt-image-1` does not exist or you do not have access to it."
    );
    assert_eq!(
        error.hint().as_deref(),
        Some(
            "run `gpterminal config set image_model gpt-image-2.6-flare`: OpenAI has shut down \
             its image models older than GPT Image 2.5"
        )
    );

    let server = serve("/v1/audio/speech", not_found("gpt-4o-mini-tts")).await;
    let (mut speech, _) = media_at(&server, "");
    speech.speech.kind = EndpointKind::Vendor;
    let error = speech
        .synthesize(&sentence("Hello."), &cancel)
        .await
        .unwrap_err();
    assert!(matches!(error, MediaError::Refused { .. }), "{error:?}");
    assert_eq!(
        error.hint().as_deref(),
        Some(
            "run `gpterminal config set t2s_model gpt-realtime-2.1-mini`: OpenAI retires every \
             model of its speech endpoint on 2027-01-06 in favour of the Realtime API"
        )
    );

    let server = serve("/v1/audio/transcriptions", not_found("whisper-1")).await;
    let (mut transcription, _) = media_at(&server, "s2t_model: whisper-1\n");
    transcription.transcription.kind = EndpointKind::Vendor;
    let error = transcription
        .transcribe(&recording("call.wav"), &cancel)
        .await
        .unwrap_err();
    assert_eq!(
        error.hint().as_deref(),
        Some(
            "run `gpterminal config set s2t_model gpt-transcribe`: OpenAI retires whisper-1 and \
             the gpt-4o transcription models on 2027-02-26"
        )
    );

    // The endpoint itself gone: a 410 without OpenAI's error body.
    let server = serve("/v1/audio/translations", ResponseTemplate::new(410)).await;
    let (mut translation, _) = media_at(&server, "");
    translation.transcription.kind = EndpointKind::Vendor;
    let request = TranscriptionRequest {
        translate: true,
        ..recording("call.wav")
    };
    let error = translation.transcribe(&request, &cancel).await.unwrap_err();
    assert_eq!(error.to_string(), "openai API error 410");
    assert_eq!(
        error.hint().as_deref(),
        Some(
            "transcribe the file with `gpterminal s2t` and pass the text to `gpterminal \
             translate`: OpenAI retires audio translation on 2027-02-26 and names no file-based \
             successor"
        )
    );
}

#[tokio::test]
async fn subtitles_have_no_successor_model_and_the_hint_says_so() {
    let cancel = CancellationToken::new();
    // whisper-1 chosen for the format with the setting at its default,
    // asked for by name, and configured: each time the way out is another
    // format or another server, never `gpt-transcribe`, which cannot write
    // subtitles and would only send the user back to whisper-1.
    let chosen = [
        ("", None),
        ("", Some("whisper-1")),
        ("s2t_model: whisper-1\n", None),
    ];
    for (settings, model) in chosen {
        let server = serve("/v1/audio/transcriptions", not_found("whisper-1")).await;
        let (mut media, _) = media_at(&server, settings);
        media.transcription.kind = EndpointKind::Vendor;
        let request = TranscriptionRequest {
            format: TranscriptFormat::Srt,
            model: model.map(str::to_owned),
            ..recording("call.wav")
        };

        let error = media.transcribe(&request, &cancel).await.unwrap_err();

        assert!(matches!(error, MediaError::Refused { .. }), "{error:?}");
        assert_eq!(
            error.hint().as_deref(),
            Some(
                "ask for `text` or `json`, or point `s2t_base_url` at a compatible server: \
                 OpenAI retires whisper-1 on 2027-02-26, and no other model of its writes srt"
            )
        );
    }
}

#[tokio::test]
async fn a_misspelt_model_is_not_told_it_was_retired() {
    let cancel = CancellationToken::new();
    let check = "check the model name against `gpterminal models`";

    let server = serve("/v1/audio/speech", not_found("gpt-4o-mini-tss")).await;
    let (mut media, _) = media_at(&server, "t2s_model: gpt-4o-mini-tss\n");
    media.speech.kind = EndpointKind::Vendor;
    let error = media
        .synthesize(&sentence("Hello."), &cancel)
        .await
        .unwrap_err();
    assert!(matches!(error, MediaError::Ai(_)), "{error:?}");
    assert_eq!(error.hint().as_deref(), Some(check));

    let server = serve("/v1/audio/transcriptions", not_found("wisper-1")).await;
    let (mut media, _) = media_at(&server, "s2t_model: wisper-1\n");
    media.transcription.kind = EndpointKind::Vendor;
    let error = media
        .transcribe(&recording("call.wav"), &cancel)
        .await
        .unwrap_err();
    assert_eq!(error.hint().as_deref(), Some(check));

    let server = serve("/v1/images/generations", not_found("gpt-imaeg-2.6-flare")).await;
    let (mut media, _) = media_at(&server, "image_model: gpt-imaeg-2.6-flare\n");
    media.images.kind = EndpointKind::Vendor;
    let error = media
        .generate_images(&picture("a lighthouse"), &cancel)
        .await
        .unwrap_err();
    assert_eq!(error.hint().as_deref(), Some(check));
}

#[tokio::test]
async fn another_server_s_404_keeps_its_own_meaning() {
    let server = serve("/v1/audio/speech", not_found("kokoro")).await;
    let (media, _) = media_at(&server, "t2s_model: kokoro\n");

    let error = media
        .synthesize(&sentence("Hello."), &CancellationToken::new())
        .await
        .unwrap_err();

    assert!(matches!(error, MediaError::Ai(_)), "{error:?}");
    assert_eq!(
        error.hint().as_deref(),
        Some("check the model name against `gpterminal models`")
    );

    // A compatible server may serve a model under any name.
    let server = serve(
        "/v1/audio/speech",
        ResponseTemplate::new(200).set_body_bytes(b"RIFF".to_vec()),
    )
    .await;
    let (local, _) = media_at(&server, "t2s_model: gpt-realtime-2.1-mini\n");
    let audio = local
        .synthesize(&sentence("Hello."), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(audio, b"RIFF");

    let server = serve("/v1/audio/transcriptions", not_found("gpt-transcribe")).await;
    let (mut current, _) = media_at(&server, "");
    current.transcription.kind = EndpointKind::Vendor;
    let error = current
        .transcribe(&recording("call.wav"), &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(error, MediaError::Ai(_)), "{error:?}");
}

#[tokio::test]
async fn a_deprecation_notice_in_another_status_is_understood_too() {
    let server = serve(
        "/v1/audio/speech",
        ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "message": "The model `tts-1` has been deprecated, learn more here: https://developers.openai.com/api/docs/deprecations",
                "type": "invalid_request_error", "param": "model", "code": null
            }
        })),
    )
    .await;
    let (mut media, _) = media_at(&server, "t2s_model: tts-1\nt2s_voice: nova\n");
    media.speech.kind = EndpointKind::Vendor;

    let error = media
        .synthesize(&sentence("Hello."), &CancellationToken::new())
        .await
        .unwrap_err();

    assert!(matches!(error, MediaError::Refused { .. }), "{error:?}");
    assert!(error.hint().unwrap().contains("gpt-realtime-2.1-mini"));

    // An ordinary bad request is not a retirement.
    let server = serve(
        "/v1/audio/speech",
        ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "Invalid voice 'bob'.", "type": "invalid_request_error", "param": "voice"}
        })),
    )
    .await;
    let (mut media, _) = media_at(&server, "");
    media.speech.kind = EndpointKind::Vendor;
    let error = media
        .synthesize(&sentence("Hello."), &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(error, MediaError::Ai(_)), "{error:?}");
    assert_eq!(error.hint(), None);
}

#[tokio::test]
async fn a_file_is_transcribed_to_plain_text() {
    let server = serve("/v1/audio/transcriptions", transcript_json()).await;
    let (media, ledger) = media_at(&server, "");
    let request = TranscriptionRequest {
        language: Some(" fr ".to_owned()),
        prompt: Some(format!("The speaker reads the key {KEY}.")),
        ..recording("/home/jane/private recordings/Meeting.WAV")
    };

    let transcript = media
        .transcribe(&request, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(transcript.content, "Deploy completed successfully.");
    assert_eq!(transcript.billed_audio, None, "billed by the token");
    let form = sent_form(&server).await;
    assert!(
        form.contains("name=\"file\"; filename=\"Meeting.WAV\"\r\n"),
        "only the file's own name is sent: {form}"
    );
    assert!(!form.contains("jane"), "{form}");
    assert!(
        form.to_lowercase().contains("content-type: audio/wav\r\n"),
        "{form}"
    );
    assert!(form.contains("RIFF....WAVEfmt "));
    assert_eq!(field(&form, "model").as_deref(), Some("gpt-transcribe"));
    assert_eq!(
        field(&form, "response_format").as_deref(),
        Some("json"),
        "text is taken out of the JSON every model returns"
    );
    assert_eq!(field(&form, "languages[]").as_deref(), Some("fr"));
    assert_eq!(field(&form, "language"), None);
    assert_eq!(
        field(&form, "prompt"),
        Some(format!("The speaker reads the key {MASK}."))
    );
    assert_eq!(
        ledger.records(),
        vec![(
            "gpt-transcribe".to_owned(),
            TokenUsage {
                input: 140,
                output: 12,
                ..TokenUsage::default()
            }
        )]
    );
}

#[tokio::test]
async fn a_transcription_billed_by_the_minute_is_left_for_the_caller_to_record() {
    let server = serve(
        "/v1/audio/transcriptions",
        ResponseTemplate::new(200).set_body_json(json!({
            "text": "Deploy completed.",
            "usage": {"type": "duration", "seconds": 12.3}
        })),
    )
    .await;
    let (media, ledger) = media_at(&server, "s2t_model: whisper-1\n");

    let transcript = media
        .transcribe(&recording("call.mp3"), &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(transcript.content, "Deploy completed.");
    assert_eq!(transcript.billed_audio, Some(Duration::from_secs_f64(12.3)));
    // Recorded here as well it would be two calls, one of them unpriced.
    assert_eq!(ledger.records(), vec![]);
}

#[tokio::test]
async fn json_is_the_server_s_own_and_subtitles_come_back_verbatim() {
    let server = serve("/v1/audio/transcriptions", transcript_json()).await;
    let (media, _) = media_at(&server, "");
    let request = TranscriptionRequest {
        format: TranscriptFormat::Json,
        ..recording("call.mp3")
    };
    let transcript = media
        .transcribe(&request, &CancellationToken::new())
        .await
        .unwrap();
    let parsed: Value = serde_json::from_str(&transcript.content).unwrap();
    assert_eq!(parsed["text"], " Deploy completed successfully.\n");
    assert_eq!(parsed["languages"], json!([{"code": "en"}]));
    assert_eq!(parsed["usage"]["input_tokens"], 140);
    assert!(
        transcript.content.starts_with("{\n  \""),
        "indented by two spaces: {}",
        transcript.content
    );

    let subtitles = "1\n00:00:00,000 --> 00:00:02,000\nDeploy completed successfully.\n\n";
    let server = serve(
        "/v1/audio/transcriptions",
        ResponseTemplate::new(200).set_body_string(subtitles),
    )
    .await;
    let (media, ledger) = media_at(&server, "s2t_model: whisper-1\n");
    let request = TranscriptionRequest {
        format: TranscriptFormat::Srt,
        language: Some("en".to_owned()),
        ..recording("call.mp3")
    };
    let transcript = media
        .transcribe(&request, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(transcript.content, subtitles);
    let form = sent_form(&server).await;
    assert_eq!(field(&form, "response_format").as_deref(), Some("srt"));
    assert_eq!(field(&form, "language").as_deref(), Some("en"));
    assert_eq!(field(&form, "languages[]"), None);
    assert!(form.to_lowercase().contains("content-type: audio/mpeg\r\n"));
    assert_eq!(
        ledger.records(),
        vec![("whisper-1".to_owned(), TokenUsage::default())],
        "a call is counted even when the answer carries no usage"
    );
}

#[tokio::test]
async fn translation_goes_to_its_endpoint_with_the_one_model_that_can() {
    let server = serve(
        "/v1/audio/translations",
        ResponseTemplate::new(200).set_body_json(json!({"text": "Hello, how are you?"})),
    )
    .await;
    // The transcription model is the built-in default, so the user chose
    // nothing that would have to be overridden.
    let (media, ledger) = media_at(&server, "");
    let request = TranscriptionRequest {
        translate: true,
        language: Some("fr".to_owned()),
        ..recording("bonjour.ogg")
    };

    let transcript = media
        .transcribe(&request, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(transcript.content, "Hello, how are you?");
    let form = sent_form(&server).await;
    assert_eq!(field(&form, "model").as_deref(), Some("whisper-1"));
    assert_eq!(field(&form, "language"), None, "the output is English");
    assert_eq!(field(&form, "languages[]"), None);
    assert_eq!(ledger.records()[0].0, "whisper-1");
}

#[tokio::test]
async fn a_chosen_model_that_cannot_do_the_job_fails_before_the_upload() {
    let server = MockServer::start().await;
    let cancel = CancellationToken::new();

    // Chosen for this call.
    let (media, _) = media_at(&server, "");
    let request = TranscriptionRequest {
        model: Some("gpt-4o-mini-transcribe".to_owned()),
        translate: true,
        ..recording("call.wav")
    };
    let error = media.transcribe(&request, &cancel).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "gpt-4o-mini-transcribe cannot translate speech"
    );
    assert_eq!(
        error.hint().as_deref(),
        Some("use `--model whisper-1`: OpenAI's translation endpoint accepts no other model")
    );

    // Chosen in the configuration.
    let (media, _) = media_at(&server, "s2t_model: gpt-transcribe\n");
    for format in [
        TranscriptFormat::Srt,
        TranscriptFormat::Vtt,
        TranscriptFormat::VerboseJson,
    ] {
        let request = TranscriptionRequest {
            format,
            ..recording("call.wav")
        };
        let error = media.transcribe(&request, &cancel).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("gpt-transcribe cannot write {}", format.as_str())
        );
        assert_eq!(
            error.hint().as_deref(),
            Some(
                "use `--model whisper-1` until OpenAI retires it on 2027-02-26, or ask for \
                 `text` or `json`"
            )
        );
    }

    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn a_model_this_code_does_not_know_is_taken_at_its_word() {
    let server = serve(
        "/v1/audio/transcriptions",
        ResponseTemplate::new(200).set_body_string("WEBVTT\n\n00:00.000 --> 00:02.000\nHi.\n"),
    )
    .await;
    let (media, _) = media_at(&server, "s2t_model: Systran/faster-whisper-large-v3\n");
    let request = TranscriptionRequest {
        format: TranscriptFormat::Vtt,
        // Not one of OpenAI's formats and larger than OpenAI takes: neither
        // limit is this server's.
        audio: Bytes::from(vec![0u8; MAX_AUDIO_BYTES + 512 * 1024]),
        ..recording("call.opus")
    };

    let transcript = media
        .transcribe(&request, &CancellationToken::new())
        .await
        .unwrap();

    assert!(transcript.content.starts_with("WEBVTT"));
    let requests = server.received_requests().await.unwrap();
    let head = String::from_utf8_lossy(&requests[0].body[..400]).to_lowercase();
    assert!(
        head.contains("content-type: application/octet-stream\r\n"),
        "{head}"
    );
}

#[tokio::test]
async fn an_upload_that_cannot_be_accepted_is_refused_before_it_is_sent() {
    let server = MockServer::start().await;
    let (mut media, _) = media_at(&server, "");
    let cancel = CancellationToken::new();
    let too_large = TranscriptionRequest {
        audio: Bytes::from(vec![0u8; MAX_AUDIO_BYTES + 512 * 1024]),
        ..recording("long.flac")
    };

    // The size limit is OpenAI's too.
    media.transcription.kind = EndpointKind::Vendor;
    let error = media.transcribe(&too_large, &cancel).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "audio file exceeds the 25 MB upload limit: 25.5 MB"
    );

    // The list of formats is OpenAI's.
    let formats = ".flac, .m4a, .mp3, .mp4, .mpeg, .mpga, .ogg, .wav, .webm";
    let error = media
        .transcribe(&recording("notes.txt"), &cancel)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("unsupported audio format \".txt\" (supported: {formats})")
    );
    for nameless in ["notes", ".wav"] {
        let error = media
            .transcribe(&recording(nameless), &cancel)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("the audio file has no extension; OpenAI accepts {formats}"),
            "{nameless}"
        );
    }

    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn text_is_spoken_with_the_configured_voice() {
    let server = serve(
        "/v1/audio/speech",
        ResponseTemplate::new(200).set_body_bytes(b"ID3\x04audio".to_vec()),
    )
    .await;
    let (media, ledger) = media_at(&server, "t2s_voice: cedar\n");
    let request = SpeechRequest {
        instructions: Some("Speak calmly.".to_owned()),
        format: SpeechFormat::Wav,
        speed: 1.25,
        ..sentence(&format!("The key is {KEY}."))
    };

    let audio = media
        .synthesize(&request, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(audio, b"ID3\x04audio");
    assert_eq!(
        sent_json(&server).await,
        json!({
            "model": "gpt-4o-mini-tts",
            "input": format!("The key is {MASK}."),
            "voice": "cedar",
            "instructions": "Speak calmly.",
            "response_format": "wav",
            "speed": 1.25
        })
    );
    assert_eq!(
        ledger.records(),
        vec![("gpt-4o-mini-tts".to_owned(), TokenUsage::default())]
    );
}

#[tokio::test]
async fn each_feature_is_recorded_with_the_kind_of_its_own_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/speech"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"ID3\x04audio".to_vec()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": [{"b64_json": "iVBORw0KGgo="}]})),
        )
        .mount(&server)
        .await;
    let (mut media, ledger) = media_at(&server, "");
    let cancel = CancellationToken::new();

    media
        .synthesize(&sentence("Hello."), &cancel)
        .await
        .unwrap();
    // What the settings say of the image endpoint, here standing in for a
    // configuration whose images alone go to OpenAI.
    media.images.kind = EndpointKind::Vendor;
    media
        .generate_images(&picture("a lighthouse"), &cancel)
        .await
        .unwrap();

    assert_eq!(
        ledger.endpoints(),
        [EndpointKind::Other, EndpointKind::Vendor]
    );
}

#[test]
fn the_kind_of_each_endpoint_comes_from_the_settings() {
    let (media, _) = media_with(&settings_from(
        "api_key: sk-test-key\ns2t_base_url: http://localhost:8000/v1\n",
    ));
    assert_eq!(media.images.kind, EndpointKind::Vendor);
    assert_eq!(media.transcription.kind, EndpointKind::Other);
    assert_eq!(media.speech.kind, EndpointKind::Vendor);
}

#[tokio::test]
async fn speech_that_cannot_work_is_not_sent() {
    let server = MockServer::start().await;
    let (mut media, _) = media_at(&server, "");
    media.speech.kind = EndpointKind::Vendor;
    let cancel = CancellationToken::new();
    let message = |request: SpeechRequest| {
        let media = &media;
        let cancel = &cancel;
        async move { media.synthesize(&request, cancel).await.unwrap_err() }
    };

    assert_eq!(
        message(sentence(" \n")).await.to_string(),
        "input text cannot be empty"
    );
    for speed in [0.1, 4.5] {
        let error = message(SpeechRequest {
            speed,
            ..sentence("Hello.")
        })
        .await;
        assert_eq!(
            error.to_string(),
            format!("speed {speed} is out of range: it must be between 0.25 and 4.0")
        );
    }
    assert_eq!(
        message(sentence(&"é".repeat(4097))).await.to_string(),
        "the text is 4097 characters long; OpenAI's speech endpoint takes at most 4096"
    );
    let error = message(SpeechRequest {
        model: Some("tts-1-hd".to_owned()),
        instructions: Some("Whisper.".to_owned()),
        ..sentence("Hello.")
    })
    .await;
    assert_eq!(
        error.to_string(),
        "tts-1-hd does not take speaking instructions"
    );
    assert_eq!(
        error.hint().as_deref(),
        Some("use `--model gpt-4o-mini-tts`, or leave the instructions out")
    );

    // The default voice is one tts-1 does not have.
    let error = message(SpeechRequest {
        model: Some("tts-1".to_owned()),
        ..sentence("Hello.")
    })
    .await;
    assert_eq!(error.to_string(), "tts-1 has no voice \"marin\"");
    assert_eq!(
        error.hint().as_deref(),
        Some(
            "use `--voice alloy`; the voices of tts-1 are alloy, ash, coral, echo, fable, onyx, \
             nova, sage, shimmer"
        )
    );

    // The successor of this endpoint's models is not one of its models.
    let error = message(SpeechRequest {
        model: Some("gpt-realtime-2.1-mini".to_owned()),
        ..sentence("Hello.")
    })
    .await;
    assert!(matches!(error, MediaError::Unsupported { .. }), "{error:?}");
    assert_eq!(
        error.to_string(),
        "gpt-realtime-2.1-mini is not a model of OpenAI's speech endpoint"
    );

    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn media_calls_are_retried_under_the_shared_policy() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/speech"))
        .respond_with(ResponseTemplate::new(503).set_body_string("<html>overloaded</html>"))
        .up_to_n_times(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/speech"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"audio".to_vec()))
        .mount(&server)
        .await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (media, ledger) = media_at(&server, "");
    let media = media.with_retry_observer({
        let seen = Arc::clone(&seen);
        Arc::new(move |notice: &RetryNotice| {
            seen.lock()
                .unwrap()
                .push((notice.attempt, notice.error.status()))
        })
    });

    let audio = media
        .synthesize(&sentence("Hello."), &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(audio, b"audio");
    assert_eq!(*seen.lock().unwrap(), [(1, Some(503)), (2, Some(503))]);
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
    assert_eq!(ledger.records().len(), 1);
}

#[tokio::test]
async fn an_exhausted_budget_stops_media_calls_too() {
    let server = MockServer::start().await;
    let over = BudgetExceeded {
        limit: 5.0,
        spent: 5.01,
    };
    let ledger = Arc::new(Ledger {
        over_budget: Some(over),
        ..Ledger::default()
    });
    let settings = settings_from(&format!("api_base_url: {}/v1\n", server.uri()));
    let http = gpterminal_core::http::client_without_proxy().unwrap();
    let redactor = Redactor::for_session(&MapEnv::new(), &settings);
    let media = Media::from_settings(&settings, http, redactor, ledger);

    let error = media
        .generate_images(&picture("a lighthouse"), &CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(error, MediaError::Ai(AiError::Budget(over)));
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn a_cancelled_upload_ends_as_an_interruption() {
    let server = serve(
        "/v1/audio/transcriptions",
        transcript_json().set_delay(Duration::from_secs(60)),
    )
    .await;
    let (media, ledger) = media_at(&server, "");
    let cancel = CancellationToken::new();
    let request = recording("call.wav");

    let call = media.transcribe(&request, &cancel);
    let cancelling = async {
        cancel.cancel();
    };
    let (outcome, ()) = tokio::join!(call, cancelling);

    let error = outcome.unwrap_err();
    assert_eq!(error, MediaError::Ai(AiError::Cancelled));
    assert_eq!(error.exit_code(), exit::INTERRUPTED);
    assert_eq!(ledger.records(), vec![]);
}

#[test]
fn format_names_are_read_the_way_3x_read_them() {
    assert_eq!(TranscriptFormat::parse(""), Some(TranscriptFormat::Text));
    assert_eq!(
        TranscriptFormat::parse(" SRT "),
        Some(TranscriptFormat::Srt)
    );
    assert_eq!(
        TranscriptFormat::parse("verbose_json"),
        Some(TranscriptFormat::VerboseJson)
    );
    assert_eq!(TranscriptFormat::parse("docx"), None);
    for format in TranscriptFormat::ALL {
        assert_eq!(TranscriptFormat::parse(format.as_str()), Some(format));
    }

    assert_eq!(SpeechFormat::parse(""), Some(SpeechFormat::Mp3));
    assert_eq!(SpeechFormat::parse("Opus"), Some(SpeechFormat::Opus));
    assert_eq!(SpeechFormat::parse("ogg"), None);
    for format in SpeechFormat::ALL {
        assert_eq!(SpeechFormat::parse(format.as_str()), Some(format));
    }
}
