//! An agent run: one objective pursued over a conversation until the model
//! answers without calling a tool, within a limit of model calls.

use std::sync::{Mutex, PoisonError};

use gpterminal_ai::{Message, MessageRole};
use gpterminal_core::session::{AgentRun, PlanStep, Session, SessionData, SessionStore};
use gpterminal_core::settings::ApprovalMode;
use tokio_util::sync::CancellationToken;

use super::{Engine, Mode, ResumeError, SaveError, SavedAs, Setup, same_directory};
use crate::events::{Event, EventSink, TurnReport};
use crate::prompts::{self, DONE_MARKER};
use crate::runner::{self, CallLimit};

/// Model calls one run may make when the caller names no limit.
pub const DEFAULT_MAX_STEPS: u32 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentOptions {
    /// Model calls one call of [`Agent::run`] may make; zero means
    /// [`DEFAULT_MAX_STEPS`].
    pub max_steps: u32,
    /// Whether the user gave `--yes`. The run only records it: approvals
    /// are the business of the approver the tool layer asks.
    pub auto_approve: bool,
}

pub struct Agent {
    engine: Engine,
    objective: String,
    /// The directory the run works in. A resumed run stays in the one it
    /// was started in.
    cwd: String,
    auto_approve: bool,
    completed: bool,
    summary: String,
    /// Model calls made while carrying out the objective, over every run
    /// of this session.
    step_count: u32,
    plan: Vec<PlanStep>,
    plan_approved: bool,
    max_steps: u32,
    /// The plan was approved and the model has not been told yet: no
    /// message saying so has stayed in the history.
    go_ahead: bool,
}

impl Agent {
    /// A run that has not made a call yet.
    pub fn start(objective: &str, options: AgentOptions, setup: Setup) -> Agent {
        let cwd = setup.system.work_dir.clone();
        Agent {
            engine: Engine::new(Mode::Agent, setup),
            objective: objective.trim().to_owned(),
            cwd,
            auto_approve: options.auto_approve,
            completed: false,
            summary: String::new(),
            step_count: 0,
            plan: Vec::new(),
            plan_approved: false,
            max_steps: effective(options.max_steps),
            go_ahead: false,
        }
    }

    /// Takes up a saved run, written by this version or by 3.x, with a
    /// fresh allowance of `max_steps` model calls.
    ///
    /// A run belongs to the directory it was started in: its history names
    /// files relative to it and its tools were confined to it. `setup` must
    /// be for that directory, or the run is refused. A caller that wants to
    /// resume from elsewhere reads the directory from the session and
    /// builds the setup for it, tool layer included. A session without a
    /// recorded directory runs in the directory of `setup`.
    pub fn resume(
        session: Session<Message>,
        max_steps: u32,
        setup: Setup,
    ) -> Result<Agent, ResumeError> {
        let kind = session.kind();
        let saved = SavedAs::of(&session);
        let SessionData::Agent(run) = session.data else {
            return Err(ResumeError::WrongKind {
                name: session.name,
                kind,
                wanted: "an agent run",
            });
        };
        let cwd = setup.system.work_dir.clone();
        if !run.cwd.trim().is_empty() && !same_directory(&run.cwd, &cwd) {
            return Err(ResumeError::WrongDirectory {
                name: session.name,
                saved: run.cwd,
                current: cwd,
            });
        }
        let go_ahead = run.plan_approved && awaits_go_ahead(&run.messages, &run.objective);
        let mut engine = Engine::bare(Mode::Agent, setup);
        engine.restore(run.messages, saved);
        Ok(Agent {
            engine,
            objective: run.objective,
            cwd,
            auto_approve: run.auto_approve,
            completed: run.completed,
            summary: run.summary,
            step_count: run.step_count,
            plan: run.plan,
            plan_approved: run.plan_approved,
            max_steps: effective(max_steps),
            go_ahead,
        })
    }

    /// The conversation the run happens in.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// For what a front end changes on the conversation itself: its session
    /// name, the model, the approval mode. Steps are counted by
    /// [`Agent::run`] only.
    pub fn engine_mut(&mut self) -> &mut Engine {
        &mut self.engine
    }

    pub fn objective(&self) -> &str {
        &self.objective
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    pub fn auto_approve(&self) -> bool {
        self.auto_approve
    }

    /// True once the model has ended a run on its own account.
    #[cfg(test)]
    pub fn is_completed(&self) -> bool {
        self.completed
    }

    /// The model's closing words of a completed run.
    pub fn summary(&self) -> &str {
        &self.summary
    }

    pub fn step_count(&self) -> u32 {
        self.step_count
    }

    pub fn max_steps(&self) -> u32 {
        self.max_steps
    }

    /// The plan the model made in the plan phase; empty without one. Its
    /// steps are not tracked one by one, so they stay pending.
    pub fn plan(&self) -> &[PlanStep] {
        &self.plan
    }

    pub fn plan_approved(&self) -> bool {
        self.plan_approved
    }

    /// The plan phase: the model works out a plan for the objective in
    /// plan mode, where it can look but cannot change anything, whatever
    /// approval mode the run itself uses. The answer is the plan to show
    /// the user; nothing of it is carried out before
    /// [`Agent::approve_plan`] and [`Agent::run`].
    ///
    /// The phase has its own tool list and system prompt, as every change
    /// of approval mode does ([`Engine::set_approval_mode`]): what the
    /// model found out stays in the conversation, its reasoning state from
    /// the phase does not.
    pub async fn make_plan(
        &mut self,
        events: &dyn EventSink,
        cancel: &CancellationToken,
    ) -> TurnReport {
        let configured = self.engine.settings.approval_mode();
        self.engine.set_approval_mode(ApprovalMode::Plan);
        let request = Message::user(prompts::plan_request(&self.objective));
        let limit = CallLimit::Rounds(runner::round_cap(&self.engine.settings));
        let report = self.engine.turn(Some(request), limit, events, cancel).await;
        self.engine.set_approval_mode(configured);
        if report.end.is_complete() {
            self.plan = prompts::parse_plan(&report.text);
            self.plan_approved = false;
        }
        report
    }

    /// Records the user's approval of the plan. The next [`Agent::run`]
    /// tells the model to carry it out.
    pub fn approve_plan(&mut self) {
        self.plan_approved = true;
        self.go_ahead = true;
    }

    /// Works on the objective until the model answers without calling a
    /// tool, which completes the run, or until the step limit, a failure
    /// or a cancellation stops it. A run that stopped can be run again; it
    /// goes on from what it has done.
    ///
    /// As with [`Engine::send`], stop a run with `cancel`, not by dropping
    /// this future.
    pub async fn run(&mut self, events: &dyn EventSink, cancel: &CancellationToken) -> TurnReport {
        let last = self.engine.history.last().map(|message| message.role);
        let approving = self.go_ahead;
        let next = if approving {
            Some(prompts::PLAN_APPROVED)
        } else {
            match last {
                None | Some(MessageRole::System) => Some(self.objective.as_str()),
                // A session of 3.x ends with its own request to continue.
                Some(MessageRole::User) => None,
                Some(MessageRole::Assistant | MessageRole::Tool) => Some(prompts::CONTINUE_RUN),
            }
        };
        let shown = WithoutMarker {
            events,
            held: Mutex::new(String::new()),
        };
        let limit = CallLimit::Steps {
            calls: self.max_steps,
            resumable: self.engine.session_name().is_some(),
        };
        let mut report = self
            .engine
            .turn(next.map(Message::user), limit, &shown, cancel)
            .await;
        // A turn that stored nothing took the approval out of the history
        // again, so the next run has to say it once more.
        if approving && report.stored {
            self.go_ahead = false;
        }
        self.step_count = self.step_count.saturating_add(report.rounds);
        if report.end.is_complete() {
            self.completed = true;
            self.summary = prompts::summary_of(&report.text);
        }
        report.text = prompts::without_marker(&report.text);
        report
    }

    /// Writes the run to its session file.
    pub fn save(&mut self, store: &SessionStore) -> Result<(), SaveError> {
        let run = AgentRun {
            objective: self.objective.clone(),
            messages: self.engine.history.iter().collect(),
            cwd: self.cwd.clone(),
            auto_approve: self.auto_approve,
            completed: self.completed,
            summary: self.summary.clone(),
            step_count: self.step_count,
            plan: self.plan.clone(),
            plan_approved: self.plan_approved,
        };
        let saved = self.engine.write(store, SessionData::Agent(run))?;
        self.engine.saved = Some(saved);
        Ok(())
    }
}

fn effective(max_steps: u32) -> u32 {
    match max_steps {
        0 => DEFAULT_MAX_STEPS,
        steps => steps,
    }
}

/// Whether a saved run with an approved plan was never told to carry it
/// out: nothing has been said to the model since it was asked for the plan.
/// Once the run has begun, or a summary has replaced the conversation, the
/// request for the plan is no longer the latest message of the user.
fn awaits_go_ahead(history: &[Message], objective: &str) -> bool {
    history
        .iter()
        .rev()
        .find(|message| message.role == MessageRole::User)
        .is_some_and(|message| message.text() == prompts::plan_request(objective))
}

/// Passes events on with the 3.x completion marker taken out of the text.
/// Text arrives in pieces, so the end of a piece that could be the start of
/// the marker is held back until the next piece settles it.
struct WithoutMarker<'a> {
    events: &'a dyn EventSink,
    held: Mutex<String>,
}

impl EventSink for WithoutMarker<'_> {
    fn emit(&self, event: Event) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        match event {
            Event::Text { delta } => {
                held.push_str(&delta);
                if held.contains(DONE_MARKER) {
                    *held = held.replace(DONE_MARKER, "");
                }
                let keep = (1..DONE_MARKER.len())
                    .rev()
                    .find(|&length| held.ends_with(&DONE_MARKER[..length]))
                    .unwrap_or(0);
                let settled = held.len() - keep;
                let ready: String = held.drain(..settled).collect();
                drop(held);
                if !ready.is_empty() {
                    self.events.emit(Event::Text { delta: ready });
                }
            }
            // What was held back was not a marker after all once something
            // other than text follows it.
            event @ (Event::ToolStarted { .. } | Event::Finished { .. }) => {
                let rest = std::mem::take(&mut *held);
                drop(held);
                if !rest.is_empty() {
                    self.events.emit(Event::Text { delta: rest });
                }
                self.events.emit(event);
            }
            event => {
                drop(held);
                self.events.emit(event);
            }
        }
    }
}
