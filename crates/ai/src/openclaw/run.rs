//! One turn on an open connection: the gateway's frames, read one at a time
//! in the order they arrive, become the events of the response.
//!
//! From the moment `chat.send` is written the remote agent may be acting on
//! the message, and the same message sent again would make it act twice. The
//! client sends a request again when the first thing its stream yields is an
//! error that a second attempt can cure. So until the first event has gone
//! to the caller, a lost or silent connection is reported here as an error
//! of the gateway, which is never retried. The one failure that is retried
//! is a refusal the gateway itself marks as worth repeating.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt, stream};
use gpterminal_core::settings::ProviderKind;
use serde_json::json;
use serde_json::value::RawValue;
use tokio::time::{Instant, Interval, MissedTickBehavior};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_util::sync::CancellationToken;

use super::protocol::{
    Agent, Block, Chat, ChatAbort, Frame, Piece, Request, SEND_ID, ToolActivity, pieces, readable,
};
use super::refusal;
use crate::error::{AiError, ApiError, TimeoutStage};
use crate::provider::{EventStream, StreamEvent};
use crate::types::StopReason;
use crate::websocket::{self, Socket, transport_error};

/// A turn from the moment `chat.send` has been written.
pub(super) struct Run {
    /// Gone once the connection is lost or handed to the closing handshake.
    socket: Option<Socket>,
    cancel: CancellationToken,
    session_key: String,
    /// The gateway's name for this run: from its answer to `chat.send`, or
    /// from the first event of this session when the answer named none.
    run_id: Option<String>,
    /// The gateway's heartbeat interval, at which pings go out.
    tick: Duration,
    keepalive: Interval,
    /// When the gateway will have sent nothing at all, not even a pong, for
    /// too long.
    silent_until: Instant,
    /// A ping has gone out since the last frame came in.
    ping_unanswered: bool,
    /// The gateway has answered `chat.send`.
    acknowledged: bool,
    early: Early,
    /// The response has begun for the caller: the session key is out, and
    /// the first piece of the reply follows it.
    announced: bool,
    reply: Reply,
    tools: ToolStarts,
    ready: VecDeque<Result<StreamEvent, AiError>>,
    over: bool,
}

enum Step {
    Cancelled,
    Frame(Option<Result<Message, WsError>>),
    KeepaliveDue,
    Silence,
}

/// How a turn broke off.
enum Break {
    /// The connection is gone, with what is known about why.
    Lost(Option<String>),
    Silence,
}

impl Run {
    /// `tick` is the gateway's heartbeat interval: a ping goes out that
    /// often, and two of them without a frame coming in mean the connection
    /// is dead. `held_limit` is how many bytes of events may come before the
    /// gateway has answered `chat.send`.
    pub(super) fn new(
        socket: Socket,
        tick: Duration,
        session_key: String,
        held_limit: usize,
        cancel: CancellationToken,
    ) -> Run {
        let mut keepalive = tokio::time::interval_at(Instant::now() + tick, tick);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Run {
            socket: Some(socket),
            cancel,
            session_key,
            run_id: None,
            tick,
            keepalive,
            silent_until: Instant::now() + tick * 2,
            ping_unanswered: false,
            acknowledged: false,
            early: Early::with_limit(held_limit),
            announced: false,
            reply: Reply::default(),
            tools: ToolStarts::default(),
            ready: VecDeque::new(),
            over: false,
        }
    }

    pub(super) fn into_stream(self) -> EventStream {
        Box::pin(stream::unfold(self, |mut run| async move {
            let item = run.next().await?;
            Some((item, run))
        }))
    }

    async fn next(&mut self) -> Option<Result<StreamEvent, AiError>> {
        loop {
            if let Some(item) = self.ready.pop_front() {
                return Some(item);
            }
            if self.over {
                // The last event is with the caller; the goodbye can take
                // its time without holding the answer back.
                if let Some(socket) = self.socket.take() {
                    websocket::close(socket, None).await;
                }
                return None;
            }
            let socket = self.socket.as_mut()?;
            let step = tokio::select! {
                biased;
                () = self.cancel.cancelled() => Step::Cancelled,
                frame = socket.next() => Step::Frame(frame),
                _ = self.keepalive.tick() => Step::KeepaliveDue,
                () = tokio::time::sleep_until(self.silent_until) => Step::Silence,
            };
            match step {
                Step::Cancelled => self.abort(AiError::Cancelled).await,
                Step::Frame(Some(Ok(message))) => {
                    self.silent_until = Instant::now() + self.tick * 2;
                    self.ping_unanswered = false;
                    match message {
                        Message::Text(text) => {
                            if let Err(error) = self.on_frame(&text) {
                                self.abort(error).await;
                            }
                        }
                        Message::Close(frame) => self.break_off(Break::Lost(parting_words(frame))),
                        _ => {}
                    }
                }
                Step::Frame(Some(Err(error))) => self.on_transport_error(error),
                Step::Frame(None) => self.break_off(Break::Lost(None)),
                Step::KeepaliveDue => {
                    // A write to a gateway that has stopped reading can
                    // wait for ever, so this one is watched like a read: a
                    // ping that does not go out within a heartbeat is the
                    // silence it was meant to detect.
                    let ping = socket.send(Message::Ping(Bytes::new()));
                    let sent = tokio::select! {
                        biased;
                        () = self.cancel.cancelled() => continue,
                        sent = tokio::time::timeout(self.tick, ping) => sent,
                    };
                    match sent {
                        Err(_) => self.break_off(Break::Silence),
                        Ok(Err(error)) => self.on_transport_error(error),
                        // A ping that goes out late, because nobody polled
                        // this stream for a while, still gets a whole
                        // interval to be answered: that silence was ours.
                        Ok(Ok(())) if !self.ping_unanswered => {
                            self.ping_unanswered = true;
                            self.silent_until = self.silent_until.max(Instant::now() + self.tick);
                        }
                        Ok(Ok(())) => {}
                    }
                }
                Step::Silence => self.break_off(Break::Silence),
            }
        }
    }

    /// Takes one frame of the gateway. The error is a reason to give the
    /// turn up while the agent may still be at work on it.
    fn on_frame(&mut self, text: &str) -> Result<(), AiError> {
        let Some(frame) = Frame::parse(text) else {
            return Ok(());
        };
        if !self.acknowledged {
            if frame.is_response_to(SEND_ID) {
                self.on_acknowledgement(&frame);
            } else if (frame.is_event("chat") || frame.is_event("agent")) && !self.early.hold(text)
            {
                self.early.take();
                return Err(unanswered(
                    "the gateway kept sending events without acknowledging the message",
                ));
            }
        } else {
            self.on_event(&frame);
        }
        Ok(())
    }

    /// The response to `chat.send`. It names the run, and a gateway that
    /// does not stream puts the whole outcome in it.
    fn on_acknowledgement(&mut self, frame: &Frame<'_>) {
        if !frame.ok {
            let refusal = refusal(frame.error().as_ref(), "the gateway refused the message");
            return self.fail(refusal.into());
        }
        self.acknowledged = true;
        let outcome = payload::<Chat>(frame);
        self.run_id = outcome.as_ref().and_then(|chat| chat.run_id.clone());

        for early in self.early.take() {
            if let Some(frame) = Frame::parse(&early)
                && !self.over
            {
                self.on_event(&frame);
            }
        }
        if let Some(chat) = outcome
            && !self.over
        {
            self.on_chat(chat);
        }
    }

    fn on_event(&mut self, frame: &Frame<'_>) {
        if frame.is_event("chat") {
            if let Some(chat) = payload::<Chat>(frame)
                && self.is_ours(chat.run_id.as_deref(), chat.session_key.as_deref())
            {
                // The answer to `chat.send` named no run, and this event is
                // ours by its session key: the run it names is ours. From
                // here on that name decides, also for the agent's events,
                // which carry no session key to tell them by.
                if self.run_id.is_none() && chat.session_key.is_some() {
                    self.run_id.clone_from(&chat.run_id);
                }
                self.on_chat(chat);
            }
        } else if frame.is_event("agent")
            && let Some(agent) = payload::<Agent>(frame)
            && self.is_ours(agent.run_id.as_deref(), None)
        {
            self.on_agent(&agent);
        }
    }

    /// Whether an event belongs to this turn. The run id decides when both
    /// sides have one. Without it the session key does, and an event that
    /// names neither is taken, as 3.x took every event.
    fn is_ours(&self, run_id: Option<&str>, session_key: Option<&str>) -> bool {
        match (self.run_id.as_deref(), run_id) {
            (Some(ours), Some(theirs)) => ours == theirs,
            _ => session_key.is_none_or(|theirs| same_session(theirs, &self.session_key)),
        }
    }

    fn on_chat(&mut self, chat: Chat<'_>) {
        match chat.state.as_deref() {
            Some("delta") => self.take_content(chat.message),
            Some("final") => {
                self.take_content(chat.message);
                self.finish(stop(chat.stop_reason));
            }
            Some("error") => {
                let message = chat
                    .error_message
                    .unwrap_or_else(|| "the agent reported an error without a message".to_owned());
                self.fail(ApiError::in_stream(ProviderKind::OpenClaw, message).into());
            }
            Some("aborted") => self.finish(StreamEvent::Stop {
                reason: StopReason::Other,
                detail: Some("aborted by the gateway".to_owned()),
            }),
            _ => {}
        }
    }

    /// Passes on what a message snapshot holds beyond the ones before it,
    /// text and tool calls in the order the message has them.
    fn take_content(&mut self, message: Option<&RawValue>) {
        let pieces = content(message);
        let text: String = pieces
            .iter()
            .filter_map(|piece| match piece {
                Piece::Text(text) => Some(text.as_str()),
                Piece::ToolUse { .. } => None,
            })
            .collect();
        let new_from = self.reply.advance(&text);
        let mut offset = 0;
        for piece in pieces {
            match piece {
                Piece::Text(part) => {
                    // `new_from` is a character boundary of the whole text
                    // and `offset` the start of this part in it, so the
                    // difference is a boundary of the part.
                    let skip = new_from.map(|from| from.saturating_sub(offset).min(part.len()));
                    offset += part.len();
                    if let Some(new) = skip.map(|skip| &part[skip..])
                        && !new.is_empty()
                    {
                        self.emit(StreamEvent::Text(new.to_owned()));
                    }
                }
                Piece::ToolUse { block, name, input } => {
                    if self.tools.in_message(block, &name) {
                        self.emit(StreamEvent::ServerToolStart {
                            id: None,
                            name,
                            arguments: input.to_owned(),
                        });
                    }
                }
            }
        }
    }

    fn on_agent(&mut self, agent: &Agent<'_>) {
        if agent.stream.as_deref() != Some("tool") {
            return;
        }
        let Some(activity) = agent
            .data
            .and_then(|data| serde_json::from_str::<ToolActivity>(data.get()).ok())
        else {
            return;
        };
        let Some(name) = activity.name else {
            return;
        };
        match activity.phase.as_deref() {
            Some("start") => {
                if self.tools.in_event(&name) {
                    self.emit(StreamEvent::ServerToolStart {
                        id: None,
                        name,
                        arguments: activity
                            .args
                            .map_or_else(String::new, |args| args.get().to_owned()),
                    });
                }
            }
            Some("result") => self.emit(StreamEvent::ServerToolResult {
                id: None,
                name,
                result: activity.result.map_or_else(String::new, readable),
            }),
            _ => {}
        }
    }

    /// Passes an event of the response on. The first one is preceded by the
    /// session key, for the caller to store with the turn: only now has
    /// something of the reply arrived, and a provider says nothing before.
    fn emit(&mut self, event: StreamEvent) {
        if !self.announced {
            self.announced = true;
            self.ready.push_back(Ok(StreamEvent::ProviderState(
                json!({ "session_key": self.session_key }),
            )));
        }
        self.ready.push_back(Ok(event));
    }

    fn finish(&mut self, stop: StreamEvent) {
        self.emit(stop);
        self.over = true;
    }

    fn fail(&mut self, error: AiError) {
        self.ready.push_back(Err(error));
        self.over = true;
    }

    /// The connection failed while a frame was read or a ping written.
    fn on_transport_error(&mut self, error: WsError) {
        match transport_error(error) {
            AiError::Network { message } => self.break_off(Break::Lost(Some(message))),
            // A frame that arrived and cannot be read, such as one over the
            // size limit. Nothing more can be read behind it.
            unreadable => {
                self.socket = None;
                self.fail(unreadable);
            }
        }
    }

    /// The turn cannot go on. What the failure is called depends on whether
    /// the caller has seen anything of the response: see the module
    /// documentation.
    fn break_off(&mut self, how: Break) {
        self.socket = None;
        let error = match how {
            Break::Silence if self.announced => AiError::Timeout {
                stage: TimeoutStage::Response,
            },
            Break::Silence if self.acknowledged => {
                unanswered("the gateway stopped responding before the agent answered")
            }
            Break::Silence => {
                unanswered("the gateway stopped responding before it acknowledged the message")
            }
            Break::Lost(cause) => {
                let what = if self.announced {
                    "the connection to the gateway was lost before the reply finished"
                } else if self.acknowledged {
                    "the connection to the gateway was lost before the agent answered"
                } else {
                    "the connection was lost before the gateway acknowledged the message"
                };
                let message = match cause {
                    Some(cause) => format!("{what}: {cause}"),
                    None => what.to_owned(),
                };
                if self.announced {
                    AiError::network(message)
                } else {
                    unanswered(message)
                }
            }
        };
        self.fail(error);
    }

    /// Tells the gateway to stop the run, so the remote agent does not keep
    /// working for nobody, then closes and ends the turn with `error`. A
    /// failure to say so changes nothing for the caller, who is waiting for
    /// the turn to end.
    async fn abort(&mut self, error: AiError) {
        if let Some(socket) = self.socket.take() {
            let abort = Request::chat_abort(ChatAbort {
                session_key: &self.session_key,
                run_id: self.run_id.as_deref(),
            });
            websocket::close(socket, websocket::json_frame(&abort).ok()).await;
        }
        self.fail(error);
    }
}

fn payload<'a, T: serde::Deserialize<'a>>(frame: &Frame<'a>) -> Option<T> {
    serde_json::from_str(frame.payload?.get()).ok()
}

/// A gateway may report a session under its full name, with the agent in
/// front, when it was given the short one.
fn same_session(theirs: &str, ours: &str) -> bool {
    theirs == ours
        || theirs
            .strip_suffix(ours)
            .is_some_and(|prefix| prefix.ends_with(':'))
}

fn stop(reason: Option<String>) -> StreamEvent {
    match reason.as_deref() {
        Some("max_tokens" | "length") => StreamEvent::Stop {
            reason: StopReason::MaxTokens,
            detail: reason,
        },
        _ => StreamEvent::stop(StopReason::End),
    }
}

/// A failure at a point where the message may have reached the agent. An
/// error of the gateway is the one kind the client never retries.
fn unanswered(what: impl Into<String>) -> AiError {
    ApiError::in_stream(ProviderKind::OpenClaw, what).into()
}

/// What the gateway said when it closed the connection, if anything.
fn parting_words(close: Option<CloseFrame>) -> Option<String> {
    let reason = close?.reason;
    (!reason.is_empty()).then(|| format!("the gateway closed it: {reason}"))
}

fn content(message: Option<&RawValue>) -> Vec<Piece<'_>> {
    message.map(pieces).unwrap_or_default()
}

/// The events that came before the gateway answered `chat.send`, as
/// received.
///
/// Whose event one is can only be told once the gateway has named the run:
/// another run of the same session, still going after it was cancelled,
/// must not end this turn with its end. So they wait, and a gateway that
/// streams a whole reply without ever answering is given up at `limit`.
struct Early {
    frames: Vec<String>,
    bytes: usize,
    limit: usize,
}

impl Early {
    fn with_limit(limit: usize) -> Early {
        Early {
            frames: Vec::new(),
            bytes: 0,
            limit,
        }
    }

    /// Keeps `frame`. False when there is no room left for it.
    ///
    /// A snapshot of the reply that only continues the one held before it
    /// takes its place. Every snapshot repeats the text so far, so a reply
    /// that runs ahead of its acknowledgement would otherwise be held many
    /// times over.
    fn hold(&mut self, frame: &str) -> bool {
        match self.frames.last_mut() {
            Some(last) if supersedes(frame, last) => {
                self.bytes -= last.len();
                frame.clone_into(last);
            }
            _ => self.frames.push(frame.to_owned()),
        }
        self.bytes += frame.len();
        self.bytes <= self.limit
    }

    fn take(&mut self) -> Vec<String> {
        self.bytes = 0;
        std::mem::take(&mut self.frames)
    }
}

/// True when the chat event `later` leaves nothing for `earlier` to add:
/// both are snapshots of one run's reply, and the later one holds all of the
/// earlier.
fn supersedes(later: &str, earlier: &str) -> bool {
    let (Some(later), Some(earlier)) = (snapshot(later), snapshot(earlier)) else {
        return false;
    };
    later.run_id == earlier.run_id
        && later.session_key == earlier.session_key
        && continues(&content(earlier.message), &content(later.message))
}

/// The payload of a chat event that carries the reply as it stands.
fn snapshot(frame: &str) -> Option<Chat<'_>> {
    let frame = Frame::parse(frame)?;
    if !frame.is_event("chat") {
        return None;
    }
    payload::<Chat>(&frame).filter(|chat| chat.state.as_deref() == Some("delta"))
}

/// True when `later` has the pieces of `earlier` in the same places, the
/// last of them grown at most.
fn continues(earlier: &[Piece<'_>], later: &[Piece<'_>]) -> bool {
    let Some((last, before)) = earlier.split_last() else {
        return true;
    };
    let Some(grown) = later.get(before.len()) else {
        return false;
    };
    later[..before.len()] == *before
        && match (last, grown) {
            (Piece::Text(old), Piece::Text(new)) => new.starts_with(old.as_str()),
            (old, new) => old == new,
        }
}

/// The text of the reply passed on so far.
///
/// The gateway does not send increments: every event carries the text as it
/// stands. What is new is the part after the text already passed on. A
/// snapshot that does not continue it is a new piece of text (the agent
/// started another message after using a tool) and is passed on whole.
#[derive(Default)]
struct Reply {
    passed_on: String,
}

impl Reply {
    /// Where the new part of `snapshot` begins, or `None` when it holds
    /// nothing new. The position is a character boundary.
    fn advance(&mut self, snapshot: &str) -> Option<usize> {
        if self.passed_on.starts_with(snapshot) {
            return None;
        }
        let new_from = if snapshot.starts_with(&self.passed_on) {
            self.passed_on.len()
        } else {
            0
        };
        snapshot.clone_into(&mut self.passed_on);
        Some(new_from)
    }
}

/// Which tool calls the caller has been told about.
///
/// A gateway can announce the same call twice: as a `tool_use` block in the
/// reply and as an agent event. Agent events carry no call id, so the two
/// are matched by counting: the n-th call of a tool in the reply and the
/// n-th start event of that tool are the same call, and whichever comes
/// first announces it.
#[derive(Default)]
struct ToolStarts {
    seen_blocks: HashSet<Block>,
    in_messages: HashMap<String, usize>,
    in_events: HashMap<String, usize>,
    announced: HashMap<String, usize>,
}

impl ToolStarts {
    /// True when this block of the reply is a call not announced yet.
    fn in_message(&mut self, block: Block, name: &str) -> bool {
        self.seen_blocks.insert(block)
            && Self::is_news(&mut self.in_messages, &mut self.announced, name)
    }

    /// True when this start event is a call not announced yet.
    fn in_event(&mut self, name: &str) -> bool {
        Self::is_news(&mut self.in_events, &mut self.announced, name)
    }

    fn is_news(
        counted: &mut HashMap<String, usize>,
        announced: &mut HashMap<String, usize>,
        name: &str,
    ) -> bool {
        let ordinal = counted.entry(name.to_owned()).or_default();
        *ordinal += 1;
        let announced = announced.entry(name.to_owned()).or_default();
        if *ordinal > *announced {
            *announced = *ordinal;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_new_part_of_a_snapshot_is_passed_on() {
        let mut reply = Reply::default();
        assert_eq!(reply.advance("Hel"), Some(0));
        assert_eq!(reply.advance("Hello"), Some(3));
        assert_eq!(reply.advance("Hello"), None);
        // An older snapshot that arrives late changes nothing.
        assert_eq!(reply.advance("Hell"), None);
        assert_eq!(reply.advance("Hello, world"), Some(5));
    }

    #[test]
    fn a_snapshot_that_does_not_continue_the_text_starts_over() {
        let mut reply = Reply::default();
        reply.advance("Let me look.");
        assert_eq!(reply.advance("The file is empty."), Some(0));
        assert_eq!(reply.advance("The file is empty. Done."), Some(18));
    }

    #[test]
    fn the_new_part_never_starts_inside_a_character() {
        let mut reply = Reply::default();
        reply.advance("ab");
        // Two bytes are passed on, and the rewritten text has a two-byte
        // character across that position, where 3.x cut it in half.
        let snapshot = "aé!";
        assert!(!snapshot.is_char_boundary(2));
        let from = reply.advance(snapshot).unwrap();
        assert_eq!(&snapshot[from..], "aé!");

        let mut reply = Reply::default();
        reply.advance("日本");
        let snapshot = "日本語";
        let from = reply.advance(snapshot).unwrap();
        assert_eq!(&snapshot[from..], "語");
    }

    #[test]
    fn a_call_announced_by_both_sources_is_news_once() {
        let mut tools = ToolStarts::default();
        assert!(tools.in_message(Block::Id("t1".into()), "exec"));
        assert!(!tools.in_event("exec"));
        // The second call is reported by its event first.
        assert!(tools.in_event("exec"));
        assert!(!tools.in_message(Block::Id("t2".into()), "exec"));
        // A block seen again in a later snapshot is not a new call.
        assert!(!tools.in_message(Block::Id("t1".into()), "exec"));
        assert!(tools.in_message(Block::Id("t3".into()), "read"));
    }

    fn delta(run_id: &str, message: &str) -> String {
        format!(
            r#"{{"type":"event","event":"chat","payload":{{"runId":"{run_id}","sessionKey":"gpterminal-1","state":"delta","message":{message}}}}}"#
        )
    }

    #[test]
    fn a_snapshot_that_continues_the_one_before_takes_its_place() {
        let look = r#"{"type":"tool_use","id":"t1","name":"exec","input":{"command":"ls"}}"#;
        let mut early = Early::with_limit(usize::MAX);
        let snapshots = [
            delta("r1", r#""Let""#),
            delta("r1", r#""Let me look.""#),
            delta(
                "r1",
                &format!(r#"{{"content":[{{"type":"text","text":"Let me look."}},{look}]}}"#),
            ),
            delta(
                "r1",
                &format!(
                    r#"{{"content":[{{"type":"text","text":"Let me look."}},{look},{{"type":"text","text":" One"}}]}}"#
                ),
            ),
        ];
        for snapshot in &snapshots {
            assert!(early.hold(snapshot));
        }
        assert_eq!(early.bytes, snapshots[3].len());
        assert_eq!(early.take(), [snapshots[3].clone()]);
        assert_eq!(early.bytes, 0);
    }

    #[test]
    fn what_a_later_snapshot_does_not_repeat_stays_held() {
        let look = r#"{"type":"tool_use","id":"t1","name":"exec","input":{"command":"ls"}}"#;
        let result = r#"{"type":"event","event":"agent","payload":{"runId":"r1","stream":"tool","data":{"phase":"result","name":"exec","result":"a"}}}"#;
        let kept = [
            delta("r1", r#""Let me look.""#),
            // The text starts over: the agent began another message.
            delta("r1", r#""The file is empty.""#),
            // Another run's reply, though it reads like a continuation.
            delta("r0", r#""The file is empty. Really.""#),
            delta(
                "r1",
                &format!(r#"{{"content":[{{"type":"text","text":"So"}},{look}]}}"#),
            ),
            // The text before the tool call changed, and the order in which
            // text and call are passed on with it.
            delta(
                "r1",
                &format!(r#"{{"content":[{{"type":"text","text":"So far"}},{look}]}}"#),
            ),
            // An event between two snapshots keeps its place between them.
            result.to_owned(),
            delta(
                "r1",
                &format!(r#"{{"content":[{{"type":"text","text":"So far"}},{look}]}}"#),
            ),
            // Only snapshots are replaced, never the end of a run.
            delta("r1", r#""Done""#).replace(r#""state":"delta""#, r#""state":"final""#),
            delta("r1", r#""Done.""#),
        ];
        let mut early = Early::with_limit(usize::MAX);
        for frame in &kept {
            assert!(early.hold(frame));
        }
        assert_eq!(early.bytes, kept.iter().map(String::len).sum::<usize>());
        assert_eq!(early.take(), kept);
    }

    #[test]
    fn events_are_held_up_to_the_limit_and_no_further() {
        let result = r#"{"type":"event","event":"agent","payload":{"runId":"r1","stream":"tool","data":{"phase":"result","name":"exec","result":"a"}}}"#;
        let mut early = Early::with_limit(result.len() * 3);
        assert!(early.hold(result));
        assert!(early.hold(result));
        assert!(early.hold(result));
        assert!(!early.hold(result));
    }

    #[test]
    fn a_session_reported_under_its_full_name_is_the_same_session() {
        assert!(same_session("gpterminal-1", "gpterminal-1"));
        assert!(same_session("agent:main:gpterminal-1", "gpterminal-1"));
        assert!(!same_session("gpterminal-12", "gpterminal-1"));
        assert!(!same_session("other-gpterminal-1", "gpterminal-1"));
        assert!(!same_session("agent:main:gpterminal-2", "gpterminal-1"));
    }
}
