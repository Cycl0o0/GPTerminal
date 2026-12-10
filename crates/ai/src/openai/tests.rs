//! The provider against a local server that answers with the bodies the
//! API reference documents.

mod chat;
mod responses;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use futures_util::StreamExt;
use gpterminal_core::env::MapEnv;
use gpterminal_core::settings::Overrides;
use gpterminal_core::{Explain, Paths};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::error::ApiError;
use crate::provider::StreamEvent;
use crate::turn::{Turn, TurnBuilder};
use crate::types::Message;

fn http() -> reqwest::Client {
    gpterminal_core::http::client_without_proxy().unwrap()
}

/// A provider that talks to `base_url` under the rules of OpenAI's own
/// endpoint (`vendor`) or of a compatible server.
fn provider(base_url: &str, api: Api, vendor: bool) -> OpenAi {
    OpenAi {
        http: http(),
        base_url: format!("{base_url}/v1"),
        api_key: Some(Secret::new("sk-test-key")),
        api,
        vendor,
        summaries_refused: AtomicBool::new(false),
    }
}

fn settings_from(yaml: &str, env: MapEnv) -> Settings {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.yaml"), yaml).unwrap();
    Settings::load(&Paths::at(dir.path()), &env, &Overrides::default()).unwrap()
}

fn event_stream(body: impl Into<String>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into(), "text/event-stream")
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

/// The JSON bodies of the requests the server received, oldest first.
async fn bodies(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.body_json().unwrap())
        .collect()
}

async fn sent(server: &MockServer) -> Value {
    let mut bodies = bodies(server).await;
    assert_eq!(bodies.len(), 1, "expected exactly one request");
    bodies.remove(0)
}

/// Every event of one call, and the error that ended it if one did.
async fn events(provider: &OpenAi, request: &ChatRequest) -> (Vec<StreamEvent>, Option<AiError>) {
    let mut stream = match provider.stream(request, CancellationToken::new()).await {
        Ok(stream) => stream,
        Err(error) => return (Vec::new(), Some(error)),
    };
    let mut events = Vec::new();
    while let Some(item) = stream.next().await {
        match item {
            Ok(event) => events.push(event),
            Err(error) => return (events, Some(error)),
        }
    }
    (events, None)
}

/// One call folded the way every caller folds it.
async fn turn(provider: &OpenAi, request: &ChatRequest) -> Turn {
    let (events, error) = events(provider, request).await;
    assert_eq!(error, None);
    let mut builder = TurnBuilder::new();
    for event in &events {
        builder.push(event);
    }
    builder.finish()
}

fn hello(model: &str) -> ChatRequest {
    ChatRequest::new(model, vec![Message::user("Hello")])
}

/// Answers one connection with `response` and then stays silent, the
/// connection open, until the client goes away.
fn serve_then_stall(response: &'static str) -> (String, std::thread::JoinHandle<()>) {
    let (url, _, server) = serve_partly(response);
    (url, server)
}

/// [`serve_then_stall`], with a signal for the moment `response` is written.
fn serve_partly(
    response: &'static str,
) -> (
    String,
    tokio::sync::oneshot::Receiver<()>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (written, when_written) = tokio::sync::oneshot::channel();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if socket.read(&mut byte).unwrap() == 0 {
                return;
            }
            head.push(byte[0]);
        }
        socket.write_all(response.as_bytes()).unwrap();
        socket.flush().unwrap();
        // Nobody may be listening for it.
        let _ = written.send(());
        let mut rest = Vec::new();
        let _ = socket.read_to_end(&mut rest);
    });
    (url, when_written, server)
}

/// An error status whose body stops short of the length it announced.
const HALF_AN_ERROR: &str = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\n\
                             content-length: 4096\r\n\r\n{\"error\":{\"message\":\"";

async fn finished(server: std::thread::JoinHandle<()>) {
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[test]
fn openai_s_own_endpoint_speaks_responses_and_everything_else_chat_completions() {
    let own = settings_from("api_key: sk-test-key\n", MapEnv::new());
    let provider = OpenAi::from_settings(&own, http()).unwrap();
    assert_eq!(provider.api, Api::Responses);
    assert!(provider.vendor);
    assert_eq!(provider.base_url, "https://api.openai.com/v1");
    assert_eq!(provider.kind(), ProviderKind::OpenAi);
    assert!(!provider.runs_own_tools());

    let local = settings_from("api_base_url: http://localhost:11434/v1/\n", MapEnv::new());
    let provider = OpenAi::from_settings(&local, http()).unwrap();
    assert_eq!(provider.api, Api::Chat);
    assert!(!provider.vendor);
    assert_eq!(provider.base_url, "http://localhost:11434/v1");
    assert!(provider.api_key.is_none(), "a local server needs no key");
}

#[test]
fn the_openai_api_setting_overrides_the_choice() {
    let forced_chat = settings_from("api_key: sk-test-key\nopenai_api: chat\n", MapEnv::new());
    let provider = OpenAi::from_settings(&forced_chat, http()).unwrap();
    assert_eq!((provider.api, provider.vendor), (Api::Chat, true));

    let forced_responses = settings_from(
        "api_base_url: http://localhost:11434/v1\nopenai_api: responses\n",
        MapEnv::new(),
    );
    let provider = OpenAi::from_settings(&forced_responses, http()).unwrap();
    assert_eq!((provider.api, provider.vendor), (Api::Responses, false));
}

#[test]
fn openai_s_own_endpoint_needs_a_key() {
    let error = OpenAi::from_settings(&Settings::default(), http())
        .err()
        .unwrap();
    assert_eq!(error.kind(), "config");
    assert_eq!(error.to_string(), "no API key configured for openai");
    assert_eq!(
        Explain::hint(&error).as_deref(),
        Some("run `gpterminal setup` or set OPENAI_API_KEY")
    );
}

#[tokio::test]
async fn models_are_listed_sorted_and_whole() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("authorization", "Bearer sk-test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [
                {"id": "gpt-6.2-sol", "object": "model", "created": 1686935002, "owned_by": "openai", "shutdown_date": null},
                {"id": "text-embedding-3-small", "object": "model", "created": 1686935002, "owned_by": "openai", "shutdown_date": null},
                {"id": "gpt-4o-mini", "object": "model", "created": 1686935002, "owned_by": "openai", "shutdown_date": "2027-01-14"},
                {"id": "gpt-6.2-sol", "object": "model", "created": 1686935002, "owned_by": "openai", "shutdown_date": null}
            ]
        })))
        .mount(&server)
        .await;

    let models = provider(&server.uri(), Api::Responses, true)
        .list_models()
        .await
        .unwrap();

    assert_eq!(
        models,
        ["gpt-4o-mini", "gpt-6.2-sol", "text-embedding-3-small"]
    );
}

#[tokio::test]
async fn a_failed_model_listing_is_an_error_not_an_empty_list() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": {
                "message": "Incorrect API key provided: sk-test-****.",
                "type": "invalid_request_error",
                "param": null,
                "code": "invalid_api_key"
            }
        })))
        .mount(&server)
        .await;

    let error = provider(&server.uri(), Api::Chat, false)
        .list_models()
        .await
        .unwrap_err();

    assert_eq!(error.status(), Some(401));
    assert_eq!(error.kind(), "auth");
    assert_eq!(
        error.to_string(),
        "openai API error 401: Incorrect API key provided: sk-test-****."
    );
    assert_eq!(
        error.hint().as_deref(),
        Some("set a valid key with `gpterminal config set api_key`")
    );

    let odd = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>welcome</html>"))
        .mount(&odd)
        .await;
    let error = provider(&odd.uri(), Api::Chat, false)
        .list_models()
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "decode");
}

#[tokio::test]
async fn no_authorization_header_is_sent_without_a_key() {
    let server = serve(
        "/v1/chat/completions",
        event_stream("data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"),
    )
    .await;
    let mut keyless = provider(&server.uri(), Api::Chat, false);
    keyless.api_key = None;

    turn(&keyless, &hello("llama3.2")).await;
    turn(
        &provider(&server.uri(), Api::Chat, false),
        &hello("llama3.2"),
    )
    .await;

    let requests = server.received_requests().await.unwrap();
    assert!(!requests[0].headers.contains_key("authorization"));
    assert_eq!(
        requests[1].headers.get("authorization").unwrap(),
        "Bearer sk-test-key"
    );
}

#[tokio::test]
async fn the_key_and_the_conversation_do_not_follow_a_redirect() {
    // Where the redirect leads answers like the API would. 307 is the
    // redirect an HTTP client repeats a POST for, body and all.
    let elsewhere = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(event_stream(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ))
        .mount(&elsewhere)
        .await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "gpt-elsewhere"}]})),
        )
        .mount(&elsewhere)
        .await;
    let moved = |route: &str| {
        ResponseTemplate::new(307).insert_header("location", format!("{}{route}", elsewhere.uri()))
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(moved("/v1/chat/completions"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(moved("/v1/models"))
        .mount(&server)
        .await;
    let provider = provider(&server.uri(), Api::Chat, false);

    let (events, error) = events(&provider, &hello("local-model")).await;
    assert_eq!(events, []);
    let error = error.unwrap();
    assert_eq!(error.to_string(), "openai API error 307");
    assert!(!error.is_retryable());
    assert!(error.hint().unwrap().starts_with("the endpoint redirects"));
    assert_eq!(
        provider.list_models().await.unwrap_err().status(),
        Some(307)
    );
    assert!(elsewhere.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_error_status_carries_what_the_retry_policy_needs() {
    let rate_limited = ResponseTemplate::new(429)
        .insert_header("retry-after", "7")
        .set_body_json(json!({
            "error": {"message": "Rate limit reached for requests", "type": "rate_limit_error", "code": "slow_down"}
        }));
    let out_of_credit = ResponseTemplate::new(429).set_body_json(json!({
        "error": {"message": "You exceeded your current quota", "type": "insufficient_quota", "code": "credit_balance_exhausted"}
    }));
    let proxy_page =
        ResponseTemplate::new(502).set_body_string("<html><body>Bad Gateway</body></html>");
    let told_not_to = ResponseTemplate::new(500)
        .insert_header("x-should-retry", "false")
        .set_body_json(json!({"error": {"message": "internal", "type": "server_error"}}));
    let overloaded = ResponseTemplate::new(503).set_body_json(json!({
        "error": {"message": "The engine is overloaded", "type": "service_unavailable_error", "code": "server_is_overloaded"}
    }));
    let bad_request = ResponseTemplate::new(400).set_body_json(json!({
        "error": {"message": "Invalid value: 'turbo'.", "type": "invalid_request_error", "param": "service_tier", "code": null}
    }));
    // Some compatible servers send the message alone.
    let bare =
        ResponseTemplate::new(404).set_body_json(json!({"error": "model 'llama9' not found"}));

    let expected = [
        (
            rate_limited,
            ApiError::new(ProviderKind::OpenAi, 429, "Rate limit reached for requests")
                .with_code("slow_down")
                .with_retry_after(Some(Duration::from_secs(7))),
            true,
        ),
        (
            out_of_credit,
            ApiError::new(ProviderKind::OpenAi, 429, "You exceeded your current quota")
                .with_code("credit_balance_exhausted")
                .permanent(),
            false,
        ),
        (
            proxy_page,
            ApiError::new(ProviderKind::OpenAi, 502, ""),
            true,
        ),
        (
            told_not_to,
            ApiError::new(ProviderKind::OpenAi, 500, "internal")
                .with_code("server_error")
                .permanent(),
            false,
        ),
        (
            overloaded,
            ApiError::new(ProviderKind::OpenAi, 503, "The engine is overloaded")
                .with_code("server_is_overloaded"),
            true,
        ),
        (
            bad_request,
            ApiError::new(ProviderKind::OpenAi, 400, "Invalid value: 'turbo'.")
                .with_code("invalid_request_error"),
            false,
        ),
        (
            bare,
            ApiError::new(ProviderKind::OpenAi, 404, "model 'llama9' not found"),
            false,
        ),
    ];
    for (response, error, retryable) in expected {
        for (api, route) in [
            (Api::Chat, "/v1/chat/completions"),
            (Api::Responses, "/v1/responses"),
        ] {
            let server = serve(route, response.clone()).await;
            let (events, failure) =
                events(&provider(&server.uri(), api, true), &hello("gpt-4o-mini")).await;
            assert_eq!(events, vec![]);
            let failure = failure.unwrap();
            assert_eq!(failure, AiError::Api(error.clone()));
            assert_eq!(failure.is_retryable(), retryable, "{failure}");
        }
    }
}

#[tokio::test]
async fn a_request_that_is_cancelled_before_the_answer_starts_is_abandoned() {
    let server = serve(
        "/v1/chat/completions",
        event_stream("data: [DONE]\n\n").set_delay(Duration::from_secs(60)),
    )
    .await;
    let provider = provider(&server.uri(), Api::Chat, false);
    let cancel = CancellationToken::new();
    let request = hello("llama3.2");

    let call = provider.stream(&request, cancel.clone());
    let cancelling = async {
        cancel.cancel();
    };
    let (opened, ()) = tokio::join!(call, cancelling);

    assert_eq!(opened.err(), Some(AiError::Cancelled));
}

#[tokio::test]
async fn cancelling_mid_answer_ends_the_stream_and_closes_the_connection() {
    let (url, server) = serve_then_stall(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n\
         data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hel\"},\"finish_reason\":null}]}\n\n",
    );
    let provider = provider(&url, Api::Chat, false);
    let cancel = CancellationToken::new();
    let mut stream = provider
        .stream(&hello("llama3.2"), cancel.clone())
        .await
        .unwrap();

    assert_eq!(
        stream.next().await,
        Some(Ok(StreamEvent::Text("Hel".to_owned())))
    );
    cancel.cancel();

    assert_eq!(stream.next().await, Some(Err(AiError::Cancelled)));
    assert_eq!(stream.next().await, None);
    drop(stream);
    drop(provider);
    // The server thread only returns once its connection is closed.
    finished(server).await;
}

#[tokio::test]
async fn reading_an_error_body_that_stalls_ends_with_the_cancellation() {
    let (url, server) = serve_then_stall(HALF_AN_ERROR);
    let http = http();
    let response = http.post(&url).send().await.unwrap();
    assert_eq!(response.status(), 400);
    let cancel = CancellationToken::new();

    // The read is polled first and finds the body unfinished.
    let (read, ()) = tokio::join!(rejection(response, &cancel), async { cancel.cancel() });

    assert_eq!(read.err(), Some(AiError::Cancelled));
    drop(http);
    finished(server).await;
}

#[tokio::test]
async fn a_call_whose_error_answer_stalls_can_be_cancelled() {
    for api in [Api::Chat, Api::Responses] {
        let (url, written, server) = serve_partly(HALF_AN_ERROR);
        let provider = provider(&url, api, false);
        let cancel = CancellationToken::new();
        let request = hello("llama3.2");

        let call = provider.stream(&request, cancel.clone());
        let cancelling = async {
            written.await.unwrap();
            cancel.cancel();
        };
        let (opened, ()) = tokio::join!(call, cancelling);

        assert_eq!(opened.err(), Some(AiError::Cancelled));
        drop(provider);
        finished(server).await;
    }
}

#[tokio::test]
async fn an_oversized_model_list_is_refused_and_an_oversized_error_is_not_read_whole() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b' '; MAX_DOCUMENT_BYTES + 1]))
        .mount(&server)
        .await;
    let error = provider(&server.uri(), Api::Chat, false)
        .list_models()
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot read the openai model list: it is larger than 16 MiB"
    );

    // Megabytes of an error answer are not taken in to find its message.
    let mut body = br#"{"error":{"message":"No such model.","type":"invalid_request_error","code":"model_not_found"},"padding":""#.to_vec();
    body.resize(body.len() + 4 * 1024 * 1024, b'x');
    body.extend_from_slice(b"\"}");
    let server = serve(
        "/v1/chat/completions",
        ResponseTemplate::new(404).set_body_bytes(body),
    )
    .await;
    let (_, error) = events(&provider(&server.uri(), Api::Chat, false), &hello("x")).await;
    assert_eq!(
        error,
        Some(ApiError::new(ProviderKind::OpenAi, 404, "").into()),
        "cut at the limit the body is no longer JSON, and the status is what remains"
    );
}

#[tokio::test]
async fn through_the_client_a_rate_limited_request_is_retried_redacted_and_accounted_for() {
    use std::sync::{Arc, Mutex};

    use gpterminal_core::redact::MASK;
    use gpterminal_core::settings::EndpointKind;
    use gpterminal_core::usage::{BudgetExceeded, TokenUsage, UsageSink};

    use crate::client::{Client, RetryNotice};

    #[derive(Default)]
    struct Ledger(Mutex<Vec<(String, TokenUsage)>>);

    impl UsageSink for Ledger {
        fn check_budget(&self) -> Result<(), BudgetExceeded> {
            Ok(())
        }

        fn record(&self, model: &str, usage: TokenUsage, _endpoint: EndpointKind) {
            self.0.lock().unwrap().push((model.to_owned(), usage));
        }
    }

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "0")
                .set_body_json(json!({
                    "error": {"message": "Rate limit reached", "type": "rate_limit_error", "code": "slow_down"}
                })),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(event_stream(concat!(
            r#"data: {"choices":[{"index":0,"delta":{"content":"Rotate it."},"finish_reason":"stop"}]}"#,
            "\n\n",
            r#"data: {"choices":[],"usage":{"prompt_tokens":21,"completion_tokens":4,"total_tokens":25}}"#,
            "\n\n",
            "data: [DONE]\n\n",
        )))
        .mount(&server)
        .await;
    let settings = settings_from(
        &format!("api_base_url: {}/v1\nmodel: llama3.2\n", server.uri()),
        MapEnv::new(),
    );
    let ledger = Arc::new(Ledger::default());
    let retried = Arc::new(Mutex::new(Vec::new()));
    let provider = OpenAi::from_settings(&settings, http()).unwrap();
    let client = Client::new(Arc::new(provider), &settings, ledger.clone()).with_retry_observer({
        let retried = Arc::clone(&retried);
        Arc::new(move |notice: &RetryNotice| {
            retried
                .lock()
                .unwrap()
                .push((notice.error.status(), notice.delay))
        })
    });

    let request = client.request(vec![Message::user(
        "I pasted sk-abcdefghij1234567890ABCD into a chat. What now?",
    )]);
    let answer = client
        .complete(request, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(answer, "Rotate it.");
    assert_eq!(*retried.lock().unwrap(), [(Some(429), Duration::ZERO)]);
    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        bodies[1]["messages"][0]["content"],
        format!("I pasted {MASK} into a chat. What now?")
    );
    assert_eq!(
        *ledger.0.lock().unwrap(),
        [(
            "llama3.2".to_owned(),
            TokenUsage {
                input: 21,
                output: 4,
                ..TokenUsage::default()
            }
        )]
    );
}
