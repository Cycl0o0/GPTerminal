use futures_util::{StreamExt, stream};

use super::*;

fn event(name: Option<&str>, data: &str) -> SseEvent {
    SseEvent {
        event: name.map(str::to_owned),
        data: data.to_owned(),
    }
}

/// Decodes `input` cut into chunks of `size` bytes.
fn decode_in_chunks(input: &[u8], size: usize) -> Vec<SseEvent> {
    let mut decoder = SseDecoder::new();
    let mut events = Vec::new();
    for chunk in input.chunks(size) {
        events.extend(decoder.feed(chunk).unwrap());
    }
    events.extend(decoder.finish());
    events
}

/// Decodes `input` cut in two at `at`.
fn decode_split_at(input: &[u8], at: usize) -> Vec<SseEvent> {
    let mut decoder = SseDecoder::new();
    let mut events = decoder.feed(&input[..at]).unwrap();
    events.extend(decoder.feed(&input[at..]).unwrap());
    events.extend(decoder.finish());
    events
}

/// From the Anthropic streaming documentation (`research/providers.md` 2.4).
const ANTHROPIC_STREAM: &str = concat!(
    "event: message_start\n",
    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_014p7gG3wDgGV9EUtLvnow3U\",\"usage\":{\"input_tokens\":472,\"output_tokens\":2}}}\n",
    "\n",
    "event: content_block_start\n",
    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n",
    "\n",
    "event: ping\n",
    "data: {\"type\": \"ping\"}\n",
    "\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Okay\"}}\n",
    "\n",
    "event: message_stop\n",
    "data: {\"type\":\"message_stop\"}\n",
    "\n",
);

/// From the OpenAI Chat Completions documentation (`research/providers.md` 3.3).
const OPENAI_STREAM: &str = concat!(
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n",
    "\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"},\"finish_reason\":null}]}\n",
    "\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
    "\n",
    "data: [DONE]\n",
    "\n",
);

#[test]
fn named_events_carry_their_name_and_data() {
    let events = decode_in_chunks(ANTHROPIC_STREAM.as_bytes(), usize::MAX);
    let names: Vec<_> = events
        .iter()
        .map(|event| event.event.as_deref().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "message_start",
            "content_block_start",
            "ping",
            "content_block_delta",
            "message_stop"
        ]
    );
    assert_eq!(events[2].data, r#"{"type": "ping"}"#);
    assert_eq!(
        events[3].data,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Okay"}}"#
    );
}

#[test]
fn data_only_events_have_no_name() {
    let events = decode_in_chunks(OPENAI_STREAM.as_bytes(), usize::MAX);
    assert_eq!(events.len(), 4);
    assert!(events.iter().all(|event| event.event.is_none()));
    assert_eq!(events[3], event(None, "[DONE]"));
}

#[test]
fn any_chunking_gives_the_same_events() {
    let multibyte = "event: delta\ndata: {\"text\":\"caf\u{e9} \u{65e5}\u{672c}\u{8a9e} \u{1f980}\"}\n\ndata: \u{2713}\n\n";
    let crlf = ANTHROPIC_STREAM.replace('\n', "\r\n");
    let lone_cr = OPENAI_STREAM.replace('\n', "\r");
    for input in [
        ANTHROPIC_STREAM,
        OPENAI_STREAM,
        multibyte,
        crlf.as_str(),
        lone_cr.as_str(),
    ] {
        let whole = decode_in_chunks(input.as_bytes(), usize::MAX);
        assert!(!whole.is_empty());
        for size in [1, 2, 3, 5, 7, 16] {
            assert_eq!(
                decode_in_chunks(input.as_bytes(), size),
                whole,
                "chunks of {size} bytes"
            );
        }
        for at in 0..=input.len() {
            assert_eq!(
                decode_split_at(input.as_bytes(), at),
                whole,
                "split at byte {at}"
            );
        }
    }
}

#[test]
fn a_chunk_boundary_inside_a_character_does_not_damage_it() {
    let input = "data: \u{1f980}\u{e9}\n\n".as_bytes();
    // Byte 8 is in the middle of the four-byte crab.
    assert!(std::str::from_utf8(&input[..8]).is_err());
    assert_eq!(decode_split_at(input, 8), [event(None, "\u{1f980}\u{e9}")]);
    assert_eq!(decode_in_chunks(input, 1), [event(None, "\u{1f980}\u{e9}")]);
}

#[test]
fn a_crlf_cut_between_its_two_bytes_is_one_line_ending() {
    let mut decoder = SseDecoder::new();
    // If the line feed that opens the second chunk counted as a blank line,
    // the event would be delivered here with only its first data line.
    assert_eq!(decoder.feed(b"data: a\r").unwrap(), []);
    assert_eq!(decoder.feed(b"\ndata: b\r").unwrap(), []);
    assert_eq!(decoder.feed(b"\n\r").unwrap(), [event(None, "a\nb")]);
    assert_eq!(
        decoder.feed(b"\ndata: c\r\n\r\n").unwrap(),
        [event(None, "c")]
    );
    assert_eq!(decoder.finish(), None);
}

#[test]
fn an_empty_chunk_between_cr_and_lf_changes_nothing() {
    let mut decoder = SseDecoder::new();
    assert_eq!(decoder.feed(b"data: a\r").unwrap(), []);
    assert_eq!(decoder.feed(b"").unwrap(), []);
    assert_eq!(decoder.feed(b"\n\r\n").unwrap(), [event(None, "a")]);
}

#[test]
fn crlf_and_lone_cr_streams_decode_like_lf() {
    let expected = decode_in_chunks(ANTHROPIC_STREAM.as_bytes(), usize::MAX);
    let crlf = ANTHROPIC_STREAM.replace('\n', "\r\n");
    let lone_cr = ANTHROPIC_STREAM.replace('\n', "\r");
    assert_eq!(decode_in_chunks(crlf.as_bytes(), usize::MAX), expected);
    assert_eq!(decode_in_chunks(lone_cr.as_bytes(), usize::MAX), expected);
}

#[test]
fn several_data_lines_are_joined_with_newlines() {
    let events = decode_in_chunks(b"data: first\ndata:\ndata: third\n\n", usize::MAX);
    assert_eq!(events, [event(None, "first\n\nthird")]);
}

#[test]
fn only_one_space_after_the_colon_is_dropped() {
    let events = decode_in_chunks(b"data:tight\n\ndata: one\n\ndata:  two\n\n", usize::MAX);
    assert_eq!(
        events,
        [
            event(None, "tight"),
            event(None, "one"),
            event(None, " two")
        ]
    );
}

#[test]
fn comments_and_unknown_fields_are_skipped_without_limit() {
    let mut input = String::new();
    // More keep-alive lines than the 300 after which go-openai gave up.
    for _ in 0..1000 {
        input.push_str(": keep-alive\n\n");
    }
    input.push_str("id: 7\nretry: 3000\nnonsense\ndata: payload\n\n");
    assert_eq!(
        decode_in_chunks(input.as_bytes(), 64),
        [event(None, "payload")]
    );
}

#[test]
fn an_event_without_data_is_not_delivered_and_its_name_does_not_leak() {
    let events = decode_in_chunks(b"event: lonely\n\ndata: next\n\n", usize::MAX);
    assert_eq!(events, [event(None, "next")]);
}

#[test]
fn an_empty_event_name_means_no_name() {
    let events = decode_in_chunks(b"event:\ndata: x\n\n", usize::MAX);
    assert_eq!(events, [event(None, "x")]);
}

#[test]
fn a_leading_byte_order_mark_is_ignored() {
    let input = b"\xEF\xBB\xBFdata: x\n\ndata: y\n\n";
    for size in [1, 2, usize::MAX] {
        assert_eq!(
            decode_in_chunks(input, size),
            [event(None, "x"), event(None, "y")]
        );
    }
}

#[test]
fn the_last_event_is_delivered_when_the_stream_ends_without_a_blank_line() {
    let mut decoder = SseDecoder::new();
    assert_eq!(
        decoder
            .feed(b"data: one\n\nevent: end\ndata: [DONE]")
            .unwrap(),
        [event(None, "one")]
    );
    assert_eq!(decoder.finish(), Some(event(Some("end"), "[DONE]")));
    assert_eq!(decoder.finish(), None);

    let mut decoder = SseDecoder::new();
    assert_eq!(decoder.feed(b"data: complete line\n").unwrap(), []);
    assert_eq!(decoder.finish(), Some(event(None, "complete line")));
}

#[test]
fn bytes_that_are_not_utf8_are_replaced_not_fatal() {
    let events = decode_in_chunks(b"data: a\xFFb\n\n", usize::MAX);
    assert_eq!(events, [event(None, "a\u{fffd}b")]);
}

#[tokio::test]
async fn a_byte_stream_becomes_an_event_stream() {
    let chunks = ["event: a\nda", "ta: 1\n\ndata: 2\n", "\ndata: 3"]
        .map(|chunk| Ok::<_, AiError>(chunk.as_bytes().to_vec()));
    let decoded: Vec<_> = events(stream::iter(chunks)).collect().await;
    assert_eq!(
        decoded,
        [
            Ok(event(Some("a"), "1")),
            Ok(event(None, "2")),
            Ok(event(None, "3"))
        ]
    );
}

#[tokio::test]
async fn an_error_of_the_byte_stream_is_passed_on_and_ends_the_events() {
    let chunks = vec![
        Ok("data: before\n\ndata: half".as_bytes()),
        Err(AiError::network("connection reset")),
        Ok("\n\ndata: after\n\n".as_bytes()),
    ];
    let decoded: Vec<_> = events(stream::iter(chunks)).collect().await;
    assert_eq!(
        decoded,
        [
            Ok(event(None, "before")),
            Err(AiError::network("connection reset"))
        ]
    );
}

/// A decoder that gives up on an event of more than `limit` bytes.
fn decoder_limited_to(limit: usize) -> SseDecoder {
    SseDecoder {
        limit,
        ..SseDecoder::new()
    }
}

#[test]
fn a_line_that_never_ends_is_given_up_at_the_limit() {
    let mut decoder = decoder_limited_to(16);
    assert_eq!(decoder.feed(b"data: 0123456789").unwrap(), []);
    assert_eq!(decoder.feed(b"x"), Err(EventTooLong));
    assert_eq!(
        EventTooLong.to_string(),
        "an event is longer than 32 MiB",
        "the limit every decoder outside this test has"
    );
}

#[test]
fn data_lines_without_the_blank_line_that_ends_an_event_count_together() {
    let mut decoder = decoder_limited_to(16);
    assert_eq!(decoder.feed(b"data: 01234567\n").unwrap(), []);
    assert_eq!(decoder.feed(b"data: 0123456\n").unwrap(), []);
    // Two lines and the line feed between them are sixteen bytes; the line
    // feed before a third is one more.
    assert_eq!(decoder.feed(b"data: \n"), Err(EventTooLong));
}

#[test]
fn what_an_event_does_not_keep_does_not_count_toward_its_size() {
    let mut decoder = decoder_limited_to(16);
    for _ in 0..100 {
        assert_eq!(decoder.feed(b": keep-alive\nid: 7\n").unwrap(), []);
    }
    assert_eq!(
        decoder.feed(b"data: 0123456789abcdef\n\n").unwrap(),
        [event(None, "0123456789abcdef")]
    );
    // Each event starts from nothing.
    assert_eq!(
        decoder.feed(b"data: 0123456789abcdef\n\n").unwrap(),
        [event(None, "0123456789abcdef")]
    );
}

#[tokio::test]
async fn a_body_that_is_no_event_stream_ends_the_events_with_an_error() {
    let endless = vec![b'x'; MAX_EVENT_BYTES / 2 + 1];
    let chunks = vec![
        Ok::<_, AiError>("data: first\n\n".as_bytes()),
        Ok(endless.as_slice()),
        Ok(endless.as_slice()),
        Ok("\n\ndata: after\n\n".as_bytes()),
    ];
    let decoded: Vec<_> = events(stream::iter(chunks)).collect().await;
    assert_eq!(decoded.len(), 2);
    assert_eq!(decoded[0], Ok(event(None, "first")));
    let error = decoded[1].clone().unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot read the event stream: an event is longer than 32 MiB"
    );
    assert_eq!(error.kind(), "decode");
    assert!(!error.is_retryable());
}
