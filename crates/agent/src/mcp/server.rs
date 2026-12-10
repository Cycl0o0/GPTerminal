//! One configured server through a session: started, restarted when its
//! connection breaks, stopped.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gpterminal_core::settings::McpServer;
use gpterminal_exec::{ProcessError, Program};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use super::allowlist::{self, NotAllowed};
use super::connection::{Connection, RequestError};
use super::log::ServerLog;
use super::protocol::{
    Listed, PROTOCOL_VERSION, Unusable, check_initialize, initialize_params, list_params,
    read_tools_page, revision_to_retry,
};
use crate::ports::McpFailure;

/// How many tools one server may offer. Every one of them is sent to the
/// model with every request, and no provider takes a list this long.
const MAX_TOOLS: usize = 1000;

/// How many pages a tool list may come in. A server could hand out new
/// cursors for as long as it is asked.
const MAX_LIST_PAGES: usize = 100;

/// The time limits of a server's life.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// To start, answer `initialize` and list the tools.
    pub startup: Duration,
    /// For one tool call, unless the server's `timeout` says otherwise.
    pub call: Duration,
    /// To exit by itself once its input is closed.
    pub exit: Duration,
    /// From the stop signal to the kill.
    pub stop: Duration,
}

impl Limits {
    pub(super) const DEFAULT: Limits = Limits {
        startup: Duration::from_secs(10),
        call: Duration::from_secs(120),
        exit: Duration::from_secs(1),
        stop: Duration::from_secs(2),
    };
}

#[derive(Debug, thiserror::Error)]
enum StartError {
    #[error(transparent)]
    NotAllowed(#[from] NotAllowed),
    #[error(transparent)]
    Spawn(#[from] ProcessError),
    #[error("the server was not ready within {}", seconds(*.0))]
    TimedOut(Duration),
    #[error("starting was cancelled")]
    Cancelled,
    /// The server was stopped for good while it was starting.
    #[error("the session ended")]
    Ended,
    /// The connection ended during the handshake, for the reason given.
    #[error("{0} before it was ready")]
    Lost(String),
    #[error("the server refused `{method}`: {message} (code {code})")]
    Refused {
        method: &'static str,
        message: String,
        code: i64,
        /// The revision to ask for in a second start, when `initialize` was
        /// refused for the one it asked for.
        retry_with: Option<&'static str>,
    },
    /// The server answered, but not with what the protocol asks for.
    #[error("{0}")]
    Protocol(String),
    #[error("the server offers no tools")]
    NoTools,
}

fn seconds(limit: Duration) -> String {
    if limit.subsec_nanos() == 0 {
        format!("{}s", limit.as_secs())
    } else {
        format!("{:.1}s", limit.as_secs_f64())
    }
}

enum Slot {
    Up(Arc<Connection>),
    /// Not running, and why. It stays that way for the rest of the session:
    /// a server that could not be restarted once is not tried on every call.
    Down(String),
}

/// What [`Server::recover`] found or did.
pub(super) enum Recovery {
    /// A new process is running.
    Restarted(Arc<Connection>),
    /// Another call had restarted the server already.
    AlreadyUp(Arc<Connection>),
}

pub(super) struct Server {
    name: String,
    spec: McpServer,
    log: Arc<ServerLog>,
    limits: Limits,
    slot: Mutex<Slot>,
    /// Held by whoever replaces the connection, so that two calls that lost
    /// the same connection start one process between them.
    replacing: tokio::sync::Mutex<()>,
    /// Fires when the server is stopped for good, which gives up a restart
    /// that is under way.
    stopping: CancellationToken,
}

impl Server {
    /// Starts the server and asks for its tools. A server that cannot be
    /// started is still returned, down, with the reason.
    pub(super) async fn start(
        name: String,
        spec: McpServer,
        allowlist: &[String],
        log: Arc<ServerLog>,
        limits: Limits,
        cancel: &CancellationToken,
    ) -> (Server, Vec<Listed>) {
        let server = Server {
            name,
            spec,
            log,
            limits,
            slot: Mutex::new(Slot::Down(String::new())),
            replacing: tokio::sync::Mutex::new(()),
            stopping: CancellationToken::new(),
        };
        let started = match allowlist::check(allowlist, &server.spec.command) {
            Ok(()) => server.connect(true, cancel).await,
            Err(refused) => Err(refused.into()),
        };
        let tools = match started {
            Ok((connection, tools)) => {
                *server.slot() = Slot::Up(connection);
                tools
            }
            Err(error) => {
                *server.slot() = Slot::Down(error.to_string());
                Vec::new()
            }
        };
        (server, tools)
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn call_limit(&self) -> Duration {
        self.spec.timeout.unwrap_or(self.limits.call)
    }

    pub(super) fn log_path(&self) -> Option<&Path> {
        self.log.path()
    }

    /// Why the server is not running, when it is not.
    pub(super) fn down(&self) -> Option<String> {
        match &*self.slot() {
            Slot::Up(connection) => connection.closed(),
            Slot::Down(reason) => Some(reason.clone()),
        }
    }

    pub(super) fn connection(&self) -> Result<Arc<Connection>, String> {
        match &*self.slot() {
            Slot::Up(connection) => Ok(connection.clone()),
            Slot::Down(reason) => Err(self.unavailable(reason)),
        }
    }

    /// Replaces a connection that ended for `reason` with a new process.
    /// One restart is all a lost connection gets: when it fails, the server
    /// is down for the rest of the session.
    pub(super) async fn recover(
        &self,
        failed: &Arc<Connection>,
        reason: &str,
        cancel: &CancellationToken,
    ) -> Result<Recovery, McpFailure> {
        let _replacing = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(McpFailure::Cancelled),
            replacing = self.replacing.lock() => replacing,
        };
        match &*self.slot() {
            Slot::Up(current) if !Arc::ptr_eq(current, failed) => {
                return Ok(Recovery::AlreadyUp(current.clone()));
            }
            Slot::Down(reason) => return Err(McpFailure::Transport(self.unavailable(reason))),
            Slot::Up(_) => {}
        }
        failed.shutdown(self.limits.exit, self.limits.stop).await;
        match self.connect(false, cancel).await {
            Ok((connection, _)) => {
                *self.slot() = Slot::Up(connection.clone());
                Ok(Recovery::Restarted(connection))
            }
            // The slot keeps the dead connection, so the next call tries
            // again instead of finding the server written off.
            Err(StartError::Cancelled) => Err(McpFailure::Cancelled),
            Err(ended @ StartError::Ended) => {
                Err(McpFailure::Transport(self.unavailable(&ended.to_string())))
            }
            Err(error) => {
                let reason = format!("{reason}, and it could not be restarted: {error}");
                let failure = self.unavailable(&reason);
                *self.slot() = Slot::Down(reason);
                Err(McpFailure::Transport(failure))
            }
        }
    }

    /// Ends the server for good.
    pub(super) async fn stop(&self) {
        self.stopping.cancel();
        let _replacing = self.replacing.lock().await;
        let ended = Slot::Down(StartError::Ended.to_string());
        let previous = std::mem::replace(&mut *self.slot(), ended);
        if let Slot::Up(connection) = previous {
            connection
                .shutdown(self.limits.exit, self.limits.stop)
                .await;
        }
    }

    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn unavailable(&self, reason: &str) -> String {
        format!("MCP server `{}` is not running: {reason}", self.name)
    }

    /// Starts the server and takes it through the handshake, all within the
    /// startup limit. With `list` the tools are asked for as well.
    async fn connect(
        &self,
        list: bool,
        cancel: &CancellationToken,
    ) -> Result<(Arc<Connection>, Vec<Listed>), StartError> {
        let deadline = Instant::now() + self.limits.startup;
        match self.attempt(PROTOCOL_VERSION, list, deadline, cancel).await {
            // 3.x asked for the oldest revision, so a server that turns the
            // newest down outright, where most answer with their own,
            // started there. It is asked once more, in a new process, for a
            // revision it has.
            Err(StartError::Refused {
                retry_with: Some(revision),
                ..
            }) => self.attempt(revision, list, deadline, cancel).await,
            outcome => outcome,
        }
    }

    /// One process, asked for `revision`.
    async fn attempt(
        &self,
        revision: &'static str,
        list: bool,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<(Arc<Connection>, Vec<Listed>), StartError> {
        let mut line = format!("[gpterminal] starting {}", self.spec.command);
        for arg in &self.spec.args {
            line.push(' ');
            line.push_str(arg);
        }
        self.log.line(&line).await;

        // The server inherits this process's environment and directory, as
        // in 3.x: configurations rely on a token exported in the shell.
        let child = Program::new(&self.spec.command)
            .args(&self.spec.args)
            .envs(&self.spec.env)
            .spawn_piped()?;
        let connection =
            Arc::new(Connection::open(child, self.log.clone()).map_err(StartError::Protocol)?);
        let limit = self.limits.startup;
        let ready = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(StartError::Cancelled),
            () = self.stopping.cancelled() => Err(StartError::Ended),
            ready = timeout_at(deadline, self.handshake(&connection, revision, list, cancel)) => {
                ready.unwrap_or(Err(StartError::TimedOut(limit)))
            }
        };
        match ready {
            Ok(tools) => Ok((connection, tools)),
            Err(error) => {
                connection
                    .shutdown(self.limits.exit, self.limits.stop)
                    .await;
                Err(error)
            }
        }
    }

    async fn handshake(
        &self,
        connection: &Connection,
        revision: &'static str,
        list: bool,
        cancel: &CancellationToken,
    ) -> Result<Vec<Listed>, StartError> {
        let limit = self.limits.startup;
        let failed = |method: &'static str, error: RequestError| match error {
            RequestError::Rpc(error) => StartError::Refused {
                method,
                retry_with: (method == "initialize")
                    .then(|| revision_to_retry(revision, &error))
                    .flatten(),
                message: error.message,
                code: error.code,
            },
            RequestError::Transport { reason, .. } => StartError::Lost(reason),
            RequestError::TimedOut => StartError::TimedOut(limit),
            RequestError::Cancelled => StartError::Cancelled,
        };

        let answer = connection
            .request(
                "initialize",
                Some(initialize_params(revision)),
                limit,
                cancel,
            )
            .await
            .map_err(|error| failed("initialize", error))?;
        check_initialize(&answer).map_err(|unusable| match unusable {
            Unusable::NoTools => StartError::NoTools,
            Unusable::Revision(revision) if revision.is_empty() => {
                StartError::Protocol("the server did not say which MCP revision it speaks".into())
            }
            Unusable::Revision(revision) => StartError::Protocol(format!(
                "the server speaks MCP revision `{revision}`, which this client does not"
            )),
        })?;
        connection.notify("notifications/initialized");

        let mut tools = Vec::new();
        if !list {
            return Ok(tools);
        }
        let mut cursor: Option<String> = None;
        let mut cursors = HashSet::new();
        for _ in 0..MAX_LIST_PAGES {
            let answer = connection
                .request("tools/list", list_params(cursor.as_deref()), limit, cancel)
                .await
                .map_err(|error| failed("tools/list", error))?;
            let page = read_tools_page(&self.name, &answer).ok_or_else(|| {
                StartError::Protocol("the server answered `tools/list` without a tool list".into())
            })?;
            tools.extend(page.tools);
            if tools.len() > MAX_TOOLS {
                return Err(StartError::Protocol(format!(
                    "the server lists more than {MAX_TOOLS} tools"
                )));
            }
            match page.next_cursor {
                // A server that hands back a cursor it gave before would be
                // asked for the same pages until the time ran out.
                Some(next) if cursors.insert(next.clone()) => cursor = Some(next),
                _ => return Ok(tools),
            }
        }
        Err(StartError::Protocol(format!(
            "the server lists its tools on more than {MAX_LIST_PAGES} pages"
        )))
    }
}
