//! One running server: its process and the JSON-RPC exchange over its pipes.
//!
//! A message is one line of JSON. Four tasks serve a connection: one writes
//! what is queued for the server, one reads what the server prints and hands
//! each answer to the request waiting for it, one copies the server's stderr
//! into its log, and one waits for the process to exit. No request reads the
//! pipe itself, so a notification, a `ping` or a stray line between a request
//! and its answer disturbs nothing.
//!
//! A connection ends once, for the first reason anyone finds: the process
//! exited, a pipe broke, the server sent what no client should have to read,
//! or the client stopped it. Every request waiting then, and every one made
//! later, is told that reason.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gpterminal_core::fsutil::head;
use gpterminal_exec::{ChildStderr, ChildStdin, ChildStdout, Exit, PipedChild};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::log::ServerLog;

/// The longest line a server may send. A tool result can carry an encoded
/// image; nothing honest is larger than this.
const MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;

/// How many JSON values one message may hold. A value costs a few dozen
/// bytes of memory however few it took to write, so a line of nothing but
/// small ones would unfold to many times its size. A tool list of a thousand
/// tools stays far below this.
const MAX_MESSAGE_VALUES: usize = 1_000_000;

/// Longer stderr lines are logged in pieces.
const MAX_STDERR_LINE_BYTES: u64 = 64 * 1024;

/// How much of a stdout line that is not a message goes into the log.
const LOGGED_LINE_CHARS: usize = 2000;

/// Messages that may wait for the server to read its input. Requests wait
/// their turn behind a full queue; answers to the server's own requests are
/// dropped then, because the reader must never wait for the writer.
const QUEUED_MESSAGES: usize = 64;

/// How long one sign of a server's end waits for the other: a pipe at its
/// end for the exit that explains it, an exit for the last of the output.
const EXIT_NOTICE: Duration = Duration::from_secs(1);

/// How long the tasks get to finish reading once the process is gone.
const DRAIN: Duration = Duration::from_secs(1);

const METHOD_NOT_FOUND: i64 = -32601;

/// What a request that nobody waits for any more is cancelled with when its
/// caller left without a word.
const ABANDONED: &str = "the call was abandoned";

/// A JSON-RPC error answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RpcError {
    pub code: i64,
    pub message: String,
    /// What the server added to explain itself; `Null` when nothing.
    pub data: Value,
}

/// Why a request has no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RequestError {
    /// The server answered with an error.
    Rpc(RpcError),
    /// The connection ended, for `reason`. `sent` says whether the request
    /// had reached the pipe by then, which is to say whether the server may
    /// have acted on it.
    Transport {
        reason: String,
        sent: bool,
    },
    TimedOut,
    Cancelled,
}

type Answer = Result<Value, RpcError>;

enum Outgoing {
    Line {
        text: String,
        /// Told once the line has reached the pipe, and dropped if it never
        /// will.
        written: Option<oneshot::Sender<()>>,
    },
    /// Close the server's input.
    Close,
}

/// The requests in flight, shared by the tasks and the callers.
struct Exchange {
    state: Mutex<ExchangeState>,
    /// Fires when the connection ends.
    ended: CancellationToken,
}

struct ExchangeState {
    next_id: u64,
    waiting: HashMap<u64, oneshot::Sender<Answer>>,
    /// Why the connection is unusable, once it is.
    closed: Option<String>,
}

impl Exchange {
    fn new() -> Exchange {
        Exchange {
            state: Mutex::new(ExchangeState {
                next_id: 1,
                waiting: HashMap::new(),
                closed: None,
            }),
            ended: CancellationToken::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, ExchangeState> {
        // Nothing done under the lock can leave the map half-updated.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn register(&self) -> Result<(u64, oneshot::Receiver<Answer>), String> {
        let mut state = self.state();
        if let Some(reason) = &state.closed {
            return Err(reason.clone());
        }
        let id = state.next_id;
        state.next_id += 1;
        let (answer, receiver) = oneshot::channel();
        state.waiting.insert(id, answer);
        Ok((id, receiver))
    }

    fn forget(&self, id: u64) {
        self.state().waiting.remove(&id);
    }

    fn resolve(&self, id: u64, answer: Answer) {
        // An answer to a request that was given up on finds nobody waiting.
        if let Some(waiting) = self.state().waiting.remove(&id) {
            let _ = waiting.send(answer);
        }
    }

    /// Ends the connection. Every waiting request learns of it by its
    /// sender going away. Returns false when the connection had ended
    /// already; the reason it ended for then is the one that stays.
    fn close(&self, reason: String) -> bool {
        {
            let mut state = self.state();
            if state.closed.is_some() {
                return false;
            }
            state.closed = Some(reason);
            state.waiting.clear();
        }
        self.ended.cancel();
        true
    }

    fn closed(&self) -> Option<String> {
        self.state().closed.clone()
    }

    fn closed_reason(&self) -> String {
        self.closed()
            .unwrap_or_else(|| "the connection to the server is closed".to_owned())
    }
}

/// Ends the connection for `reason`, unless it has ended already, and puts
/// the reason where someone who wonders about the server will look.
async fn end(exchange: &Exchange, log: &ServerLog, reason: String) {
    if exchange.close(reason.clone()) {
        log.line(&format!("[gpterminal] {reason}")).await;
    }
}

/// Ends the connection for `reason` unless, within `grace`, something else
/// has: a process that dies is seen here as a pipe at its end a moment
/// before its exit status is known, and the status says more. A server that
/// keeps running behind a dead pipe is the one reported for the pipe.
async fn end_unless_explained(
    exchange: &Exchange,
    log: &ServerLog,
    reason: String,
    grace: Duration,
) {
    if timeout(grace, exchange.ended.cancelled()).await.is_err() {
        end(exchange, log, reason).await;
    }
}

/// How a process ended, for a sentence that starts "the server exited with".
fn status(exit: &Exit) -> String {
    match (exit.code, exit.signal) {
        (Some(code), _) => format!("status {code}"),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "no status".to_owned(),
    }
}

/// Stops its tasks when dropped, so that none outlives the connection.
struct Tasks(Vec<JoinHandle<()>>);

impl Drop for Tasks {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

pub(super) struct Connection {
    exchange: Arc<Exchange>,
    outgoing: mpsc::Sender<Outgoing>,
    /// Held by the task that waits for the exit until `released` fires.
    child: Arc<tokio::sync::Mutex<PipedChild>>,
    released: CancellationToken,
    log: Arc<ServerLog>,
    tasks: Mutex<Tasks>,
}

impl Connection {
    /// Takes over a freshly spawned server. Must be called inside a runtime.
    pub(super) fn open(mut child: PipedChild, log: Arc<ServerLog>) -> Result<Connection, String> {
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err("the server was started without pipes".to_owned());
        };
        let exchange = Arc::new(Exchange::new());
        let (outgoing, queued) = mpsc::channel(QUEUED_MESSAGES);
        let child = Arc::new(tokio::sync::Mutex::new(child));
        let released = CancellationToken::new();
        let read_out = CancellationToken::new();
        let tasks = vec![
            tokio::spawn(write_messages(stdin, queued, exchange.clone(), log.clone())),
            tokio::spawn(read_messages(
                stdout,
                exchange.clone(),
                outgoing.clone(),
                log.clone(),
                read_out.clone(),
            )),
            tokio::spawn(copy_stderr(stderr, log.clone())),
            tokio::spawn(watch_exit(
                child.clone(),
                released.clone(),
                exchange.clone(),
                log.clone(),
                read_out,
            )),
        ];
        Ok(Connection {
            exchange,
            outgoing,
            child,
            released,
            log,
            tasks: Mutex::new(Tasks(tasks)),
        })
    }

    /// Sends a request and waits for its answer, for at most `limit`. A
    /// request given up on, by the limit, by `cancel` or by the caller
    /// dropping this future, is cancelled at the server as well.
    pub(super) async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        limit: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value, RequestError> {
        let (id, answer) = self
            .exchange
            .register()
            .map_err(|reason| RequestError::Transport {
                reason,
                sent: false,
            })?;
        let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        let mut pending = Pending {
            connection: self,
            id,
            // The protocol forbids cancelling `initialize`; a server that
            // does not answer it is stopped instead.
            cancellable: method != "initialize",
            queued: false,
            given_up: Some(ABANDONED),
        };
        let exchanging = self.exchange_one(message.to_string(), answer, &mut pending.queued);
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(RequestError::Cancelled),
            outcome = timeout(limit, exchanging) => {
                outcome.unwrap_or(Err(RequestError::TimedOut))
            }
        };
        pending.given_up = match &outcome {
            Err(RequestError::Cancelled) => Some("the user cancelled the call"),
            Err(RequestError::TimedOut) => Some("the call timed out"),
            // Answered, or gone with the connection and everything on it.
            Ok(_) | Err(RequestError::Rpc(_) | RequestError::Transport { .. }) => None,
        };
        outcome
    }

    async fn exchange_one(
        &self,
        text: String,
        answer: oneshot::Receiver<Answer>,
        queued: &mut bool,
    ) -> Result<Value, RequestError> {
        let unsent = || RequestError::Transport {
            reason: self.exchange.closed_reason(),
            sent: false,
        };
        let (written, was_written) = oneshot::channel();
        let line = Outgoing::Line {
            text,
            written: Some(written),
        };
        if self.outgoing.send(line).await.is_err() {
            return Err(unsent());
        }
        *queued = true;
        if was_written.await.is_err() {
            return Err(unsent());
        }
        match answer.await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => Err(RequestError::Rpc(error)),
            Err(_) => Err(RequestError::Transport {
                reason: self.exchange.closed_reason(),
                sent: true,
            }),
        }
    }

    /// Queues a notification. It is not worth waiting for: a server that no
    /// longer reads will fail the next request.
    pub(super) fn notify(&self, method: &str) {
        self.post(json!({"jsonrpc": "2.0", "method": method}));
    }

    fn post(&self, message: Value) {
        let _ = self.outgoing.try_send(Outgoing::Line {
            text: message.to_string(),
            written: None,
        });
    }

    /// Why the connection can no longer be used, if it cannot.
    pub(super) fn closed(&self) -> Option<String> {
        self.exchange.closed()
    }

    /// The requests that still wait for an answer.
    #[cfg(test)]
    pub(super) fn in_flight(&self) -> usize {
        self.exchange.state().waiting.len()
    }

    /// Ends the server: closes its input, gives it `exit_grace` to leave,
    /// then stops its process tree (the stop signal, and the kill after
    /// `stop_grace`). Safe to call more than once; later calls find nothing
    /// left to do.
    pub(super) async fn shutdown(&self, exit_grace: Duration, stop_grace: Duration) {
        end(
            &self.exchange,
            &self.log,
            "the server was stopped".to_owned(),
        )
        .await;
        // A writer stuck on a full pipe never sees this; stopping the
        // process is what frees it then.
        let _ = self.outgoing.try_send(Outgoing::Close);
        self.released.cancel();
        let mut child = self.child.lock().await;
        if !matches!(timeout(exit_grace, child.wait()).await, Ok(Ok(_))) {
            let _ = child.stop(stop_grace).await;
        }
        drop(child);
        // With the tree gone the pipes are at their end; the last of stderr
        // is worth having in the log.
        let tasks = std::mem::take(&mut self.tasks().0);
        for mut task in tasks {
            if timeout(DRAIN, &mut task).await.is_err() {
                task.abort();
            }
        }
    }

    fn tasks(&self) -> MutexGuard<'_, Tasks> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A request from its registration to its answer. Dropped before the answer
/// came, it stops waiting for one and, if the request went out, tells the
/// server that nobody wants the result any more. The note is queued behind
/// the request, so the server never reads it first.
struct Pending<'a> {
    connection: &'a Connection,
    id: u64,
    cancellable: bool,
    /// The request was handed to the writer.
    queued: bool,
    /// Why the request was given up on; `None` once it needs no cancelling.
    given_up: Option<&'static str>,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let Some(reason) = self.given_up else {
            return;
        };
        self.connection.exchange.forget(self.id);
        // The protocol lets a client cancel only what it has sent.
        if self.queued && self.cancellable {
            self.connection.post(json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": self.id, "reason": reason},
            }));
        }
    }
}

async fn write_messages(
    mut stdin: ChildStdin,
    mut queued: mpsc::Receiver<Outgoing>,
    exchange: Arc<Exchange>,
    log: Arc<ServerLog>,
) {
    while let Some(Outgoing::Line { mut text, written }) = queued.recv().await {
        text.push('\n');
        let outcome = async {
            stdin.write_all(text.as_bytes()).await?;
            stdin.flush().await
        }
        .await;
        match outcome {
            Ok(()) => {
                if let Some(written) = written {
                    let _ = written.send(());
                }
            }
            Err(error) => {
                // The request that waits on `written` is let go only once
                // the connection has its reason.
                let reason = format!("writing to the server failed: {error}");
                end_unless_explained(&exchange, &log, reason, EXIT_NOTICE).await;
                break;
            }
        }
    }
    // Dropping the pipe is the end of input for the server.
}

/// `read_out` is fired once nothing more will be read: by then every
/// answer the server wrote has reached its request.
async fn read_messages(
    stdout: ChildStdout,
    exchange: Arc<Exchange>,
    replies: mpsc::Sender<Outgoing>,
    log: Arc<ServerLog>,
    read_out: CancellationToken,
) {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    // A server that breaks the rules is reported at once; a pipe that
    // breaks may only be the first sign of an exit.
    let (reason, grace) = loop {
        line.clear();
        let read = (&mut reader)
            .take(MAX_MESSAGE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .await;
        match read {
            Ok(0) => break ("the server closed its output".to_owned(), EXIT_NOTICE),
            Ok(_) if line.len() > MAX_MESSAGE_BYTES && !line.ends_with(b"\n") => {
                let reason = format!(
                    "the server sent a message longer than {} MiB",
                    MAX_MESSAGE_BYTES / (1024 * 1024)
                );
                break (reason, Duration::ZERO);
            }
            Ok(_) => {}
            Err(error) => {
                break (
                    format!("reading from the server failed: {error}"),
                    EXIT_NOTICE,
                );
            }
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        match parse_message(text, MAX_MESSAGE_VALUES) {
            Ok(Value::Object(message)) => {
                if let Some(reply) = dispatch(message, &exchange) {
                    let _ = replies.try_send(Outgoing::Line {
                        text: reply.to_string(),
                        written: None,
                    });
                }
            }
            Err(Unread::TooManyValues) => {
                let reason = format!(
                    "the server sent a message of more than {} million values",
                    MAX_MESSAGE_VALUES / 1_000_000
                );
                break (reason, Duration::ZERO);
            }
            // Servers print banners and debug lines to stdout by mistake.
            Ok(_) | Err(Unread::NotJson) => {
                log.line(&format!("[stdout] {}", head(text, LOGGED_LINE_CHARS)))
                    .await;
            }
        }
    };
    read_out.cancel();
    end_unless_explained(&exchange, &log, reason, grace).await;
}

/// Why a line was not read as a message.
#[derive(Debug, PartialEq, Eq)]
enum Unread {
    NotJson,
    TooManyValues,
}

/// Reads a line as JSON, giving up once it holds more than `max_values`
/// values.
fn parse_message(text: &str, max_values: usize) -> Result<Value, Unread> {
    let budget = Budget {
        left: Cell::new(max_values),
        overdrawn: Cell::new(false),
    };
    let mut json = serde_json::Deserializer::from_str(text);
    let value = Counted(&budget)
        .deserialize(&mut json)
        .and_then(|value| json.end().map(|()| value));
    value.map_err(|_| {
        if budget.overdrawn.get() {
            Unread::TooManyValues
        } else {
            Unread::NotJson
        }
    })
}

struct Budget {
    left: Cell<usize>,
    overdrawn: Cell<bool>,
}

/// Builds a [`Value`] as `serde_json` does, counting each one against a
/// budget.
struct Counted<'a>(&'a Budget);

impl Counted<'_> {
    fn spend<E: serde::de::Error>(&self) -> Result<(), E> {
        match self.0.left.get().checked_sub(1) {
            Some(left) => {
                self.0.left.set(left);
                Ok(())
            }
            None => {
                self.0.overdrawn.set(true);
                Err(E::custom("too many values"))
            }
        }
    }
}

impl<'de> DeserializeSeed<'de> for Counted<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        self.spend()?;
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Counted<'_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(Number::from_f64(value).map_or(Value::Null, Value::Number))
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        let mut array = Vec::new();
        while let Some(item) = items.next_element_seed(Counted(self.0))? {
            array.push(item);
        }
        Ok(Value::Array(array))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some(key) = entries.next_key::<String>()? {
            object.insert(key, entries.next_value_seed(Counted(self.0))?);
        }
        Ok(Value::Object(object))
    }
}

/// Routes one message from the server and returns what to answer, if the
/// message was a request.
fn dispatch(mut message: Map<String, Value>, exchange: &Exchange) -> Option<Value> {
    let id = message.remove("id").filter(|id| !id.is_null());
    if let Some(method) = message.get("method").and_then(Value::as_str) {
        // Without an id it is a notification, and none of them changes what
        // this client does: the tool list is fixed for the conversation.
        let id = id?;
        return Some(if method == "ping" {
            json!({"jsonrpc": "2.0", "id": id, "result": {}})
        } else {
            // No capability was declared, so the server has nothing to ask.
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": METHOD_NOT_FOUND, "message": format!("Method not found: {method}")},
            })
        });
    }
    let id = id?.as_u64()?;
    let answer = match message.remove("error") {
        Some(Value::Object(mut error)) => Err(RpcError {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the server gave no error message")
                .to_owned(),
            data: error.remove("data").unwrap_or(Value::Null),
        }),
        // Taken out of the message, not copied: a result may be most of it.
        _ => Ok(message.remove("result").unwrap_or(Value::Null)),
    };
    exchange.resolve(id, answer);
    None
}

async fn copy_stderr(stderr: ChildStderr, log: Arc<ServerLog>) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut reader)
            .take(MAX_STDERR_LINE_BYTES)
            .read_until(b'\n', &mut line)
            .await;
        if !matches!(read, Ok(1..)) {
            break;
        }
        // The pipe is read to its end even when the log takes no more: a
        // server blocked on a full pipe stops answering.
        let text = String::from_utf8_lossy(&line);
        log.line(text.trim_end_matches(['\n', '\r'])).await;
    }
}

/// Waits for the server to exit by itself, which ends the connection
/// whatever its pipes say: a process the server started may hold them open
/// long after the server is gone, and then nothing else would tell.
async fn watch_exit(
    child: Arc<tokio::sync::Mutex<PipedChild>>,
    released: CancellationToken,
    exchange: Arc<Exchange>,
    log: Arc<ServerLog>,
    read_out: CancellationToken,
) {
    let mut child = child.lock().await;
    let exit = tokio::select! {
        biased;
        () = released.cancelled() => return,
        exit = child.wait() => exit,
    };
    drop(child);
    let reason = match exit {
        Ok(exit) => format!("the server exited with {}", status(&exit)),
        Err(error) => format!("the server can no longer be waited for: {error}"),
    };
    end_after_output(&exchange, &log, &read_out, reason, EXIT_NOTICE).await;
}

/// Ends the connection for the server's exit, once what the server wrote
/// before it went has been read: an answer among it belongs to the call
/// that waits for it, not to a restart. The wait has a limit because a
/// process the server left behind can keep the pipe open.
async fn end_after_output(
    exchange: &Exchange,
    log: &ServerLog,
    read_out: &CancellationToken,
    reason: String,
    grace: Duration,
) {
    let _ = timeout(grace, read_out.cancelled()).await;
    end(exchange, log, reason).await;
}

#[cfg(test)]
mod tests {
    use gpterminal_core::Redactor;

    use super::*;

    fn message(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            other => panic!("not an object: {other}"),
        }
    }

    #[test]
    fn an_answer_reaches_the_request_with_its_id_and_no_other() {
        let exchange = Exchange::new();
        let (first, mut first_answer) = exchange.register().unwrap();
        let (second, mut second_answer) = exchange.register().unwrap();
        assert_eq!((first, second), (1, 2));

        let reply = dispatch(
            message(json!({"jsonrpc": "2.0", "id": 2, "result": {"ok": true}})),
            &exchange,
        );
        assert_eq!(reply, None);
        assert_eq!(second_answer.try_recv().unwrap(), Ok(json!({"ok": true})));
        assert!(first_answer.try_recv().is_err());
    }

    #[test]
    fn an_error_answer_keeps_its_code_its_message_and_its_data() {
        let exchange = Exchange::new();
        let (id, mut answer) = exchange.register().unwrap();
        dispatch(
            message(json!({"id": id, "error": {
                "code": -32602, "message": "bad params", "data": {"supported": ["2024-11-05"]},
            }})),
            &exchange,
        );
        assert_eq!(
            answer.try_recv().unwrap(),
            Err(RpcError {
                code: -32602,
                message: "bad params".into(),
                data: json!({"supported": ["2024-11-05"]}),
            })
        );

        let (id, mut answer) = exchange.register().unwrap();
        dispatch(message(json!({"id": id, "error": {}})), &exchange);
        assert_eq!(
            answer.try_recv().unwrap(),
            Err(RpcError {
                code: 0,
                message: "the server gave no error message".into(),
                data: Value::Null,
            })
        );
    }

    #[test]
    fn a_notification_is_ignored_and_leaves_requests_waiting() {
        let exchange = Exchange::new();
        let (_, mut answer) = exchange.register().unwrap();
        for notification in [
            json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}),
            json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info", "data": "hi"}}),
            json!({"jsonrpc": "2.0", "method": "notifications/progress", "id": null}),
        ] {
            assert_eq!(dispatch(message(notification), &exchange), None);
        }
        assert!(answer.try_recv().is_err());
        assert_eq!(exchange.state().waiting.len(), 1);
    }

    #[test]
    fn a_ping_from_the_server_is_answered_under_its_own_id() {
        let exchange = Exchange::new();
        assert_eq!(
            dispatch(
                message(json!({"jsonrpc": "2.0", "id": "srv-7", "method": "ping"})),
                &exchange
            ),
            Some(json!({"jsonrpc": "2.0", "id": "srv-7", "result": {}}))
        );
    }

    #[test]
    fn a_request_this_client_cannot_serve_is_refused() {
        let exchange = Exchange::new();
        // The id is one of ours too: a server request is never mistaken for
        // the answer to a request with the same number.
        let (id, mut answer) = exchange.register().unwrap();
        assert_eq!(
            dispatch(
                message(
                    json!({"jsonrpc": "2.0", "id": id, "method": "sampling/createMessage", "params": {}})
                ),
                &exchange
            ),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": {"code": -32601, "message": "Method not found: sampling/createMessage"},
            }))
        );
        assert!(answer.try_recv().is_err());
    }

    #[test]
    fn an_answer_nobody_waits_for_is_dropped() {
        let exchange = Exchange::new();
        let (id, _) = exchange.register().unwrap();
        exchange.forget(id);
        assert_eq!(
            dispatch(message(json!({"id": id, "result": {}})), &exchange),
            None
        );
        assert_eq!(
            dispatch(message(json!({"id": 99, "result": {}})), &exchange),
            None
        );
        assert_eq!(
            dispatch(message(json!({"id": "text", "result": {}})), &exchange),
            None
        );
    }

    #[test]
    fn closing_releases_every_waiting_request_and_refuses_new_ones() {
        let exchange = Exchange::new();
        let (_, mut answer) = exchange.register().unwrap();
        assert!(exchange.close("the server closed its output".into()));
        assert!(!exchange.close("a later reason".into()));
        assert!(matches!(
            answer.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert_eq!(
            exchange.register().unwrap_err(),
            "the server closed its output"
        );
        assert!(exchange.ended.is_cancelled());
    }

    #[tokio::test]
    async fn a_broken_pipe_is_the_reason_only_when_no_exit_explains_it() {
        let dir = tempfile::tempdir().unwrap();
        let log = ServerLog::open(dir.path(), "s", Redactor::new()).await;
        let read_log = || std::fs::read_to_string(dir.path().join("mcp-s.log")).unwrap();
        let pipe = || "the server closed its output".to_owned();

        // The exit is found while the pipe's end still waits to be believed.
        let exited = Exchange::new();
        tokio::join!(
            end_unless_explained(&exited, &log, pipe(), Duration::from_secs(3600)),
            end(&exited, &log, "the server exited with status 3".to_owned()),
        );
        assert_eq!(exited.closed_reason(), "the server exited with status 3");
        assert_eq!(read_log(), "[gpterminal] the server exited with status 3\n");

        // Nothing else happens: the server runs on behind a closed pipe.
        let running = Exchange::new();
        end_unless_explained(&running, &log, pipe(), Duration::from_millis(10)).await;
        assert_eq!(running.closed_reason(), "the server closed its output");
        assert!(read_log().ends_with("\n[gpterminal] the server closed its output\n"));
    }

    #[tokio::test]
    async fn an_exit_waits_for_the_answers_the_server_wrote_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let log = ServerLog::open(dir.path(), "s", Redactor::new()).await;
        let exited = || "the server exited with status 0".to_owned();

        // The exit is known first; the answer is still in the pipe.
        let exchange = Exchange::new();
        let (id, mut answer) = exchange.register().unwrap();
        let read_out = CancellationToken::new();
        let patient = Duration::from_secs(3600);
        tokio::join!(
            end_after_output(&exchange, &log, &read_out, exited(), patient),
            async {
                dispatch(message(json!({"id": id, "result": "bye"})), &exchange);
                read_out.cancel();
            },
        );
        assert_eq!(answer.try_recv().unwrap(), Ok(json!("bye")));
        assert_eq!(exchange.closed_reason(), "the server exited with status 0");

        // Something keeps the pipe open: the exit is not held back for long.
        let held = Exchange::new();
        let (_, mut unanswered) = held.register().unwrap();
        let never = CancellationToken::new();
        end_after_output(&held, &log, &never, exited(), Duration::from_millis(10)).await;
        assert!(matches!(
            unanswered.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }

    #[test]
    fn a_message_is_read_as_serde_json_reads_it() {
        let text = r#"{"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"h\u00e9"}],
            "n":[-1,0,18446744073709551615,1.5,2e10,true,null],"nested":{"a":{"b":[[],{}]}}}}"#;
        let expected: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parse_message(text, 1000), Ok(expected));

        for not_json in ["Listening on stdio", "{\"open\": ", "{} trailing", ""] {
            assert_eq!(
                parse_message(not_json, 1000),
                Err(Unread::NotJson),
                "{not_json}"
            );
        }
    }

    #[test]
    fn a_message_of_too_many_values_is_given_up_on() {
        // The array and its four numbers.
        let text = "[1,2,3,4]";
        assert_eq!(parse_message(text, 5), Ok(json!([1, 2, 3, 4])));
        assert_eq!(parse_message(text, 4), Err(Unread::TooManyValues));
        let nested = r#"{"a":{"b":[{"c":null}]}}"#;
        assert_eq!(parse_message(nested, 5).map(|_| ()), Ok(()));
        assert_eq!(parse_message(nested, 4), Err(Unread::TooManyValues));
    }
}
