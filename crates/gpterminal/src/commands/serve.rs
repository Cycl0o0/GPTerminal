//! `gpterminal serve`: the agent for a GUI client, as newline-delimited JSON
//! over standard input and output.
//!
//! The client writes one request per line and reads one event per line;
//! standard output carries nothing else. `ready` comes first. A `prompt`
//! runs one turn of a conversation and reports it as `session_started`,
//! `thinking`, `content`, `tool_call`, `approval_request`, `tool_result`,
//! `usage` and `log` events that end in exactly one `done`; everything else
//! is answered with one `result`, `pong` or `error`. The frames are in
//! [`protocol`].
//!
//! The schema version is 1, the one 3.x spoke: every request type, event
//! type, member and value of 3.x means what it meant. What differs is
//! either an addition a 3.x client does not notice or the repair of
//! something that never worked:
//!
//! - Requests are taken in the order they arrive, and one prompt runs at a
//!   time. A prompt that is refused (another is running, a member is
//!   wrong, the directory does not exist) gets `error` and then `done`
//!   with the stop reason `error`, like one that failed.
//! - Prompts that name a `session` continue that session, which is saved
//!   after every turn with its transcript and keeps its kind; a name that
//!   belongs to an agent or gptdo run is refused. Its conversation stays
//!   alive between prompts as long as the connection. `session_close`, a
//!   new request, ends the conversation the connection keeps for a
//!   session; `session_resume` makes the next prompt for a session start
//!   from its file again. A prompt without `session` is a conversation of
//!   its own, as in 3.x, and is never saved.
//! - `provider`, `model`, `effort` and `approval_mode` of a prompt hold for
//!   that prompt only, and a value that is not known is an error. `cwd` is
//!   where the conversation works from then on; the process never changes
//!   directory.
//! - An `approval_request` keeps to the two `kind` values of 3.x and says
//!   in `action` what is asked about; it carries the local policy's verdict
//!   in `policy`, and the model's `risk` only for a prompt sent with
//!   `"risk": true`. Answering with `auto_approve` stops the questions
//!   that `auto_approve_scope` names, for that conversation.
//! - `call_id` ties `tool_call`, `approval_request`, `tool_result` and the
//!   `log` lines of a tool's live output together. `usage` and `log` are
//!   sent, `is_error` is set, and `thinking` precedes the text it led to.
//!   A turn that ended before the model was finished (the output limit, a
//!   refusal, the limit on model calls) still ends `complete`, with
//!   `stop_detail` naming why, and a `log` says what happened.
//! - A request with a `request_id` always gets an event with that id:
//!   `cancel` and `approval_response` are then confirmed with a `result`.
//! - What was ignored in the configuration is sent as `log` events after
//!   `ready`, and after a `config_set` that brings something new to light;
//!   so is the warning `config set` gives when a key would go to a host
//!   configured for another provider.
//! - What comes from the machine and not from the model (tool results and
//!   output, diffs, errors, notices, session previews) has credentials
//!   masked before it is sent.
//! - The end of the input does not end a running prompt. It runs to its
//!   `done`, with every approval it still asks for answered no, and then
//!   the server exits. `shutdown` cancels a running prompt, saves, stops
//!   the MCP servers, and sends its `done` last. A client that closes its
//!   end of the output, or leaves 64 MiB of it unread, is treated like one
//!   that sent `shutdown`; one that is slow to read holds up nothing else.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use gpterminal_agent::approval::Approval;
use gpterminal_core::session::stored_name;
use gpterminal_core::settings::{ApprovalMode, Effort, Overrides, ProviderKind, Source};
use gpterminal_core::{Failure, SessionStore, Settings};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use self::approvals::Approvals;
use self::protocol::{Event, Request, STOP_ERROR, STOP_SHUTDOWN, named};
use self::turn::{Conversation, Prompt};
use self::wire::Wire;
use crate::cli::serve::ServeArgs;
use crate::commands::config;
use crate::context::{Ctx, load_settings};
use crate::conversation::Services;

mod approvals;
mod protocol;
mod queries;
mod turn;
mod wire;

#[cfg(test)]
mod tests;

/// The version `ready` and `session_started` report.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long the server waits at its end for the client to take the last
/// events. A client that reads takes them at once; one that does not is
/// not waited for longer, and a signal's grace period is longer still.
const LAST_EVENTS_PATIENCE: Duration = Duration::from_secs(2);

pub async fn run(ctx: &Ctx, _args: &ServeArgs) -> anyhow::Result<ExitCode> {
    let wire = Wire::to_stdout(&ctx.term);
    serve(ctx, wire, wire::request_lines(io::stdin())).await
}

/// Serves `requests` until they end or ask for the end, reporting to `wire`.
async fn serve(
    ctx: &Ctx,
    wire: Wire,
    mut requests: mpsc::Receiver<io::Result<Vec<u8>>>,
) -> anyhow::Result<ExitCode> {
    let notices = wire.clone();
    let server = Server {
        ctx,
        services: Services::new(ctx, move |line| notices.send(Event::log("warn", line))),
        approvals: Approvals::new(wire.clone()),
        wire,
    };
    server.wire.send(Event::ready(VERSION));
    // What was ignored in the configuration, such as an MCP server without
    // a command, is said where the client can show it.
    for warning in ctx.settings.warnings() {
        let text = ctx.redactor.redact(&warning.to_string()).into_owned();
        server.wire.send(Event::log("warn", text));
    }
    let ending = Connection::new(&server).run(&mut requests).await;
    server.services.shutdown().await;
    let ended = match ending {
        Ending::Shutdown { request_id } => {
            server
                .wire
                .send(Event::done(STOP_SHUTDOWN).for_request(&request_id));
            Ok(ExitCode::SUCCESS)
        }
        Ending::EndOfInput | Ending::ClientGone | Ending::Interrupted => Ok(ExitCode::SUCCESS),
        Ending::Unreadable(error) => {
            server.wire.send(Event {
                fatal: true,
                ..Event::error(format!("cannot read requests: {error}"))
            });
            Err(Failure::new("cannot read requests from standard input")
                .with_source(error)
                .into())
        }
    };
    // The process ends when this returns, and the last events with it
    // unless they are written first.
    server.wire.flushed(LAST_EVENTS_PATIENCE).await;
    ended
}

/// What the connection shares with the prompt that is running.
struct Server<'a> {
    /// The invocation as it started.
    ctx: &'a Ctx,
    wire: Wire,
    services: Services,
    approvals: Arc<Approvals>,
}

/// The settings in force. They start as the invocation's and are read anew
/// after each `config_set`; a prompt keeps the reading it started with.
#[derive(Clone)]
struct Live<'a> {
    started: &'a Ctx,
    /// What everything built from the settings is taken from once they
    /// were read again: the client's credentials and endpoints, the usage
    /// limits, and the redactor, which has to know a new credential.
    reread: Option<Arc<Ctx>>,
    /// Counts the readings, so a conversation can tell that its client
    /// was made from an older one.
    generation: u64,
}

impl Live<'_> {
    fn ctx(&self) -> &Ctx {
        self.reread.as_deref().unwrap_or(self.started)
    }
}

/// Why the server stops.
enum Ending {
    /// The client closed its end; what is running is finished first.
    EndOfInput,
    Shutdown {
        request_id: String,
    },
    Unreadable(io::Error),
    /// Events can no longer be delivered.
    ClientGone,
    /// The process was told to stop.
    Interrupted,
}

/// The prompt that is running.
struct InFlight<'a> {
    cancel: CancellationToken,
    /// The session its conversation is kept under; `None` for a prompt
    /// that is a conversation of its own.
    session: Option<String>,
    turn: Pin<Box<dyn Future<Output = Option<Conversation>> + 'a>>,
}

/// The one owner of everything a request can change: the settings in
/// force, the conversations, the directory. Requests are handled here one
/// after the other, in the order they arrive.
struct Connection<'a> {
    server: &'a Server<'a>,
    live: Live<'a>,
    /// The options the invocation was started with, which outrank the
    /// config file every time it is read.
    overrides: Overrides,
    /// By stored session name. The one of the running prompt is with the
    /// prompt.
    conversations: HashMap<String, Conversation>,
    /// Where a new conversation works when its prompt names no `cwd`: the
    /// directory of the latest prompt that named one, as when 3.x changed
    /// directory for good.
    dir: PathBuf,
    in_flight: Option<InFlight<'a>>,
    /// Requests that are answered beside the prompt: model listings.
    side: FuturesUnordered<Pin<Box<dyn Future<Output = ()> + 'a>>>,
}

impl<'a> Connection<'a> {
    fn new(server: &'a Server<'a>) -> Connection<'a> {
        Connection {
            server,
            live: Live {
                started: server.ctx,
                reread: None,
                generation: 0,
            },
            overrides: overrides_of(&server.ctx.settings),
            conversations: HashMap::new(),
            dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            in_flight: None,
            side: FuturesUnordered::new(),
        }
    }

    async fn run(mut self, requests: &mut mpsc::Receiver<io::Result<Vec<u8>>>) -> Ending {
        let interrupted = self.server.ctx.interrupts.token();
        let gone = self.server.wire.gone().clone();
        let mut ending: Option<Ending> = None;
        loop {
            let idle = self.in_flight.is_none();
            let answered = self.side.is_empty();
            let settled = |reason: &mut Ending| match reason {
                Ending::EndOfInput => idle && answered,
                _ => idle,
            };
            if let Some(reason) = ending.take_if(settled) {
                return reason;
            }
            // After the end of the input the server only finishes what it
            // was asked; any other ending cancels that and waits for it.
            let finishing = matches!(ending, None | Some(Ending::EndOfInput));
            tokio::select! {
                line = requests.recv(), if ending.is_none() => match line {
                    Some(Ok(line)) => {
                        if let Some(request_id) = self.handle(&line) {
                            self.stop();
                            ending = Some(Ending::Shutdown { request_id });
                        }
                    }
                    Some(Err(error)) => {
                        self.stop();
                        ending = Some(Ending::Unreadable(error));
                    }
                    None => {
                        self.server.approvals.end_of_input();
                        ending = Some(Ending::EndOfInput);
                    }
                },
                conversation = finished(&mut self.in_flight), if !idle => {
                    let session = self.in_flight.take().and_then(|prompt| prompt.session);
                    if let (Some(session), Some(conversation)) = (session, conversation) {
                        self.conversations.insert(session, conversation);
                    }
                }
                Some(()) = self.side.next(), if !self.side.is_empty() => {}
                () = gone.cancelled(), if finishing => {
                    self.stop();
                    ending = Some(Ending::ClientGone);
                }
                () = interrupted.cancelled(), if finishing => {
                    self.stop();
                    ending = Some(Ending::Interrupted);
                }
            }
        }
    }

    /// Cancels the running prompt and drops what else was being answered.
    fn stop(&mut self) {
        if let Some(prompt) = &self.in_flight {
            prompt.cancel.cancel();
        }
        self.side.clear();
    }

    /// Handles one line. Returns the id of a `shutdown` request.
    fn handle(&mut self, line: &[u8]) -> Option<String> {
        let line = String::from_utf8_lossy(line);
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        let server = self.server;
        let wire = &server.wire;
        let request = match Request::parse(line) {
            Ok(request) => request,
            Err(malformed) => {
                wire.send(
                    Event::error(format!("invalid JSON request: {}", malformed.reason))
                        .for_request(malformed.request_id.as_deref().unwrap_or_default()),
                );
                return None;
            }
        };
        let id = request.id();
        match request.kind.as_deref().unwrap_or_default() {
            "prompt" => self.prompt(&request),
            "approval_response" => self.approval_response(&request),
            "cancel" => {
                let running = self.in_flight.as_ref();
                if let Some(prompt) = running {
                    prompt.cancel.cancel();
                }
                // The prompt's own `done` is the answer; a client that
                // wants one to its request gives the request an id.
                if !id.is_empty() {
                    wire.send(
                        Event::result(json!({ "canceled": running.is_some() })).for_request(id),
                    );
                }
            }
            "config_get" => {
                let key = request.key.as_deref().unwrap_or_default();
                self.answer(id, queries::config_get(&self.live.ctx().settings, key));
            }
            "config_set" => self.config_set(&request),
            "config_list" => {
                let listed = queries::config_list(&self.live.ctx().settings);
                wire.send(Event::result(listed).for_request(id));
            }
            "sessions_list" => self.sessions_list(id),
            "session_resume" => self.session_resume(&request),
            "session_close" => self.session_close(&request),
            "models_list" => {
                let (live, wire, id) = (self.live.clone(), wire.clone(), id.to_owned());
                let cancel = server.ctx.interrupts.token();
                self.side.push(Box::pin(async move {
                    let ctx = live.ctx();
                    let event = match queries::models_list(ctx, &cancel).await {
                        Ok(models) => Event::result(models),
                        Err(failure) => Event::failure(&failure, &ctx.redactor),
                    };
                    wire.send(event.for_request(&id));
                }));
            }
            "ping" => wire.send(Event::pong().for_request(id)),
            "shutdown" => return Some(id.to_owned()),
            unknown => {
                wire.send(Event::error(format!("unknown request type: {unknown}")).for_request(id));
            }
        }
        None
    }

    fn session_store(&self) -> SessionStore {
        let ctx = self.live.ctx();
        SessionStore::new(&ctx.paths, ctx.clock.clone())
    }

    /// Sends the `result` or the `error` a request ends with.
    fn answer(&self, request_id: &str, outcome: Result<serde_json::Value, Failure>) {
        let event = match outcome {
            Ok(data) => Event::result(data),
            Err(failure) => Event::failure(&failure, &self.live.ctx().redactor),
        };
        self.server.wire.send(event.for_request(request_id));
    }

    /// `error` and `done`: the end of a prompt that does not run.
    fn refuse(&self, request_id: &str, failure: &Failure) {
        let wire = &self.server.wire;
        wire.send(Event::failure(failure, &self.live.ctx().redactor).for_request(request_id));
        wire.send(Event::done(STOP_ERROR).for_request(request_id));
    }

    fn prompt(&mut self, request: &Request) {
        let id = request.id();
        if self.in_flight.is_some() {
            return self.refuse(
                id,
                &Failure::new("a prompt is already in flight; cancel it first"),
            );
        }
        let (session, prompt) = match self.accept(request) {
            Ok(accepted) => accepted,
            Err(failure) => return self.refuse(id, &failure),
        };
        if named(&request.cwd).is_some() {
            self.dir.clone_from(&prompt.dir);
        }
        let existing = session
            .as_ref()
            .and_then(|session| self.conversations.remove(session));
        let cancel = self.server.ctx.interrupts.token().child_token();
        let turn = turn::run(
            self.server,
            self.live.clone(),
            prompt,
            existing,
            cancel.clone(),
        );
        self.in_flight = Some(InFlight {
            cancel,
            session,
            turn: Box::pin(turn),
        });
    }

    /// Checks a `prompt` request and works out what its turn runs with.
    /// Returns the name its conversation is kept under beside it.
    fn accept(&self, request: &Request) -> Result<(Option<String>, Prompt), Failure> {
        let text = request.text.clone().unwrap_or_default();
        if text.trim().is_empty() {
            return Err(Failure::new(turn::NO_TEXT));
        }
        let raw_session = request.session.clone().filter(|name| !name.is_empty());
        let session = raw_session.as_deref().map(stored_name).transpose()?;

        let mut settings = self.live.ctx().settings.clone();
        if let Some(provider) = named(&request.provider) {
            let provider = choice(
                "provider",
                provider,
                ProviderKind::NAMES,
                ProviderKind::parse,
            )?;
            if provider != settings.provider() {
                settings = settings.with_provider(provider);
            }
        }
        if let Some(model) = named(&request.model)
            && model != settings.model()
        {
            settings = settings.with_model(model);
        }
        if let Some(effort) = named(&request.effort) {
            let effort = choice("effort", effort, Effort::NAMES, Effort::parse)?;
            if effort != settings.effort() {
                settings = settings.with_effort(effort);
            }
        }
        if let Some(mode) = named(&request.approval_mode) {
            let mode = choice(
                "approval_mode",
                mode,
                ApprovalMode::NAMES,
                ApprovalMode::parse,
            )?;
            if mode != settings.approval_mode() {
                settings = settings.with_approval_mode(mode);
            }
        }

        let dir = match named(&request.cwd) {
            Some(cwd) => directory(&self.dir, cwd)?,
            None => match session
                .as_ref()
                .and_then(|session| self.conversations.get(session))
            {
                Some(conversation) => conversation.work_dir().to_path_buf(),
                None => self.dir.clone(),
            },
        };
        let prompt = Prompt {
            request_id: request.id().to_owned(),
            text,
            session: raw_session,
            dir,
            settings,
            risk: request.risk.unwrap_or(false),
        };
        Ok((session, prompt))
    }

    fn approval_response(&self, request: &Request) {
        let (wire, id) = (&self.server.wire, request.id());
        let approval_id = request.approval_id.as_deref().unwrap_or_default();
        let approved = request.approved.unwrap_or(false);
        let answer = match (approved, request.auto_approve.unwrap_or(false)) {
            (true, true) => Approval::Always,
            (true, false) => Approval::Yes,
            (false, _) => Approval::No,
        };
        if !self.server.approvals.answer(approval_id, answer) {
            wire.send(Event::error(format!("no pending approval {approval_id}")).for_request(id));
        } else if !id.is_empty() {
            wire.send(
                Event::result(json!({ "approval_id": approval_id, "approved": approved }))
                    .for_request(id),
            );
        }
    }

    fn config_set(&mut self, request: &Request) {
        let id = request.id();
        let key = request.key.as_deref().unwrap_or_default();
        let value = request.value.as_deref().unwrap_or_default();
        let saved = match queries::config_set(&self.server.ctx.store, key, value) {
            Ok(saved) => saved,
            Err(failure) => return self.answer(id, Err(failure)),
        };
        let warned = self.live.ctx().settings.warnings().to_vec();
        let reread = self.reread_settings();
        let wire = &self.server.wire;
        wire.send(
            Event::result(json!({ "key": saved.key, "value": saved.display })).for_request(id),
        );
        let mut logs = Vec::new();
        match reread {
            Err(failure) => logs.push((
                "error",
                format!(
                    "the settings could not be read again, so the earlier ones stay in force: {}",
                    failure.message()
                ),
            )),
            Ok(()) => {
                let now = &self.live.ctx().settings;
                match now.entry(saved.key).map(|entry| entry.source) {
                    Ok(Source::Env(variable)) => {
                        logs.push(("warn", config::overridden(variable, "value")));
                    }
                    Ok(Source::Flag) => logs.push((
                        "warn",
                        format!(
                            "the server was started with an option for {} that takes precedence \
                             over the saved value",
                            saved.key
                        ),
                    )),
                    _ => {}
                }
                logs.extend(
                    config::key_sent_elsewhere(
                        now,
                        saved.key,
                        "set anthropic_base_url to send them elsewhere",
                    )
                    .map(|warning| ("warn", warning)),
                );
                logs.extend(
                    now.warnings()
                        .iter()
                        .filter(|warning| !warned.contains(warning))
                        .map(|warning| ("warn", warning.to_string())),
                );
            }
        }
        let redactor = &self.live.ctx().redactor;
        for (level, text) in logs {
            let text = redactor.redact(&text).into_owned();
            wire.send(Event::log(level, text).for_request(id));
        }
    }

    /// Reads the settings again and rebuilds what is made from them.
    fn reread_settings(&mut self) -> Result<(), Failure> {
        let started = self.server.ctx;
        let loaded = load_settings(started.env.as_ref(), &self.overrides)?;
        if let Some(problem) = &loaded.problem {
            return Err(problem.failure());
        }
        let ctx = Ctx::new(
            loaded,
            started.env.clone(),
            started.term.clone(),
            started.interrupts.clone(),
        );
        ctx.usage.set_command("serve");
        self.live = Live {
            started,
            reread: Some(Arc::new(ctx)),
            generation: self.live.generation + 1,
        };
        Ok(())
    }

    fn sessions_list(&self, request_id: &str) {
        let redactor = &self.live.ctx().redactor;
        match queries::sessions_list(&self.session_store(), redactor) {
            Ok((sessions, unreadable)) => {
                let wire = &self.server.wire;
                for line in unreadable {
                    wire.send(Event::log("warn", redactor.redact(&line)).for_request(request_id));
                }
                wire.send(Event::result(sessions).for_request(request_id));
            }
            Err(failure) => self.answer(request_id, Err(failure)),
        }
    }

    /// Makes the next prompt for the session start from its file, whatever
    /// the connection holds of it.
    fn session_resume(&mut self, request: &Request) {
        let id = request.id();
        let Some(name) = request.session.as_deref().filter(|name| !name.is_empty()) else {
            return self.answer(id, Err(Failure::new("session name required")));
        };
        if self.in_flight.is_some() {
            return self.answer(
                id,
                Err(Failure::new(
                    "cannot resume a session while a prompt is in flight; cancel it first",
                )),
            );
        }
        let resumed = queries::session_resume(&self.session_store(), name);
        if resumed.is_ok()
            && let Ok(stored) = stored_name(name)
        {
            self.conversations.remove(&stored);
        }
        self.answer(id, resumed);
    }

    /// Ends the conversation the connection keeps for the session. A saved
    /// session stays on disk.
    fn session_close(&mut self, request: &Request) {
        let id = request.id();
        let Some(name) = request.session.as_deref().filter(|name| !name.is_empty()) else {
            return self.answer(id, Err(Failure::new("session name required")));
        };
        if self.in_flight.is_some() {
            return self.answer(
                id,
                Err(Failure::new(
                    "cannot close a session while a prompt is in flight; cancel it first",
                )),
            );
        }
        let closed = match stored_name(name) {
            Ok(session) => self.conversations.remove(&session).is_some(),
            Err(error) => return self.answer(id, Err(error.into())),
        };
        self.answer(id, Ok(json!({ "closed": closed, "session": name })));
    }
}

/// Resolves when the running prompt has ended, with the conversation to
/// keep. Never, while none is running.
async fn finished(prompt: &mut Option<InFlight<'_>>) -> Option<Conversation> {
    match prompt {
        Some(prompt) => prompt.turn.as_mut().await,
        None => std::future::pending().await,
    }
}

/// The global options the invocation was given, read back from its
/// settings: they are what a new reading of the config file is layered
/// under.
fn overrides_of(settings: &Settings) -> Overrides {
    let given = |key: &str| {
        settings
            .entry(key)
            .is_ok_and(|entry| entry.source == Source::Flag)
    };
    Overrides {
        provider: given("provider").then(|| settings.provider().as_str().to_owned()),
        model: given("model").then(|| settings.model().to_owned()),
        api_key: settings.api_key().filter(|_| given("api_key")).cloned(),
        api_base_url: given("api_base_url").then(|| settings.api_base_url().to_owned()),
    }
}

/// One of the values of a member that takes a fixed set, spelled in any
/// letter case.
fn choice<T>(
    member: &str,
    value: &str,
    names: &[&str],
    parse: impl Fn(&str) -> Option<T>,
) -> Result<T, Failure> {
    parse(&value.to_lowercase())
        .ok_or_else(|| Failure::new(format!("{member} must be one of: {}", names.join(", "))))
}

/// The directory `cwd` names, taken from `base` when it is relative.
fn directory(base: &Path, cwd: &str) -> Result<PathBuf, Failure> {
    let dir = base.join(cwd);
    let unusable = |error: io::Error| Failure::new(format!("cwd: {}: {error}", dir.display()));
    match std::fs::metadata(&dir) {
        // Looking up `.` in it takes the permission to enter it, without
        // which 3.x's change of directory failed, as a shell's `cd` does.
        Ok(found) if found.is_dir() => match std::fs::metadata(dir.join(".")) {
            Ok(_) => Ok(dir),
            Err(error) => Err(unusable(error)),
        },
        Ok(_) => Err(Failure::new(format!(
            "cwd: {} is not a directory",
            dir.display()
        ))),
        Err(error) => Err(unusable(error)),
    }
}
