use std::io::Read;
use std::net::TcpListener;

use gpterminal_core::Failure;

use super::*;

fn status(code: u16) -> AiError {
    ApiError::new(ProviderKind::Anthropic, code, "something went wrong").into()
}

#[test]
fn exactly_the_transient_statuses_are_retryable() {
    let retryable = [408, 409, 429, 500, 502, 503, 504, 529];
    for code in 300..600 {
        assert_eq!(
            status(code).is_retryable(),
            retryable.contains(&code),
            "status {code}"
        );
    }
}

#[test]
fn an_exhausted_quota_is_not_retried_even_though_it_is_a_429() {
    let quota: AiError =
        ApiError::new(ProviderKind::OpenAi, 429, "You exceeded your current quota")
            .with_code("insufficient_quota")
            .permanent()
            .into();
    assert!(!quota.is_retryable());
    assert_eq!(quota.kind(), "quota");
    assert_eq!(
        quota.hint().as_deref(),
        Some("the account is out of quota; check the plan and billing with the provider")
    );

    // `x-should-retry: false` on a status that is otherwise transient.
    let told_not_to: AiError = ApiError::new(ProviderKind::Anthropic, 500, "internal")
        .permanent()
        .into();
    assert!(!told_not_to.is_retryable());
}

#[test]
fn an_error_inside_a_stream_is_classified_by_the_status_it_stands_for() {
    let unknown: AiError = ApiError::in_stream(ProviderKind::OpenAi, "The model failed").into();
    assert_eq!(unknown.status(), None);
    assert!(!unknown.is_retryable());
    assert_eq!(unknown.hint(), None);
    assert_eq!(unknown.to_string(), "openai API error: The model failed");

    let overloaded: AiError = ApiError::in_stream(ProviderKind::Anthropic, "Overloaded")
        .with_code("overloaded_error")
        .with_status(529)
        .into();
    assert!(overloaded.is_retryable());
    assert_eq!(
        overloaded.to_string(),
        "anthropic API error 529: Overloaded"
    );
}

#[test]
fn network_failures_and_timeouts_are_retryable_and_nothing_else_is() {
    assert!(AiError::network("connection reset").is_retryable());
    for stage in [TimeoutStage::Connect, TimeoutStage::Response] {
        assert!(AiError::Timeout { stage }.is_retryable());
    }
    // The caller's own time is up: its retries were part of that time.
    let overdue = AiError::Timeout {
        stage: TimeoutStage::Deadline,
    };
    assert!(!overdue.is_retryable());
    assert_eq!(overdue.kind(), "timeout");

    let final_errors = [
        AiError::missing_credential(ProviderKind::OpenAi),
        AiError::decode("the model list", "expected value at line 1 column 1"),
        AiError::unsupported(ProviderKind::OpenClaw, "image input"),
        AiError::Budget(BudgetExceeded {
            limit: 2.0,
            spent: 2.5,
        }),
        AiError::Incomplete {
            reason: StopReason::MaxTokens,
            detail: None,
        },
        AiError::EmptyResponse,
        AiError::Cancelled,
    ];
    for error in final_errors {
        assert!(!error.is_retryable(), "{error}");
    }
}

#[test]
fn the_message_names_the_provider_the_status_and_what_it_said() {
    assert_eq!(
        status(400).to_string(),
        "anthropic API error 400: something went wrong"
    );
    // A proxy's HTML error page has no message to show.
    let bare: AiError = ApiError::new(ProviderKind::OpenAi, 502, "").into();
    assert_eq!(bare.to_string(), "openai API error 502");
    let coded: AiError = ApiError::new(ProviderKind::Gemini, 503, "")
        .with_code("UNAVAILABLE")
        .into();
    assert_eq!(coded.to_string(), "gemini API error 503 (UNAVAILABLE)");
}

#[test]
fn each_status_class_has_its_next_step() {
    let hint = |provider, code| AiError::from(ApiError::new(provider, code, "m")).hint();
    assert_eq!(
        hint(ProviderKind::OpenAi, 401).as_deref(),
        Some("set a valid key with `gpterminal config set api_key`")
    );
    assert_eq!(
        hint(ProviderKind::Anthropic, 401).as_deref(),
        Some("set a valid key with `gpterminal config set anthropic_api_key`")
    );
    assert_eq!(
        hint(ProviderKind::Gemini, 401).as_deref(),
        Some("set a valid key with `gpterminal config set gemini_api_key`")
    );
    assert_eq!(
        hint(ProviderKind::OpenClaw, 401).as_deref(),
        Some("set a valid key with `gpterminal config set openclaw_token`")
    );
    assert_eq!(
        hint(ProviderKind::OpenAi, 403).as_deref(),
        Some("check that the key may use this model, or pick another from `gpterminal models`")
    );
    assert_eq!(
        hint(ProviderKind::OpenAi, 404).as_deref(),
        Some("check the model name against `gpterminal models`")
    );
    assert_eq!(
        hint(ProviderKind::OpenAi, 413).as_deref(),
        Some("shorten the input, or run `/compact` in a conversation")
    );
    assert_eq!(
        hint(ProviderKind::OpenAi, 429).as_deref(),
        Some("wait a moment and try again")
    );
    for code in [408, 500, 502, 503, 504, 529] {
        assert_eq!(
            hint(ProviderKind::OpenAi, code).as_deref(),
            Some("the provider is having trouble; try again in a moment"),
            "status {code}"
        );
    }
    for code in [301, 302, 307, 308] {
        assert_eq!(
            hint(ProviderKind::OpenAi, code).as_deref(),
            Some(
                "the endpoint redirects instead of answering; set its base URL to the address \
                 that serves the API itself (`gpterminal doctor` shows which endpoint is used)"
            ),
            "status {code}"
        );
    }
    // The provider's message is the explanation; there is nothing to add.
    assert_eq!(hint(ProviderKind::OpenAi, 400), None);
    assert_eq!(hint(ProviderKind::OpenAi, 422), None);
}

#[test]
fn a_rate_limit_hint_says_how_long_to_wait() {
    let limited: AiError = ApiError::new(ProviderKind::Anthropic, 429, "slow down")
        .with_retry_after(parse_retry_after("12"))
        .into();
    assert_eq!(limited.retry_after(), Some(Duration::from_secs(12)));
    assert_eq!(limited.hint().as_deref(), Some("try again in 12s"));
    assert!(limited.is_retryable());

    let soon: AiError = ApiError::new(ProviderKind::Anthropic, 429, "slow down")
        .with_retry_after(parse_retry_after("0.3"))
        .into();
    assert_eq!(soon.hint().as_deref(), Some("try again in 1s"));
    assert_eq!(status(500).retry_after(), None);
}

#[test]
fn retry_after_is_read_in_seconds() {
    assert_eq!(parse_retry_after("30"), Some(Duration::from_secs(30)));
    assert_eq!(
        parse_retry_after(" 1.5 "),
        Some(Duration::from_millis(1500))
    );
    assert_eq!(parse_retry_after("0"), Some(Duration::ZERO));
    for unusable in [
        "",
        "soon",
        "-1",
        "NaN",
        "inf",
        "1e400",
        "Wed, 21 Oct 2026 07:28:00 GMT",
    ] {
        assert_eq!(parse_retry_after(unusable), None, "{unusable:?}");
    }
}

#[test]
fn every_failure_has_a_stable_kind() {
    let kinds = [
        (status(401), "auth"),
        (status(403), "auth"),
        (status(429), "rate_limit"),
        (status(404), "api"),
        (status(500), "api"),
        (ApiError::in_stream(ProviderKind::OpenAi, "x").into(), "api"),
        (AiError::network("reset"), "network"),
        (
            AiError::Timeout {
                stage: TimeoutStage::Connect,
            },
            "timeout",
        ),
        (AiError::missing_credential(ProviderKind::Gemini), "config"),
        (AiError::decode("the reply", "bad"), "decode"),
        (
            AiError::unsupported(ProviderKind::OpenClaw, "image input"),
            "unsupported",
        ),
        (
            AiError::Budget(BudgetExceeded {
                limit: 1.0,
                spent: 1.0,
            }),
            "budget",
        ),
        (
            AiError::Incomplete {
                reason: StopReason::Refusal,
                detail: None,
            },
            "incomplete",
        ),
        (AiError::EmptyResponse, "empty_response"),
        (AiError::Cancelled, "cancelled"),
    ];
    for (error, kind) in kinds {
        assert_eq!(error.kind(), kind, "{error}");
    }
}

#[test]
fn a_missing_credential_names_the_variable_to_set() {
    let expected = [
        (
            ProviderKind::OpenAi,
            "no API key configured for openai",
            "run `gpterminal setup` or set OPENAI_API_KEY",
        ),
        (
            ProviderKind::Anthropic,
            "no API key configured for anthropic",
            "run `gpterminal setup` or set ANTHROPIC_API_KEY",
        ),
        (
            ProviderKind::Gemini,
            "no API key configured for gemini",
            "run `gpterminal setup` or set GEMINI_API_KEY",
        ),
        (
            ProviderKind::OpenClaw,
            "no gateway token or password configured for openclaw",
            "run `gpterminal setup` or set OPENCLAW_TOKEN",
        ),
    ];
    for (provider, message, hint) in expected {
        let error = AiError::missing_credential(provider);
        assert_eq!(error.to_string(), message);
        assert_eq!(error.hint().as_deref(), Some(hint));
    }
}

#[test]
fn an_incomplete_answer_says_why_and_what_to_change() {
    let cut = AiError::Incomplete {
        reason: StopReason::MaxTokens,
        detail: None,
    };
    assert_eq!(cut.to_string(), "output cut at the token limit");
    assert_eq!(
        cut.hint().as_deref(),
        Some("raise the limit with `gpterminal config set max_tokens <n>`")
    );

    let refused = AiError::Incomplete {
        reason: StopReason::Refusal,
        detail: Some("the request asks for malware".into()),
    };
    assert_eq!(
        refused.to_string(),
        "the model declined to answer: the request asks for malware"
    );
    assert_eq!(refused.hint(), None);

    let other = AiError::Incomplete {
        reason: StopReason::Other,
        detail: Some("MALFORMED_FUNCTION_CALL".into()),
    };
    assert_eq!(
        other.to_string(),
        "the model stopped early: MALFORMED_FUNCTION_CALL"
    );
}

#[test]
fn the_remaining_messages_read_as_plain_sentences() {
    assert_eq!(
        AiError::unsupported(ProviderKind::OpenClaw, "image input").to_string(),
        "image input is not supported with openclaw"
    );
    assert_eq!(
        AiError::decode("the anthropic stream event", "missing field `type`").to_string(),
        "cannot read the anthropic stream event: missing field `type`"
    );
    assert_eq!(
        AiError::network("connection reset by peer").to_string(),
        "network error: connection reset by peer"
    );
    assert_eq!(
        AiError::Timeout {
            stage: TimeoutStage::Connect
        }
        .to_string(),
        "timed out connecting to the provider"
    );
    assert_eq!(
        AiError::Timeout {
            stage: TimeoutStage::Response
        }
        .to_string(),
        "the provider stopped responding"
    );
    // A deadline says nothing about the provider, which may have been
    // answering all the while.
    let overdue = AiError::Timeout {
        stage: TimeoutStage::Deadline,
    };
    assert_eq!(
        overdue.to_string(),
        "the answer took longer than this command waits"
    );
    assert_eq!(
        overdue.hint().as_deref(),
        Some("try again, or pass a faster model with `--model <id>`")
    );
    assert_eq!(
        AiError::EmptyResponse.to_string(),
        "the model returned an empty answer"
    );
    // The 3.x budget sentence, which scripts and GUI clients match on.
    assert_eq!(
        AiError::from(BudgetExceeded {
            limit: 2.0,
            spent: 2.34567
        })
        .to_string(),
        "monthly cost limit reached ($2.3457 / $2.00). Adjust with: gpterminal config set cost_limit <amount>"
    );
}

#[test]
fn the_binary_gets_message_hint_and_exit_code() {
    let failure = Failure::from(status(401));
    assert_eq!(
        failure.message(),
        "anthropic API error 401: something went wrong"
    );
    assert_eq!(
        failure.hint(),
        Some("set a valid key with `gpterminal config set anthropic_api_key`")
    );
    assert_eq!(failure.exit_code(), 1);
    // The message already says everything the error chain holds.
    assert_eq!(failure.causes(), Vec::<String>::new());

    assert_eq!(Failure::from(AiError::Cancelled).exit_code(), 130);
}

#[tokio::test]
async fn a_refused_connection_is_a_network_error_without_the_url() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let client = gpterminal_core::http::client_without_proxy().unwrap();
    let url = format!("http://127.0.0.1:{port}/v1/models?key=sk-not-for-logs");
    let error = AiError::from(client.get(&url).send().await.unwrap_err());

    let AiError::Network { message } = &error else {
        panic!("expected a network error, got {error:?}");
    };
    assert!(!message.is_empty());
    assert!(!error.to_string().contains("sk-not-for-logs"), "{error}");
    assert!(!error.to_string().contains("127.0.0.1"), "{error}");
    assert!(error.is_retryable());
}

#[tokio::test]
async fn a_server_that_goes_silent_is_a_response_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    // Accepts the request and never answers; ends when the client hangs up.
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut sink = Vec::new();
        let _ = socket.read_to_end(&mut sink);
    });

    let client = gpterminal_core::http::client_without_proxy().unwrap();
    let request = client.get(&url).timeout(Duration::from_millis(50));
    let error = AiError::from(request.send().await.unwrap_err());
    assert_eq!(
        error,
        AiError::Timeout {
            stage: TimeoutStage::Response
        }
    );
    assert!(error.is_retryable());

    // Closing the connection is what lets the server thread finish.
    drop(client);
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_body_in_the_wrong_format_is_a_decode_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        use std::io::Write;
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0u8; 1024];
        let _ = socket.read(&mut request);
        let body = "<html>not json</html>";
        write!(
            socket,
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });

    let client = gpterminal_core::http::client_without_proxy().unwrap();
    let response = client.get(&url).send().await.unwrap();
    let error = AiError::from(response.json::<Vec<String>>().await.unwrap_err());
    assert!(
        matches!(&error, AiError::Decode { what, detail } if what == "the response body" && detail.contains("expected value")),
        "{error:?}"
    );
    assert!(!error.is_retryable());
    server.join().unwrap();
}

/// Answers one request with `head` and `body`, then closes the connection.
fn serve_then_close(
    head: &'static str,
    body: &'static [u8],
) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        use std::io::Write;
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0u8; 1024];
        let _ = socket.read(&mut request);
        socket.write_all(head.as_bytes()).unwrap();
        socket.write_all(body).unwrap();
    });
    (url, server)
}

const CHUNKED: &str =
    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";

#[tokio::test]
async fn a_connection_lost_before_the_first_event_is_a_retryable_network_error() {
    use futures_util::StreamExt;

    let (url, server) = serve_then_close(CHUNKED, b"");
    let client = gpterminal_core::http::client_without_proxy().unwrap();
    let response = client.get(&url).send().await.unwrap();
    let mut events = Box::pin(crate::sse::events(response.bytes_stream()));
    let first = events.next().await.expect("the failure is an item");
    let error = first.unwrap_err();
    assert!(matches!(error, AiError::Network { .. }), "{error:?}");
    assert_eq!(error.kind(), "network");
    assert!(error.is_retryable());
    server.join().unwrap();
}

#[tokio::test]
async fn a_connection_lost_after_an_event_is_a_network_error_too() {
    use futures_util::StreamExt;

    // One complete event in one complete chunk, then the socket closes
    // without the terminating chunk.
    let (url, server) = serve_then_close(CHUNKED, b"f\r\ndata: {\"n\":1}\n\n\r\n");
    let client = gpterminal_core::http::client_without_proxy().unwrap();
    let response = client.get(&url).send().await.unwrap();
    let mut events = Box::pin(crate::sse::events(response.bytes_stream()));
    let first = events.next().await.unwrap().unwrap();
    assert_eq!(first.data, "{\"n\":1}");
    let error = events.next().await.unwrap().unwrap_err();
    assert!(matches!(error, AiError::Network { .. }), "{error:?}");
    server.join().unwrap();
}

#[tokio::test]
async fn a_body_shorter_than_announced_is_a_network_error_not_a_decode_error() {
    let (url, server) = serve_then_close(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 64\r\n\r\n",
        b"[\"only the start",
    );
    let client = gpterminal_core::http::client_without_proxy().unwrap();
    let response = client.get(&url).send().await.unwrap();
    let error = AiError::from(response.json::<Vec<String>>().await.unwrap_err());
    assert!(matches!(error, AiError::Network { .. }), "{error:?}");
    assert!(error.is_retryable());
    server.join().unwrap();
}

#[tokio::test]
async fn a_credential_that_cannot_be_a_header_is_not_blamed_on_the_network() {
    let client = gpterminal_core::http::client_without_proxy().unwrap();
    for key in ["sk-ant-\u{200b}api03-abc", "sk-ant-api03\nabc"] {
        let error = client
            .get("http://127.0.0.1:9/")
            .header("x-api-key", key)
            .send()
            .await
            .unwrap_err();
        let error = AiError::from(error);
        assert!(matches!(error, AiError::InvalidRequest { .. }), "{error:?}");
        assert_eq!(error.kind(), "invalid_request");
        assert!(!error.is_retryable(), "the same request fails the same way");
        assert!(
            error
                .hint()
                .unwrap()
                .starts_with("check the configured key")
        );
        assert!(!error.to_string().contains("sk-ant"), "{error}");
    }
}

#[test]
fn a_full_context_window_is_not_answered_with_a_larger_output_limit() {
    let window = AiError::Incomplete {
        reason: StopReason::ContextWindow,
        detail: Some("model_context_window_exceeded".into()),
    };
    assert_eq!(
        window.to_string(),
        "the conversation no longer fits the model's context window: model_context_window_exceeded"
    );
    assert_eq!(
        window.hint().as_deref(),
        Some("shorten the input, or run `/compact` in a conversation")
    );
    let output = AiError::Incomplete {
        reason: StopReason::MaxTokens,
        detail: None,
    };
    assert_eq!(
        output.hint().as_deref(),
        Some("raise the limit with `gpterminal config set max_tokens <n>`")
    );
}
