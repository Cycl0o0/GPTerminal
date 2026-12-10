//! What a conversation runs on.
//!
//! Chat, code, the agent, resume, serve, a template with tools and the
//! full-screen UI all drive an engine of `gpterminal-agent`. What that
//! engine is built from is put together here and nowhere else: the client,
//! the facts about the machine, the interpreter, what was remembered, the
//! project context, and the tool layer with its web tools and MCP servers.
//! So is what has to be stopped when the front end is done:
//!
//! ```text
//! let services = Services::new(ctx, |notice| ...);
//! let setup = services.setup(ctx, Options::new(Mode::Chat, &ctx.settings), approver).await?;
//! let mut engine = Engine::new(Mode::Chat, setup);
//! ...
//! services.shutdown().await;
//! ```
//!
//! A front end keeps one [`Services`] for as long as it runs and asks it for
//! a [`Setup`] per conversation. The MCP servers start with the first
//! conversation that is given them and are shared by the later ones, so a
//! front end that opens several conversations, as serve does with a working
//! directory per request, still starts each server once.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpterminal_agent::approval::Approver;
use gpterminal_agent::engine::{Mode, Setup};
use gpterminal_agent::mcp::{Registry, ServerState, ServerStatus};
use gpterminal_agent::project::ProjectContext;
use gpterminal_agent::toolbox::Toolbox;
use gpterminal_agent::tools::Tools;
use gpterminal_agent::web::HttpWeb;
use gpterminal_ai::{Client, Message};
use gpterminal_core::session::{Session, SessionData};
use gpterminal_core::{Failure, MemoryStore, Settings};
use gpterminal_exec::{Interpreter, Workspace, WorkspaceError};
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use crate::context::Ctx;

#[cfg(test)]
mod tests;

/// Which tools the model is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolAccess {
    /// None: the model answers from the conversation alone.
    Off,
    /// Those that only look: reading and searching files, the web, commands
    /// the policy proves to be inspection, MCP tools their server marks
    /// read-only.
    ReadOnly,
    /// All of them. What runs unasked is the approval mode's business.
    Full,
}

/// What the conversational commands differ in.
#[derive(Debug, Clone)]
pub struct Options {
    /// The kind of conversation, the same that the engine is given. A code
    /// conversation is told about the project in its working directory; a
    /// template brings its own instructions and is told nothing of what was
    /// remembered.
    pub mode: Mode,
    /// The settings the conversation starts with: the invocation's, with
    /// what the command line of this command changed (model, effort,
    /// approval mode).
    pub settings: Settings,
    pub tools: ToolAccess,
    /// Whether the configured MCP servers are started and their tools
    /// offered beside the built-in ones. Without tools there are none.
    pub mcp: bool,
    /// Where the conversation works: the root its file tools are confined
    /// to and the directory its commands start in. `None` is the directory
    /// the program was started in.
    pub work_dir: Option<PathBuf>,
}

impl Options {
    /// A conversation with every tool and the configured MCP servers, in
    /// the directory the program was started in.
    pub fn new(mode: Mode, settings: &Settings) -> Options {
        Options {
            mode,
            settings: settings.clone(),
            tools: ToolAccess::Full,
            mcp: true,
            work_dir: None,
        }
    }

    /// For taking up `session`. An agent run goes on in the directory it
    /// was started in, wherever the program is started now: its history
    /// names files relative to it, and the engine refuses to continue a run
    /// with a setup for another directory. Chat and code sessions record no
    /// directory.
    pub fn resuming(mut self, session: &Session<Message>) -> Options {
        if let SessionData::Agent(run) = &session.data
            && !run.cwd.trim().is_empty()
        {
            self.work_dir = Some(PathBuf::from(&run.cwd));
        }
        self
    }
}

type Notices = Arc<dyn Fn(&str) + Send + Sync>;

/// What runs beside the conversations of a front end and outlives each of
/// them: the MCP servers.
pub struct Services {
    notices: Notices,
    /// Empty until a conversation is given MCP tools.
    mcp: OnceCell<Arc<Registry>>,
}

// A front end shares its services with the tasks it starts (the answer to
// `/mcp` in a UI, the requests of serve) and may build a setup on any of
// them; this fails to compile when either stops being possible.
const _: fn(&Services, &Ctx, Options, Arc<dyn Approver>) = |services, ctx, options, approver| {
    fn shared_between_threads<T: Send + Sync>(_: &T) {}
    fn moved_between_threads<T: Send>(_: T) {}
    shared_between_threads(services);
    moved_between_threads(services.setup(ctx, options, approver));
};

impl Services {
    /// `notices` receives, one line at a time, what the user should know
    /// and no turn reports: an MCP server that did not start or had to be
    /// restarted, a memory file that cannot be read. It is called from
    /// whichever task finds out, at any time until [`shutdown`], and must
    /// not block: a front end that draws elsewhere forwards the line.
    /// Credentials in a line are masked before it is handed over.
    ///
    /// [`shutdown`]: Services::shutdown
    pub fn new(ctx: &Ctx, notices: impl Fn(&str) + Send + Sync + 'static) -> Services {
        let redactor = ctx.redactor.clone();
        Services {
            notices: Arc::new(move |line| notices(&redactor.redact(line))),
            mcp: OnceCell::new(),
        }
    }

    /// Everything an engine is built from, for one conversation. Every
    /// question a tool has for the user goes to `approver`.
    ///
    /// Fails before anything is started when the provider cannot be used as
    /// configured or the working directory is not a directory. When the
    /// command is interrupted meanwhile, the failure is that interruption.
    pub async fn setup(
        &self,
        ctx: &Ctx,
        options: Options,
        approver: Arc<dyn Approver>,
    ) -> anyhow::Result<Setup> {
        let client = ctx.client_for(&options.settings)?;
        self.setup_with(ctx, client, options, approver).await
    }

    async fn setup_with(
        &self,
        ctx: &Ctx,
        client: Client,
        options: Options,
        approver: Arc<dyn Approver>,
    ) -> anyhow::Result<Setup> {
        let Options {
            mode,
            settings,
            tools,
            mcp,
            work_dir,
        } = options;
        let work_dir = match work_dir {
            Some(dir) => dir,
            None => std::env::current_dir().map_err(|error| {
                Failure::new("cannot tell which directory the program was started in")
                    .with_source(error)
            })?,
        };
        let workspace = workspace_at(&work_dir)?;
        let web = match tools {
            ToolAccess::Off => None,
            ToolAccess::ReadOnly | ToolAccess::Full => Some(HttpWeb::new(ctx.env.as_ref())?),
        };
        let with_servers = mcp && tools != ToolAccess::Off;

        let cancel = ctx.interrupts.token();
        let (system, project, servers) = tokio::join!(
            ctx.system(),
            async {
                match mode {
                    Mode::Code => ProjectContext::gather(&work_dir, &cancel).await.to_prompt(),
                    Mode::Chat | Mode::Agent | Mode::Template { .. } => String::new(),
                }
            },
            async {
                if with_servers {
                    self.servers(ctx, &cancel).await
                } else {
                    None
                }
            },
        );
        if cancel.is_cancelled() {
            return Err(Failure::interrupted().into());
        }

        // The probe describes the machine once for the whole process; only
        // the directory differs between the conversations of a front end.
        let mut system = system.clone();
        system.work_dir = work_dir.display().to_string();
        let memory = match mode {
            Mode::Template { .. } => String::new(),
            Mode::Chat | Mode::Code | Mode::Agent => self.remembered(ctx),
        };
        let (toolbox, interpreter) = match web {
            Some(web) => {
                let mut layer =
                    Tools::new(workspace, &ctx.paths, &settings, ctx.env.as_ref(), approver)
                        .with_web(Arc::new(web));
                if tools == ToolAccess::ReadOnly {
                    layer = layer.read_only();
                }
                if let Some(servers) = servers {
                    layer = layer.with_mcp(servers);
                }
                let interpreter = layer.interpreter().clone();
                (Some(Arc::new(layer) as Arc<dyn Toolbox>), interpreter)
            }
            // No command will run, but the engine is still told which
            // interpreter would run one.
            None => (
                None,
                Interpreter::for_model(ctx.env.get("SHELL").as_deref()),
            ),
        };
        Ok(Setup {
            client,
            settings,
            toolbox,
            system,
            interpreter,
            memory,
            project,
            clock: ctx.clock.clone(),
        })
    }

    /// The MCP servers of the configuration, started on first use. `None`
    /// when none is configured.
    async fn servers(&self, ctx: &Ctx, cancel: &CancellationToken) -> Option<Arc<Registry>> {
        if ctx.settings.mcp_servers().is_empty() {
            return None;
        }
        let registry = self
            .mcp
            .get_or_init(|| async {
                let registry =
                    Registry::start(&ctx.settings, &ctx.paths, &ctx.redactor, cancel).await;
                // A server given up on because the command was interrupted
                // is no news to the user who interrupted it.
                if !cancel.is_cancelled() {
                    for server in registry.servers() {
                        if let ServerState::Down { reason } = &server.state {
                            (self.notices)(&did_not_start(&server, reason));
                        }
                    }
                }
                let notices = self.notices.clone();
                Arc::new(registry.with_notices(move |line| notices(line)))
            })
            .await;
        Some(registry.clone())
    }

    /// The memory block for the system prompt. A memory file that cannot
    /// be used costs the conversation what was remembered, not its start.
    fn remembered(&self, ctx: &Ctx) -> String {
        match MemoryStore::new(&ctx.paths, ctx.clock.clone()).load() {
            Ok(memory) => memory.prompt_block().text,
            Err(error) => {
                (self.notices)(&format!(
                    "{error}; this conversation starts without what was remembered"
                ));
                String::new()
            }
        }
    }

    /// The MCP servers as they are now, for `/mcp`: empty until a
    /// conversation was given MCP tools.
    pub fn mcp_servers(&self) -> Vec<ServerStatus> {
        self.mcp
            .get()
            .map(|registry| registry.servers())
            .unwrap_or_default()
    }

    /// Stops the MCP servers and returns when their processes are gone. A
    /// conversation that is still used afterwards finds its MCP tools
    /// failing; nothing else of it is affected.
    ///
    /// Call it on the way out, after the last turn has ended: a turn that
    /// has ended has no command running, so with the servers stopped no
    /// child process of a conversation is left.
    pub async fn shutdown(&self) {
        if let Some(registry) = self.mcp.get() {
            registry.shutdown().await;
        }
    }
}

fn workspace_at(dir: &Path) -> Result<Workspace, Failure> {
    Workspace::new(dir).map_err(|error| match error {
        WorkspaceError::Root { source, .. } => {
            Failure::new(format!("cannot work in {}: {source}", dir.display()))
        }
        other => Failure::new(format!("cannot work in {}", dir.display())).with_source(other),
    })
}

fn did_not_start(server: &ServerStatus, reason: &str) -> String {
    let mut line = format!("MCP server `{}` did not start: {reason}", server.name);
    if let Some(log) = &server.log {
        line.push_str(&format!("; its output is in {}", log.display()));
    }
    line
}
