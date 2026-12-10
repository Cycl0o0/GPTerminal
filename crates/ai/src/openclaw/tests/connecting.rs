//! Configuration, the upgrade and the handshake.

use std::time::Duration;

use tokio::sync::oneshot;

use super::*;
use crate::error::TimeoutStage;

/// Runs one turn against a gateway that completes it at once, and returns
/// the upgrade target and the `connect` request the gateway saw.
async fn connect_with(vars: &[(&str, &str)]) -> (String, String) {
    let listener = Listener::bind().await;
    let url = listener.url("http");
    let mut vars = vars.to_vec();
    vars.push(("OPENCLAW_URL", &url));
    let provider = OpenClaw::from_settings(&settings(&vars)).unwrap();
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        let connect = greet(&mut peer, 30_000).await;
        peer.receive().await;
        answer(&mut peer, "ok").await;
        peer.receive_until_close().await;
        (peer.target.clone(), connect)
    });
    let stream = provider
        .stream(&turn("hi"), CancellationToken::new())
        .await
        .unwrap();
    drain(stream).await;
    within(gateway).await.unwrap()
}

#[tokio::test]
async fn the_connect_request_is_the_one_3x_sent_with_the_token_in_its_own_field() {
    let (target, connect) = connect_with(&[("OPENCLAW_TOKEN", TOKEN)]).await;
    assert_eq!(target, "/ws");
    assert_eq!(
        connect,
        concat!(
            r#"{"type":"req","id":"go-1","method":"connect","params":{"minProtocol":3,"maxProtocol":3,"#,
            r#""client":{"id":"gateway-client","version":"0.1.0","platform":"go","mode":"backend"},"#,
            r#""role":"operator","scopes":["operator.read","operator.write"],"caps":["tool-events"],"#,
            r#""auth":{"token":"gateway-token-for-tests"},"locale":"en-US","userAgent":"openclaw-go/0.1.0"}}"#,
        )
    );
}

#[tokio::test]
async fn a_password_goes_into_the_password_field() {
    let (_, connect) = connect_with(&[("OPENCLAW_PASSWORD", "open sesame")]).await;
    let connect: Value = serde_json::from_str(&connect).unwrap();
    assert_eq!(
        connect["params"]["auth"],
        json!({"password": "open sesame"})
    );
}

#[tokio::test]
async fn the_token_wins_when_both_secrets_are_configured() {
    let (_, connect) = connect_with(&[
        ("OPENCLAW_PASSWORD", "open sesame"),
        ("OPENCLAW_TOKEN", TOKEN),
    ])
    .await;
    let connect: Value = serde_json::from_str(&connect).unwrap();
    assert_eq!(connect["params"]["auth"], json!({"token": TOKEN}));
}

#[tokio::test]
async fn the_upgrade_request_carries_no_credential() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        take_message(&mut peer).await;
        answer(&mut peer, "ok").await;
        peer.receive_until_close().await;
        peer.headers.clone()
    });
    let stream = provider
        .stream(&turn("hi"), CancellationToken::new())
        .await
        .unwrap();
    drain(stream).await;
    let headers = within(gateway).await.unwrap();
    for absent in [
        "authorization",
        "origin",
        "cookie",
        "sec-websocket-protocol",
    ] {
        assert!(!headers.contains_key(absent), "{absent} was sent");
    }
}

#[test]
fn the_address_becomes_a_websocket_address_ending_in_ws() {
    for (configured, expected) in [
        ("http://host:18789", "ws://host:18789/ws"),
        ("https://gw.example/", "wss://gw.example/ws"),
        ("ws://host:18789/ws", "ws://host:18789/ws"),
        ("wss://gw.example/base", "wss://gw.example/base/ws"),
        ("wss://gw.example/base/ws/", "wss://gw.example/base/ws"),
        // 3.x rewrote the scheme by case-sensitive text replacement and
        // appended `/ws` to the whole string, query included.
        ("HTTPS://gw.example", "wss://gw.example/ws"),
        ("http://gw:18789/?x=1", "ws://gw:18789/ws?x=1"),
        ("  http://host:18789  ", "ws://host:18789/ws"),
    ] {
        assert_eq!(
            endpoint(configured).unwrap().as_str(),
            expected,
            "{configured}"
        );
    }
}

#[test]
fn an_address_that_cannot_lead_to_a_gateway_is_a_configuration_error() {
    for configured in ["ftp://host/ws", "host:18789", "", "http://"] {
        let error = endpoint(configured).unwrap_err();
        assert_eq!(error.kind(), "config", "{configured:?}");
        assert!(error.hint().unwrap().contains("openclaw_url"));
    }
}

#[test]
fn a_provider_needs_an_address_and_a_secret() {
    let no_address = OpenClaw::from_settings(&settings(&[("OPENCLAW_TOKEN", TOKEN)]))
        .err()
        .unwrap();
    assert_eq!(
        no_address.to_string(),
        "no gateway URL configured for openclaw"
    );
    // 3.3: "Run: gpterminal config set-openclaw-url <url>" and "Or set
    // OPENCLAW_URL environment variable". The same two ways, as the hint.
    assert_eq!(
        no_address.hint().as_deref(),
        Some("set it with `gpterminal config set openclaw_url <url>` or the OPENCLAW_URL variable")
    );

    let no_secret = OpenClaw::from_settings(&settings(&[("OPENCLAW_URL", "http://gw:18789")]))
        .err()
        .unwrap();
    assert_eq!(
        no_secret,
        AiError::missing_credential(ProviderKind::OpenClaw)
    );
}

#[tokio::test]
async fn the_models_of_a_gateway_are_its_agent() {
    let named = OpenClaw::from_settings(&settings(&[
        ("OPENCLAW_URL", "http://gw:18789"),
        ("OPENCLAW_TOKEN", TOKEN),
        ("OPENCLAW_AGENT", "helper"),
    ]))
    .unwrap();
    assert_eq!(named.list_models().await.unwrap(), ["helper"]);
    assert!(named.runs_own_tools());
    assert_eq!(named.kind(), ProviderKind::OpenClaw);

    let unnamed = OpenClaw::from_settings(&settings(&[
        ("OPENCLAW_URL", "http://gw:18789"),
        ("OPENCLAW_TOKEN", TOKEN),
    ]))
    .unwrap();
    assert_eq!(unnamed.list_models().await.unwrap(), ["default"]);
}

#[tokio::test]
async fn a_first_frame_that_is_not_the_challenge_fails_the_connection() {
    for opening in [
        "this is not json".to_owned(),
        json!({"type": "event", "event": "tick", "payload": {"ts": 1}}).to_string(),
        json!({"type": "res", "id": "go-1", "ok": true, "payload": {}}).to_string(),
    ] {
        let listener = Listener::bind().await;
        let provider = provider(&listener);
        let gateway = tokio::spawn(async move {
            let mut peer = listener.accept().await;
            peer.send_text(&opening).await;
            peer.receive_until_close().await.0
        });
        let error = failure(&provider, &turn("hi")).await;
        assert_eq!(error.kind(), "config");
        assert_eq!(
            error.to_string(),
            "the server at openclaw_url did not open with a gateway challenge"
        );
        assert!(!error.is_retryable());
        // Nothing was said to a server that is not a gateway: no secret.
        assert_eq!(within(gateway).await.unwrap(), Vec::<Value>::new());
    }
}

#[tokio::test]
async fn a_rejected_connect_names_the_gateways_reason_and_the_credential() {
    for (error, expected) in [
        (
            Some(json!({"code": "INVALID_REQUEST", "message": "bad token"})),
            "the gateway rejected the connection: INVALID_REQUEST: bad token",
        ),
        (None, "the gateway rejected the connection"),
    ] {
        let listener = Listener::bind().await;
        let provider = provider(&listener);
        let gateway = tokio::spawn(async move {
            let mut peer = listener.accept().await;
            peer.send(
                json!({"type": "event", "event": "connect.challenge", "payload": {"nonce": "n"}}),
            )
            .await;
            peer.receive().await;
            let mut rejection = json!({"type": "res", "id": "go-1", "ok": false});
            if let Some(error) = error {
                rejection["error"] = error;
            }
            peer.send(rejection).await;
            peer.receive_until_close().await.0
        });
        let error = failure(&provider, &turn("hi")).await;
        assert_eq!(error.to_string(), expected);
        assert_eq!(error.kind(), "config");
        assert!(!error.is_retryable());
        assert!(error.hint().unwrap().contains("openclaw_token"));
        // The message was never sent to a gateway that turned us away.
        assert_eq!(within(gateway).await.unwrap(), Vec::<Value>::new());
    }
}

/// The error of a turn whose `connect` the gateway answers with `rejection`.
async fn rejected_with(rejection: Value) -> AiError {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        peer.send(
            json!({"type": "event", "event": "connect.challenge", "payload": {"nonce": "n"}}),
        )
        .await;
        peer.receive().await;
        peer.send(json!({"type": "res", "id": "go-1", "ok": false, "error": rejection}))
            .await;
        peer.receive_until_close().await;
    });
    let error = failure(&provider, &turn("hi")).await;
    within(gateway).await.unwrap();
    error
}

#[tokio::test]
async fn a_gateway_that_cannot_serve_right_now_is_not_a_wrong_credential() {
    // The connect was answered with a reason to come back, once reported
    // as a configuration error with the advice to check the token.
    let starting = rejected_with(json!({
        "code": "UNAVAILABLE",
        "message": "gateway is starting",
        "retryable": true,
        "retryAfterMs": 2000,
    }))
    .await;
    assert_eq!(
        starting.to_string(),
        "openclaw API error 503: gateway is starting"
    );
    assert!(starting.is_retryable());
    assert_eq!(starting.retry_after(), Some(Duration::from_secs(2)));
    assert_eq!(
        starting.hint().as_deref(),
        Some("the provider is having trouble; try again in a moment")
    );

    // Without the gateway's word for it, nothing is sent again.
    let busy = rejected_with(json!({"code": "UNAVAILABLE", "message": "no agent is free"})).await;
    assert_eq!(busy.to_string(), "openclaw API error: no agent is free");
    assert!(!busy.is_retryable());
    assert_eq!(busy.hint(), None);
}

#[tokio::test]
async fn a_gateway_that_wants_a_paired_device_is_told_apart_from_a_wrong_secret() {
    for code in ["NOT_PAIRED", "NOT_LINKED"] {
        let error = rejected_with(json!({"code": code, "message": "pair this device first"})).await;
        assert_eq!(
            error.to_string(),
            format!("the gateway rejected the connection: {code}: pair this device first")
        );
        assert_eq!(error.kind(), "config");
        assert!(!error.is_retryable());
        let hint = error.hint().unwrap();
        assert!(hint.contains("without a paired device"), "{hint}");
        assert!(!hint.contains("check the gateway credential"), "{hint}");
    }
}

#[tokio::test]
async fn frames_before_the_hello_are_skipped() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        peer.send(
            json!({"type": "event", "event": "connect.challenge", "payload": {"nonce": "n"}}),
        )
        .await;
        peer.receive().await;
        // 3.x gave up when the frame after its request was not the answer.
        peer.send(json!({"type": "event", "event": "presence", "payload": {}}))
            .await;
        peer.send_text("{ not json").await;
        peer.send(json!({"type": "res", "id": "go-7", "ok": false}))
            .await;
        peer.send(hello(30_000)).await;
        peer.receive().await;
        answer(&mut peer, "connected").await;
        peer.receive_until_close().await;
    });
    let stream = provider
        .stream(&turn("hi"), CancellationToken::new())
        .await
        .unwrap();
    let (events, error) = drain(stream).await;
    assert_eq!(error, None);
    assert!(events.contains(&text("connected")));
    within(gateway).await.unwrap();
}

#[tokio::test]
async fn a_hello_without_an_object_payload_fails_the_connection() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        peer.send(
            json!({"type": "event", "event": "connect.challenge", "payload": {"nonce": "n"}}),
        )
        .await;
        peer.receive().await;
        peer.send(json!({"type": "res", "id": "go-1", "ok": true, "payload": "hello-ok"}))
            .await;
        peer.receive_until_close().await;
    });
    let error = failure(&provider, &turn("hi")).await;
    assert_eq!(
        error.to_string(),
        "cannot read the gateway's hello: its payload is not an object"
    );
    within(gateway).await.unwrap();
}

#[tokio::test]
async fn a_gateway_that_hangs_up_during_the_handshake_can_be_tried_again() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        peer.send(
            json!({"type": "event", "event": "connect.challenge", "payload": {"nonce": "n"}}),
        )
        .await;
        peer.receive().await;
        drop(peer);
    });
    let error = failure(&provider, &turn("hi")).await;
    assert_eq!(error.kind(), "network");
    assert!(error.is_retryable());
    within(gateway).await.unwrap();
}

#[tokio::test]
async fn nobody_listening_is_a_network_error_that_can_be_tried_again() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    drop(listener);
    let error = failure(&provider, &turn("hi")).await;
    assert_eq!(error.kind(), "network");
    assert!(error.is_retryable());
}

#[tokio::test]
async fn a_server_that_answers_with_plain_http_is_not_a_gateway() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let server = tokio::spawn(async move {
        listener
            .refuse("HTTP/1.1 404 Not Found\r\ncontent-length: 9\r\n\r\nnot found")
            .await;
    });
    let error = failure(&provider, &turn("hi")).await;
    assert_eq!(
        error.to_string(),
        "the server at openclaw_url answered the WebSocket upgrade with HTTP 404"
    );
    assert_eq!(
        error.hint().as_deref(),
        Some("check that openclaw_url is the address of an OpenClaw gateway")
    );
    assert!(!error.is_retryable());
    within(server).await.unwrap();
}

#[tokio::test]
async fn a_proxy_in_trouble_in_front_of_the_gateway_can_be_tried_again() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let server = tokio::spawn(async move {
        listener
            .refuse(
                "HTTP/1.1 503 Service Unavailable\r\nretry-after: 2\r\ncontent-length: 0\r\n\r\n",
            )
            .await;
    });
    let error = failure(&provider, &turn("hi")).await;
    assert_eq!(error.status(), Some(503));
    assert_eq!(error.retry_after(), Some(Duration::from_secs(2)));
    assert!(error.is_retryable());
    within(server).await.unwrap();
}

#[tokio::test]
async fn one_deadline_covers_the_whole_handshake() {
    let listener = Listener::bind().await;
    let mut provider = provider(&listener);
    provider.connect_deadline = Duration::from_millis(150);
    let (finished, wait) = oneshot::channel::<()>();
    let gateway = tokio::spawn(async move {
        // The upgrade succeeds; the challenge never comes. 3.x gave each
        // handshake read its own ten seconds on top of the dial.
        let peer = listener.accept().await;
        let _ = wait.await;
        drop(peer);
    });
    let error = failure(&provider, &turn("hi")).await;
    assert_eq!(
        error,
        AiError::Timeout {
            stage: TimeoutStage::Connect
        }
    );
    assert!(error.is_retryable());
    finished.send(()).unwrap();
    within(gateway).await.unwrap();
}

#[tokio::test]
async fn cancelling_during_the_handshake_returns_at_once() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let cancel = CancellationToken::new();
    let (connected, on_connected) = oneshot::channel::<()>();
    let (finished, wait) = oneshot::channel::<()>();
    let gateway = tokio::spawn(async move {
        let peer = listener.accept().await;
        connected.send(()).unwrap();
        let _ = wait.await;
        drop(peer);
    });
    let request = turn("hi");
    let (outcome, ()) = within(async {
        tokio::join!(provider.stream(&request, cancel.clone()), async {
            on_connected.await.unwrap();
            cancel.cancel();
        })
    })
    .await;
    assert_eq!(outcome.err(), Some(AiError::Cancelled));
    finished.send(()).unwrap();
    within(gateway).await.unwrap();
}
