//! The provider against a local server speaking the documented wire format.

use std::cell::Cell;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use futures_util::StreamExt;
use gpterminal_core::MapEnv;
use gpterminal_core::http::client_without_proxy;
use gpterminal_core::settings::{ConfigFile, Effort, Overrides};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::*;
use crate::error::ApiError;
use crate::turn::{Turn, TurnBuilder};
use crate::types::{Message, StopReason, ToolCall, ToolDef, Usage};

const KEY: &str = "AIzaSy-test-key";
const STREAM_PATH: &str = "/v1beta/models/gemini-4-hydrogen:streamGenerateContent";

fn settings(base_url: &str, key: Option<&str>) -> Settings {
    let mut env = MapEnv::new().with("GEMINI_BASE_URL", base_url);
    if let Some(key) = key {
        env = env.with("GEMINI_API_KEY", key);
    }
    Settings::resolve(&ConfigFile::default(), &env, &Overrides::default()).unwrap()
}

fn provider(base_url: &str) -> Gemini {
    Gemini::from_settings(
        &settings(base_url, Some(KEY)),
        client_without_proxy().unwrap(),
    )
    .unwrap()
}

fn refused(settings: &Settings) -> AiError {
    match Gemini::from_settings(settings, client_without_proxy().unwrap()) {
        Ok(_) => panic!("the provider was built"),
        Err(error) => error,
    }
}

fn sse(chunks: &[Value]) -> ResponseTemplate {
    let body: String = chunks
        .iter()
        .map(|chunk| format!("data: {chunk}\r\n\r\n"))
        .collect();
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

fn text_chunk(text: &str) -> Value {
    json!({"candidates": [{"content": {"role": "model", "parts": [{"text": text}]}, "index": 0}]})
}

fn last_chunk(text: &str, finish_reason: &str) -> Value {
    json!({"candidates": [{
        "content": {"role": "model", "parts": [{"text": text}]},
        "finishReason": finish_reason,
        "index": 0
    }]})
}

fn with_usage(mut chunk: Value, prompt: u64, candidates: u64) -> Value {
    chunk["usageMetadata"] =
        json!({"promptTokenCount": prompt, "candidatesTokenCount": candidates});
    chunk
}

fn used(input: u64, output: u64) -> Usage {
    Usage {
        input,
        output,
        ..Usage::default()
    }
}

fn hello() -> ChatRequest {
    ChatRequest::new("gemini-4-hydrogen", vec![Message::user("hello")])
}

async fn requests(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.unwrap()
}

/// Everything the stream yields, in order.
async fn items(provider: &Gemini, request: &ChatRequest) -> Vec<Result<StreamEvent, AiError>> {
    provider
        .stream(request, CancellationToken::new())
        .await
        .unwrap()
        .collect()
        .await
}

async fn turn(provider: &Gemini, request: &ChatRequest) -> Turn {
    let mut builder = TurnBuilder::new();
    for item in items(provider, request).await {
        builder.push(&item.unwrap());
    }
    builder.finish()
}

async fn call_error(provider: &Gemini, request: &ChatRequest) -> AiError {
    match provider.stream(request, CancellationToken::new()).await {
        Ok(_) => panic!("the call succeeded"),
        Err(error) => error,
    }
}

#[tokio::test]
async fn a_tool_round_goes_out_and_comes_back_in_the_documented_shapes() {
    let server = MockServer::start().await;
    // The second request carries the answer to the call; it is told apart
    // by that and answered with the final text.
    Mock::given(method("POST"))
        .and(path(STREAM_PATH))
        .and(|request: &Request| request.body.windows(16).any(|w| w == b"functionResponse"))
        .respond_with(sse(&[last_chunk("Two files.", "STOP")]))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(STREAM_PATH))
        .respond_with(sse(&[
            json!({"candidates": [{"content": {"role": "model", "parts": [
                {"text": "The user wants a listing.", "thought": true}
            ]}}]}),
            json!({
                "candidates": [{
                    "content": {"role": "model", "parts": [{
                        "functionCall": {"id": "8f2b1a3c", "name": "run_command", "args": {"command": "ls"}},
                        "thoughtSignature": "<Signature A>"
                    }]},
                    "finishReason": "STOP",
                    "index": 0
                }],
                "usageMetadata": {"promptTokenCount": 40, "candidatesTokenCount": 12, "thoughtsTokenCount": 30, "totalTokenCount": 82}
            }),
        ]))
        .mount(&server)
        .await;

    let provider = provider(&server.uri());
    assert_eq!(provider.kind(), ProviderKind::Gemini);
    assert!(!provider.runs_own_tools());

    let mut request = ChatRequest::new(
        "gemini-4-hydrogen",
        vec![
            Message::system("You are a shell assistant."),
            Message::user("what is in here?"),
        ],
    );
    request.tools = vec![ToolDef::new(
        "run_command",
        "Run a shell command",
        json!({"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}),
    )];
    request.max_tokens = Some(8_192);
    request.effort = Effort::High;
    // An old config file's value; this model no longer takes it.
    request.temperature = Some(0.7);

    let first = turn(&provider, &request).await;
    assert_eq!(first.reasoning, "The user wants a listing.");
    assert_eq!(first.text, "");
    assert_eq!(
        first.tool_calls,
        [ToolCall::new(
            "8f2b1a3c",
            "run_command",
            r#"{"command":"ls"}"#
        )]
    );
    assert_eq!(first.stop, Some(StopReason::ToolUse));
    assert_eq!(
        first.usage,
        Some(Usage {
            input: 40,
            cached_input: 0,
            cache_write: 0,
            output: 42,
            reasoning: 30,
        })
    );

    let call = first.tool_calls[0].clone();
    request
        .messages
        .push(first.into_message(ProviderKind::Gemini));
    request
        .messages
        .push(Message::tool_result(&call, "file1\nfile2"));
    let second = turn(&provider, &request).await;
    assert_eq!(second.text, "Two files.");
    assert_eq!(second.stop, Some(StopReason::End));

    let received = requests(&server).await;
    assert_eq!(received.len(), 2);
    for request in &received {
        assert_eq!(request.url.path(), STREAM_PATH);
        assert_eq!(
            request.url.query(),
            Some("alt=sse"),
            "the key stays out of the URL"
        );
        assert_eq!(request.headers["x-goog-api-key"], KEY);
        assert_eq!(request.headers["content-type"], "application/json");
    }

    let declared = json!([{"functionDeclarations": [{
        "name": "run_command",
        "description": "Run a shell command",
        "parametersJsonSchema": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}
    }]}]);
    let config = json!({
        "maxOutputTokens": 40_960,
        "thinkingConfig": {"thinkingLevel": "high", "includeThoughts": true}
    });
    assert_eq!(
        received[0].body_json::<Value>().unwrap(),
        json!({
            "systemInstruction": {"parts": [{"text": "You are a shell assistant."}]},
            "contents": [{"role": "user", "parts": [{"text": "what is in here?"}]}],
            "tools": declared,
            "generationConfig": config
        })
    );
    // The call returns under Gemini's id with its signature on the same
    // part, and the result repeats the id.
    assert_eq!(
        received[1].body_json::<Value>().unwrap(),
        json!({
            "systemInstruction": {"parts": [{"text": "You are a shell assistant."}]},
            "contents": [
                {"role": "user", "parts": [{"text": "what is in here?"}]},
                {"role": "model", "parts": [{
                    "functionCall": {"id": "8f2b1a3c", "name": "run_command", "args": {"command": "ls"}},
                    "thoughtSignature": "<Signature A>"
                }]},
                {"role": "user", "parts": [{
                    "functionResponse": {"id": "8f2b1a3c", "name": "run_command", "response": {"output": "file1\nfile2"}}
                }]}
            ],
            "tools": declared,
            "generationConfig": config
        })
    );
}

#[tokio::test]
async fn a_streamed_answer_returns_as_the_parts_it_arrived_in() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(&[
            text_chunk("Hello"),
            text_chunk(" wörld"),
            json!({"candidates": [{
                "content": {"parts": [{"text": "", "thoughtSignature": "<Signature B>"}]},
                "finishReason": "STOP"
            }]}),
        ]))
        .mount(&server)
        .await;
    let provider = provider(&server.uri());

    let mut request = hello();
    let answer = turn(&provider, &request).await;
    assert_eq!(answer.text, "Hello wörld");
    request
        .messages
        .push(answer.into_message(ProviderKind::Gemini));
    request.messages.push(Message::user("again"));
    turn(&provider, &request).await;

    let body: Value = requests(&server).await[1].body_json().unwrap();
    assert_eq!(
        body["contents"][1],
        json!({"role": "model", "parts": [
            {"text": "Hello wörld"},
            {"text": "", "thoughtSignature": "<Signature B>"}
        ]})
    );
}

#[tokio::test]
async fn a_model_id_is_addressed_with_or_without_its_collection() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(&[last_chunk("ok", "STOP")]))
        .mount(&server)
        .await;
    // A gateway root with a path of its own and a trailing slash.
    let provider = provider(&format!("{}/gateway/", server.uri()));

    for model in [
        "gemini-4-hydrogen",
        "models/gemini-4-hydrogen",
        "tunedModels/my-model-abc",
    ] {
        let request = ChatRequest::new(model, vec![Message::user("hi")]);
        assert_eq!(turn(&provider, &request).await.text, "ok");
    }
    let paths: Vec<String> = requests(&server)
        .await
        .iter()
        .map(|request| request.url.path().to_owned())
        .collect();
    assert_eq!(
        paths,
        [
            "/gateway/v1beta/models/gemini-4-hydrogen:streamGenerateContent",
            "/gateway/v1beta/models/gemini-4-hydrogen:streamGenerateContent",
            "/gateway/v1beta/tunedModels/my-model-abc:streamGenerateContent",
        ]
    );
}

#[tokio::test]
async fn nothing_in_a_model_id_reaches_another_path_or_the_query() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(&[last_chunk("ok", "STOP")]))
        .mount(&server)
        .await;
    let provider = provider(&server.uri());

    let request = ChatRequest::new(
        "../../admin/keys?alt=json&key=x#frag",
        vec![Message::user("hi")],
    );
    turn(&provider, &request).await;

    let received = requests(&server).await;
    assert_eq!(
        received[0].url.path(),
        "/v1beta/admin/keys%3Falt=json&key=x%23frag:streamGenerateContent"
    );
    assert_eq!(received[0].url.query(), Some("alt=sse"));
}

#[tokio::test]
async fn an_error_status_fails_the_call_before_any_event() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "7")
                .set_body_json(json!({"error": {
                    "code": 429,
                    "message": "Resource has been exhausted (e.g. check quota).",
                    "status": "RESOURCE_EXHAUSTED"
                }})),
        )
        .mount(&server)
        .await;

    let error = call_error(&provider(&server.uri()), &hello()).await;
    assert_eq!(
        error,
        AiError::Api(
            ApiError::new(
                ProviderKind::Gemini,
                429,
                "Resource has been exhausted (e.g. check quota)."
            )
            .with_code("RESOURCE_EXHAUSTED")
            .with_retry_after(Some(Duration::from_secs(7)))
        )
    );
    assert!(error.is_retryable());
}

#[tokio::test]
async fn a_gateway_s_error_page_is_classified_by_its_status() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(502)
                .set_body_raw("<html><body>Bad Gateway</body></html>", "text/html"),
        )
        .mount(&server)
        .await;

    let error = call_error(&provider(&server.uri()), &hello()).await;
    assert_eq!(error.to_string(), "gemini API error 502");
    assert!(error.is_retryable());
}

#[tokio::test]
async fn a_rejected_key_is_reported_as_an_authentication_failure() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": {
            "code": 400,
            "message": "API key not valid. Please pass a valid API key.",
            "status": "INVALID_ARGUMENT",
            "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "API_KEY_INVALID"}]
        }})))
        .mount(&server)
        .await;

    let error = call_error(&provider(&server.uri()), &hello()).await;
    assert_eq!(error.kind(), "auth");
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn a_request_the_api_cannot_take_is_refused_without_a_call() {
    let server = MockServer::start().await;
    let request = ChatRequest::new(
        "gemini-4-hydrogen",
        vec![Message::user(vec![crate::types::Part::Image(
            crate::types::Image::from_url("https://example.com/cat.png"),
        )])],
    );
    let error = call_error(&provider(&server.uri()), &request).await;
    assert_eq!(error.kind(), "unsupported");
    assert_eq!(requests(&server).await.len(), 0);
}

#[tokio::test]
async fn an_error_sent_as_the_first_chunk_is_the_first_item_so_it_can_be_retried() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(&[json!({"error": {
            "code": 503,
            "message": "The model is overloaded. Please try again later.",
            "status": "UNAVAILABLE"
        }})]))
        .mount(&server)
        .await;

    let items = items(&provider(&server.uri()), &hello()).await;
    assert_eq!(items.len(), 1, "{items:?}");
    let error = items[0].as_ref().unwrap_err();
    assert_eq!(error.status(), Some(503));
    assert!(error.is_retryable());
}

#[tokio::test]
async fn an_error_after_only_bookkeeping_is_still_the_first_item() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(&[
            json!({"usageMetadata": {"promptTokenCount": 9}}),
            json!({"error": {"code": 500, "message": "Internal error encountered.", "status": "INTERNAL"}}),
        ]))
        .mount(&server)
        .await;

    let items = items(&provider(&server.uri()), &hello()).await;
    assert_eq!(items.len(), 1, "{items:?}");
    assert!(items[0].as_ref().unwrap_err().is_retryable());
}

#[tokio::test]
async fn a_stream_that_closes_without_a_finish_reason_has_no_stop() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(&[with_usage(text_chunk("The first half"), 12, 3)]))
        .mount(&server)
        .await;

    let answer = turn(&provider(&server.uri()), &hello()).await;
    assert_eq!(answer.text, "The first half");
    assert_eq!(answer.stop, None);
    // What the cut answer used is recorded all the same.
    assert_eq!(answer.usage, Some(used(12, 3)));
}

#[tokio::test]
async fn a_turn_that_fails_midway_is_reported_with_what_it_used() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(&[
            with_usage(text_chunk("Hel"), 9, 1),
            json!({"error": {"code": 503, "message": "The model is overloaded."}}),
        ]))
        .mount(&server)
        .await;

    let items = items(&provider(&server.uri()), &hello()).await;
    assert_eq!(items.len(), 3, "{items:?}");
    assert_eq!(items[0], Ok(StreamEvent::Text("Hel".to_owned())));
    assert_eq!(items[1], Ok(StreamEvent::Usage(used(9, 1))));
    assert_eq!(items[2].as_ref().unwrap_err().status(), Some(503));
}

#[tokio::test]
async fn a_success_status_over_something_that_is_no_event_stream_names_the_endpoint() {
    // A captive portal's page, an empty answer, and the JSON array the API
    // sends when `alt=sse` did not reach it.
    for response in [
        ResponseTemplate::new(200).set_body_raw("<html>Sign in</html>", "text/html"),
        ResponseTemplate::new(204),
        ResponseTemplate::new(200).set_body_json(json!([text_chunk("Hello")])),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(response)
            .mount(&server)
            .await;

        let items = items(&provider(&server.uri()), &hello()).await;
        assert_eq!(items.len(), 1, "{items:?}");
        let error = items[0].as_ref().unwrap_err();
        assert_eq!(error.kind(), "config");
        assert_eq!(
            error.to_string(),
            format!(
                "{} does not answer as the Gemini API: the response held no event",
                server.uri()
            )
        );
        assert_eq!(
            error.hint().as_deref(),
            Some(
                "set the API's address with `gpterminal config set gemini_base_url <url>`, or unset it to use Google's endpoint"
            )
        );
    }
}

#[tokio::test]
async fn a_redirect_is_reported_as_a_wrong_address() {
    let server = MockServer::start().await;
    // 300 with a target, and 302 without one: the redirects that are not
    // followed below this code whatever the HTTP client is set to do.
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(300)
                .insert_header("location", "https://login.example/sso?ticket=s3cret#top"),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(302))
        .mount(&server)
        .await;
    let provider = provider(&server.uri());

    let error = call_error(&provider, &hello()).await;
    assert_eq!(error.kind(), "config");
    assert!(!error.is_retryable());
    assert_eq!(
        error.to_string(),
        format!(
            "{} does not answer as the Gemini API: it redirects to https://login.example/sso",
            server.uri()
        )
    );
    assert!(error.hint().unwrap().contains("gemini_base_url"));

    let error = provider.list_models().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "{} does not answer as the Gemini API: it answered with status 302",
            server.uri()
        )
    );
}

#[tokio::test]
async fn the_key_and_the_conversation_do_not_follow_a_redirect() {
    // Where the redirect leads answers like the API would. 307 and 308 are
    // the redirects an HTTP client repeats a POST for, body and all.
    let elsewhere = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(&[last_chunk("Hi", "STOP")]))
        .mount(&elsewhere)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"models": [listed("models/gemini-elsewhere", &["generateContent"])]}),
        ))
        .mount(&elsewhere)
        .await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(307)
                .insert_header("location", format!("{}{STREAM_PATH}", elsewhere.uri())),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(308)
                .insert_header("location", format!("{}/v1beta/models", elsewhere.uri())),
        )
        .mount(&server)
        .await;
    let provider = provider(&server.uri());

    let error = call_error(&provider, &hello()).await;
    assert_eq!(
        error.to_string(),
        format!(
            "{} does not answer as the Gemini API: it redirects to {}{STREAM_PATH}",
            server.uri(),
            elsewhere.uri()
        )
    );
    let error = provider.list_models().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "{} does not answer as the Gemini API: it redirects to {}/v1beta/models",
            server.uri(),
            elsewhere.uri()
        )
    );
    assert!(elsewhere.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_response_cut_in_the_middle_of_an_event_is_a_network_failure() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"data: {"candidates": [{"content": {"parts": [{"text": "Hel"#,
            "text/event-stream",
        ))
        .mount(&server)
        .await;

    let items = items(&provider(&server.uri()), &hello()).await;
    assert_eq!(
        items,
        [Err(AiError::network(
            "the response ended in the middle of an event"
        ))]
    );
    assert!(items[0].as_ref().unwrap_err().is_retryable());
}

#[tokio::test]
async fn an_answer_cut_at_the_limit_stops_as_such_and_keeps_only_the_model_s_text() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(&[last_chunk(
            "The first half of the ans",
            "MAX_TOKENS",
        )]))
        .mount(&server)
        .await;

    let answer = turn(&provider(&server.uri()), &hello()).await;
    assert_eq!(answer.text, "The first half of the ans");
    assert_eq!(answer.stop, Some(StopReason::MaxTokens));
    assert_eq!(
        requests(&server).await.len(),
        1,
        "a cap the caller set is not continued"
    );
}

fn continuation_chunk(text: &str, token: &str, prompt: u64, candidates: u64) -> Value {
    json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"text": text}]},
            "finishReason": "CONTINUATION",
            "continuationToken": token
        }],
        "usageMetadata": {"promptTokenCount": prompt, "candidatesTokenCount": candidates}
    })
}

#[tokio::test]
async fn a_long_answer_is_continued_over_several_requests_as_one_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"continuationToken": "token-2"})))
        .respond_with(sse(&[json!({
            "candidates": [{"content": {"parts": [{"text": " three."}]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 30, "candidatesTokenCount": 3}
        })]))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"continuationToken": "token-1"})))
        .respond_with(sse(&[continuation_chunk(" two,", "token-2", 20, 2)]))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(sse(&[
            text_chunk("One,"),
            continuation_chunk("", "token-1", 10, 1),
        ]))
        .mount(&server)
        .await;

    let mut request = hello();
    request.max_tokens = Some(100_000);
    let items = items(&provider(&server.uri()), &request).await;
    let events: Vec<StreamEvent> = items.into_iter().map(Result::unwrap).collect();
    let usage = |input, output| {
        StreamEvent::Usage(Usage {
            input,
            output,
            ..Usage::default()
        })
    };
    assert_eq!(
        events,
        [
            StreamEvent::Text("One,".to_owned()),
            usage(10, 1),
            StreamEvent::Text(" two,".to_owned()),
            // Each hop is billed; the totals add up.
            usage(30, 3),
            StreamEvent::Text(" three.".to_owned()),
            usage(60, 6),
            StreamEvent::stop(StopReason::End),
        ]
    );

    let bodies: Vec<Value> = requests(&server)
        .await
        .iter()
        .map(|request| request.body_json().unwrap())
        .collect();
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[0].get("continuationToken"), None);
    assert_eq!(bodies[0]["generationConfig"]["maxOutputTokens"], 132_768);
    // The same request again with the latest token, and none of the partial
    // output added to it.
    for (body, token) in bodies[1..].iter().zip(["token-1", "token-2"]) {
        let mut body = body.clone();
        assert_eq!(body["continuationToken"], token);
        body.as_object_mut().unwrap().remove("continuationToken");
        assert_eq!(body, bodies[0]);
    }
}

#[tokio::test]
async fn a_server_that_never_stops_continuing_is_cut_off_at_the_hop_limit() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(&[continuation_chunk("more ", "again", 1, 1)]))
        .mount(&server)
        .await;

    let answer = turn(&provider(&server.uri()), &hello()).await;
    assert_eq!(answer.text, "more ".repeat(16));
    assert_eq!(answer.stop, Some(StopReason::MaxTokens));
    assert_eq!(answer.stop_detail.as_deref(), Some("CONTINUATION"));
    assert_eq!(requests(&server).await.len(), 16);
}

#[tokio::test]
async fn a_failed_continuation_fails_the_stream_after_what_had_arrived() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"continuationToken": "token-1"})))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({"error": {
            "code": 503,
            "message": "The service is currently unavailable.",
            "status": "UNAVAILABLE"
        }})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(sse(&[continuation_chunk("One,", "token-1", 10, 1)]))
        .mount(&server)
        .await;

    let items = items(&provider(&server.uri()), &hello()).await;
    assert_eq!(items.len(), 3, "{items:?}");
    assert_eq!(items[0], Ok(StreamEvent::Text("One,".to_owned())));
    assert!(matches!(items[1], Ok(StreamEvent::Usage(_))));
    assert_eq!(items[2].as_ref().unwrap_err().status(), Some(503));
}

/// A server that answers one connection after another, each with the next
/// of `responses` once its request head has arrived. After the last one it
/// reports through the returned channel and stays silent until the client
/// hangs up, which ends its thread. An empty response is no answer at all.
fn stalling_server(
    responses: Vec<String>,
) -> (String, oneshot::Receiver<()>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (served, was_served) = oneshot::channel();
    let handle = std::thread::spawn(move || {
        // Every connection stays open to the end: closing one with the
        // request body still unread would reset it under its response.
        let mut sockets = Vec::new();
        for response in responses {
            let (mut socket, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if socket.read(&mut byte).unwrap() == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            socket.write_all(response.as_bytes()).unwrap();
            socket.flush().unwrap();
            sockets.push(socket);
        }
        let _ = served.send(());
        // Ends with end-of-file or a reset, whichever way the client leaves.
        if let Some(last) = sockets.last_mut() {
            let mut rest = Vec::new();
            let _ = last.read_to_end(&mut rest);
        }
    });
    (url, was_served, handle)
}

/// Waits for the server thread off the runtime thread: it ends when the
/// client's connection closes, and closing it needs the runtime.
async fn client_hung_up(server: std::thread::JoinHandle<()>) {
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn cancelling_while_the_api_is_silent_returns_cancelled_and_drops_the_connection() {
    let (url, request_arrived, server) = stalling_server(vec![String::new()]);
    let provider = provider(&url);
    let cancel = CancellationToken::new();

    let request = hello();
    let call = provider.stream(&request, cancel.clone());
    let cancel_once_sent = async {
        request_arrived.await.unwrap();
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(call, cancel_once_sent);
    assert!(matches!(result, Err(AiError::Cancelled)));

    client_hung_up(server).await;
}

#[tokio::test]
async fn cancelling_mid_answer_ends_the_stream_with_cancelled_and_drops_the_connection() {
    let event = format!("data: {}\n\n", with_usage(text_chunk("Hel"), 7, 1));
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{event}\r\n",
        event.len()
    );
    let (url, _served, server) = stalling_server(vec![response]);
    let provider = provider(&url);
    let cancel = CancellationToken::new();

    let mut stream = provider.stream(&hello(), cancel.clone()).await.unwrap();
    assert_eq!(
        stream.next().await,
        Some(Ok(StreamEvent::Text("Hel".to_owned())))
    );
    cancel.cancel();
    // A cancelled turn is recorded with the tokens it had used.
    assert_eq!(
        stream.next().await,
        Some(Ok(StreamEvent::Usage(used(7, 1))))
    );
    assert_eq!(stream.next().await, Some(Err(AiError::Cancelled)));
    assert_eq!(stream.next().await, None);

    drop(stream);
    client_hung_up(server).await;
}

#[tokio::test]
async fn dropping_the_stream_abandons_the_request() {
    let event = format!("data: {}\n\n", text_chunk("Hel"));
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{event}\r\n",
        event.len()
    );
    let (url, _served, server) = stalling_server(vec![response]);
    let provider = provider(&url);

    let mut stream = provider
        .stream(&hello(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        stream.next().await,
        Some(Ok(StreamEvent::Text("Hel".to_owned())))
    );
    drop(stream);
    client_hung_up(server).await;
}

#[tokio::test]
async fn the_end_of_a_hop_is_delivered_before_the_next_hop_is_asked_for() {
    let event = format!(
        "data: {}\n\n",
        json!({"candidates": [{
            "content": {"parts": [{"text": "part one"}]},
            "finishReason": "CONTINUATION",
            "continuationToken": "token-1"
        }]})
    );
    let hop_one = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{event}",
        event.len()
    );
    // The second hop is asked for and never answered.
    let (url, second_request_arrived, server) = stalling_server(vec![hop_one, String::new()]);
    let provider = provider(&url);
    let cancel = CancellationToken::new();
    let mut stream = provider.stream(&hello(), cancel.clone()).await.unwrap();

    let second_hop_asked = Cell::new(false);
    let read = async {
        let first = stream.next().await;
        let waited_for_the_second_hop = second_hop_asked.get();
        (first, waited_for_the_second_hop, stream.next().await)
    };
    let cancel_once_asked = async {
        second_request_arrived.await.unwrap();
        second_hop_asked.set(true);
        cancel.cancel();
    };
    let ((first, waited_for_the_second_hop, second), ()) = tokio::join!(read, cancel_once_asked);
    assert_eq!(first, Some(Ok(StreamEvent::Text("part one".to_owned()))));
    assert!(
        !waited_for_the_second_hop,
        "the text of the first hop was held back until the second one was asked for"
    );
    assert_eq!(second, Some(Err(AiError::Cancelled)));

    drop(stream);
    client_hung_up(server).await;
}

#[tokio::test]
async fn a_stream_that_never_completes_an_event_is_given_up() {
    // A line without an end, from a server that keeps the connection open.
    // It is one byte longer than an event may be, so the stream fails on
    // the last byte the server has to write.
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {}",
        "x".repeat(crate::sse::MAX_EVENT_BYTES + 1 - "data: ".len())
    );
    let (url, _served, server) = stalling_server(vec![response]);
    let provider = provider(&url);

    let mut stream = provider
        .stream(&hello(), CancellationToken::new())
        .await
        .unwrap();
    let error = stream.next().await.unwrap().unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot read the gemini stream: an event is longer than 32 MiB"
    );
    assert_eq!(stream.next().await, None);

    drop(stream);
    client_hung_up(server).await;
}

fn listed(name: &str, methods: &[&str]) -> Value {
    json!({
        "name": name,
        "displayName": name,
        "inputTokenLimit": 1_048_576,
        "outputTokenLimit": 65_536,
        "supportedGenerationMethods": methods
    })
}

#[tokio::test]
async fn models_are_listed_over_all_pages_filtered_and_without_the_prefix() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1beta/models"))
        .and(|request: &Request| request.url.query() == Some("pageSize=1000&pageToken=page+2%2F2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
            listed("models/gemini-4-carbon", &["generateContent", "countTokens"]),
            listed("models/gemini-embedding-001", &["embedContent"]),
            listed("models/gemini-4-hydrogen", &["generateContent"])
        ]})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1beta/models"))
        .and(|request: &Request| request.url.query() == Some("pageSize=1000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "models": [
                listed("models/gemini-4-neon", &["generateContent", "countTokens"]),
                listed("models/gemini-4-hydrogen", &["generateContent"]),
                listed("models/aqa", &["generateAnswer"]),
                {"name": "models/no-methods-listed"}
            ],
            "nextPageToken": "page 2/2"
        })))
        .mount(&server)
        .await;

    let models = provider(&server.uri()).list_models().await.unwrap();
    assert_eq!(
        models,
        ["gemini-4-carbon", "gemini-4-hydrogen", "gemini-4-neon"]
    );
    let received = requests(&server).await;
    assert_eq!(received.len(), 2);
    assert!(
        received
            .iter()
            .all(|request| request.headers["x-goog-api-key"] == KEY)
    );
}

#[tokio::test]
async fn a_failed_listing_is_an_error_and_not_an_empty_list() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({"error": {
            "code": 403,
            "message": "Method doesn't allow unregistered callers.",
            "status": "PERMISSION_DENIED"
        }})))
        .mount(&server)
        .await;

    let error = provider(&server.uri()).list_models().await.unwrap_err();
    assert_eq!(error.status(), Some(403));
    assert_eq!(error.kind(), "auth");
    assert_eq!(
        error.to_string(),
        "gemini API error 403: Method doesn't allow unregistered callers."
    );
}

#[tokio::test]
async fn a_listing_in_some_other_format_is_an_error() {
    let server = MockServer::start().await;
    // An OpenAI-style list, as a wrongly configured endpoint would send.
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"object": "list", "data": [{"id": "gpt-6.2-sol"}]})),
        )
        .mount(&server)
        .await;
    let error = provider(&server.uri()).list_models().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot read the gemini model list: it names no model that generates content"
    );

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("<html>login</html>", "text/html"))
        .mount(&server)
        .await;
    let error = provider(&server.uri()).list_models().await.unwrap_err();
    assert_eq!(error.kind(), "decode");
}

#[tokio::test]
async fn a_listing_whose_pages_never_end_is_given_up() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "models": [listed("models/gemini-4-hydrogen", &["generateContent"])],
            "nextPageToken": "more"
        })))
        .mount(&server)
        .await;

    let error = provider(&server.uri()).list_models().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot read the gemini model list: it does not end"
    );
    assert_eq!(requests(&server).await.len(), 50);
}

#[tokio::test]
async fn a_model_list_of_no_plausible_size_is_not_read_to_its_end() {
    let server = MockServer::start().await;
    // A valid list behind more padding than any list is long.
    let mut body = " ".repeat(MODEL_PAGE_LIMIT);
    body.push_str(&json!({"models": [listed("models/a", &["generateContent"])]}).to_string());
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
        .mount(&server)
        .await;

    let error = provider(&server.uri()).list_models().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot read the gemini model list: it is larger than a list of models can be"
    );
}

#[tokio::test]
async fn a_routed_legacy_id_is_still_asked_for_by_its_own_name() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(&[last_chunk("ok", "STOP")]))
        .mount(&server)
        .await;
    let provider = provider(&server.uri());

    let mut request = ChatRequest::new("gemini-2.5-pro", vec![Message::user("hi")]);
    request.effort = Effort::Low;
    turn(&provider, &request).await;

    let received = requests(&server).await;
    assert_eq!(
        received[0].url.path(),
        "/v1beta/models/gemini-2.5-pro:streamGenerateContent"
    );
    // What it is asked is what `gemini-3.8-flash`, which answers, takes.
    assert_eq!(
        received[0].body_json::<Value>().unwrap()["generationConfig"],
        json!({"thinkingConfig": {"thinkingLevel": "low", "includeThoughts": true}})
    );
}

#[tokio::test]
async fn a_base_url_given_with_the_version_is_not_versioned_twice() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(&[last_chunk("ok", "STOP")]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"models": [listed("models/gemini-4-hydrogen", &["generateContent"])]}),
        ))
        .mount(&server)
        .await;

    for base in ["/v1beta", "/v1beta/", "/gateway/v1beta"] {
        let provider = provider(&format!("{}{base}", server.uri()));
        assert_eq!(turn(&provider, &hello()).await.text, "ok");
        provider.list_models().await.unwrap();
    }
    let paths: Vec<String> = requests(&server)
        .await
        .iter()
        .map(|request| request.url.path().to_owned())
        .collect();
    assert_eq!(
        paths,
        [
            STREAM_PATH,
            "/v1beta/models",
            STREAM_PATH,
            "/v1beta/models",
            "/gateway/v1beta/models/gemini-4-hydrogen:streamGenerateContent",
            "/gateway/v1beta/models",
        ]
    );
}

#[test]
fn v1_is_taken_for_the_api_version_only_at_google_s_own_host() {
    let models_url = |base: &str| provider(base).url("models").unwrap().to_string();
    for base in [
        "https://generativelanguage.googleapis.com",
        "https://generativelanguage.googleapis.com/v1",
        "https://generativelanguage.googleapis.com/v1beta/",
    ] {
        assert_eq!(
            models_url(base),
            "https://generativelanguage.googleapis.com/v1beta/models",
            "{base}"
        );
    }
    // A gateway may be rooted at a `/v1` of its own.
    assert_eq!(
        models_url("https://gateway.example/v1"),
        "https://gateway.example/v1/v1beta/models"
    );
    // Only the last segment is looked at.
    assert_eq!(
        models_url("https://gateway.example/v1beta/gemini"),
        "https://gateway.example/v1beta/gemini/v1beta/models"
    );
}

#[test]
fn google_s_own_endpoint_needs_a_key() {
    let error = refused(&Settings::default());
    assert_eq!(error.kind(), "config");
    assert_eq!(error.to_string(), "no API key configured for gemini");
    assert_eq!(
        error.hint().as_deref(),
        Some("run `gpterminal setup` or set GEMINI_API_KEY")
    );
}

#[tokio::test]
async fn a_gateway_may_need_no_key_and_is_then_sent_none() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(&[last_chunk("ok", "STOP")]))
        .mount(&server)
        .await;
    let provider = Gemini::from_settings(
        &settings(&server.uri(), None),
        client_without_proxy().unwrap(),
    )
    .unwrap();

    assert_eq!(turn(&provider, &hello()).await.text, "ok");
    let received = requests(&server).await;
    assert!(!received[0].headers.contains_key("x-goog-api-key"));
}

#[test]
fn a_key_that_cannot_be_a_header_is_refused_without_being_shown() {
    let settings = settings("http://127.0.0.1:9", Some("AIza\nSy-secret"));
    let error = refused(&settings);
    assert_eq!(error.kind(), "invalid_request");
    assert!(!error.to_string().contains("secret"), "{error}");
}
