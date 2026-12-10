//! The provider against a local server that speaks the documented wire
//! format.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use gpterminal_core::env::MapEnv;
use gpterminal_core::http::client_without_proxy;
use gpterminal_core::paths::Paths;
use gpterminal_core::settings::Overrides;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;
use crate::provider::StreamEvent;
use crate::turn::{Turn, TurnBuilder};
use crate::types::{Message, ProviderState, StopReason, ToolCall, ToolDef, Usage};

const ANSWER: &str = concat!(
    "event: message_start\n",
    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-5-5\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":11,\"cache_read_input_tokens\":2000,\"output_tokens\":1}}}\n\n",
    "event: content_block_start\n",
    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: ping\n",
    "data: {\"type\":\"ping\"}\n\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Bonjour\"}}\n\n",
    "event: content_block_stop\n",
    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\n",
    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":7}}\n\n",
    "event: message_stop\n",
    "data: {\"type\":\"message_stop\"}\n\n",
);

fn settings(vars: &[(&str, &str)], overrides: &Overrides) -> Settings {
    let dir = tempfile::tempdir().unwrap();
    let env: MapEnv = vars.iter().copied().collect();
    Settings::load(&Paths::at(dir.path()), &env, overrides).unwrap()
}

fn provider_with(vars: &[(&str, &str)]) -> Result<Anthropic, AiError> {
    Anthropic::from_settings(
        &settings(vars, &Overrides::default()),
        client_without_proxy().unwrap(),
    )
}

/// A provider with a key, pointed at `base_url`.
fn provider_at(base_url: &str) -> Anthropic {
    provider_with(&[
        ("ANTHROPIC_API_KEY", "sk-ant-test"),
        ("ANTHROPIC_BASE_URL", base_url),
    ])
    .unwrap()
}

fn question() -> ChatRequest {
    ChatRequest::new(
        "claude-sonnet-5-5",
        vec![
            Message::system("Be brief."),
            Message::user("Say hello in French."),
        ],
    )
}

fn event_stream(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.to_owned(), "text/event-stream")
}

fn api_error(status: u16, kind: &str, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({
        "type": "error",
        "error": {"type": kind, "message": message},
        "request_id": "req_018EeWyXxfu5pfWkrYcMdjWG",
    }))
}

async fn answer_messages(server: &MockServer, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(response)
        .mount(server)
        .await;
}

async fn collect(mut stream: EventStream) -> (Turn, Option<AiError>) {
    let mut builder = TurnBuilder::new();
    while let Some(item) = stream.next().await {
        match item {
            Ok(event) => builder.push(&event),
            Err(error) => {
                assert!(stream.next().await.is_none(), "an error ends the stream");
                return (builder.finish(), Some(error));
            }
        }
    }
    (builder.finish(), None)
}

async fn failure(provider: &Anthropic, request: &ChatRequest) -> AiError {
    match provider.stream(request, CancellationToken::new()).await {
        Ok(_) => panic!("the request went through"),
        Err(error) => error,
    }
}

async fn bodies(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.body_json().unwrap())
        .collect()
}

#[tokio::test]
async fn a_question_is_posted_and_its_answer_streamed_back() {
    let server = MockServer::start().await;
    answer_messages(&server, event_stream(ANSWER)).await;
    let provider = provider_at(&server.uri());
    assert_eq!(provider.kind(), ProviderKind::Anthropic);
    assert!(!provider.runs_own_tools());

    let stream = provider
        .stream(&question(), CancellationToken::new())
        .await
        .unwrap();
    let (turn, error) = collect(stream).await;
    assert_eq!(error, None);
    assert_eq!(turn.text, "Bonjour");
    assert_eq!(turn.stop, Some(StopReason::End));
    assert_eq!(
        turn.usage,
        Some(Usage {
            input: 11,
            cached_input: 2000,
            output: 7,
            ..Usage::default()
        })
    );

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let sent = &requests[0];
    let header = |name: &str| sent.headers.get(name).map(|value| value.to_str().unwrap());
    assert_eq!(header("x-api-key"), Some("sk-ant-test"));
    assert_eq!(header("anthropic-version"), Some("2026-10-21"));
    assert_eq!(header("content-type"), Some("application/json"));
    assert_eq!(header("authorization"), None);
    assert_eq!(header("anthropic-beta"), None);
    assert_eq!(
        sent.body_json::<Value>().unwrap(),
        json!({
            "model": "claude-sonnet-5-5",
            "max_tokens": 64000,
            "stream": true,
            "system": [{"type": "text", "text": "Be brief."}],
            "thinking": {"type": "adaptive", "display": "summarized"},
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "Say hello in French."}]},
            ],
        })
    );
}

#[tokio::test]
async fn the_auth_token_travels_as_a_bearer_token_beside_the_key() {
    for (vars, key, bearer) in [
        (
            vec![("ANTHROPIC_AUTH_TOKEN", "oauth-token")],
            None,
            Some("Bearer oauth-token"),
        ),
        (
            vec![
                ("ANTHROPIC_AUTH_TOKEN", "oauth-token"),
                ("ANTHROPIC_API_KEY", "sk-ant-test"),
            ],
            Some("sk-ant-test"),
            Some("Bearer oauth-token"),
        ),
        (vec![], None, None),
    ] {
        let server = MockServer::start().await;
        answer_messages(&server, event_stream(ANSWER)).await;
        let uri = server.uri();
        let mut env: Vec<(&str, &str)> = vars.clone();
        env.push(("ANTHROPIC_BASE_URL", uri.as_str()));
        let provider = provider_with(&env).unwrap();
        let stream = provider
            .stream(&question(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(collect(stream).await.0.text, "Bonjour");

        let requests = server.received_requests().await.unwrap();
        let header = |name: &str| {
            requests[0]
                .headers
                .get(name)
                .map(|value| value.to_str().unwrap())
        };
        assert_eq!(header("x-api-key"), key);
        assert_eq!(header("authorization"), bearer);
    }
}

#[tokio::test]
async fn a_gateway_url_is_used_as_the_root_whether_or_not_it_ends_in_v1() {
    let server = MockServer::start().await;
    answer_messages(&server, event_stream(ANSWER)).await;
    let own = format!("{}/v1/", server.uri());
    let shared = format!("{}/v1", server.uri());
    let providers = [
        provider_at(&own),
        // The 3.x way: the shared endpoint setting pointing at a gateway.
        Anthropic::from_settings(
            &settings(
                &[("ANTHROPIC_API_KEY", "sk-ant-test")],
                &Overrides {
                    api_base_url: Some(shared),
                    ..Overrides::default()
                },
            ),
            client_without_proxy().unwrap(),
        )
        .unwrap(),
    ];
    for provider in &providers {
        let stream = provider
            .stream(&question(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(collect(stream).await.0.text, "Bonjour");
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request.url.path() == "/v1/messages")
    );
}

#[tokio::test]
async fn the_api_paths_go_below_the_path_of_the_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/team/anthropic/v1/messages"))
        .respond_with(event_stream(ANSWER))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/team/anthropic/v1/models"))
        .and(query_param("limit", "1000"))
        .respond_with(model_page(&["claude-sonnet-5-5"], false))
        .mount(&server)
        .await;
    for base_url in [
        format!("{}/team/anthropic", server.uri()),
        format!("{}/team/anthropic/", server.uri()),
    ] {
        let provider = provider_at(&base_url);
        let stream = provider
            .stream(&question(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(collect(stream).await.0.text, "Bonjour");
        assert_eq!(provider.list_models().await.unwrap(), ["claude-sonnet-5-5"]);
    }
}

#[test]
fn an_endpoint_the_api_paths_cannot_be_added_to_is_refused() {
    for base_url in [
        "http://127.0.0.1:9/v1?api-version=2026-01-01&key=query-secret",
        "http://127.0.0.1:9/proxy/v1/#frag",
        "http://127.0.0.1:9?",
    ] {
        let error = provider_with(&[
            ("ANTHROPIC_API_KEY", "sk-ant-test"),
            ("ANTHROPIC_BASE_URL", base_url),
        ])
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the Anthropic endpoint must be a plain address, without a query string or a fragment",
            "{base_url}"
        );
        assert_eq!(error.kind(), "config");
        let hint = error.hint().unwrap();
        assert!(hint.starts_with("set anthropic_base_url to "), "{hint}");
        assert!(!format!("{error:?}").contains("query-secret"));
    }
}

#[tokio::test]
async fn a_redirect_is_an_error_and_its_target_is_never_taken_for_the_api() {
    // Where the redirect leads answers like the API would.
    let elsewhere = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(event_stream(ANSWER))
        .mount(&elsewhere)
        .await;
    Mock::given(method("GET"))
        .respond_with(model_page(&["claude-elsewhere"], false))
        .mount(&elsewhere)
        .await;
    let sign_in = format!("{}/signin?next=%2Fv1", elsewhere.uri());

    let server = MockServer::start().await;
    answer_messages(
        &server,
        ResponseTemplate::new(307).insert_header("location", sign_in.as_str()),
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", sign_in.as_str()))
        .mount(&server)
        .await;
    let provider = provider_at(&server.uri());
    let expected = format!(
        "the Anthropic endpoint redirects to {}/signin",
        elsewhere.uri()
    );

    let error = failure(&provider, &question()).await;
    assert_eq!(error.to_string(), expected);
    assert_eq!(error.kind(), "config");
    assert!(!error.is_retryable());
    assert_eq!(
        error.hint().as_deref(),
        Some(
            "set anthropic_base_url to the address that serves the API itself, or sign in to the gateway again"
        )
    );
    assert_eq!(
        provider.list_models().await.unwrap_err().to_string(),
        expected
    );
    // The key and the conversation went to the configured endpoint alone.
    assert!(elsewhere.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_redirect_within_the_endpoint_or_to_nowhere_is_an_error_too() {
    let server = MockServer::start().await;
    answer_messages(
        &server,
        ResponseTemplate::new(308).insert_header("location", "/login"),
    )
    .await;
    let error = failure(&provider_at(&server.uri()), &question()).await;
    assert_eq!(
        error.to_string(),
        format!("the Anthropic endpoint redirects to {}/login", server.uri())
    );

    let nowhere = MockServer::start().await;
    answer_messages(&nowhere, ResponseTemplate::new(302)).await;
    let error = failure(&provider_at(&nowhere.uri()), &question()).await;
    assert_eq!(
        error.to_string(),
        "the Anthropic endpoint answers with a redirect"
    );
}

#[tokio::test]
async fn a_gateway_is_not_sent_fields_it_may_not_know() {
    let server = MockServer::start().await;
    answer_messages(&server, event_stream(ANSWER)).await;
    let mut request = question();
    request.tools = vec![ToolDef::new("probe", "Probe", json!({"type": "object"}))];
    let stream = provider_at(&server.uri())
        .stream(&request, CancellationToken::new())
        .await
        .unwrap();
    collect(stream).await;
    let sent = &bodies(&server).await[0];
    assert_eq!(
        sent["tools"],
        json!([{
            "name": "probe",
            "description": "Probe",
            "input_schema": {"type": "object"},
        }])
    );
}

#[test]
fn anthropic_itself_needs_a_credential_and_a_gateway_does_not() {
    let error = provider_with(&[]).unwrap_err();
    assert_eq!(error.to_string(), "no API key configured for anthropic");
    assert_eq!(
        error.hint().as_deref(),
        Some("run `gpterminal setup` or set ANTHROPIC_API_KEY")
    );
    assert_eq!(error.kind(), "config");

    assert!(provider_with(&[("ANTHROPIC_AUTH_TOKEN", "oauth-token")]).is_ok());
    assert!(provider_with(&[("ANTHROPIC_BASE_URL", "http://127.0.0.1:9")]).is_ok());
}

#[test]
fn a_credential_that_cannot_be_a_header_is_refused_without_showing_it() {
    for vars in [
        [("ANTHROPIC_API_KEY", "sk-ant-secret\nsecond-line")],
        [("ANTHROPIC_AUTH_TOKEN", "oauth-secret\nsecond-line")],
    ] {
        let error = provider_with(&vars).unwrap_err();
        assert_eq!(error.kind(), "config");
        let shown = format!("{error} {:?} {error:?}", error.hint());
        assert!(!shown.contains("secret"), "{shown}");
        assert!(shown.contains("cannot be sent in a header"), "{shown}");
    }
}

#[test]
fn the_provider_does_not_show_its_credentials_when_debugged() {
    let provider = provider_with(&[
        ("ANTHROPIC_API_KEY", "sk-ant-secret"),
        ("ANTHROPIC_AUTH_TOKEN", "oauth-secret"),
    ])
    .unwrap();
    let shown = format!("{provider:?}");
    assert!(!shown.contains("secret"), "{shown}");
}

#[tokio::test]
async fn an_error_status_says_whether_and_when_to_try_again() {
    let server = MockServer::start().await;
    answer_messages(
        &server,
        api_error(
            429,
            "rate_limit_error",
            "Number of request tokens has exceeded your per-minute rate limit.",
        )
        .insert_header("retry-after", "7"),
    )
    .await;
    let error = failure(&provider_at(&server.uri()), &question()).await;
    assert!(error.is_retryable());
    assert_eq!(error.retry_after(), Some(Duration::from_secs(7)));
    assert_eq!(error.kind(), "rate_limit");
    assert_eq!(
        error.to_string(),
        "anthropic API error 429: Number of request tokens has exceeded your per-minute rate limit."
    );
    assert_eq!(error.hint().as_deref(), Some("try again in 7s"));
}

#[tokio::test]
async fn a_rejected_key_names_the_setting_to_fix() {
    let server = MockServer::start().await;
    answer_messages(
        &server,
        api_error(401, "authentication_error", "invalid x-api-key"),
    )
    .await;
    let error = failure(&provider_at(&server.uri()), &question()).await;
    assert!(!error.is_retryable());
    assert_eq!(error.kind(), "auth");
    assert_eq!(
        error.hint().as_deref(),
        Some("set a valid key with `gpterminal config set anthropic_api_key`")
    );
}

#[tokio::test]
async fn an_overload_reported_before_any_output_is_the_first_item_of_the_stream() {
    let overloaded = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
    let started = ANSWER.split("event: content_block_start").next().unwrap();
    for body in [overloaded.to_owned(), format!("{started}{overloaded}")] {
        let server = MockServer::start().await;
        answer_messages(&server, event_stream(&body)).await;
        let mut stream = provider_at(&server.uri())
            .stream(&question(), CancellationToken::new())
            .await
            .unwrap();
        let first = stream.next().await.unwrap().unwrap_err();
        assert!(first.is_retryable(), "{body}");
        assert_eq!(first.status(), Some(529));
        assert!(stream.next().await.is_none());
    }
}

#[tokio::test]
async fn what_arrived_before_a_failure_is_delivered_ahead_of_it() {
    let begun = ANSWER.split("event: content_block_stop").next().unwrap();
    let server = MockServer::start().await;
    answer_messages(
        &server,
        event_stream(&format!(
            "{begun}event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"api_error\",\"message\":\"Internal server error\"}}}}\n\n"
        )),
    )
    .await;
    let stream = provider_at(&server.uri())
        .stream(&question(), CancellationToken::new())
        .await
        .unwrap();
    let (turn, error) = collect(stream).await;
    assert_eq!(turn.text, "Bonjour");
    assert_eq!(turn.usage.unwrap().input, 11);
    assert_eq!(turn.stop, None);
    assert_eq!(error.unwrap().status(), Some(500));
}

#[tokio::test]
async fn a_body_that_ends_inside_an_event_is_an_answer_cut_off() {
    let begun = ANSWER.split("event: content_block_stop").next().unwrap();
    let server = MockServer::start().await;
    answer_messages(
        &server,
        event_stream(&format!(
            "{begun}event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_del"
        )),
    )
    .await;
    let stream = provider_at(&server.uri())
        .stream(&question(), CancellationToken::new())
        .await
        .unwrap();
    let (turn, error) = collect(stream).await;
    assert_eq!(error, None);
    assert_eq!(turn.text, "Bonjour");
    assert!(!turn.is_complete());
}

#[tokio::test]
async fn the_event_stream_type_is_recognised_however_it_is_written() {
    let server = MockServer::start().await;
    answer_messages(
        &server,
        ResponseTemplate::new(200)
            .set_body_raw(ANSWER.to_owned(), "Text/Event-Stream; charset=utf-8"),
    )
    .await;
    let stream = provider_at(&server.uri())
        .stream(&question(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(collect(stream).await.0.text, "Bonjour");
}

#[tokio::test]
async fn a_success_that_is_not_an_event_stream_is_reported_as_unreadable() {
    let server = MockServer::start().await;
    answer_messages(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({"type": "message", "content": []})),
    )
    .await;
    let error = failure(&provider_at(&server.uri()), &question()).await;
    assert_eq!(
        error.to_string(),
        "cannot read the anthropic response: expected an event stream, got `application/json`"
    );
}

/// A conversation whose assistant turn carries a thinking block.
fn conversation_with_thinking() -> ChatRequest {
    let call = ToolCall::new("toolu_1", "probe", "{}");
    let turn = Message {
        provider_state: Some(ProviderState::new(
            ProviderKind::Anthropic,
            json!({"blocks": [
                {"type": "thinking", "thinking": "", "signature": "ErUBCkYIBRgC"},
                {"type": "text", "len": 6},
                {"type": "tool_use"},
            ]}),
        )),
        ..Message::assistant_tool_calls("On it.", vec![call.clone()])
    };
    ChatRequest::new(
        "claude-fable-5-2",
        vec![
            Message::user("Probe it."),
            turn,
            Message::tool_result(&call, "fine"),
        ],
    )
}

fn block_types(body: &Value) -> Vec<&str> {
    body["messages"][1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| block["type"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_conversation_whose_thinking_is_rejected_is_sent_once_more_without_it() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(api_error(
            400,
            "invalid_request_error",
            "messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation.",
        ))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    answer_messages(&server, event_stream(ANSWER)).await;

    let stream = provider_at(&server.uri())
        .stream(&conversation_with_thinking(), CancellationToken::new())
        .await
        .unwrap();
    let (turn, error) = collect(stream).await;
    assert_eq!(error, None);
    assert_eq!(turn.text, "Bonjour");

    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), 2);
    assert_eq!(block_types(&bodies[0]), ["thinking", "text", "tool_use"]);
    assert_eq!(block_types(&bodies[1]), ["text", "tool_use"]);
    // Nothing else differs between the two.
    let mut first = bodies[0].clone();
    first["messages"][1]["content"]
        .as_array_mut()
        .unwrap()
        .remove(0);
    assert_eq!(first, bodies[1]);
}

#[tokio::test]
async fn a_request_refused_twice_fails_with_the_second_answer() {
    let server = MockServer::start().await;
    answer_messages(
        &server,
        api_error(
            400,
            "invalid_request_error",
            "prompt is too long: 1200000 tokens > 1000000 maximum",
        ),
    )
    .await;
    let error = failure(&provider_at(&server.uri()), &conversation_with_thinking()).await;
    assert_eq!(error.status(), Some(400));
    assert!(!error.is_retryable());
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_bad_request_without_thinking_in_it_is_not_repeated() {
    let server = MockServer::start().await;
    answer_messages(
        &server,
        api_error(
            400,
            "invalid_request_error",
            "max_tokens: 64000 > 32000, which is the maximum allowed",
        ),
    )
    .await;
    let error = failure(&provider_at(&server.uri()), &question()).await;
    assert_eq!(error.status(), Some(400));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn only_a_bad_request_is_answered_by_leaving_thinking_out() {
    let server = MockServer::start().await;
    answer_messages(&server, api_error(529, "overloaded_error", "Overloaded")).await;
    let error = failure(&provider_at(&server.uri()), &conversation_with_thinking()).await;
    assert!(error.is_retryable());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

fn model_page(ids: &[&str], has_more: bool) -> ResponseTemplate {
    let data: Vec<Value> = ids
        .iter()
        .map(|id| json!({"type": "model", "id": id, "display_name": id, "created_at": "2026-09-21T00:00:00Z"}))
        .collect();
    ResponseTemplate::new(200).set_body_json(json!({
        "data": data,
        "first_id": ids.first(),
        "last_id": ids.last(),
        "has_more": has_more,
    }))
}

#[tokio::test]
async fn every_page_of_the_model_list_is_read_and_the_ids_sorted() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(query_param("after_id", "claude-haiku-5-5"))
        .respond_with(model_page(&["claude-opus-5-5", "claude-fable-5-2"], false))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(model_page(&["claude-sonnet-5-5", "claude-haiku-5-5"], true))
        .mount(&server)
        .await;

    let models = provider_at(&server.uri()).list_models().await.unwrap();
    assert_eq!(
        models,
        [
            "claude-fable-5-2",
            "claude-haiku-5-5",
            "claude-opus-5-5",
            "claude-sonnet-5-5"
        ]
    );

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.headers.get("x-api-key").unwrap(), "sk-ant-test");
        assert_eq!(
            request.headers.get("anthropic-version").unwrap(),
            "2026-10-21"
        );
        assert!(request.url.query().unwrap().starts_with("limit=1000"));
    }
}

#[tokio::test]
async fn a_listing_that_never_advances_ends_instead_of_looping() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(model_page(&["claude-sonnet-5-5"], true))
        .mount(&server)
        .await;
    let models = provider_at(&server.uri()).list_models().await.unwrap();
    assert_eq!(models, ["claude-sonnet-5-5"]);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

/// Answers every request with one more model and the promise of another.
struct PagesWithoutEnd(AtomicUsize);

impl Respond for PagesWithoutEnd {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let page = self.0.fetch_add(1, Ordering::Relaxed);
        model_page(&[&format!("claude-model-{page}")], true)
    }
}

#[tokio::test]
async fn a_listing_that_always_promises_more_is_given_up_on() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(PagesWithoutEnd(AtomicUsize::new(0)))
        .mount(&server)
        .await;
    let error = provider_at(&server.uri()).list_models().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot read the anthropic model list: it goes on after 20 pages"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 20);
}

#[tokio::test]
async fn an_endpoint_without_a_model_list_says_to_name_the_model() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(404).set_body_string("<html>Not Found</html>"))
        .mount(&server)
        .await;
    let error = provider_at(&server.uri()).list_models().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "listing models is not supported with anthropic"
    );
    assert_eq!(error.kind(), "unsupported");
    assert_eq!(
        error.hint().as_deref(),
        Some(
            "this endpoint has no model list; name the model with `gpterminal config set model <id>`"
        )
    );
}

#[tokio::test]
async fn a_failed_listing_is_an_error_and_not_a_made_up_list() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(api_error(401, "authentication_error", "invalid x-api-key"))
        .mount(&server)
        .await;
    let error = provider_at(&server.uri()).list_models().await.unwrap_err();
    assert_eq!(error.kind(), "auth");
    assert_eq!(
        error.to_string(),
        "anthropic API error 401: invalid x-api-key"
    );

    let unreadable = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>login</html>"))
        .mount(&unreadable)
        .await;
    let error = provider_at(&unreadable.uri())
        .list_models()
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("cannot read the anthropic model list: "),
        "{error}"
    );
}

/// Serves one connection: reads the request head, writes `response`, says
/// so, then keeps the socket open until the client closes it.
fn hold_open(response: String) -> (String, oneshot::Receiver<()>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (served, on_served) = oneshot::channel();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && socket.read(&mut byte).unwrap() == 1 {
            head.push(byte[0]);
        }
        socket.write_all(response.as_bytes()).unwrap();
        socket.flush().unwrap();
        served.send(()).unwrap();
        let mut rest = Vec::new();
        let _ = socket.read_to_end(&mut rest);
    });
    (url, on_served, server)
}

/// Serves one connection: reads the request head, writes `head`, then
/// writes body without end until the client closes the connection.
fn pour(head: &'static str) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut byte = [0u8; 1];
        while !request.ends_with(b"\r\n\r\n") && socket.read(&mut byte).unwrap() == 1 {
            request.push(byte[0]);
        }
        socket.write_all(head.as_bytes()).unwrap();
        let chunk = format!("1000\r\n{}\r\n", "x".repeat(0x1000));
        while socket.write_all(chunk.as_bytes()).is_ok() {}
    });
    (url, server)
}

/// Returns once the server has seen its connection close.
async fn closed(server: std::thread::JoinHandle<()>) {
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_request_cancelled_before_it_starts_is_never_sent() {
    let server = MockServer::start().await;
    answer_messages(&server, event_stream(ANSWER)).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = provider_at(&server.uri()).stream(&question(), cancel).await;
    assert!(matches!(result, Err(AiError::Cancelled)));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn cancelling_while_the_api_is_silent_ends_the_call_and_the_connection() {
    let (url, on_request, server) = hold_open(String::new());
    let provider = provider_at(&url);
    let cancel = CancellationToken::new();
    let call = tokio::spawn({
        let cancel = cancel.clone();
        async move { provider.stream(&question(), cancel).await.map(|_| ()) }
    });
    on_request.await.unwrap();
    cancel.cancel();
    assert_eq!(call.await.unwrap(), Err(AiError::Cancelled));
    closed(server).await;
}

#[tokio::test]
async fn cancelling_mid_answer_ends_the_stream_and_the_connection() {
    let begun = ANSWER.split("event: content_block_stop").next().unwrap();
    let (url, on_response, server) = hold_open(format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{begun}\r\n",
        begun.len()
    ));
    let cancel = CancellationToken::new();
    let mut stream = provider_at(&url)
        .stream(&question(), cancel.clone())
        .await
        .unwrap();
    on_response.await.unwrap();
    assert!(matches!(
        stream.next().await,
        Some(Ok(StreamEvent::Usage(_)))
    ));
    assert_eq!(
        stream.next().await,
        Some(Ok(StreamEvent::Text("Bonjour".into())))
    );

    cancel.cancel();
    assert_eq!(stream.next().await, Some(Err(AiError::Cancelled)));
    // The connection is gone before the stream is: the server sees the
    // close while the stream is still alive.
    closed(server).await;
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn an_error_body_without_end_does_not_hold_the_error_back() {
    let (url, server) = pour(
        "HTTP/1.1 500 Internal Server Error\r\ncontent-type: text/html\r\ntransfer-encoding: chunked\r\n\r\n",
    );
    let error = failure(&provider_at(&url), &question()).await;
    assert_eq!(error.to_string(), "anthropic API error 500");
    assert!(error.is_retryable());
    closed(server).await;
}

#[tokio::test]
async fn an_error_body_that_stalls_is_not_waited_for() {
    let (url, on_response, server) = hold_open(
        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 4096\r\n\r\n{\"type\":\"error\","
            .to_owned(),
    );
    let response = client_without_proxy()
        .unwrap()
        .get(&url)
        .send()
        .await
        .unwrap();
    on_response.await.unwrap();
    let error = error_of(response, Duration::from_millis(50)).await;
    assert_eq!(error.to_string(), "anthropic API error 400");
    assert!(!error.is_retryable());
    closed(server).await;
}

#[tokio::test]
async fn a_model_list_without_end_is_an_error() {
    let (url, server) = pour(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n",
    );
    let error = provider_at(&url).list_models().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot read the anthropic model list: a page of it is larger than 8 MiB"
    );
    closed(server).await;
}
