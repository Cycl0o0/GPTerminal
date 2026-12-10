//! What a turn yields for what the gateway sends.

use std::time::Duration;

use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use super::*;
use crate::error::TimeoutStage;

/// Runs the turn `hi` against a gateway that sends `frames` after the
/// message has arrived, each as the given text, and returns what the stream
/// yielded.
async fn turn_answered_with(frames: Vec<String>) -> (Vec<StreamEvent>, Option<AiError>) {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        take_message(&mut peer).await;
        for frame in frames {
            peer.send_text(&frame).await;
        }
        peer.receive_until_close().await;
    });
    let stream = provider
        .stream(&turn("hi"), CancellationToken::new())
        .await
        .unwrap();
    let outcome = drain(stream).await;
    within(gateway).await.unwrap();
    outcome
}

fn frames(frames: &[Value]) -> Vec<String> {
    frames.iter().map(Value::to_string).collect()
}

#[tokio::test]
async fn every_event_passes_on_only_what_is_new_and_the_turn_ends_with_a_close() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        take_message(&mut peer).await;
        peer.send(started("r1")).await;
        peer.send(chat("r1", "delta", says("Hello wor"))).await;
        peer.send(chat("r1", "delta", says("Hello world"))).await;
        let mut done = chat("r1", "final", says("Hello world."));
        done["payload"]["stopReason"] = json!("end_turn");
        done["payload"]["usage"] = json!({});
        peer.send(done).await;
        peer.receive_until_close().await
    });
    let stream = provider
        .stream(&turn("hi"), CancellationToken::new())
        .await
        .unwrap();
    let (events, error) = drain(stream).await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            text("Hello wor"),
            text("ld"),
            text("."),
            StreamEvent::stop(StopReason::End),
        ]
    );
    let (after_the_message, close) = within(gateway).await.unwrap();
    assert_eq!(after_the_message, Vec::<Value>::new());
    let close = close.expect("the client closes with a close frame");
    assert_eq!(close.code, CloseCode::Normal);
    assert_eq!(close.reason.as_str(), "");
}

#[tokio::test]
async fn the_message_may_be_a_string_an_object_with_text_or_blocks() {
    let (events, error) = turn_answered_with(frames(&[
        started("r1"),
        chat("r1", "delta", json!("Hel")),
        // 3.x read nothing out of this shape.
        chat(
            "r1",
            "delta",
            json!({"role": "assistant", "content": "Hello"}),
        ),
        chat("r1", "delta", says("Hello, wörld")),
        chat("r1", "final", json!("Hello, wörld")),
    ]))
    .await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            text("Hel"),
            text("lo"),
            text(", wörld"),
            StreamEvent::stop(StopReason::End),
        ]
    );
}

#[tokio::test]
async fn text_that_starts_over_is_passed_on_whole() {
    let (events, error) = turn_answered_with(frames(&[
        started("r1"),
        chat("r1", "delta", says("Let me look at the file.")),
        // Shorter than what was passed on and not its beginning: 3.x
        // swallowed it until it outgrew the old length, then cut into it.
        chat("r1", "delta", says("It is é")),
        chat("r1", "final", says("It is émpty.")),
    ]))
    .await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            text("Let me look at the file."),
            text("It is é"),
            text("mpty."),
            StreamEvent::stop(StopReason::End),
        ]
    );
}

#[tokio::test]
async fn tool_activity_arrives_in_order_with_its_json_untouched() {
    // Keys out of order, an integer beyond 2^53 and markup: everything the
    // Go client changed by parsing and printing the value again.
    let arguments = r#"{"zeta":1,"alpha":{"big":9007199254740993},"html":"<b>&</b>"}"#;
    let start = format!(
        r#"{{"type":"event","event":"agent","payload":{{"runId":"r1","seq":5,"stream":"tool","ts":1765271641000,"data":{{"phase":"start","name":"exec","args":{arguments}}}}}}}"#
    );
    let (events, error) = turn_answered_with(vec![
        started("r1").to_string(),
        start,
        tool(
            "r1",
            json!({"phase": "result", "name": "exec", "result": "Error: denied\nline two"}),
        )
        .to_string(),
        tool("r1", json!({"phase": "start", "name": "read"})).to_string(),
        tool(
            "r1",
            json!({"phase": "result", "name": "read", "result": {"lines": 3}}),
        )
        .to_string(),
        // The final arrives right behind the last result; 3.x handled each
        // event on its own thread and could lose the result.
        chat("r1", "final", says("Done.")).to_string(),
    ])
    .await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            StreamEvent::ServerToolStart {
                id: None,
                name: "exec".into(),
                arguments: arguments.into(),
            },
            StreamEvent::ServerToolResult {
                id: None,
                name: "exec".into(),
                result: "Error: denied\nline two".into(),
            },
            StreamEvent::ServerToolStart {
                id: None,
                name: "read".into(),
                arguments: String::new(),
            },
            StreamEvent::ServerToolResult {
                id: None,
                name: "read".into(),
                result: r#"{"lines":3}"#.into(),
            },
            text("Done."),
            StreamEvent::stop(StopReason::End),
        ]
    );
}

#[tokio::test]
async fn tool_events_that_cannot_be_used_are_skipped() {
    let (events, error) = turn_answered_with(frames(&[
        started("r1"),
        tool("r1", json!({"phase": "start", "args": {"command": "ls"}})),
        tool("r1", json!({"phase": "update", "name": "exec", "partialResult": "…"})),
        tool("r1", json!("not an object")),
        json!({"type": "event", "event": "agent", "payload": {"runId": "r1", "seq": "five", "stream": "lifecycle", "ts": "now", "data": {"phase": "start", "name": "exec"}}}),
        // A sequence number that is not a number made 3.x drop the event.
        json!({"type": "event", "event": "agent", "payload": {"runId": "r1", "seq": "six", "stream": "tool", "ts": "now", "data": {"phase": "start", "name": "exec", "args": [1, 2]}}}),
        chat("r1", "final", says("ok")),
    ]))
    .await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            StreamEvent::ServerToolStart {
                id: None,
                name: "exec".into(),
                arguments: "[1,2]".into(),
            },
            text("ok"),
            StreamEvent::stop(StopReason::End),
        ]
    );
}

#[tokio::test]
async fn every_tool_block_of_a_message_is_announced_once() {
    let with_tools = json!({"role": "assistant", "content": [
        {"type": "text", "text": "Let me look."},
        {"type": "tool_use", "id": "t1", "name": "exec", "input": {"command": "ls"}},
        {"type": "tool_use", "id": "t2", "name": "read", "input": {"path": "a"}},
    ]});
    let finished = json!({"role": "assistant", "content": [
        {"type": "text", "text": "Let me look."},
        {"type": "tool_use", "id": "t1", "name": "exec", "input": {"command": "ls"}},
        {"type": "tool_use", "id": "t2", "name": "read", "input": {"path": "a"}},
        {"type": "text", "text": " Two files."},
    ]});
    let (events, error) = turn_answered_with(frames(&[
        started("r1"),
        // Two calls in one snapshot: 3.x announced the first only.
        chat("r1", "delta", with_tools.clone()),
        // The same calls again as agent events, and in a later snapshot.
        tool(
            "r1",
            json!({"phase": "start", "name": "exec", "args": {"command": "ls"}}),
        ),
        tool(
            "r1",
            json!({"phase": "start", "name": "read", "args": {"path": "a"}}),
        ),
        chat("r1", "delta", with_tools),
        tool(
            "r1",
            json!({"phase": "result", "name": "exec", "result": "a\nb"}),
        ),
        // A second call of a tool already used is a new call.
        tool(
            "r1",
            json!({"phase": "start", "name": "exec", "args": {"command": "pwd"}}),
        ),
        chat("r1", "final", finished),
    ]))
    .await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            text("Let me look."),
            StreamEvent::ServerToolStart {
                id: None,
                name: "exec".into(),
                arguments: r#"{"command":"ls"}"#.into(),
            },
            StreamEvent::ServerToolStart {
                id: None,
                name: "read".into(),
                arguments: r#"{"path":"a"}"#.into(),
            },
            StreamEvent::ServerToolResult {
                id: None,
                name: "exec".into(),
                result: "a\nb".into(),
            },
            StreamEvent::ServerToolStart {
                id: None,
                name: "exec".into(),
                arguments: r#"{"command":"pwd"}"#.into(),
            },
            text(" Two files."),
            StreamEvent::stop(StopReason::End),
        ]
    );
}

#[tokio::test]
async fn events_of_another_run_are_not_ours() {
    let (events, error) = turn_answered_with(frames(&[
        started("r1"),
        chat("r0", "delta", says("INTRUDER")),
        tool("r0", json!({"phase": "start", "name": "exec", "args": {}})),
        // The end of a run cancelled earlier in the same session must not
        // end this one.
        chat("r0", "final", says("INTRUDER")),
        json!({"type": "event", "event": "chat", "payload": {"runId": "r0", "sessionKey": WORK, "state": "aborted"}}),
        chat("r1", "final", says("mine")),
    ]))
    .await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            text("mine"),
            StreamEvent::stop(StopReason::End)
        ]
    );
}

#[tokio::test]
async fn events_before_the_acknowledgement_wait_until_the_run_has_a_name() {
    let (events, error) = turn_answered_with(frames(&[
        // A run of this session that was cancelled a moment ago winds down
        // while the new message is on its way.
        json!({"type": "event", "event": "chat", "payload": {"runId": "r0", "sessionKey": WORK, "state": "aborted"}}),
        chat("r0", "final", says("INTRUDER")),
        tool("r0", json!({"phase": "result", "name": "exec", "result": "late"})),
        // The first event of the new run overtakes its acknowledgement.
        chat("r1", "delta", says("Mi")),
        started("r1"),
        chat("r1", "final", says("Mine")),
    ]))
    .await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            text("Mi"),
            text("ne"),
            StreamEvent::stop(StopReason::End)
        ]
    );
}

#[tokio::test]
async fn without_a_run_id_the_session_key_tells_whose_event_it_is() {
    let from = |session_key: &str, state: &str, said: &str| json!({"type": "event", "event": "chat", "payload": {"sessionKey": session_key, "state": state, "message": says(said)}});
    let (events, error) = turn_answered_with(frames(&[
        // An acknowledgement that names no run.
        json!({"type": "res", "id": "go-2", "ok": true, "payload": {}}),
        from("gpterminal-other", "final", "INTRUDER"),
        from("agent:main:gpterminal-work", "delta", "mi"),
        // Nothing to tell it by: taken, as 3.x took everything.
        json!({"type": "event", "event": "chat", "payload": {"state": "final", "message": says("mine")}}),
    ]))
    .await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            text("mi"),
            text("ne"),
            StreamEvent::stop(StopReason::End)
        ]
    );
}

#[tokio::test]
async fn a_run_the_acknowledgement_did_not_name_is_named_by_its_first_event() {
    let exec = |run_id: &str, command: &str| {
        tool(
            run_id,
            json!({"phase": "start", "name": "exec", "args": {"command": command}}),
        )
    };
    let (events, error) = turn_answered_with(frames(&[
        json!({"type": "res", "id": "go-2", "ok": true, "payload": {"status": "started"}}),
        // This session's first event names the run. Agent events carry no
        // session key, so until here there was nothing to tell them by.
        chat("r1", "delta", says("Looking.")),
        exec("r0", "rm -rf /srv/other"),
        tool(
            "r0",
            json!({"phase": "result", "name": "exec", "result": "INTRUDER"}),
        ),
        exec("r1", "ls"),
        // Another session's event does not rename the run.
        json!({"type": "event", "event": "chat", "payload": {"runId": "r0", "sessionKey": "gpterminal-other", "state": "final", "message": says("INTRUDER")}}),
        // And once the run has a name, the session key alone is not enough.
        chat("r0", "final", says("INTRUDER")),
        chat("r1", "final", says("Looking. One file.")),
    ]))
    .await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            text("Looking."),
            StreamEvent::ServerToolStart {
                id: None,
                name: "exec".into(),
                arguments: r#"{"command":"ls"}"#.into(),
            },
            text(" One file."),
            StreamEvent::stop(StopReason::End),
        ]
    );
}

#[tokio::test]
async fn a_run_named_by_its_first_event_is_aborted_by_that_name() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let cancel = CancellationToken::new();
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        take_message(&mut peer).await;
        peer.send(json!({"type": "res", "id": "go-2", "ok": true, "payload": {}}))
            .await;
        peer.send(chat("r7", "delta", says("Working"))).await;
        peer.receive_until_close().await.0
    });
    let mut stream = provider.stream(&turn("hi"), cancel.clone()).await.unwrap();
    assert_eq!(within(stream.next()).await, Some(Ok(session(WORK))));
    assert_eq!(within(stream.next()).await, Some(Ok(text("Working"))));
    cancel.cancel();
    assert_eq!(within(stream.next()).await, Some(Err(AiError::Cancelled)));
    assert_eq!(
        within(gateway).await.unwrap(),
        [json!({
            "type": "req",
            "id": "go-3",
            "method": "chat.abort",
            "params": {"sessionKey": WORK, "runId": "r7"},
        })]
    );
}

#[tokio::test]
async fn an_answer_inside_the_acknowledgement_is_the_whole_turn() {
    // What the SDK's mock gateway answers: no events at all. 3.x waited for
    // events forever.
    let (events, error) = turn_answered_with(frames(&[json!({
        "type": "res",
        "id": "go-2",
        "ok": true,
        "payload": {"runId": "run-1", "sessionKey": WORK, "seq": 1, "state": "final", "message": "Mock response to: hi"},
    })]))
    .await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            text("Mock response to: hi"),
            StreamEvent::stop(StopReason::End),
        ]
    );
}

#[tokio::test]
async fn an_answer_cut_at_the_token_limit_says_so() {
    let mut cut = chat("r1", "final", says("Once upon a"));
    cut["payload"]["stopReason"] = json!("max_tokens");
    let (events, error) = turn_answered_with(frames(&[started("r1"), cut])).await;
    assert_eq!(error, None);
    assert_eq!(
        events.last(),
        Some(&StreamEvent::Stop {
            reason: StopReason::MaxTokens,
            detail: Some("max_tokens".into()),
        })
    );
}

#[tokio::test]
async fn frames_that_are_not_for_this_turn_are_skipped() {
    let (events, error) = turn_answered_with(vec![
        "this is not json".to_owned(),
        "[1, 2, 3]".to_owned(),
        json!({"type": "res", "id": "go-99", "ok": false, "error": {"code": "X", "message": "not ours"}})
            .to_string(),
        json!({"type": "event", "event": "tick", "payload": {"ts": 1}}).to_string(),
        json!({"type": "event", "event": "shutdown", "payload": {"reason": "restart"}}).to_string(),
        json!({"type": "event", "event": "chat", "payload": 7}).to_string(),
        json!({"type": "event", "event": "chat", "payload": {"runId": "r1", "state": "thinking"}})
            .to_string(),
        json!({"type": "invoke", "id": "i1"}).to_string(),
        started("r1").to_string(),
        chat("r1", "final", says("still here")).to_string(),
    ])
    .await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            text("still here"),
            StreamEvent::stop(StopReason::End)
        ]
    );
}

#[tokio::test]
async fn a_refused_message_is_an_error_and_closes_the_connection() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        take_message(&mut peer).await;
        peer.send(json!({
            "type": "res",
            "id": "go-2",
            "ok": false,
            "error": {"code": "INVALID_REQUEST", "message": "unknown agent"},
        }))
        .await;
        peer.receive_until_close().await.1
    });
    let stream = provider
        .stream(&turn("hi"), CancellationToken::new())
        .await
        .unwrap();
    let (events, error) = drain(stream).await;
    assert_eq!(events, []);
    let error = error.unwrap();
    assert_eq!(error.to_string(), "openclaw API error: unknown agent");
    assert!(!error.is_retryable());
    // 3.x left the socket and its reader running after this.
    let close = within(gateway).await.unwrap();
    assert_eq!(close.map(|frame| frame.code), Some(CloseCode::Normal));
}

#[tokio::test]
async fn a_refusal_the_gateway_marks_as_worth_repeating_can_be_sent_again() {
    for (refusal, expected, wait) in [
        (
            json!({"code": "UNAVAILABLE", "message": "gateway is starting", "retryable": true, "retryAfterMs": 2000}),
            "openclaw API error 503: gateway is starting",
            Some(Duration::from_secs(2)),
        ),
        (
            json!({"code": "AGENT_TIMEOUT", "retryable": true}),
            "openclaw API error 503 (AGENT_TIMEOUT)",
            None,
        ),
    ] {
        let (events, error) = turn_answered_with(frames(&[
            json!({"type": "res", "id": "go-2", "ok": false, "error": refusal}),
        ]))
        .await;
        // The first thing the stream yields, which is what lets the client
        // send the message again: the gateway did not take it.
        assert_eq!(events, []);
        let error = error.unwrap();
        assert_eq!(error.to_string(), expected);
        assert!(error.is_retryable());
        assert_eq!(error.retry_after(), wait);
        assert_eq!(
            error.hint().as_deref(),
            Some("the provider is having trouble; try again in a moment")
        );
    }

    let (_, error) =
        turn_answered_with(frames(&[json!({"type": "res", "id": "go-2", "ok": false})])).await;
    let error = error.unwrap();
    assert_eq!(
        error.to_string(),
        "openclaw API error: the gateway refused the message"
    );
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn an_error_of_the_agent_ends_the_turn_with_its_message() {
    for (payload, expected) in [
        (
            json!({"runId": "r1", "sessionKey": WORK, "state": "error", "errorMessage": "the model is overloaded"}),
            "openclaw API error: the model is overloaded",
        ),
        (
            json!({"runId": "r1", "sessionKey": WORK, "state": "error"}),
            "openclaw API error: the agent reported an error without a message",
        ),
    ] {
        let (events, error) = turn_answered_with(frames(&[
            started("r1"),
            chat("r1", "delta", says("Let me")),
            json!({"type": "event", "event": "chat", "payload": payload}),
        ]))
        .await;
        assert_eq!(events, [session(WORK), text("Let me")]);
        assert_eq!(error.unwrap().to_string(), expected);
    }
}

#[tokio::test]
async fn a_run_the_gateway_aborted_is_reported_as_stopped_early() {
    let (events, error) = turn_answered_with(frames(&[
        started("r1"),
        chat("r1", "delta", says("Let me")),
        json!({"type": "event", "event": "chat", "payload": {"runId": "r1", "sessionKey": WORK, "state": "aborted"}}),
    ]))
    .await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            text("Let me"),
            StreamEvent::Stop {
                reason: StopReason::Other,
                detail: Some("aborted by the gateway".into()),
            },
        ]
    );
}

#[tokio::test]
async fn a_connection_lost_before_the_end_is_an_error_not_a_short_answer() {
    const LOST: &str =
        "network error: the connection to the gateway was lost before the reply finished";
    for (parting, expected) in [
        (None, None),
        (Some(""), Some(LOST.to_owned())),
        (
            Some("service restart"),
            Some(format!("{LOST}: the gateway closed it: service restart")),
        ),
    ] {
        let listener = Listener::bind().await;
        let provider = provider(&listener);
        let gateway = tokio::spawn(async move {
            let mut peer = listener.accept().await;
            take_message(&mut peer).await;
            peer.send(started("r1")).await;
            peer.send(chat("r1", "delta", says("The answer is"))).await;
            if let Some(reason) = parting {
                peer.close(reason).await;
            }
        });
        let stream = provider
            .stream(&turn("hi"), CancellationToken::new())
            .await
            .unwrap();
        let (events, error) = drain(stream).await;
        // What had arrived is delivered first, then the loss is reported.
        assert_eq!(events, [session(WORK), text("The answer is")]);
        let error = error.unwrap();
        assert_eq!(error.kind(), "network");
        match expected {
            Some(expected) => assert_eq!(error.to_string(), expected),
            // A connection that is cut off says why in the words of the
            // operating system or the WebSocket library.
            None => assert!(error.to_string().starts_with(LOST), "{error}"),
        }
        within(gateway).await.unwrap();
    }
}

#[tokio::test]
async fn a_frame_that_cannot_be_read_is_reported_as_what_it_is() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        take_message(&mut peer).await;
        peer.send(started("r1")).await;
        peer.send(chat("r1", "delta", says("So far"))).await;
        peer.send_malformed_text(b"\xff\xfe not text").await;
        peer.receive_until_close().await;
    });
    let stream = provider
        .stream(&turn("hi"), CancellationToken::new())
        .await
        .unwrap();
    let (events, error) = drain(stream).await;
    assert_eq!(events, [session(WORK), text("So far")]);
    // Once "the connection to the gateway was lost", with the advice to
    // check the connection.
    let error = error.unwrap();
    assert_eq!(error.kind(), "decode");
    assert!(
        error
            .to_string()
            .starts_with("cannot read the WebSocket message: UTF-8 encoding error"),
        "{error}"
    );
    within(gateway).await.unwrap();
}

#[tokio::test]
async fn a_loss_before_the_reply_begins_is_never_sent_again() {
    for (acknowledged, expected) in [
        (
            false,
            "openclaw API error: the connection was lost before the gateway acknowledged the message",
        ),
        (
            true,
            "openclaw API error: the connection to the gateway was lost before the agent answered",
        ),
    ] {
        let listener = Listener::bind().await;
        let provider = provider(&listener);
        let gateway = tokio::spawn(async move {
            let mut peer = listener.accept().await;
            take_message(&mut peer).await;
            if acknowledged {
                peer.send(started("r1")).await;
            }
            peer.close("").await;
        });
        let stream = provider
            .stream(&turn("hi"), CancellationToken::new())
            .await
            .unwrap();
        let (events, error) = drain(stream).await;
        // Nothing, not even the session key: the error is the first thing
        // the caller sees, and it must not invite a second attempt. The
        // gateway read the message, so the agent may be acting on it.
        assert_eq!(events, []);
        let error = error.unwrap();
        assert_eq!(error.to_string(), expected);
        assert!(!error.is_retryable());
        within(gateway).await.unwrap();
    }
}

#[tokio::test]
async fn a_gateway_that_streams_without_acknowledging_is_given_up() {
    let listener = Listener::bind().await;
    let mut provider = provider(&listener);
    provider.held_limit = 4_096;
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        take_message(&mut peer).await;
        // Tool results do not replace one another the way snapshots of the
        // reply do, so each of these takes its room.
        for _ in 0..8 {
            peer.send(tool(
                "r1",
                json!({"phase": "result", "name": "read", "result": "x".repeat(1_000)}),
            ))
            .await;
        }
        peer.receive_until_close().await
    });
    let stream = provider
        .stream(&turn("hi"), CancellationToken::new())
        .await
        .unwrap();
    let (events, error) = drain(stream).await;
    assert_eq!(events, []);
    let error = error.unwrap();
    assert_eq!(
        error.to_string(),
        "openclaw API error: the gateway kept sending events without acknowledging the message"
    );
    assert!(!error.is_retryable());
    // The agent is at work, evidently, and nobody is listening any more.
    let (sent, close) = within(gateway).await.unwrap();
    assert_eq!(
        sent,
        [json!({
            "type": "req",
            "id": "go-3",
            "method": "chat.abort",
            "params": {"sessionKey": WORK},
        })]
    );
    assert_eq!(close.map(|frame| frame.code), Some(CloseCode::Normal));
}

#[tokio::test]
async fn a_reply_that_runs_ahead_of_its_acknowledgement_is_held_once() {
    let listener = Listener::bind().await;
    let mut provider = provider(&listener);
    provider.held_limit = 4_096;
    let reply = "word ".repeat(400);
    let whole = reply.clone();
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        take_message(&mut peer).await;
        // Forty snapshots of up to 2,000 bytes: far more than the limit if
        // each were kept, as they all were once.
        for end in (50..=reply.len()).step_by(50) {
            peer.send(chat("r1", "delta", says(&reply[..end]))).await;
        }
        peer.send(started("r1")).await;
        peer.send(chat("r1", "final", says(&reply))).await;
        peer.receive_until_close().await;
    });
    let stream = provider
        .stream(&turn("hi"), CancellationToken::new())
        .await
        .unwrap();
    let (events, error) = drain(stream).await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            session(WORK),
            text(&whole),
            StreamEvent::stop(StopReason::End)
        ]
    );
    within(gateway).await.unwrap();
}

#[tokio::test]
async fn cancelling_tells_the_gateway_to_stop_the_run() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let cancel = CancellationToken::new();
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        take_message(&mut peer).await;
        peer.send(started("r1")).await;
        peer.send(chat("r1", "delta", says("Working on it"))).await;
        peer.receive_until_close().await
    });
    let mut stream = provider.stream(&turn("hi"), cancel.clone()).await.unwrap();
    assert_eq!(within(stream.next()).await, Some(Ok(session(WORK))));
    assert_eq!(within(stream.next()).await, Some(Ok(text("Working on it"))));
    cancel.cancel();
    assert_eq!(within(stream.next()).await, Some(Err(AiError::Cancelled)));
    assert_eq!(within(stream.next()).await, None);

    let (sent, close) = within(gateway).await.unwrap();
    assert_eq!(
        sent,
        [json!({
            "type": "req",
            "id": "go-3",
            "method": "chat.abort",
            "params": {"sessionKey": WORK, "runId": "r1"},
        })]
    );
    assert_eq!(close.map(|frame| frame.code), Some(CloseCode::Normal));
}

#[tokio::test]
async fn a_run_cancelled_before_it_has_a_name_is_aborted_by_session() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let cancel = CancellationToken::new();
    let (received, on_received) = oneshot::channel::<()>();
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        take_message(&mut peer).await;
        received.send(()).unwrap();
        peer.receive_until_close().await.0
    });
    let stream = provider.stream(&turn("hi"), cancel.clone()).await.unwrap();
    on_received.await.unwrap();
    cancel.cancel();
    let (events, error) = drain(stream).await;
    assert_eq!(events, []);
    assert_eq!(error, Some(AiError::Cancelled));
    assert_eq!(
        within(gateway).await.unwrap(),
        [json!({
            "type": "req",
            "id": "go-3",
            "method": "chat.abort",
            "params": {"sessionKey": WORK},
        })]
    );
}

#[tokio::test]
async fn pings_go_out_at_the_interval_the_gateway_names() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        greet(&mut peer, 100).await;
        peer.receive().await;
        peer.send(started("r1")).await;
        let first = peer.receive_ping().await;
        let second = peer.receive_ping().await;
        peer.send(chat("r1", "final", says("pong"))).await;
        peer.receive_until_close().await;
        (first, second)
    });
    let stream = provider
        .stream(&turn("hi"), CancellationToken::new())
        .await
        .unwrap();
    let (events, error) = drain(stream).await;
    assert_eq!(error, None);
    assert!(events.contains(&text("pong")));
    // Control frames with an empty payload, as the Go client sent them.
    assert_eq!(within(gateway).await.unwrap(), (Vec::new(), Vec::new()));
}

#[tokio::test]
async fn a_gateway_that_falls_silent_fails_the_turn() {
    #[derive(Clone, Copy, Debug)]
    enum Reached {
        Sent,
        Acknowledged,
        Answering,
    }
    for reached in [Reached::Sent, Reached::Acknowledged, Reached::Answering] {
        let listener = Listener::bind().await;
        let provider = provider(&listener);
        let (finished, wait) = oneshot::channel::<()>();
        let gateway = tokio::spawn(async move {
            let mut peer = listener.accept().await;
            greet(&mut peer, 100).await;
            peer.receive().await;
            if matches!(reached, Reached::Acknowledged | Reached::Answering) {
                peer.send(started("r1")).await;
            }
            if matches!(reached, Reached::Answering) {
                peer.send(chat("r1", "delta", says("Let me"))).await;
            }
            // Not reading means not answering pings either: for the client
            // this is a connection that died without a word.
            let _ = wait.await;
            drop(peer);
        });
        let stream = provider
            .stream(&turn("hi"), CancellationToken::new())
            .await
            .unwrap();
        let (events, error) = drain(stream).await;
        let error = error.unwrap();
        match reached {
            Reached::Answering => {
                assert_eq!(events, [session(WORK), text("Let me")]);
                assert_eq!(
                    error,
                    AiError::Timeout {
                        stage: TimeoutStage::Response
                    }
                );
            }
            // Until the caller has seen something of the response, the
            // error is one the client does not answer with a second
            // attempt: the acknowledgement alone yields no event.
            Reached::Sent | Reached::Acknowledged => {
                assert_eq!(events, [], "{reached:?}");
                let what = match reached {
                    Reached::Sent => "it acknowledged the message",
                    _ => "the agent answered",
                };
                assert_eq!(
                    error.to_string(),
                    format!("openclaw API error: the gateway stopped responding before {what}")
                );
                assert!(!error.is_retryable());
            }
        }
        finished.send(()).unwrap();
        within(gateway).await.unwrap();
    }
}

#[tokio::test]
async fn a_quiet_agent_is_not_a_dead_connection() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        greet(&mut peer, 100).await;
        peer.receive().await;
        peer.send(started("r1")).await;
        // The agent says nothing for three heartbeats. Reading the pings
        // answers them, and that is all the client needs to keep waiting.
        for _ in 0..3 {
            peer.receive_ping().await;
        }
        peer.send(chat("r1", "final", says("after a long thought")))
            .await;
        peer.receive_until_close().await;
    });
    let stream = provider
        .stream(&turn("hi"), CancellationToken::new())
        .await
        .unwrap();
    let (events, error) = drain(stream).await;
    assert_eq!(error, None);
    assert!(events.contains(&text("after a long thought")));
    within(gateway).await.unwrap();
}

#[tokio::test]
async fn a_caller_that_was_away_does_not_make_the_gateway_look_dead() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let gateway = tokio::spawn(async move {
        let mut peer = listener.accept().await;
        greet(&mut peer, 100).await;
        peer.receive().await;
        peer.send(started("r1")).await;
        peer.send(chat("r1", "delta", says("still"))).await;
        peer.receive_ping().await;
        peer.send(chat("r1", "final", says("still here"))).await;
        peer.receive_until_close().await;
    });
    let mut stream = provider
        .stream(&turn("hi"), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(within(stream.next()).await, Some(Ok(session(WORK))));
    assert_eq!(within(stream.next()).await, Some(Ok(text("still"))));
    // Nobody polls the stream for longer than two heartbeats, so no ping
    // goes out in that time. The wait is the thing under test.
    tokio::time::sleep(Duration::from_millis(350)).await;
    let (events, error) = drain(stream).await;
    assert_eq!(error, None);
    assert_eq!(events, [text(" here"), StreamEvent::stop(StopReason::End)]);
    within(gateway).await.unwrap();
}

#[tokio::test]
async fn two_turns_on_one_provider_do_not_disturb_each_other() {
    let listener = Listener::bind().await;
    let provider = provider(&listener);
    let gateway = tokio::spawn(async move {
        let mut first = listener.accept().await;
        take_message(&mut first).await;
        // 3.x closed the first turn's socket when the second one started.
        let mut second = listener.accept().await;
        take_message(&mut second).await;
        answer(&mut second, "second").await;
        answer(&mut first, "first").await;
        first.receive_until_close().await;
        second.receive_until_close().await;
    });
    let first = provider
        .stream(&turn("one"), CancellationToken::new())
        .await
        .unwrap();
    let second = provider
        .stream(&turn("two"), CancellationToken::new())
        .await
        .unwrap();
    let (first, second) = tokio::join!(drain(first), drain(second));
    assert_eq!(
        first,
        (
            vec![
                session(WORK),
                text("first"),
                StreamEvent::stop(StopReason::End)
            ],
            None
        )
    );
    assert_eq!(
        second,
        (
            vec![
                session(WORK),
                text("second"),
                StreamEvent::stop(StopReason::End)
            ],
            None
        )
    );
    within(gateway).await.unwrap();
}
