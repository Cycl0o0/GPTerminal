//! The MCP client: the servers named in the configuration, started as child
//! processes that speak JSON-RPC over their standard streams, and their tools
//! offered to the model beside the built-in ones.
//!
//! Servers start in parallel when a session begins. One that fails is left
//! out with a reason, and the others are not affected. Whatever a server
//! sends is untrusted data: tool descriptions and results are passed on as
//! text, and nothing in them is acted on here.

pub mod allowlist;
mod connection;
mod log;
mod names;
mod protocol;
mod server;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use gpterminal_core::fsutil::head;
use gpterminal_core::settings::McpServer;
use gpterminal_core::{Paths, Redactor, Settings};
use gpterminal_exec::MAX_OUTPUT_CHARS;
use serde_json::Value;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use self::connection::RequestError;
use self::log::ServerLog;
use self::names::Names;
use self::protocol::{Listed, call_params, read_call_result};
use self::server::{Limits, Recovery, Server};
use crate::ports::{McpFailure, McpTool, McpTools};
use crate::toolbox::BUILTIN_TOOLS;

/// Ends a result that was cut to fit. The marker is the one 3.x used.
const TRUNCATED: &str = "\n...[truncated]";

/// A server as the session sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerStatus {
    pub name: String,
    pub state: ServerState,
    /// Its tools, under the names the model uses for them.
    pub tools: Vec<String>,
    /// Where its stderr is kept, when the log could be opened.
    pub log: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerState {
    Running,
    /// Not running, and why. A server that failed to start offers no tools.
    /// One that stopped later keeps its tools: the next call starts it
    /// again, and if that fails it stays down and its calls fail.
    Down {
        reason: String,
    },
}

/// The MCP servers of a session.
///
/// Call [`shutdown`](Self::shutdown) before the session ends so that the
/// servers can leave in order. A registry that is dropped instead stops the
/// tasks that hold its servers, and each server is killed as the runtime
/// lets go of its task, so none outlives the runtime either way.
pub struct Registry {
    servers: Vec<Arc<Server>>,
    offered: Vec<Offered>,
    by_name: HashMap<String, usize>,
    notices: Option<NoticeSink>,
}

type NoticeSink = Box<dyn Fn(&str) + Send + Sync>;

struct Offered {
    tool: McpTool,
    /// Index into [`Registry::servers`].
    server: usize,
    /// The name the server knows the tool by.
    original: String,
}

impl Registry {
    /// Starts every server in `mcp_servers` and collects their tools. It
    /// returns once each server is ready, has failed, or has used up its ten
    /// seconds; [`servers`](Self::servers) tells which. `cancel` gives up on
    /// the servers that are still starting.
    pub async fn start(
        settings: &Settings,
        paths: &Paths,
        redactor: &Redactor,
        cancel: &CancellationToken,
    ) -> Registry {
        Registry::start_servers(
            settings.mcp_servers(),
            settings.mcp_allowlist(),
            &paths.logs_dir(),
            redactor,
            Limits::DEFAULT,
            cancel,
        )
        .await
    }

    async fn start_servers(
        specs: &BTreeMap<String, McpServer>,
        allowlist: &[String],
        logs: &Path,
        redactor: &Redactor,
        limits: Limits,
        cancel: &CancellationToken,
    ) -> Registry {
        let mut starting = JoinSet::new();
        for (position, (name, spec)) in specs.iter().enumerate() {
            let (name, spec, allowlist) = (name.clone(), spec.clone(), allowlist.to_vec());
            let (logs, redactor, cancel) = (logs.to_path_buf(), redactor.clone(), cancel.clone());
            starting.spawn(async move {
                let log = Arc::new(ServerLog::open(&logs, &name, redactor).await);
                let started = Server::start(name, spec, &allowlist, log, limits, &cancel).await;
                (position, started)
            });
        }
        let mut started: Vec<Option<(Server, Vec<Listed>)>> = specs.iter().map(|_| None).collect();
        while let Some(joined) = starting.join_next().await {
            match joined {
                Ok((position, server)) => started[position] = Some(server),
                Err(failure) => {
                    if let Ok(panic) = failure.try_into_panic() {
                        std::panic::resume_unwind(panic);
                    }
                }
            }
        }

        // The map is sorted by server name and a server lists its tools in
        // an order of its own, so the tool list, and who wins a name, are
        // the same in every session: a reordered list would miss the
        // provider's prompt cache on every request.
        let mut names = Names::new(&BUILTIN_TOOLS);
        let mut registry = Registry {
            servers: Vec::new(),
            offered: Vec::new(),
            by_name: HashMap::new(),
            notices: None,
        };
        for (server, listed) in started.into_iter().flatten() {
            for tool in listed {
                let name = names.assign(server.name(), &tool.name);
                registry
                    .by_name
                    .insert(name.clone(), registry.offered.len());
                registry.offered.push(Offered {
                    tool: McpTool {
                        name,
                        description: tool.description,
                        parameters: tool.schema,
                        server: server.name().to_owned(),
                        read_only: tool.read_only,
                    },
                    server: registry.servers.len(),
                    original: tool.name,
                });
            }
            registry.servers.push(Arc::new(server));
        }
        registry
    }

    /// Registers who is told, in one line of text, that a server had to be
    /// restarted during a call. The call's own result does not say so when
    /// the restart went well.
    pub fn with_notices(mut self, sink: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.notices = Some(Box::new(sink));
        self
    }

    /// Every configured server that had a command, by name.
    pub fn servers(&self) -> Vec<ServerStatus> {
        self.servers
            .iter()
            .enumerate()
            .map(|(index, server)| ServerStatus {
                name: server.name().to_owned(),
                state: match server.down() {
                    Some(reason) => ServerState::Down { reason },
                    None => ServerState::Running,
                },
                tools: self
                    .offered
                    .iter()
                    .filter(|offered| offered.server == index)
                    .map(|offered| offered.tool.name.clone())
                    .collect(),
                log: server.log_path().map(Path::to_path_buf),
            })
            .collect()
    }

    /// Stops every server: its input is closed, it gets a moment to leave,
    /// then its process tree is stopped. Calls made afterwards fail.
    pub async fn shutdown(&self) {
        let mut stopping = JoinSet::new();
        for server in &self.servers {
            let server = server.clone();
            stopping.spawn(async move { server.stop().await });
        }
        while let Some(stopped) = stopping.join_next().await {
            if let Err(failure) = stopped
                && let Ok(panic) = failure.try_into_panic()
            {
                std::panic::resume_unwind(panic);
            }
        }
    }

    fn notice(&self, text: &str) {
        if let Some(sink) = &self.notices {
            sink(text);
        }
    }
}

#[async_trait]
impl McpTools for Registry {
    fn tools(&self) -> Vec<McpTool> {
        self.offered
            .iter()
            .map(|offered| offered.tool.clone())
            .collect()
    }

    async fn call(
        &self,
        name: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<String, McpFailure> {
        let Some(offered) = self.by_name.get(name).map(|&index| &self.offered[index]) else {
            return Err(McpFailure::Tool(format!("unknown MCP tool: {name}")));
        };
        let server = &self.servers[offered.server];
        let Some(params) = call_params(&offered.original, arguments) else {
            return Err(McpFailure::Tool(
                "the arguments of an MCP tool must be a JSON object".to_owned(),
            ));
        };
        let limit = server.call_limit();
        let connection = server.connection().map_err(McpFailure::Transport)?;
        let mut answer = connection
            .request("tools/call", Some(params.clone()), limit, cancel)
            .await;

        // Only a lost connection is worth a restart: a tool that failed or a
        // server that said no has answered, and asking again would run the
        // tool a second time.
        if let Err(RequestError::Transport { reason, sent }) = answer {
            let connection = match server.recover(&connection, &reason, cancel).await? {
                Recovery::Restarted(connection) => {
                    self.notice(&format!(
                        "MCP server `{}` stopped ({reason}) and was restarted",
                        server.name()
                    ));
                    connection
                }
                Recovery::AlreadyUp(connection) => connection,
            };
            if sent && !offered.tool.read_only {
                return Err(McpFailure::Transport(format!(
                    "MCP server `{}` stopped during the call ({reason}). It is running again, \
                     but the call was not repeated: it may already have taken effect.",
                    server.name()
                )));
            }
            answer = connection
                .request("tools/call", Some(params), limit, cancel)
                .await;
        }

        match answer {
            Ok(result) => match read_call_result(&result) {
                Ok(text) if text.is_empty() => Ok("(no output)".to_owned()),
                Ok(text) => Ok(fitted(text)),
                Err(message) => Err(McpFailure::Tool(fitted(message))),
            },
            Err(RequestError::Rpc(error)) => Err(McpFailure::Tool(fitted(format!(
                "{} (code {})",
                error.message, error.code
            )))),
            Err(RequestError::Transport { reason, .. }) => Err(McpFailure::Transport(format!(
                "MCP server `{}` stopped again right after a restart: {reason}",
                server.name()
            ))),
            Err(RequestError::TimedOut) => Err(McpFailure::TimedOut),
            Err(RequestError::Cancelled) => Err(McpFailure::Cancelled),
        }
    }
}

/// Cuts `text` so that it and the marker together stay within what a tool
/// result may hold, whoever measures it afterwards.
fn fitted(text: String) -> String {
    if text.len() <= MAX_OUTPUT_CHARS || text.chars().count() <= MAX_OUTPUT_CHARS {
        return text;
    }
    let kept = head(&text, MAX_OUTPUT_CHARS - TRUNCATED.len());
    format!("{kept}{TRUNCATED}")
}
