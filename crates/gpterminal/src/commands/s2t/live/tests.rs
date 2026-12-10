use futures_util::stream;
use gpterminal_ai::Usage;
use gpterminal_ai::realtime::RealtimeUsage;
use gpterminal_ui::Capture;
use tokio::io::AsyncWriteExt as _;

use super::*;

fn delta(item: &str, text: &str) -> TranscriptEvent {
    TranscriptEvent::Delta {
        item: item.to_owned(),
        text: text.to_owned(),
    }
}

fn completed(item: &str, text: &str) -> TranscriptEvent {
    TranscriptEvent::Completed {
        item: item.to_owned(),
        text: text.to_owned(),
        usage: None,
    }
}

fn events(
    events: Vec<Result<TranscriptEvent, AiError>>,
) -> impl Stream<Item = Result<TranscriptEvent, AiError>> + Unpin {
    stream::iter(events)
}

#[tokio::test]
async fn the_recording_is_handed_on_until_the_recorder_closes_it() {
    let recording: Vec<u8> = (0..10_000u32).map(|n| n as u8).collect();
    let (feed, mut audio) = mpsc::unbounded_channel();
    let never = CancellationToken::new();

    let captured = capture(&recording[..], feed, &never, &never).await;
    assert!(matches!(captured.ending, Ending::Closed));
    assert_eq!(captured.bytes, 10_000);

    let mut received = Vec::new();
    while let Some(chunk) = audio.recv().await {
        assert!(chunk.len() <= CHUNK_BYTES);
        received.extend_from_slice(&chunk);
    }
    assert_eq!(
        received, recording,
        "the audio ends once the capture returns"
    );
}

#[tokio::test]
async fn stopping_ends_the_audio_while_the_recorder_still_writes() {
    let (mut recorder, recording) = tokio::io::duplex(64 * 1024);
    recorder.write_all(&[7; 4_800]).await.expect("write");
    let (feed, mut audio) = mpsc::unbounded_channel();
    let stop = CancellationToken::new();
    let halt = CancellationToken::new();

    let (captured, first) = tokio::join!(capture(recording, feed, &stop, &halt), async {
        let first = audio.recv().await;
        stop.cancel();
        first
    });
    assert!(matches!(captured.ending, Ending::Stopped));
    assert_eq!(captured.bytes, 4_800);
    assert_eq!(first.expect("a chunk").len(), 4_800);
    assert!(audio.recv().await.is_none(), "nothing follows the stop");
    drop(recorder);
}

#[tokio::test]
async fn a_session_that_is_gone_ends_the_recording() {
    let (feed, audio) = mpsc::unbounded_channel();
    drop(audio);
    let never = CancellationToken::new();
    let captured = capture(&[1u8; 100][..], feed, &never, &never).await;
    assert!(matches!(captured.ending, Ending::Halted));
    assert_eq!(captured.bytes, 0);

    let (feed, _audio) = mpsc::unbounded_channel();
    let halt = CancellationToken::new();
    halt.cancel();
    let (_recorder, recording) = tokio::io::duplex(64);
    let captured = capture(recording, feed, &never, &halt).await;
    assert!(matches!(captured.ending, Ending::Halted));
}

#[tokio::test]
async fn the_last_line_of_the_recorders_errors_explains_its_end() {
    let output =
        b"In:0.00% 00:00:00.00\nsox FAIL formats: can't open input `default': no device\n\n";
    assert_eq!(
        last_complaint(&output[..]).await.as_deref(),
        Some("sox FAIL formats: can't open input `default': no device")
    );
    assert_eq!(last_complaint(&b""[..]).await, None);

    let mut long = vec![b'x'; 3 * COMPLAINT_BYTES];
    long.extend_from_slice(b"\nthe end\n");
    assert_eq!(last_complaint(&long[..]).await.as_deref(), Some("the end"));
}

#[tokio::test]
async fn finished_turns_become_lines_and_turns_in_flight_never_mix() {
    let capture = Capture::plain();
    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("notes").join("meeting.txt");
    let mut transcriber = Transcriber::new(capture.term(), Some(&output), CancellationToken::new());

    transcriber
        .follow(events(vec![
            Ok(delta("a", "Good mor")),
            Ok(delta("b", "Second")),
            Ok(delta("a", "ning")),
            Ok(completed("b", " Second turn. ")),
            Ok(completed("silence", "  ")),
            Ok(TranscriptEvent::Failed {
                item: "c".to_owned(),
                message: "The audio could not be transcribed.".to_owned(),
            }),
            Ok(completed("a", "Good morning.")),
        ]))
        .await
        .expect("the session ends normally");
    let summary = transcriber.finish();

    assert_eq!(capture.out(), "Second turn.\nGood morning.\n");
    assert!(
        capture
            .err()
            .contains("a turn could not be transcribed: The audio could not be transcribed.")
    );
    assert_eq!(summary.turns, 2);
    assert_eq!(summary.saved.as_deref(), Some(output.as_path()));
    assert_eq!(
        std::fs::read_to_string(&output).expect("the transcript file"),
        "Second turn.\nGood morning.\n"
    );
}

#[tokio::test]
async fn the_output_file_is_left_alone_until_a_turn_is_written() {
    let capture = Capture::plain();
    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("notes.txt");
    std::fs::write(&output, "kept\n").expect("write");
    let mut transcriber = Transcriber::new(capture.term(), Some(&output), CancellationToken::new());

    let error = transcriber
        .follow(events(vec![
            Ok(completed("a", "")),
            Err(AiError::network("the Realtime API closed the connection")),
        ]))
        .await
        .expect_err("the session's error comes back");
    assert!(error.to_string().contains("closed the connection"));
    let summary = transcriber.finish();

    assert_eq!(summary.saved, None);
    assert_eq!(std::fs::read_to_string(&output).expect("read"), "kept\n");
    assert_eq!(capture.out(), "");
}

#[tokio::test]
async fn reported_tokens_add_up_over_the_turns() {
    let capture = Capture::plain();
    let mut transcriber = Transcriber::new(capture.term(), None, CancellationToken::new());
    let usage = |text: u64, audio: u64, output: u64| RealtimeUsage {
        text: Usage {
            input: text,
            output,
            ..Usage::default()
        },
        audio: Usage {
            input: audio,
            cached_input: 1,
            ..Usage::default()
        },
    };
    transcriber
        .follow(events(vec![
            Ok(TranscriptEvent::Completed {
                item: "a".to_owned(),
                text: "One.".to_owned(),
                usage: Some(usage(10, 100, 5)),
            }),
            Ok(TranscriptEvent::Completed {
                item: "b".to_owned(),
                text: "Two.".to_owned(),
                usage: Some(usage(20, 200, 7)),
            }),
        ]))
        .await
        .expect("session");
    assert_eq!(
        transcriber.finish().tokens,
        Some(TokenUsage {
            input: 330,
            cached_input: 2,
            cache_write: 0,
            output: 12,
        })
    );

    let mut by_the_minute = Transcriber::new(capture.term(), None, CancellationToken::new());
    by_the_minute
        .follow(events(vec![Ok(completed("a", "One."))]))
        .await
        .expect("session");
    assert_eq!(by_the_minute.finish().tokens, None);
}

#[tokio::test]
async fn the_words_that_came_are_kept_when_the_end_of_the_recording_is_not_transcribed() {
    let capture = Capture::plain();
    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("notes.txt");
    let mut transcriber = Transcriber::new(capture.term(), Some(&output), CancellationToken::new());

    let error = transcriber
        .follow(events(vec![
            Ok(completed("a", "First turn.")),
            Ok(delta("b", "And then we")),
            Ok(delta("b", " went")),
            Err(AiError::Timeout {
                stage: TimeoutStage::Response,
            }),
        ]))
        .await
        .expect_err("the wait for the last words ran out");
    assert!(ran_out_of_time(&error));
    transcriber
        .keep_unfinished()
        .expect("the words are written");
    let summary = transcriber.finish();

    assert_eq!(capture.out(), "First turn.\nAnd then we went\n");
    assert!(
        capture.err().contains(
            "the transcript of the end of the recording did not finish in time; the words that \
             came are kept"
        ),
        "{}",
        capture.err()
    );
    assert_eq!(summary.turns, 2);
    assert_eq!(summary.saved.as_deref(), Some(output.as_path()));
    assert_eq!(
        std::fs::read_to_string(&output).expect("the transcript file"),
        "First turn.\nAnd then we went\n"
    );
}

#[test]
fn only_the_wait_for_transcripts_running_out_counts_as_running_out_of_time() {
    assert!(!ran_out_of_time(&AiError::Cancelled.into()));
    assert!(!ran_out_of_time(
        &AiError::Timeout {
            stage: TimeoutStage::Connect
        }
        .into()
    ));
    assert!(!ran_out_of_time(&anyhow!("cannot write the transcript")));
}

/// stdout a pipe, stderr a terminal `columns` wide.
fn progress_on_a_terminal(columns: u16) -> Capture {
    use gpterminal_ui::style::{Caps, ColorLevel};
    Capture::new(
        Caps::new(ColorLevel::None, true, None, false),
        Caps::new(ColorLevel::None, true, Some(columns), true),
    )
}

#[test]
fn unfinished_text_is_drawn_with_what_the_session_is_doing() {
    let capture = progress_on_a_terminal(80);
    let stopped = CancellationToken::new();
    let mut transcriber = Transcriber::new(capture.term(), None, stopped.clone());

    transcriber.take(delta("a", "Good mor")).expect("delta");
    let drawn = capture.err();
    assert!(drawn.contains("Good mor"), "{drawn}");
    assert!(drawn.contains("listening · ctrl+c to stop…"), "{drawn}");

    stopped.cancel();
    transcriber.take(delta("a", "ning")).expect("delta");
    let drawn = capture.err();
    assert!(drawn.contains("Good morning"), "{drawn}");
    assert!(
        drawn.contains("finishing the transcript · ctrl+c to give up…"),
        "{drawn}"
    );

    transcriber
        .take(completed("a", "Good morning."))
        .expect("completed");
    transcriber.finish();
    // Progress stays on the terminal; the transcript alone goes to stdout.
    assert_eq!(capture.out(), "Good morning.\n");
}

#[test]
fn a_narrow_terminal_cuts_the_status_words_and_keeps_the_time() {
    let capture = progress_on_a_terminal(20);
    let mut transcriber = Transcriber::new(capture.term(), None, CancellationToken::new());
    transcriber.take(delta("a", "Good mor")).expect("delta");
    let drawn = capture.err();
    // The last line of a pin has three columns less than the terminal: 14
    // for the words, 3 for the time, which is dim.
    assert!(
        drawn.contains("listening · c…\u{1b}[2m 0s\u{1b}[0m"),
        "{drawn}"
    );
}

fn shown(notes: &[Status]) -> String {
    let capture = Capture::plain();
    for note in notes {
        capture.term().err().show(note).expect("show");
    }
    capture.err()
}

#[test]
fn the_live_model_comes_from_the_flags_then_the_setting() {
    let (model, notes) = live_model(
        Some("gpt-transcribe"),
        Some("whisper-1"),
        "gpt-live-transcribe",
    );
    assert_eq!((model.as_str(), notes.len()), ("gpt-transcribe", 0));
    let (model, notes) = live_model(None, Some("gpt-4o-transcribe"), "gpt-live-transcribe");
    assert_eq!((model.as_str(), notes.len()), ("gpt-4o-transcribe", 0));
    let (model, notes) = live_model(None, None, "gpt-realtime-whisper");
    assert_eq!((model.as_str(), notes.len()), ("gpt-realtime-whisper", 0));
}

#[test]
fn the_conversation_model_3x_stored_is_passed_over_with_a_note() {
    let (model, notes) = live_model(None, None, "gpt-realtime");
    assert_eq!(model, "gpt-live-transcribe");
    let shown = shown(&notes);
    assert!(shown.contains("realtime_model is gpt-realtime, a conversation model"));
    assert!(shown.contains("`gpterminal config set realtime_model gpt-live-transcribe`"));

    let (model, notes) = live_model(Some("gpt-realtime"), None, "gpt-transcribe");
    assert_eq!(model, "gpt-transcribe");
    assert!(shown_contains(
        &notes,
        "passing over `--session-model gpt-realtime`"
    ));

    // `--model` was 3.x's live model as well: what it names is taken.
    let (model, notes) = live_model(None, Some("gpt-realtime-2.1-mini"), "gpt-live-transcribe");
    assert_eq!((model.as_str(), notes.len()), ("gpt-realtime-2.1-mini", 0));
}

fn shown_contains(notes: &[Status], text: &str) -> bool {
    shown(notes).contains(text)
}

#[test]
fn durations_and_exit_statuses_read_plainly() {
    assert_eq!(duration_text(48_000 * 12 + 4_800), "12.1s");
    assert_eq!(duration_text(48_000 * 72), "1m 12s");
    assert_eq!(
        status_of(&Exit {
            code: Some(1),
            signal: None,
            timed_out: false
        }),
        "exit status 1"
    );
    assert_eq!(
        status_of(&Exit {
            code: None,
            signal: Some(9),
            timed_out: false
        }),
        "signal 9"
    );
}
