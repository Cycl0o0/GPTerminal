//! Live transcription: audio goes up as it is recorded, transcripts come
//! back while it is still being spoken.
//!
//! The audio is cut into turns, and each turn is transcribed as one
//! segment. The older transcription models let the service find the pauses
//! (server VAD). The current ones require the client to end each turn with
//! a commit, which is done here after a pause in the audio, or when a turn
//! has grown long without one.
//!
//! One loop reads the service and feeds it, so a fatal event stops the
//! session at once instead of being found after the recording is over, as
//! it was in 3.x.

use std::collections::{HashSet, VecDeque};
use std::pin::Pin;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use gpterminal_core::http::CONNECT_TIMEOUT;
use gpterminal_core::settings::ProviderKind;
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{Realtime, RealtimeUsage, SAMPLE_RATE, api_error, next_event, token_usage};
use crate::error::{AiError, TimeoutStage};
use crate::websocket::{self, Socket};

/// The service refuses to commit less than 100 ms of audio.
const MIN_COMMIT_BYTES: usize = 4_800;

/// What to transcribe with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranscriptionOptions {
    pub model: String,
    /// The ISO-639-1 code of the language spoken, when it is known.
    pub language: Option<String>,
    /// Words to expect, or what the recording is about.
    pub prompt: Option<String>,
}

/// What a transcription session reports. Events of different segments can
/// interleave; `item` tells them apart.
#[derive(Debug, Clone, PartialEq)]
pub enum TranscriptEvent {
    /// More of the text of a segment.
    Delta { item: String, text: String },
    /// A segment is finished. `text` is all of it, also what the deltas
    /// already brought, and may be empty for a turn without speech.
    Completed {
        item: String,
        text: String,
        /// `None` for a model billed by the length of the audio.
        usage: Option<RealtimeUsage>,
    },
    /// A segment could not be transcribed. The session goes on.
    Failed { item: String, message: String },
}

/// The events of a session. It ends, without an error, once the audio has
/// ended and everything sent has been transcribed.
pub type TranscriptStream = Pin<Box<dyn Stream<Item = Result<TranscriptEvent, AiError>> + Send>>;

impl Realtime {
    /// Opens a transcription session and returns once the service has
    /// accepted its configuration, so the caller can start recording knowing
    /// that the audio has somewhere to go. A model that cannot transcribe
    /// live, or cannot do what `options` ask, is refused before connecting.
    ///
    /// `audio` yields PCM in chunks of any size, each at most 15 MiB (see
    /// the module documentation of [`crate::realtime`] for the format). When
    /// it ends, what is left is transcribed and the session closes; that is
    /// the way to stop. Transcripts that have not come ten seconds after the
    /// audio ended are given up with a timeout error. Cancelling `cancel`
    /// ends the session at once, with [`AiError::Cancelled`], and loses the
    /// transcripts still on their way. A service that stops taking the
    /// audio ends it with a timeout error, ten seconds into the write it
    /// does not take.
    pub async fn transcribe<A>(
        &self,
        options: &TranscriptionOptions,
        audio: A,
        cancel: CancellationToken,
    ) -> Result<TranscriptStream, AiError>
    where
        A: Stream<Item = Bytes> + Send + 'static,
    {
        let turns = turn_taking(options)?;
        let prompt = options
            .prompt
            .as_deref()
            .map(|prompt| self.redacted(prompt).into_owned());
        let options = &TranscriptionOptions {
            prompt,
            ..options.clone()
        };
        let configuration = session_update(options, &turns);
        let mut socket = websocket::establish(
            CONNECT_TIMEOUT,
            &cancel,
            self.open(&self.transcription_endpoint, ("intent", "transcription")),
        )
        .await?;

        let confirmation = async {
            websocket::send_json(&mut socket, &configuration).await?;
            loop {
                let event = next_event(&mut socket).await?;
                match event["type"].as_str() {
                    // The second name is the one this event had before the
                    // API merged its two kinds of session, which servers
                    // written against that version still send.
                    Some("session.updated" | "transcription_session.updated") => return Ok(()),
                    Some("error") => return Err(api_error(&event["error"])),
                    _ => {}
                }
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(AiError::Cancelled),
            confirmed = tokio::time::timeout(self.confirm_limit, confirmation) => {
                confirmed.unwrap_or_else(|_| Err(unconfirmed()))?;
            }
        }

        let session = Session {
            socket,
            audio: Box::pin(audio),
            cancel,
            turns,
            uncommitted: 0,
            own_commits_in_flight: 0,
            committed: HashSet::new(),
            phase: Phase::Recording,
            write_limit: self.write_limit,
            drain_limit: self.drain_limit,
            ready: VecDeque::new(),
            failed: false,
        };
        Ok(Box::pin(stream::unfold(
            session,
            |mut session| async move {
                if !session.failed {
                    match session.next().await {
                        Ok(Some(event)) => return Some((Ok(event), session)),
                        Ok(None) => {}
                        // The error goes out before the goodbye, which takes
                        // its time with a service that has stopped reading.
                        Err(error) => {
                            session.failed = true;
                            return Some((Err(error), session));
                        }
                    }
                }
                websocket::close(session.socket, None).await;
                None
            },
        )))
    }
}

/// The connection is up and the configuration went out, but the service
/// neither confirmed nor rejected it. That is not a connection that could
/// not be made, and trying again does not change what the endpoint speaks.
fn unconfirmed() -> AiError {
    AiError::Config {
        provider: ProviderKind::OpenAi,
        message: "the realtime service did not confirm the transcription session".to_owned(),
        hint: Some(
            "check that realtime_url speaks the Realtime API and that it knows the transcription model"
                .to_owned(),
        ),
    }
}

/// Who ends the turns.
enum Turns {
    /// The service, by its voice activity detection.
    Service,
    /// This client, with a commit after each pause.
    Client(PauseDetector),
}

/// Decides how turns end for the model, and refuses the models and options
/// the service would reject.
fn turn_taking(options: &TranscriptionOptions) -> Result<Turns, AiError> {
    let model = options.model.trim();
    let whisper = model.starts_with("gpt-realtime-whisper");
    if model.starts_with("gpt-realtime") && !whisper {
        return Err(AiError::Unsupported {
            provider: ProviderKind::OpenAi,
            feature: format!("live transcription with the conversation model {model}"),
            hint: Some("use a transcription model such as gpt-live-transcribe".to_owned()),
        });
    }
    if whisper && text(options.prompt.as_deref()).is_some() {
        return Err(AiError::Unsupported {
            provider: ProviderKind::OpenAi,
            feature: format!("a transcription prompt with {model}"),
            hint: Some("leave the prompt out, or use gpt-live-transcribe".to_owned()),
        });
    }
    // The models 3.x was written for. They are the ones documented to find
    // the turns themselves; every other model gets explicit commits, which
    // all of them accept.
    let service_finds_turns = model == "whisper-1"
        || model.starts_with("gpt-4o-transcribe")
        || model.starts_with("gpt-4o-mini-transcribe");
    Ok(if service_finds_turns {
        Turns::Service
    } else {
        Turns::Client(PauseDetector::default())
    })
}

fn session_update(options: &TranscriptionOptions, turns: &Turns) -> Value {
    let model = options.model.trim();
    let mut transcription = json!({ "model": model });
    if let Some(language) = text(options.language.as_deref()) {
        // The two current models take a list and reject the single field.
        if model.starts_with("gpt-transcribe") || model.starts_with("gpt-live-transcribe") {
            transcription["languages"] = json!([language]);
        } else {
            transcription["language"] = json!(language);
        }
    }
    if let Some(prompt) = text(options.prompt.as_deref()) {
        transcription["prompt"] = json!(prompt);
    }
    let turn_detection = match turns {
        Turns::Service => json!({
            "type": "server_vad",
            "threshold": 0.5,
            "prefix_padding_ms": 300,
            "silence_duration_ms": 500,
        }),
        Turns::Client(_) => Value::Null,
    };
    json!({
        "type": "session.update",
        "session": {
            "type": "transcription",
            "audio": {
                "input": {
                    "format": {"type": "audio/pcm", "rate": SAMPLE_RATE},
                    "noise_reduction": {"type": "near_field"},
                    "transcription": transcription,
                    "turn_detection": turn_detection,
                },
            },
        },
    })
}

fn text(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

struct Session {
    socket: Socket,
    audio: Pin<Box<dyn Stream<Item = Bytes> + Send>>,
    cancel: CancellationToken,
    turns: Turns,
    /// Bytes of audio sent since the last commit, by either side.
    uncommitted: usize,
    /// Commits sent that the service has not answered yet.
    own_commits_in_flight: usize,
    /// Turns the service has taken and not yet transcribed.
    committed: HashSet<String>,
    phase: Phase,
    write_limit: Duration,
    drain_limit: Duration,
    ready: VecDeque<TranscriptEvent>,
    /// The session ended with an error, which the caller has.
    failed: bool,
}

#[derive(Clone, Copy)]
enum Phase {
    Recording,
    /// The audio has ended; the transcripts still owed are awaited until
    /// the given time.
    Draining(Instant),
}

enum Step {
    Cancelled,
    Event(Result<Value, AiError>),
    Audio(Option<Bytes>),
    DrainedOut,
}

impl Session {
    /// The next event, or `None` when the session has done its work.
    async fn next(&mut self) -> Result<Option<TranscriptEvent>, AiError> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return Ok(Some(event));
            }
            let drain_until = match self.phase {
                Phase::Recording => None,
                Phase::Draining(until) => Some(until),
            };
            if drain_until.is_some() && self.nothing_owed() {
                return Ok(None);
            }
            let step = tokio::select! {
                biased;
                () = self.cancel.cancelled() => Step::Cancelled,
                event = next_event(&mut self.socket) => Step::Event(event),
                chunk = self.audio.next(), if drain_until.is_none() => Step::Audio(chunk),
                () = tokio::time::sleep_until(drain_until.unwrap_or_else(Instant::now)),
                    if drain_until.is_some() => Step::DrainedOut,
            };
            match step {
                Step::Cancelled => return Err(AiError::Cancelled),
                Step::Event(event) => self.on_event(&event?)?,
                Step::Audio(Some(chunk)) => self.send_audio(&chunk).await?,
                Step::Audio(None) => self.stop_recording().await?,
                Step::DrainedOut => {
                    return Err(AiError::Timeout {
                        stage: TimeoutStage::Response,
                    });
                }
            }
        }
    }

    fn nothing_owed(&self) -> bool {
        self.own_commits_in_flight == 0 && self.committed.is_empty()
    }

    fn on_event(&mut self, event: &Value) -> Result<(), AiError> {
        let item = || event["item_id"].as_str().unwrap_or_default().to_owned();
        match event["type"].as_str() {
            Some("conversation.item.input_audio_transcription.delta") => {
                if let Some(text) = event["delta"].as_str().filter(|text| !text.is_empty()) {
                    self.ready.push_back(TranscriptEvent::Delta {
                        item: item(),
                        text: text.to_owned(),
                    });
                }
            }
            Some("conversation.item.input_audio_transcription.completed") => {
                let item = item();
                self.committed.remove(&item);
                self.ready.push_back(TranscriptEvent::Completed {
                    item,
                    text: event["transcript"].as_str().unwrap_or_default().to_owned(),
                    usage: token_usage(&event["usage"]),
                });
            }
            Some("conversation.item.input_audio_transcription.failed") => {
                let item = item();
                self.committed.remove(&item);
                let details = &event["error"];
                let message = details["message"]
                    .as_str()
                    .or(details["code"].as_str())
                    .unwrap_or("the audio could not be transcribed");
                self.ready.push_back(TranscriptEvent::Failed {
                    item,
                    message: message.to_owned(),
                });
            }
            Some("input_audio_buffer.committed") => {
                // A commit nobody here asked for is the service's own, after
                // it heard a pause: the buffer is empty again.
                if self.own_commits_in_flight == 0 {
                    self.uncommitted = 0;
                } else {
                    self.own_commits_in_flight -= 1;
                }
                self.committed.insert(item());
            }
            Some("error") => {
                let details = &event["error"];
                // The service had committed the audio itself a moment before
                // our commit arrived. 3.x stopped listening at this point and
                // lost the transcript of the turn that had just been taken.
                if details["code"].as_str() != Some("input_audio_buffer_commit_empty") {
                    return Err(api_error(details));
                }
                self.own_commits_in_flight = self.own_commits_in_flight.saturating_sub(1);
            }
            _ => {}
        }
        Ok(())
    }

    async fn send_audio(&mut self, chunk: &[u8]) -> Result<(), AiError> {
        if chunk.is_empty() {
            return Ok(());
        }
        let append = json!({"type": "input_audio_buffer.append", "audio": BASE64.encode(chunk)});
        self.send(&append).await?;
        self.uncommitted += chunk.len();
        let turn_ended = match &mut self.turns {
            Turns::Service => false,
            Turns::Client(pauses) => pauses.turn_ended(chunk),
        };
        if turn_ended {
            self.commit().await?;
        }
        Ok(())
    }

    /// The audio is over: what was sent since the last commit becomes the
    /// last turn, and the session stays until its transcript is in.
    async fn stop_recording(&mut self) -> Result<(), AiError> {
        self.commit().await?;
        self.phase = Phase::Draining(Instant::now() + self.drain_limit);
        Ok(())
    }

    async fn commit(&mut self) -> Result<(), AiError> {
        if self.uncommitted < MIN_COMMIT_BYTES {
            return Ok(());
        }
        self.send(&json!({"type": "input_audio_buffer.commit"}))
            .await?;
        self.uncommitted = 0;
        self.own_commits_in_flight += 1;
        Ok(())
    }

    /// Writes one event to the service, for as long as the session is
    /// wanted and the service takes it. A write to a peer that has stopped
    /// reading never finishes by itself: unwatched, it would hold the
    /// session here, deaf to its cancellation and to the end of the audio.
    async fn send(&mut self, event: &Value) -> Result<(), AiError> {
        let written = websocket::send_json(&mut self.socket, event);
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(AiError::Cancelled),
            written = tokio::time::timeout(self.write_limit, written) => {
                written.unwrap_or(Err(AiError::Timeout {
                    stage: TimeoutStage::Response,
                }))
            }
        }
    }
}

/// 20 ms of audio, the unit the loudness is measured over.
const WINDOW_SAMPLES: usize = SAMPLE_RATE as usize / 50;

/// The root mean square of its samples from which a window is loud enough
/// to be speech at all, about 35 dB below full scale: above the hiss of a
/// quiet room, below a voice at arm's length.
const LOUD_LEVEL: u64 = 600;

/// What the room is judged by: the quietest window of the last three
/// seconds.
const ROOM_WINDOWS: usize = 150;

/// How many times the level of the room a loud window must have to be
/// speech.
const STAND_OUT: u64 = 3;

/// Half a second without speech after speech ends a turn, as the service's
/// own detector does by default.
const PAUSE_WINDOWS: u32 = 25;

/// Fifteen seconds from its first loud window, a turn ends at the next
/// window that is not speech.
const LONG_TURN_WINDOWS: u32 = 750;

/// Finds the end of a turn in the audio, for the models that leave that to
/// the client.
///
/// A turn ends with a pause after speech. Speech is what is loud and stands
/// out from the room, and the room is whatever has been there for three
/// seconds: a steady noise, however loud, stops counting as speech, and a
/// voice over it is still heard. None of the levels has been tuned against
/// real microphones.
///
/// Where no pause can be heard (someone speaks on and on, the noise keeps
/// changing, or it drowns the voice) a turn ends once it is long, so that
/// text keeps coming and does not wait for the recording to end. The cut
/// falls on a window without speech, between two words where there is such
/// a place; nothing stays louder than its own last three seconds for long.
/// Quiet audio does not start a turn, so silence is not sent off on its own.
#[derive(Default)]
struct PauseDetector {
    /// The first byte of a sample that the end of a chunk cut in two.
    half_sample: Option<u8>,
    /// The sum of the squares of the samples of the window being filled.
    window_energy: u64,
    window_samples: usize,
    /// That sum for each of the last windows, oldest first.
    recent: VecDeque<u64>,
    /// Windows since the first loud one of this turn, itself included.
    turn_windows: u32,
    heard_speech: bool,
    quiet_windows: u32,
}

impl PauseDetector {
    /// Takes the next audio. True when a turn ended within it.
    fn turn_ended(&mut self, pcm: &[u8]) -> bool {
        let mut ended = false;
        let mut bytes = self
            .half_sample
            .take()
            .into_iter()
            .chain(pcm.iter().copied());
        while let Some(low) = bytes.next() {
            let Some(high) = bytes.next() else {
                self.half_sample = Some(low);
                break;
            };
            let sample = u64::from(i16::from_le_bytes([low, high]).unsigned_abs());
            self.window_energy += sample * sample;
            self.window_samples += 1;
            if self.window_samples == WINDOW_SAMPLES {
                ended |= self.close_window();
            }
        }
        ended
    }

    fn close_window(&mut self) -> bool {
        let energy = std::mem::take(&mut self.window_energy);
        self.window_samples = 0;
        if self.recent.len() == ROOM_WINDOWS {
            self.recent.pop_front();
        }
        self.recent.push_back(energy);
        // This window is among them, so a recording that begins in the
        // middle of a sound takes that sound for the room.
        let room = self.recent.iter().copied().min().unwrap_or(energy);

        // Energies are sums of squares, hence the squared factors.
        let loud = energy >= LOUD_LEVEL * LOUD_LEVEL * WINDOW_SAMPLES as u64;
        let speech = loud && energy >= room.saturating_mul(STAND_OUT * STAND_OUT);
        if speech {
            self.heard_speech = true;
            self.quiet_windows = 0;
        } else if self.heard_speech {
            self.quiet_windows += 1;
        }
        if loud || self.turn_windows > 0 {
            self.turn_windows += 1;
        }

        let paused = self.quiet_windows == PAUSE_WINDOWS;
        let long = self.turn_windows >= LONG_TURN_WINDOWS && !speech;
        if paused || long {
            self.heard_speech = false;
            self.quiet_windows = 0;
            self.turn_windows = 0;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `millis` of a tone whose samples all have the magnitude `level`.
    fn tone(millis: usize, level: i16) -> Vec<u8> {
        let samples = SAMPLE_RATE as usize * millis / 1000;
        (0..samples)
            .flat_map(|index| {
                let sample = if index % 2 == 0 { level } else { -level };
                sample.to_le_bytes()
            })
            .collect()
    }

    /// How many turns end in `audio` when it arrives in chunks of `size`.
    fn turns_in(audio: &[u8], size: usize) -> usize {
        let mut pauses = PauseDetector::default();
        audio
            .chunks(size)
            .filter(|chunk| pauses.turn_ended(chunk))
            .count()
    }

    /// One tone after another, each given as `(millis, level)`.
    fn audio(pieces: &[(usize, i16)]) -> Vec<u8> {
        pieces
            .iter()
            .flat_map(|(millis, level)| tone(*millis, *level))
            .collect()
    }

    /// The seconds into `audio` at which its turns end, with the audio
    /// arriving in the 100 ms chunks a recorder delivers.
    fn turn_ends(audio: &[u8]) -> Vec<f64> {
        let mut pauses = PauseDetector::default();
        audio
            .chunks(4800)
            .enumerate()
            .filter(|(_, chunk)| pauses.turn_ended(chunk))
            .map(|(index, _)| (index + 1) as f64 / 10.0)
            .collect()
    }

    #[test]
    fn a_turn_ends_half_a_second_after_the_speech() {
        let mut pauses = PauseDetector::default();
        assert!(!pauses.turn_ended(&tone(100, 0)));
        assert!(!pauses.turn_ended(&tone(300, 8000)));
        assert!(!pauses.turn_ended(&tone(480, 0)));
        assert!(pauses.turn_ended(&tone(20, 0)));
        // The quiet goes on: there is no second turn in it.
        assert!(!pauses.turn_ended(&tone(20_000, 0)));
        // The next utterance is a turn of its own.
        assert!(!pauses.turn_ended(&tone(100, 8000)));
        assert!(pauses.turn_ended(&tone(500, 0)));
    }

    #[test]
    fn quiet_without_speech_and_short_breaks_within_speech_end_nothing() {
        // A minute of a quiet room: nothing in it is worth sending off.
        assert_eq!(turns_in(&tone(60_000, 40), 4800), 0);

        let broken = audio(&[(100, 0), (200, 8000), (300, 0), (200, 8000), (300, 0)]);
        assert_eq!(turns_in(&broken, 4800), 0);
    }

    #[test]
    fn the_level_that_counts_as_speech_in_a_quiet_room_is_the_documented_one() {
        let just_below = audio(&[(100, 0), (200, 599), (600, 0)]);
        assert_eq!(turns_in(&just_below, 4800), 0);

        let at_the_level = audio(&[(100, 0), (200, 600), (600, 0)]);
        assert_eq!(turns_in(&at_the_level, 4800), 1);
    }

    #[test]
    fn chunks_that_cut_samples_in_two_change_nothing() {
        let recording = audio(&[(100, 0), (260, 8000), (700, 0), (120, 8000), (540, 0)]);
        for size in [1, 7, 333, 4800, 4801] {
            assert_eq!(turns_in(&recording, size), 2, "chunks of {size} bytes");
        }
    }

    #[test]
    fn speech_is_told_from_a_steady_noise_however_loud() {
        // Ten utterances of a second, a second and a half apart, in a room
        // whose noise is above the level that counts as loud. Measured
        // against that level alone, the noise between them was speech too
        // and no turn ended before the recording did.
        for room in [40, 700, 2000] {
            let mut pieces = Vec::new();
            for _ in 0..10 {
                pieces.extend([(1500, room), (1000, 8000)]);
            }
            pieces.push((1500, room));
            let ends = turn_ends(&audio(&pieces));
            let expected: Vec<f64> = (1..=10).map(|n| f64::from(n) * 2.5 + 0.5).collect();
            assert_eq!(ends, expected, "a room at level {room}");
        }
    }

    #[test]
    fn a_voice_too_close_to_the_noise_is_not_speech() {
        // Less than three times the room: no pause is heard, and the turn
        // ends when it has grown long instead.
        let recording = audio(&[(2000, 1000), (1000, 2900), (13_000, 1000)]);
        assert_eq!(turn_ends(&recording), [15.0]);
    }

    #[test]
    fn a_sound_that_stays_becomes_the_room() {
        // A fan is switched on. For three seconds it stands out from the
        // quiet before, then it is the room, and half a second later the
        // turn it began is over. From then on it is noise, sent off every
        // fifteen seconds so that a voice it drowns is transcribed at all.
        let recording = audio(&[(100, 0), (40_000, 3000)]);
        assert_eq!(turn_ends(&recording), [3.6, 18.6, 33.6]);
    }

    #[test]
    fn a_recording_that_begins_in_the_middle_of_a_sound_takes_it_for_the_room() {
        let recording = audio(&[(1000, 8000), (1500, 700), (1000, 8000), (1500, 700)]);
        // The first second is not a turn of its own; it goes with the next.
        assert_eq!(turn_ends(&recording), [4.0]);
    }

    #[test]
    fn speech_without_a_pause_is_cut_where_it_dips_once_the_turn_is_long() {
        // Forty seconds of talking with a 20 ms dip every 200 ms and never
        // half a second of quiet: one turn until the recording ends, before
        // turns had a longest length.
        let mut pieces = vec![(100, 0)];
        for _ in 0..200 {
            pieces.extend([(180, 8000), (20, 0)]);
        }
        let ends = turn_ends(&audio(&pieces));
        assert_eq!(ends, [15.1, 30.1]);

        // The cut waits for a dip. Here the fifteen seconds are over in the
        // middle of a word that goes on until 16.2 s.
        let mut pieces = vec![(100, 0)];
        for _ in 0..73 {
            pieces.extend([(180, 8000), (20, 0)]);
        }
        pieces.extend([(1500, 8000), (20, 0), (1000, 8000)]);
        assert_eq!(turn_ends(&audio(&pieces)), [16.3]);
    }

    #[test]
    fn the_models_of_3x_keep_their_session_and_let_the_service_find_the_turns() {
        let options = TranscriptionOptions {
            model: "gpt-4o-mini-transcribe".to_owned(),
            language: Some("fr".to_owned()),
            prompt: Some("terminal".to_owned()),
        };
        let turns = turn_taking(&options).unwrap();
        assert!(matches!(turns, Turns::Service));
        assert_eq!(
            session_update(&options, &turns),
            json!({
                "type": "session.update",
                "session": {
                    "type": "transcription",
                    "audio": {
                        "input": {
                            "format": {"type": "audio/pcm", "rate": 24000},
                            "noise_reduction": {"type": "near_field"},
                            "transcription": {
                                "model": "gpt-4o-mini-transcribe",
                                "language": "fr",
                                "prompt": "terminal",
                            },
                            "turn_detection": {
                                "type": "server_vad",
                                "threshold": 0.5,
                                "prefix_padding_ms": 300,
                                "silence_duration_ms": 500,
                            },
                        },
                    },
                },
            })
        );
    }

    #[test]
    fn who_ends_the_turns_and_how_the_language_is_named_follow_the_model() {
        for (model, service_finds_turns, language_field) in [
            ("whisper-1", true, "language"),
            ("gpt-4o-transcribe", true, "language"),
            ("gpt-4o-mini-transcribe-2025-12-15", true, "language"),
            ("gpt-4o-transcribe-diarize", true, "language"),
            ("gpt-live-transcribe", false, "languages"),
            ("gpt-transcribe", false, "languages"),
            ("gpt-realtime-whisper", false, "language"),
            ("a-local-model", false, "language"),
        ] {
            let options = TranscriptionOptions {
                model: model.to_owned(),
                language: Some("de".to_owned()),
                prompt: Some("  ".to_owned()),
            };
            let turns = turn_taking(&options).unwrap();
            assert_eq!(
                matches!(turns, Turns::Service),
                service_finds_turns,
                "{model}"
            );
            let update = session_update(&options, &turns);
            let input = &update["session"]["audio"]["input"];
            assert_eq!(
                input["turn_detection"].is_null(),
                !service_finds_turns,
                "{model}"
            );
            let transcription = input["transcription"].as_object().unwrap();
            let fields: Vec<&str> = transcription.keys().map(String::as_str).collect();
            // A blank prompt is no prompt.
            assert_eq!(fields, [language_field, "model"], "{model}");
        }
    }
}
