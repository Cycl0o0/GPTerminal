//! The conversation behind the screen: the engine, the job that has it
//! while a turn runs, and everything the state asks to have done.
//!
//! The engine can do one thing at a time and its turns take long, so a
//! turn runs as a task that owns the engine and hands it back when it ends.
//! Its events, the tools' questions and the results of side work all come
//! in through [`App::incoming`], one at a time and in order, and are applied
//! to the state by [`App::handle`]. No terminal is involved here: the loop
//! in `conversation.rs` adds keys and drawing, and tests drive an `App`
//! without either.

use std::collections::{HashMap, VecDeque};
use std::future;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt as _;
use gpterminal_agent::approval::Approval;
use gpterminal_agent::compact::{CompactError, Compaction};
use gpterminal_agent::engine::{Engine, Mode};
use gpterminal_agent::events::{Event, TurnReport};
use gpterminal_agent::mcp::ServerStatus;
use gpterminal_ai::assist::{self, Host};
use gpterminal_core::system::Clock;
use gpterminal_core::{Explain, Failure, SessionStore};
use gpterminal_ui::components::{ErrorBlock, Status};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use super::link::{Ask, Inbox};
use super::state::{Doing, Effect, Facts, Msg, State};
use super::transcript::{Answer, Entry, Paint};
use super::{Ending, Explainer, KeepUnnamed, Launch, menu};
use crate::slash::attachment::Attachment;
use crate::slash::{self, clipboard, history};

/// How long the model may take to explain a command: the limit of the
/// `risk` command, whose question this is.
const EXPLAIN_DEADLINE: Duration = Duration::from_secs(90);

/// The work that has the engine.
struct Job {
    handle: JoinHandle<Box<Returned>>,
    cancel: CancellationToken,
}

/// What a job hands back when it ends.
pub(crate) struct Returned {
    engine: Engine,
    finished: Finished,
}

/// Writes bytes to the terminal outside a frame.
pub(crate) type TerminalWriter = Box<dyn FnMut(&[u8]) -> io::Result<()> + Send>;

/// How a job ended.
pub(crate) enum Finished {
    Turn(TurnReport),
    Compaction(Result<Compaction, CompactError>),
}

/// How long side work is given to stop once the UI is leaving.
const SIDE_PATIENCE: Duration = Duration::from_secs(1);

/// What side work reports when it is done.
pub(crate) enum Report {
    Msg(Msg),
    /// No clipboard program took the text: ask the terminal.
    CopyThroughTerminal(String),
    /// The branch the project is on now.
    Branch(Option<String>),
    /// The file `/add` named was read, or why it could not be.
    Read {
        path: String,
        outcome: Result<Attachment, String>,
    },
    /// The provider's models, for the id `/model` was given, or why they
    /// could not be listed.
    Models {
        id: String,
        listed: Result<Vec<String>, String>,
    },
}

/// One thing that arrived from the conversation's side.
pub(crate) enum Incoming {
    Agent(Event),
    Ask(Ask),
    Notice(String),
    Report(Report),
    Job(Result<Box<Returned>, JoinError>),
}

pub(crate) struct App {
    pub(crate) state: State,
    /// `None` while a job has it.
    pub(super) engine: Option<Engine>,
    job: Option<Job>,
    inbox: Inbox,
    events: mpsc::UnboundedSender<Event>,
    events_inbox: mpsc::UnboundedReceiver<Event>,
    pub(super) reports: mpsc::UnboundedSender<Report>,
    reports_inbox: mpsc::UnboundedReceiver<Report>,
    /// Messages for the state that came out of performing an effect.
    queue: VecDeque<Msg>,
    /// Where the answer to each open request goes.
    replies: HashMap<u64, oneshot::Sender<Approval>>,
    /// Side work: git, the clipboard, path listings, explanations.
    pub(super) side: JoinSet<()>,
    pub(super) side_cancel: CancellationToken,
    pub(super) sessions: SessionStore,
    input_history: PathBuf,
    pub(super) mcp_servers: Box<dyn Fn() -> Vec<ServerStatus> + Send + Sync>,
    pub(super) work_dir: PathBuf,
    pub(super) clock: Clock,
    pub(super) explainer: Option<Arc<Explainer>>,
    keep_unnamed: Option<KeepUnnamed>,
    /// The message to send once the screen is up.
    first_message: Option<String>,
    terminal: TerminalWriter,
    pub(super) project: Option<String>,
    pub(super) branch: Option<String>,
    /// The name the conversation was last written under.
    pub(super) saved_as: Option<String>,
    /// The conversation differs from what is on disk.
    pub(super) unsaved: bool,
    /// Why the last attempt to save did not work.
    pub(super) save_failure: Option<Failure>,
    /// The conversation is started afresh once the running job has handed
    /// the engine back.
    new_conversation_pending: bool,
    /// Files `/add` is still reading.
    pub(super) reads_pending: usize,
    /// The message that was sent while they were read. It was typed after
    /// the command, so its turn starts when the files are in the
    /// conversation.
    pub(super) held_message: Option<String>,
    leaving: bool,
    /// The job's task ended without handing the engine back.
    lost: bool,
}

impl App {
    /// Sets the conversation up for a screen of `size`. `terminal` is where
    /// bytes for the terminal itself go.
    pub(crate) fn new(
        launch: Launch,
        size: (u16, u16),
        terminal: TerminalWriter,
    ) -> Result<App, Failure> {
        let Launch {
            engine,
            link,
            term,
            sessions,
            input_history,
            mcp_servers,
            opening_notice,
            first_message,
            work_dir,
            clock,
            stop: _,
            explainer,
            keep_unnamed,
        } = launch;
        let inbox = link.inbox().ok_or_else(|| {
            Failure::new("this conversation is already shown by another interface")
        })?;
        let mut caps = term.out().caps();
        caps.width = size.0;
        let paint = Paint {
            caps,
            mode: term.theme_mode(),
            tool_detail: false,
            thinking: false,
        };
        let project = matches!(engine.mode(), Mode::Code)
            .then(|| {
                work_dir
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .flatten();
        let (events, events_inbox) = mpsc::unbounded_channel();
        let (reports, reports_inbox) = mpsc::unbounded_channel();
        let now = Instant::now();
        let mut app = App {
            state: State::new(
                facts(&engine, project.clone(), None),
                paint,
                history::load(&input_history),
                explainer.is_some(),
                now,
            ),
            saved_as: None,
            engine: Some(engine),
            job: None,
            inbox,
            events,
            events_inbox,
            reports,
            reports_inbox,
            queue: VecDeque::new(),
            replies: HashMap::new(),
            side: JoinSet::new(),
            side_cancel: CancellationToken::new(),
            sessions,
            input_history,
            mcp_servers,
            work_dir,
            clock,
            explainer: explainer.map(Arc::new),
            keep_unnamed,
            first_message,
            terminal,
            project,
            branch: None,
            unsaved: false,
            save_failure: None,
            new_conversation_pending: false,
            reads_pending: 0,
            held_message: None,
            leaving: false,
            lost: false,
        };
        app.dispatch(Msg::Resize(size.0, size.1));
        app.open(opening_notice);
        app.refresh_branch();
        Ok(app)
    }

    /// Sends the message the UI was started with. For when the screen is
    /// up: from here on a turn may be running.
    pub(crate) fn begin(&mut self) {
        if let Some(message) = self.first_message.take() {
            self.dispatch(Msg::Submit(message));
        }
    }

    /// Shows what the conversation holds when the UI starts: what a resumed
    /// session said so far, and the notes that go above the first prompt.
    fn open(&mut self, opening_notice: Option<String>) {
        let Some(engine) = &self.engine else {
            return;
        };
        let mut entries: Vec<Entry> = engine
            .transcript()
            .iter()
            .map(|message| match message.role.as_str() {
                "user" => Entry::User(message.content.clone()),
                "assistant" => Entry::Answer(Answer::finished(message.content.clone())),
                _ => Entry::Status(Status::info(message.content.clone())),
            })
            .collect();
        if let Some(notice) = opening_notice {
            entries.push(Entry::Status(Status::info(notice)));
        }
        if engine.runs_own_tools() {
            entries.push(Entry::Status(Status::caution(slash::REMOTE_AGENT)));
        }
        if !entries.is_empty() {
            self.dispatch(Msg::Earlier(entries));
        }
    }

    /// The user asked to leave; a running job is being stopped first.
    pub(crate) fn is_leaving(&self) -> bool {
        self.leaving
    }

    /// Nothing is running any more and the UI can end.
    pub(crate) fn has_left(&self) -> bool {
        self.leaving && self.job.is_none()
    }

    /// The next thing the conversation's side has to say. It only waits,
    /// so dropping it loses nothing.
    pub(crate) async fn incoming(&mut self) -> Incoming {
        let job = async {
            match &mut self.job {
                Some(job) => (&mut job.handle).await,
                None => future::pending().await,
            }
        };
        // In this order a job is seen as ended only after everything it
        // sent has been taken: its events and withdrawn questions are in
        // their channels before its task returns.
        tokio::select! {
            biased;
            Some(event) = self.events_inbox.recv() => Incoming::Agent(event),
            Some(ask) = self.inbox.asks.recv() => Incoming::Ask(ask),
            Some(report) = self.reports_inbox.recv() => Incoming::Report(report),
            Some(notice) = self.inbox.notices.recv() => Incoming::Notice(notice),
            joined = job => Incoming::Job(joined),
        }
    }

    pub(crate) fn handle(&mut self, incoming: Incoming) {
        // Side work that has reported is done; forget its task.
        while self.side.try_join_next().is_some() {}
        match incoming {
            Incoming::Agent(event) => self.dispatch(Msg::Agent(event)),
            Incoming::Ask(Ask::Request { id, request, reply }) => {
                self.replies.insert(id, reply);
                self.dispatch(Msg::Asked { id, request });
            }
            Incoming::Ask(Ask::Withdrawn { id }) => {
                self.replies.remove(&id);
                self.dispatch(Msg::Withdrawn { id });
            }
            Incoming::Notice(text) => self.dispatch(Msg::Notice(text)),
            Incoming::Report(Report::Msg(msg)) => self.dispatch(msg),
            Incoming::Report(Report::CopyThroughTerminal(text)) => {
                let sent = (self.terminal)(&clipboard::osc52(&text));
                let status = match sent {
                    Ok(()) => clipboard::asked_the_terminal(&text),
                    Err(error) => Status::failure(format!("could not copy the answer: {error}")),
                };
                self.dispatch(Msg::Show(vec![Entry::Status(status)]));
            }
            Incoming::Report(Report::Branch(branch)) => {
                self.branch = branch;
                let facts = self.facts();
                self.dispatch(Msg::Facts(facts));
            }
            Incoming::Report(Report::Read { path, outcome }) => {
                self.attach(&path, outcome);
                self.reads_pending = self.reads_pending.saturating_sub(1);
                if self.reads_pending == 0
                    && let Some(message) = self.held_message.take()
                {
                    self.start_turn(message);
                }
                self.drain();
            }
            Incoming::Report(Report::Models { id, listed }) => {
                self.model_listed(&id, listed);
                self.drain();
            }
            Incoming::Job(joined) => self.job_ended(joined),
        }
    }

    /// Applies `first` and what else is ready, `limit` things at most.
    /// Pieces of one tool's output that arrived together are applied as
    /// one, so the transcript is laid out once for a burst of them and not
    /// once for each: a command that floods the screen must not keep the
    /// keyboard waiting.
    pub(crate) fn handle_burst(&mut self, first: Incoming, limit: usize) {
        let mut held = first;
        for _ in 0..limit {
            // The handle of a job that has ended is spent; nothing more
            // can be looked for until its end has been dealt with.
            if matches!(held, Incoming::Job(_)) {
                break;
            }
            let Some(next) = self.incoming().now_or_never() else {
                break;
            };
            if let Some(next) = joined(&mut held, next) {
                self.handle(std::mem::replace(&mut held, next));
            }
        }
        self.handle(held);
    }

    /// Applies `msg` to the state and carries out what that asks for.
    pub(crate) fn dispatch(&mut self, msg: Msg) {
        self.dispatch_at(msg, Instant::now());
    }

    /// [`dispatch`](Self::dispatch) for a message that arrived at `now`.
    pub(crate) fn dispatch_at(&mut self, msg: Msg, now: Instant) {
        for effect in self.state.update(msg, now) {
            self.perform(effect);
        }
        self.drain();
    }

    /// Queues a message for the state from inside an effect.
    pub(super) fn tell(&mut self, msg: Msg) {
        self.queue.push_back(msg);
    }

    pub(super) fn show(&mut self, entry: Entry) {
        self.tell(Msg::Show(vec![entry]));
    }

    pub(super) fn show_failure(&mut self, error: &(impl Explain + ?Sized)) {
        let mut block = ErrorBlock::new(error.to_string());
        if let Some(hint) = error.hint() {
            block = block.hint(hint);
        }
        self.show(Entry::Failure(block));
    }

    fn perform(&mut self, effect: Effect) {
        match effect {
            Effect::Send(message) if self.reads_pending > 0 => self.held_message = Some(message),
            Effect::Send(message) => self.start_turn(message),
            Effect::Cancel => match &self.job {
                Some(job) => job.cancel.cancel(),
                None => {
                    if self.give_up_held_message() {
                        self.show(Entry::Status(Status::info(
                            "cancelled; the message was not sent",
                        )));
                    }
                }
            },
            Effect::Answer { id, approval } => {
                if let Some(reply) = self.replies.remove(&id) {
                    // The tool may have stopped waiting meanwhile.
                    let _ = reply.send(approval);
                }
            }
            Effect::Run(command) => self.run_command(command),
            Effect::Save => self.save(None),
            Effect::NewConversation => self.new_conversation(),
            Effect::Explain { id, command } => self.explain(id, command),
            Effect::ListPaths(partial) => {
                let root = self.work_dir.clone();
                let reports = self.reports.clone();
                self.side.spawn_blocking(move || {
                    let matches = menu::matching_paths(&root, &partial);
                    let _ = reports.send(Report::Msg(Msg::Paths { partial, matches }));
                });
            }
            Effect::Remember => {
                if let Err(error) = history::store(&self.input_history, self.state.editor.history())
                {
                    self.tell(Msg::Flash(format!(
                        "the input history could not be written: {error}"
                    )));
                }
            }
            Effect::Quit => self.leave(),
        }
    }

    /// Ends the UI once the running job has stopped.
    pub(crate) fn leave(&mut self) {
        self.leaving = true;
        if let Some(job) = &self.job {
            job.cancel.cancel();
            self.dispatch(Msg::Leaving);
        }
    }

    /// Drops the message that waits for a file to be read, and says that
    /// the conversation can be used again: its turn never began. Returns
    /// whether there was one.
    fn give_up_held_message(&mut self) -> bool {
        let held = self.held_message.take().is_some();
        if held {
            let facts = self.facts();
            self.tell(Msg::Idle(facts));
        }
        held
    }

    fn start_turn(&mut self, message: String) {
        let Some(mut engine) = self.engine.take() else {
            self.tell(Msg::Flash("a turn is running: esc cancels it".to_owned()));
            return;
        };
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let events = self.events.clone();
        let handle = tokio::spawn(async move {
            let sink = move |event: Event| {
                let _ = events.send(event);
            };
            let report = engine.send(message, &sink, &token).await;
            Box::new(Returned {
                engine,
                finished: Finished::Turn(report),
            })
        });
        self.job = Some(Job { handle, cancel });
    }

    /// Starts the job that replaces the conversation by its summary.
    pub(super) fn start_compaction(&mut self) {
        let Some(mut engine) = self.engine.take() else {
            return;
        };
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let events = self.events.clone();
        let handle = tokio::spawn(async move {
            let sink = move |event: Event| {
                let _ = events.send(event);
            };
            let result = engine.compact(&sink, &token).await;
            Box::new(Returned {
                engine,
                finished: Finished::Compaction(result),
            })
        });
        self.job = Some(Job { handle, cancel });
        self.tell(Msg::Started(Doing::Compacting));
    }

    fn job_ended(&mut self, joined: Result<Box<Returned>, JoinError>) {
        self.job = None;
        let Ok(returned) = joined else {
            self.lost = true;
            self.leaving = true;
            return;
        };
        let Returned { engine, finished } = *returned;
        self.engine = Some(engine);
        match finished {
            Finished::Turn(report) => {
                if report.stored {
                    self.unsaved = true;
                    self.keep_session();
                }
            }
            Finished::Compaction(Ok(compaction)) => {
                self.unsaved = true;
                self.show(Entry::Status(slash::compacted(compaction.replaced)));
                self.keep_session();
            }
            Finished::Compaction(Err(error)) if error.is_cancelled() => {
                self.show(Entry::Status(slash::compaction_cancelled()));
            }
            Finished::Compaction(Err(error)) => self.show_failure(&error),
        }
        let facts = self.facts();
        self.tell(Msg::Idle(facts));
        self.drain();
        if std::mem::take(&mut self.new_conversation_pending) {
            self.new_conversation();
            self.drain();
        }
        self.refresh_branch();
    }

    /// Applies what is queued for the state, and what that queues in turn.
    fn drain(&mut self) {
        while let Some(msg) = self.queue.pop_front() {
            for effect in self.state.update(msg, Instant::now()) {
                self.perform(effect);
            }
        }
    }

    /// The header's facts as the engine has them now.
    pub(super) fn facts(&self) -> Facts {
        match &self.engine {
            Some(engine) => facts(engine, self.project.clone(), self.branch.clone()),
            // A job has the engine; what the state last heard still holds.
            None => Facts {
                branch: self.branch.clone(),
                ..self.state.facts.clone()
            },
        }
    }

    /// Writes the conversation after a change, as 3.x did after every
    /// answer: a named one to its session, one without a name through the
    /// command that keeps it, if it does.
    fn keep_session(&mut self) {
        let Some(engine) = &mut self.engine else {
            return;
        };
        let name = engine.session_name().map(str::to_owned);
        let kept = match (&name, &mut self.keep_unnamed) {
            (Some(_), _) => engine.save(&self.sessions).map_err(Failure::from),
            (None, Some(keep)) => keep(engine),
            (None, None) => return,
        };
        match kept {
            Ok(()) => {
                self.saved_as = name;
                self.unsaved = false;
                self.save_failure = None;
            }
            Err(failure) => {
                // Said once; the same failure after every turn would bury
                // the conversation.
                if self.save_failure.is_none() {
                    let what = match name {
                        Some(_) => "session",
                        None => "conversation",
                    };
                    let mut block = ErrorBlock::new(format!(
                        "the {what} could not be saved: {}",
                        failure.message()
                    ));
                    if let Some(hint) = failure.hint() {
                        block = block.hint(hint.to_owned());
                    }
                    self.show(Entry::Failure(block));
                }
                self.save_failure = Some(failure);
            }
        }
    }

    /// Starts the conversation afresh, once the running job has stopped.
    fn new_conversation(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.cancel();
            self.new_conversation_pending = true;
            return;
        }
        self.give_up_held_message();
        self.start_afresh("new conversation");
    }

    /// Empties the conversation, on screen and where it is kept: 3.x wrote
    /// the new, empty one at once too.
    pub(super) fn start_afresh(&mut self, said: &str) {
        let Some(engine) = &mut self.engine else {
            return;
        };
        engine.clear();
        self.unsaved = true;
        let facts = self.facts();
        self.tell(Msg::Cleared);
        self.tell(Msg::Facts(facts));
        self.show(Entry::Status(Status::info(said.to_owned())));
        self.keep_session();
    }

    fn explain(&mut self, id: u64, command: String) {
        let Some(explainer) = self.explainer.clone() else {
            return;
        };
        let reports = self.reports.clone();
        let cancel = self.side_cancel.child_token();
        self.side.spawn(async move {
            let client = explainer.client.clone().with_deadline(EXPLAIN_DEADLINE);
            let host = Host {
                system: &explainer.system,
                interpreter: &explainer.interpreter,
            };
            let outcome = assist::assess(&client, &host, &command, &cancel)
                .await
                .map_err(|error| error.to_string());
            let _ = reports.send(Report::Msg(Msg::Explained { id, outcome }));
        });
    }

    /// Winds the conversation down and hands it back: the session is
    /// written when it has a name and changed, and side work is stopped.
    pub(crate) async fn finish(mut self, stopped_by_signal: bool) -> Result<Ending, Failure> {
        self.side_cancel.cancel();
        let side_ends = async { while self.side.join_next().await.is_some() {} };
        if tokio::time::timeout(SIDE_PATIENCE, side_ends)
            .await
            .is_err()
        {
            // Git and the clipboard programs stop when told to. A file read
            // or a directory listing on a mount that no longer answers
            // cannot be stopped: it is no longer waited for, and its result
            // goes nowhere.
            self.side.abort_all();
        }
        if self.lost {
            return Err(Failure::new(
                "the conversation stopped unexpectedly and could not be saved",
            ));
        }
        if self.unsaved {
            self.keep_session();
        }
        let Some(engine) = self.engine else {
            return Err(Failure::new(
                "the running turn did not stop; the conversation could not be saved",
            ));
        };
        Ok(Ending {
            engine,
            saved_as: self.saved_as,
            stopped_by_signal,
            unsaved: self.save_failure,
        })
    }

    /// Stops waiting for a job that does not end: its task is abandoned
    /// and the engine with it.
    pub(crate) fn abandon_job(&mut self) {
        if let Some(job) = self.job.take() {
            job.handle.abort();
        }
    }
}

/// Adds `next` to `held` when both are output of the same tool call, and
/// gives it back when they are not.
fn joined(held: &mut Incoming, next: Incoming) -> Option<Incoming> {
    match (held, next) {
        (
            Incoming::Agent(Event::ToolOutput { id, chunk }),
            Incoming::Agent(Event::ToolOutput {
                id: next_id,
                chunk: more,
            }),
        ) if *id == next_id => {
            chunk.push_str(&more);
            None
        }
        (_, next) => Some(next),
    }
}

fn facts(engine: &Engine, project: Option<String>, branch: Option<String>) -> Facts {
    let settings = engine.settings();
    Facts {
        mode: engine.mode().as_str(),
        project,
        branch,
        session: engine.session_name().map(str::to_owned),
        model: settings.model().to_owned(),
        effort: settings.effort(),
        approval: settings.approval_mode(),
        totals: engine.usage(),
        context: engine.context(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(id: &str, chunk: &str) -> Incoming {
        Incoming::Agent(Event::ToolOutput {
            id: id.to_owned(),
            chunk: chunk.to_owned(),
        })
    }

    #[test]
    fn pieces_of_one_calls_output_become_one_and_nothing_else_does() {
        let mut held = output("a", "one\n");
        assert!(joined(&mut held, output("a", "two\n")).is_none());
        assert!(matches!(
            &held,
            Incoming::Agent(Event::ToolOutput { id, chunk }) if id == "a" && chunk == "one\ntwo\n"
        ));

        // Another call's output, and anything that is not output, stay
        // apart and in their order.
        assert!(matches!(
            joined(&mut held, output("b", "three\n")),
            Some(Incoming::Agent(Event::ToolOutput { id, .. })) if id == "b"
        ));
        assert!(matches!(
            joined(&mut held, Incoming::Notice("a note".to_owned())),
            Some(Incoming::Notice(_))
        ));
        let mut note = Incoming::Notice("a note".to_owned());
        assert!(joined(&mut note, output("a", "four\n")).is_some());
        assert!(matches!(
            &held,
            Incoming::Agent(Event::ToolOutput { chunk, .. }) if chunk == "one\ntwo\n"
        ));
    }
}
