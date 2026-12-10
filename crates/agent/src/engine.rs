//! A conversation: what every conversational front end drives.
//!
//! An [`Engine`] owns the history, the system prompt and the tool list of
//! one conversation and runs its turns. The system prompt and the tool list
//! are fixed when the conversation starts and the history only grows:
//! providers cache on the unchanged beginning of a request, and some bind
//! the reasoning state they want replayed to it. What does change them is
//! named on the method that does it: a new approval mode, a new model or
//! provider, compaction, clearing. Whenever the beginning changes, the
//! reasoning state made under the old one is dropped.
//!
//! [`Agent`] pursues one objective over such a conversation, with a step
//! limit and an optional plan phase.

mod agent;
#[cfg(test)]
mod tests;

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use gpterminal_ai::{Client, Content, Message, MessageRole, ProviderKind, ToolDef};
use gpterminal_core::error::Explain;
use gpterminal_core::session::{
    self, Conversation, Session, SessionData, SessionError, SessionKind, SessionStore,
    TranscriptMessage,
};
use gpterminal_core::settings::{ApprovalMode, Effort, Settings};
use gpterminal_core::system::{Clock, SystemInfo, Timestamp};
use gpterminal_exec::Interpreter;
use tokio_util::sync::CancellationToken;

use crate::compact::{self, Automatic, CompactError, Compaction, Then};
use crate::events::{ContextFill, Event, EventSink, Notice, Totals, TurnEnd, TurnReport};
use crate::prompts::{self, Facts};
use crate::runner::{self, CallLimit, Ledger, ModelCall, TurnOutcome, TurnSetup};
use crate::snapshot::Undo;
use crate::toolbox::Toolbox;

pub use agent::{Agent, AgentOptions, DEFAULT_MAX_STEPS};

/// What kind of conversation this is. It decides the system prompt and the
/// kind of session file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Chat,
    Code,
    Agent,
    /// A user-defined template, whose instructions take the place of the
    /// built-in ones.
    Template {
        instructions: String,
    },
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Chat => "chat",
            Mode::Code => "code",
            Mode::Agent => "agent",
            Mode::Template { .. } => "template",
        }
    }
}

/// What a conversation is built from. All of it is fixed for the life of
/// the conversation except through the engine's own methods.
pub struct Setup {
    pub client: Client,
    /// The model, effort, approval mode, round cap and prices in force.
    pub settings: Settings,
    /// `None` for a conversation without tools.
    pub toolbox: Option<Arc<dyn Toolbox>>,
    pub system: SystemInfo,
    /// The interpreter the tool layer runs the model's commands with.
    pub interpreter: Interpreter,
    /// The memory block for the prompt (`Memory::prompt_block`), or empty.
    pub memory: String,
    /// The project context for the prompt (`ProjectContext::to_prompt`),
    /// or empty.
    pub project: String,
    pub clock: Clock,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResumeError {
    #[error("session \"{name}\" is of kind `{kind}` and cannot be continued as {wanted}")]
    WrongKind {
        name: String,
        kind: SessionKind,
        wanted: &'static str,
    },
    #[error("agent session \"{name}\" was started in {saved} and cannot be continued in {current}")]
    WrongDirectory {
        name: String,
        saved: String,
        current: String,
    },
}

impl Explain for ResumeError {
    fn hint(&self) -> Option<String> {
        match self {
            ResumeError::WrongKind { name, .. } => Some(format!(
                "`gpterminal resume {name}` continues a session as what it is"
            )),
            ResumeError::WrongDirectory { name, saved, .. } => Some(format!(
                "change to {saved} and run `gpterminal resume {name}` there"
            )),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("the conversation has no session name")]
    Unnamed,
    #[error("a {mode} conversation has no session file")]
    NotSaved { mode: &'static str },
    #[error(transparent)]
    Store(#[from] SessionError),
}

impl Explain for SaveError {
    fn hint(&self) -> Option<String> {
        match self {
            SaveError::Unnamed => Some("name it with `/save <name>`".to_owned()),
            SaveError::NotSaved { .. } => None,
            SaveError::Store(error) => error.hint(),
        }
    }
}

/// The session file a conversation is saved to, and what of that file is
/// carried from one save to the next.
#[derive(Debug, Clone)]
struct SavedAs {
    name: String,
    created_at: Option<Timestamp>,
    requested_name: Option<String>,
    /// The key a remote agent knew this conversation by when it was last
    /// saved under such a provider.
    remote_key: Option<String>,
}

pub struct Engine {
    mode: Mode,
    client: Client,
    settings: Settings,
    toolbox: Option<Arc<dyn Toolbox>>,
    system: SystemInfo,
    interpreter: Interpreter,
    memory: String,
    project: String,
    clock: Clock,
    /// The tools offered with every request.
    tools: Vec<ToolDef>,
    history: Vec<Message>,
    transcript: Vec<TranscriptMessage>,
    ledger: Ledger,
    saved: Option<SavedAs>,
    /// Names this conversation for a service that keeps conversations on
    /// its side. Sent with every request; other providers ignore it.
    remote_key: String,
}

impl Engine {
    /// A new conversation.
    pub fn new(mode: Mode, setup: Setup) -> Engine {
        let mut engine = Engine::bare(mode, setup);
        engine.refresh_outline();
        engine
    }

    /// Continues a conversation of which only what was shown is known, as
    /// the unnamed chat is kept: the user's and the assistant's words
    /// become the history. A message whose turn ended before the assistant
    /// said anything is left out, as it was taken out of the history then.
    pub fn with_transcript(mode: Mode, transcript: Vec<TranscriptMessage>, setup: Setup) -> Engine {
        let mut engine = Engine::new(mode, setup);
        engine.history.extend(spoken(&transcript));
        engine.transcript = transcript;
        engine
    }

    /// Continues a saved chat or code session, written by this version or
    /// by 3.x.
    ///
    /// The stored system prompt is replaced by a current one: it described
    /// the machine, the tools and the approval mode of the session that
    /// wrote it. The rest of the history is kept, made valid where 3.x left
    /// it otherwise: an assistant message that says nothing is dropped, and
    /// every tool call gets a result. Stored reasoning state is not
    /// replayed: it was made under the old prompt and tools, by a model the
    /// file does not name.
    pub fn resume(session: Session<Message>, setup: Setup) -> Result<Engine, ResumeError> {
        let kind = session.kind();
        let saved = SavedAs::of(&session);
        let (mode, conversation) = match session.data {
            SessionData::Chat(conversation) => (Mode::Chat, conversation),
            SessionData::Code(conversation) => (Mode::Code, conversation),
            SessionData::GptDo(_) | SessionData::Agent(_) => {
                return Err(ResumeError::WrongKind {
                    name: session.name,
                    kind,
                    wanted: "a conversation",
                });
            }
        };
        let mut engine = Engine::bare(mode, setup);
        engine.transcript = conversation.transcript;
        engine.restore(conversation.history, saved);
        Ok(engine)
    }

    fn bare(mode: Mode, setup: Setup) -> Engine {
        let Setup {
            client,
            settings,
            toolbox,
            system,
            interpreter,
            memory,
            project,
            clock,
        } = setup;
        Engine {
            mode,
            ledger: Ledger::new(&settings, client.kind(), clock.clone()),
            remote_key: fresh_key(&clock, None),
            client,
            settings,
            toolbox,
            system,
            interpreter,
            memory,
            project,
            clock,
            tools: Vec::new(),
            history: Vec::new(),
            transcript: Vec::new(),
            saved: None,
        }
    }

    /// Takes over a stored history and the file it came from.
    fn restore(&mut self, mut history: Vec<Message>, saved: SavedAs) {
        repair(&mut history);
        self.history = history;
        // Unconditionally: the file records neither the tool list nor the
        // model its reasoning state was made with, so neither can be shown
        // to be unchanged.
        self.forget_provider_state();
        self.refresh_outline();
        if self.client.kind() == ProviderKind::OpenClaw
            && let Some(key) = &saved.remote_key
        {
            self.remote_key = key.clone();
        }
        self.saved = Some(saved);
    }

    pub fn mode(&self) -> &Mode {
        &self.mode
    }

    /// The settings in force, session changes included: the model, the
    /// effort and the approval mode are read from here.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn provider(&self) -> ProviderKind {
        self.client.kind()
    }

    /// True when the service runs tools itself. Approval modes do not
    /// constrain such an agent, and a front end says so once.
    pub fn runs_own_tools(&self) -> bool {
        self.client.runs_own_tools()
    }

    /// What the model is sent, system prompt first.
    pub fn history(&self) -> &[Message] {
        &self.history
    }

    /// What was shown: the user's messages, the assistant's final text of
    /// each turn (of a turn that broke off, the last thing it had said),
    /// and `system` entries that mark a turn as cut short or the
    /// conversation as compacted.
    pub fn transcript(&self) -> &[TranscriptMessage] {
        &self.transcript
    }

    /// The tools offered to the model.
    pub fn tools(&self) -> &[ToolDef] {
        &self.tools
    }

    /// What this conversation has used since the process started it.
    pub fn usage(&self) -> Totals {
        self.ledger.totals()
    }

    pub fn context(&self) -> ContextFill {
        self.ledger.context()
    }

    /// The stored name of the session this conversation is saved to.
    pub fn session_name(&self) -> Option<&str> {
        self.saved.as_ref().map(|saved| saved.name.as_str())
    }

    /// Sends a message of the user and runs the turn it starts. The events
    /// of the turn go to `events`, ending with [`Event::Finished`];
    /// cancelling `cancel` ends the turn and keeps what it had produced.
    ///
    /// A turn that ends before the model said or did anything leaves the
    /// history as it was, without the message: the user can send it again.
    /// A blank message is not sent at all and ends the turn as
    /// [`TurnEnd::EmptyMessage`].
    ///
    /// Stop a turn with `cancel`, not by dropping this future. A dropped
    /// turn keeps a valid history (tool calls it left unanswered are stored
    /// as abandoned), but the service is not told to stop, the transcript
    /// gets no mark and no [`Event::Finished`] is sent.
    pub async fn send(
        &mut self,
        input: impl Into<Content>,
        events: &dyn EventSink,
        cancel: &CancellationToken,
    ) -> TurnReport {
        let limit = CallLimit::Rounds(runner::round_cap(&self.settings));
        self.turn(Some(Message::user(input)), limit, events, cancel)
            .await
    }

    /// One turn: `user`, when there is one, then as many model calls as
    /// `limit` allows. Without `user` the model answers the history as it
    /// stands.
    async fn turn(
        &mut self,
        user: Option<Message>,
        limit: CallLimit,
        events: &dyn EventSink,
        cancel: &CancellationToken,
    ) -> TurnReport {
        let started = Instant::now();
        let before = self.ledger.totals();
        let outcome = match user {
            Some(message) if is_blank(&message.content) => {
                TurnOutcome::unstarted(TurnEnd::EmptyMessage)
            }
            user => self.run_and_record(user, limit, events, cancel).await,
        };
        events.emit(Event::Finished {
            end: outcome.end.clone(),
        });
        TurnReport {
            end: outcome.end,
            text: outcome.text,
            rounds: outcome.rounds,
            stored: outcome.stored,
            usage: self.ledger.totals().since(&before),
            duration: started.elapsed(),
        }
    }

    /// Runs the turn and writes what it showed to the transcript.
    async fn run_and_record(
        &mut self,
        user: Option<Message>,
        limit: CallLimit,
        events: &dyn EventSink,
        cancel: &CancellationToken,
    ) -> TurnOutcome {
        if let Some(toolbox) = &self.toolbox {
            toolbox.begin_turn();
        }
        if let Some(message) = &user {
            self.note("user", message.text());
        }
        // Without a message of the user, the summary itself has to say
        // that the work goes on.
        let then = match user {
            Some(_) => Then::AwaitUser,
            None => Then::ContinueTurn,
        };
        let cancelled_early = self.compact_when_due(then, events, cancel).await;

        let mark = self.history.len();
        let asked = user.is_some();
        let outcome = if cancelled_early {
            TurnOutcome::unstarted(TurnEnd::Cancelled)
        } else {
            self.history.extend(user);
            let setup = TurnSetup {
                call: model_call(&self.client, &self.settings, &self.tools, &self.remote_key),
                toolbox: local_tools(&self.client, &self.toolbox),
                approval: self.settings.approval_mode(),
                limit,
                auto_compact: self.settings.auto_compact(),
            };
            runner::run_turn(&setup, &mut self.history, &mut self.ledger, events, cancel).await
        };
        if asked && !outcome.stored {
            self.history.truncate(mark);
        }

        for replaced in &outcome.compacted {
            self.note_compaction(*replaced);
        }
        // A turn that broke off in a later round was still shown what the
        // model said in an earlier one.
        if !outcome.last_said.is_empty() {
            self.note("assistant", outcome.last_said.as_str());
        }
        if let Some(mark) = transcript_mark(&outcome.end, self.session_name().is_some()) {
            self.note("system", mark);
        }
        outcome
    }

    /// Compacts before the user's next message when the last request left
    /// the context window nearly full and `auto_compact` is on. Returns
    /// true when the user cancelled meanwhile.
    async fn compact_when_due(
        &mut self,
        then: Then,
        events: &dyn EventSink,
        cancel: &CancellationToken,
    ) -> bool {
        if !self.settings.auto_compact() {
            return false;
        }
        let call = model_call(&self.client, &self.settings, &self.tools, &self.remote_key);
        let done = compact::compact_when_due(
            &call,
            &mut self.history,
            then,
            &mut self.ledger,
            events,
            cancel,
        )
        .await;
        match done {
            Automatic::Done(done) => self.note_compaction(done.replaced),
            Automatic::Cancelled => return true,
            Automatic::NotNeeded | Automatic::Failed => {}
        }
        false
    }

    /// Replaces the history by a summary the model writes of it (`/compact`).
    /// The system prompt stays; the transcript keeps what was shown and
    /// gains a line saying that the conversation was compacted.
    pub async fn compact(
        &mut self,
        events: &dyn EventSink,
        cancel: &CancellationToken,
    ) -> Result<Compaction, CompactError> {
        let call = model_call(&self.client, &self.settings, &self.tools, &self.remote_key);
        let done = compact::compact(
            &call,
            &mut self.history,
            Then::AwaitUser,
            &mut self.ledger,
            events,
            cancel,
        )
        .await?;
        self.note_compaction(done.replaced);
        Ok(done)
    }

    fn note_compaction(&mut self, replaced: usize) {
        let mark = Notice::Compacted { messages: replaced };
        self.note("system", mark.to_string());
    }

    /// Starts over (`/clear`): the history is the system prompt again, the
    /// transcript is empty, and a service that keeps the conversation on
    /// its side is given a new one. Usage totals stay.
    pub fn clear(&mut self) {
        self.history.clear();
        self.refresh_outline();
        self.transcript.clear();
        self.remote_key = fresh_key(&self.clock, Some(&self.remote_key));
        self.ledger.context_replaced();
    }

    /// Puts `content` before the model as a message of the user without
    /// asking for an answer (`/add`). `shown` is what the transcript says
    /// instead of the content.
    pub fn attach(&mut self, content: impl Into<Content>, shown: &str) {
        self.history.push(Message::user(content));
        self.note("user", shown);
    }

    /// Puts back the files the assistant wrote in its latest turn that
    /// wrote any (`/undo`), unless one of them changed since. When files
    /// were put back the model is told, so that it does not go on from
    /// files that are no longer there.
    pub fn undo(&mut self) -> io::Result<Undo> {
        let Some(toolbox) = &self.toolbox else {
            return Ok(Undo::Restored(Vec::new()));
        };
        let undo = toolbox.undo_last_turn()?;
        if let Undo::Restored(restored) = &undo
            && !restored.is_empty()
        {
            let paths: Vec<String> = restored
                .iter()
                .map(|path| path.display().to_string())
                .collect();
            self.history.push(Message::user(format!(
                "[The user undid your latest file changes. These files are back to what they \
                 were before: {}]",
                paths.join(", ")
            )));
        }
        Ok(undo)
    }

    /// Uses another model of the same provider from the next request on.
    /// What the old model wanted replayed (its reasoning state) is dropped
    /// from the history: it means nothing to another model. An empty name
    /// changes nothing.
    pub fn set_model(&mut self, model: &str) {
        let settings = self.settings.with_model(model);
        if settings.model() == self.settings.model() {
            return;
        }
        self.settings = settings;
        self.forget_provider_state();
        self.ledger.follow(&self.settings, self.client.kind());
    }

    pub fn set_effort(&mut self, effort: Effort) {
        self.settings = self.settings.with_effort(effort);
    }

    /// Changes what tool calls need approval. The tools that cannot run in
    /// the new mode are no longer offered, those that now can are, and the
    /// system prompt is rewritten to say what the mode does: the one case
    /// where a running conversation gets a new beginning, at the price of
    /// the provider's cache and of the reasoning state made so far.
    pub fn set_approval_mode(&mut self, mode: ApprovalMode) {
        if mode == self.settings.approval_mode() {
            return;
        }
        self.settings = self.settings.with_approval_mode(mode);
        self.refresh_outline();
    }

    /// Moves the conversation to another client and its settings: another
    /// provider, endpoint or credential. The history stays. The system
    /// prompt and tool list are rebuilt for what the new provider offers,
    /// and reasoning state is dropped when the provider, the model or
    /// either of those two changed.
    pub fn reconnect(&mut self, client: Client, settings: Settings) {
        let same_model =
            client.kind() == self.client.kind() && settings.model() == self.settings.model();
        self.client = client;
        self.settings = settings;
        if !same_model {
            self.forget_provider_state();
        }
        self.ledger.follow(&self.settings, self.client.kind());
        self.refresh_outline();
    }

    /// Names the session file this conversation is saved to from now on
    /// (`--session`, `/save <name>`). The session dates from now: an agent
    /// run that takes the name of a finished one replaces that one's file
    /// and keeps nothing of it, its creation time included.
    pub fn name_session(&mut self, name: &str) {
        self.saved = Some(SavedAs {
            name: session::normalize_name(name),
            created_at: Some(self.clock.now()),
            requested_name: Some(name.trim().to_owned()),
            remote_key: None,
        });
    }

    /// Writes the conversation to its session file.
    pub fn save(&mut self, store: &SessionStore) -> Result<(), SaveError> {
        let conversation = Conversation {
            transcript: self.transcript.clone(),
            history: self.history.iter().collect(),
        };
        let data = match self.mode {
            Mode::Chat => SessionData::Chat(conversation),
            Mode::Code => SessionData::Code(conversation),
            Mode::Agent | Mode::Template { .. } => {
                return Err(SaveError::NotSaved {
                    mode: self.mode.as_str(),
                });
            }
        };
        let saved = self.write(store, data)?;
        self.saved = Some(saved);
        Ok(())
    }

    /// Writes `data` under this conversation's session name and returns
    /// what the file now records.
    fn write(
        &self,
        store: &SessionStore,
        data: SessionData<&Message>,
    ) -> Result<SavedAs, SaveError> {
        let saved = self.saved.as_ref().ok_or(SaveError::Unnamed)?;
        let remote_key = if self.client.kind() == ProviderKind::OpenClaw {
            Some(self.remote_key.clone())
        } else {
            saved.remote_key.clone()
        };
        let mut session = Session {
            name: saved.name.clone(),
            updated_at: None,
            created_at: saved.created_at,
            requested_name: saved.requested_name.clone(),
            openclaw_session_key: remote_key,
            data,
        };
        store.save(&mut session)?;
        Ok(SavedAs::of(&session))
    }

    fn facts(&self) -> Facts<'_> {
        Facts {
            system: &self.system,
            interpreter: &self.interpreter,
            tools: &self.tools,
            approval: self.settings.approval_mode(),
            memory: &self.memory,
            project: &self.project,
        }
    }

    /// Works out the tool list and the system prompt for the conversation
    /// as it is now configured, and puts the prompt at the head of the
    /// history in place of whatever system messages were there. A service
    /// that runs its own agent gets neither.
    ///
    /// Reasoning state is bound to the beginning of the request that
    /// produced it: Anthropic answers a thinking block replayed under
    /// another system prompt or tool list with a 400. So when either
    /// changes, the state made so far is dropped, as it is for a new model.
    fn refresh_outline(&mut self) {
        let remote = self.client.runs_own_tools();
        let tools = match local_tools(&self.client, &self.toolbox) {
            Some(toolbox) => toolbox.definitions(self.settings.approval_mode()),
            None => Vec::new(),
        };
        let retooled = tools != self.tools;
        self.tools = tools;
        let facts = self.facts();
        let prompt = (!remote).then(|| match &self.mode {
            Mode::Chat => prompts::chat(&facts),
            Mode::Code => prompts::code(&facts),
            Mode::Agent => prompts::agent(&facts),
            Mode::Template { instructions } => prompts::template(instructions, &facts),
        });
        let said = self
            .history
            .iter()
            .position(|message| message.role != MessageRole::System)
            .unwrap_or(self.history.len());
        let outline: Vec<Message> = prompt.map(Message::system).into_iter().collect();
        let reworded = self.history[..said] != outline[..];
        self.history.splice(..said, outline);
        if retooled || reworded {
            self.forget_provider_state();
        }
    }

    fn forget_provider_state(&mut self) {
        for message in &mut self.history {
            message.provider_state = None;
        }
    }

    fn note(&mut self, role: &str, content: impl Into<String>) {
        self.transcript
            .push(TranscriptMessage::new(role, content, &self.clock));
    }
}

impl SavedAs {
    fn of<M>(session: &Session<M>) -> SavedAs {
        SavedAs {
            name: session.name.clone(),
            created_at: session.created_at,
            requested_name: session.requested_name.clone(),
            remote_key: session.openclaw_session_key.clone(),
        }
    }
}

fn model_call<'a>(
    client: &'a Client,
    settings: &'a Settings,
    tools: &'a [ToolDef],
    session_key: &'a str,
) -> ModelCall<'a> {
    ModelCall {
        client,
        model: settings.model(),
        effort: settings.effort(),
        tools,
        session_key: Some(session_key),
    }
}

/// Neither text nor an image: nothing a model could answer.
fn is_blank(content: &Content) -> bool {
    content.text().trim().is_empty() && content.images().next().is_none()
}

/// Whether two spellings name one directory. Links are resolved where both
/// exist: 3.x recorded the directory as the shell spelled it.
fn same_directory(one: &str, other: &str) -> bool {
    let (one, other) = (Path::new(one), Path::new(other));
    one == other
        || matches!(
            (one.canonicalize(), other.canonicalize()),
            (Ok(one), Ok(other)) if one == other
        )
}

/// The history a transcript stands for: what the user and the assistant
/// said. A message of the user is left out when its turn ended in a
/// `system` mark before the assistant said anything: the engine took it out
/// of the history when that happened, and rebuilding it here would send it
/// a second time, next to the retry.
fn spoken(transcript: &[TranscriptMessage]) -> Vec<Message> {
    let mut history: Vec<Message> = Vec::new();
    // Where the latest message of the user is, until the assistant answers
    // it, and whether a mark has followed it. A mark alone does not settle
    // it: the line about a compaction stands between a message and its
    // answer.
    let mut unanswered: Option<usize> = None;
    let mut marked = false;
    for entry in transcript {
        if entry.content.trim().is_empty() {
            continue;
        }
        match entry.role.as_str() {
            "user" => {
                if let Some(at) = unanswered.filter(|_| marked) {
                    history.truncate(at);
                }
                unanswered = Some(history.len());
                marked = false;
                history.push(Message::user(entry.content.as_str()));
            }
            "assistant" => {
                unanswered = None;
                history.push(Message::assistant(entry.content.as_str()));
            }
            "system" => marked = true,
            _ => {}
        }
    }
    if let Some(at) = unanswered.filter(|_| marked) {
        history.truncate(at);
    }
    history
}

/// The tool layer, unless the service runs the tools itself.
fn local_tools<'a>(
    client: &Client,
    toolbox: &'a Option<Arc<dyn Toolbox>>,
) -> Option<&'a dyn Toolbox> {
    if client.runs_own_tools() {
        return None;
    }
    toolbox.as_deref()
}

/// What the transcript says after a turn that did not simply complete.
/// `named` says whether the conversation has a session name.
fn transcript_mark(end: &TurnEnd, named: bool) -> Option<String> {
    match end {
        TurnEnd::Complete => None,
        TurnEnd::Cancelled => Some("cancelled".to_owned()),
        TurnEnd::Failed(error) => Some(format!("failed: {error}")),
        TurnEnd::Stopped { reason, detail } => Some(
            Notice::Stopped {
                reason: *reason,
                detail: detail.clone(),
            }
            .to_string(),
        ),
        TurnEnd::RoundCap { rounds } => Some(Notice::RoundCap { rounds: *rounds }.to_string()),
        TurnEnd::StepLimit { steps } => Some(
            Notice::StepLimit {
                steps: *steps,
                resumable: named,
            }
            .to_string(),
        ),
        // Nothing was shown, so there is nothing to mark.
        TurnEnd::EmptyMessage => None,
    }
}

/// A name for the conversation on a service that keeps conversations: the
/// time in milliseconds, which the provider marks as this program's, as 3.x
/// named its gateway sessions. Never the same as `previous`.
fn fresh_key(clock: &Clock, previous: Option<&str>) -> String {
    let millis =
        Timestamp::from_unix_seconds(0).map_or(0, |epoch| clock.now().since(epoch).as_millis());
    let key = millis.to_string();
    if previous == Some(key.as_str()) {
        return (millis + 1).to_string();
    }
    key
}

/// Makes a stored history one a provider accepts.
///
/// 3.x stored an assistant turn that said nothing as `{"role":
/// "assistant"}`, and a session saved after a failure can hold tool calls
/// whose results never came. Servers reject both on replay. Empty assistant
/// messages are dropped, every call gets a result (an error where none was
/// recorded), in the order of the calls, and a result that answers no call
/// is dropped.
fn repair(history: &mut Vec<Message>) {
    let mut repaired = Vec::with_capacity(history.len());
    let mut stored = std::mem::take(history).into_iter().peekable();
    while let Some(message) = stored.next() {
        match message.role {
            MessageRole::Tool => {}
            MessageRole::Assistant if !message.tool_calls.is_empty() => {
                let calls = message.tool_calls.clone();
                repaired.push(message);
                let mut results = Vec::new();
                while let Some(result) = stored.next_if(|next| next.role == MessageRole::Tool) {
                    results.push(result);
                }
                for call in &calls {
                    let answer = results.iter().position(|result| {
                        result.tool_call_id.as_deref().unwrap_or_default() == call.id
                    });
                    repaired.push(match answer {
                        Some(position) => results.remove(position),
                        None => Message::tool_error(
                            call,
                            "Error: no result was recorded for this call.",
                        ),
                    });
                }
            }
            MessageRole::Assistant if message.text().trim().is_empty() => {}
            _ => repaired.push(message),
        }
    }
    *history = repaired;
}
