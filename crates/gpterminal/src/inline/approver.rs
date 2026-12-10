//! The approver that asks on the terminal.
//!
//! A request is shown as its card and asked about with the one choice
//! prompt. Whatever is not a clear yes is no: a key that is not offered,
//! Esc, a terminal that hangs up, no terminal at all. A no declines the one
//! request; `q` and Ctrl-C end the turn as well. The local policy's verdict
//! stands on the card from the start; a model is asked about a command
//! only when the user presses `?`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use gpterminal_agent::approval::{Action, Approval, ApprovalRequest, Approver, Gate, gate};
use gpterminal_ai::assist::{self, Host};
use gpterminal_core::settings::ApprovalMode;
use gpterminal_exec::Verdict;
use gpterminal_ui::components::{Answer, Choice, ChoicePrompt, Dismissed, Reason, Spinner, Status};
use gpterminal_ui::layout::{self, Breaks};
use gpterminal_ui::style::Role;
use ratatui::text::Span;
use tokio_util::sync::CancellationToken;

use super::request::{self, Canvas};
use super::{Shared, Stop, Unattended, lock};

/// How often a prompt that has to go is told so until it has gone. Once is
/// not enough: a prompt forgets what it was told before it opened.
const WITHDRAW_EVERY: Duration = Duration::from_millis(20);

/// The columns a record of an answer stands in from the left edge, which
/// the rows it continues on keep.
const RECORD_INDENT: usize = 2;

pub(super) struct TerminalApprover {
    shared: Arc<Shared>,
}

impl TerminalApprover {
    pub(super) fn new(shared: Arc<Shared>) -> TerminalApprover {
        TerminalApprover { shared }
    }
}

#[async_trait]
impl Approver for TerminalApprover {
    async fn approve(&self, request: &ApprovalRequest, cancel: &CancellationToken) -> Approval {
        let shared = &self.shared;
        // The spinner of the call that asks would count the time the user
        // takes to answer.
        let waiting = lock(&shared.stage).settle();
        let answering = Answering {
            shared,
            since: Instant::now(),
        };
        let approval = decide(shared, request, cancel).await;
        drop(answering);
        if let Some(label) = waiting {
            lock(&shared.stage).wait(&shared.term, label);
        }
        approval
    }
}

/// Counts the time a request waits for its answer as the user's, also when
/// the wait ends with the turn being cancelled and this future dropped.
struct Answering<'a> {
    shared: &'a Shared,
    since: Instant,
}

impl Drop for Answering<'_> {
    fn drop(&mut self) {
        if let Some(running) = lock(&self.shared.turn).as_mut() {
            running.answering += self.since.elapsed();
        }
    }
}

/// A command the policy denies runs in no approval mode. The tool layer
/// does not ask about one; should a request for one arrive all the same,
/// no key and no `--yes` makes the answer a yes.
fn is_refused_in_every_mode(request: &ApprovalRequest) -> bool {
    match request {
        ApprovalRequest::Command(request) => {
            gate(ApprovalMode::Yolo, Action::command(&request.verdict)) == Gate::Refuse
        }
        ApprovalRequest::Code(request) => request.policy.as_ref().is_some_and(Verdict::is_denied),
        ApprovalRequest::FileWrite(_)
        | ApprovalRequest::Mcp(_)
        | ApprovalRequest::Memory(_)
        | ApprovalRequest::PrivateFetch(_) => false,
    }
}

async fn decide(
    shared: &Arc<Shared>,
    request: &ApprovalRequest,
    cancel: &CancellationToken,
) -> Approval {
    let err = shared.term.err();
    let canvas = Canvas {
        look: err.look(),
        caps: err.caps(),
        mode: shared.term.theme_mode(),
    };
    let look = &canvas.look;
    let mut card = request::card(request, &canvas);
    lock(&shared.stage).begin_card(&shared.term);
    // A card that cannot be written leaves a question nobody can see, and
    // that is answered no.
    let _ = err.text(std::mem::take(&mut card.lines));

    if is_refused_in_every_mode(request) {
        let _ = err.show(&Status::caution("not asked: the policy blocks this"));
        return Approval::No;
    }
    let always = request.always();
    if shared.approvals.yes {
        let yes = Answer {
            choice: Choice::Yes,
            reason: Reason::Pressed,
        };
        let mut record = ChoicePrompt::new(card.question).record(&yes, look);
        record
            .spans
            .push(Span::styled(" (`--yes`)", look.style(Role::Dim)));
        let _ = err.text(layout::wrap_line(
            &record,
            look.width(),
            RECORD_INDENT,
            Breaks::Words,
        ));
        return Approval::Yes;
    }

    let explainer = lock(&shared.explainer).clone();
    let mut explainable = card.command.take().zip(explainer);
    loop {
        // An explanation can take long enough for the turn to be cancelled
        // meanwhile, and nobody is asked on behalf of a turn that is over.
        if cancel.is_cancelled() {
            return Approval::No;
        }
        // "No" skips this one request and the model carries on; the way
        // out of the whole turn is offered beside it.
        let mut prompt =
            ChoicePrompt::new(card.question.clone()).option_labelled(Choice::Quit, "stop");
        if card.enter_approves {
            prompt = prompt.default_yes();
        }
        if let Some(scope) = &always {
            prompt =
                prompt.option_labelled(Choice::Always, format!("always: {}", scope.describe()));
        }
        if !card.rest.is_empty() {
            prompt = prompt.option_labelled(Choice::Diff, "whole diff");
        }
        if explainable.is_some() {
            prompt = prompt.option(Choice::Explain);
        }
        let answer = ask(shared, prompt).await;
        match answer.choice {
            Choice::Yes => return Approval::Yes,
            Choice::Always => return Approval::Always,
            Choice::Diff => {
                let _ = err.text(std::mem::take(&mut card.rest));
            }
            Choice::Explain => {
                if let Some((command, explainer)) = explainable.take() {
                    explain(shared, &command, &explainer, cancel).await;
                }
            }
            Choice::No | Choice::Edit | Choice::Quit => {
                declined(shared, &answer);
                return Approval::No;
            }
        }
    }
}

/// What a no means beyond this one request.
fn declined(shared: &Shared, answer: &Answer) {
    if answer.is_interrupt() {
        // Ctrl-C at a prompt is a key, not a signal: nothing else would
        // end the turn the user wants out of.
        shared.stop_turn(Stop::Interrupt);
    } else if answer.choice == Choice::Quit {
        shared.stop_turn(Stop::Quit);
    } else if answer.reason == Reason::Dismissed(Dismissed::NoTerminal) {
        shared.unanswered.fetch_add(1, Ordering::SeqCst);
        if shared.approvals.unattended == Unattended::EndTurn {
            shared.stop_turn(Stop::NobodyToAsk);
        }
    }
}

/// Has the model say what `command` does and prints that under the card.
async fn explain(
    shared: &Shared,
    command: &str,
    explainer: &super::Explainer,
    cancel: &CancellationToken,
) {
    let err = shared.term.err();
    let spinner = Spinner::start(
        &shared.term,
        format!("asking {} about the command", explainer.model),
    );
    let host = Host {
        system: &explainer.system,
        interpreter: &explainer.interpreter,
    };
    let assessed = assist::assess(&explainer.client, &host, command, cancel).await;
    drop(spinner);
    match assessed {
        Ok(assessment) => {
            let _ = err.text(request::advisory(command, &assessment, &err.look()));
        }
        // The turn is ending; the prompt that would follow is not asked.
        Err(_) if cancel.is_cancelled() => {}
        // Without its hint: that names what to change about a command
        // line, and here there is a question to answer.
        Err(error) => {
            let said = format!("no explanation: {error}");
            let _ = err.show(&Status::caution(shared.redactor.redact(&said)));
        }
    }
}

/// Whether the thread of a prompt has ended, and whether it should.
#[derive(Default)]
struct Asking {
    withdrawn: AtomicBool,
    over: Mutex<bool>,
    ended: Condvar,
}

/// Marks the prompt's thread as ended when it ends, or when it never ran.
struct Ending(Arc<Asking>);

impl Drop for Ending {
    fn drop(&mut self) {
        *lock(&self.0.over) = true;
        self.0.ended.notify_all();
    }
}

/// Takes the prompt down when the question is no longer asked: the tool
/// layer drops the approver's future the moment its turn is cancelled.
struct Withdraw<'a> {
    asking: Arc<Asking>,
    shared: &'a Shared,
}

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        self.asking.withdrawn.store(true, Ordering::SeqCst);
        let mut over = lock(&self.asking.over);
        while !*over {
            self.shared.term.interrupt();
            (over, _) = self
                .asking
                .ended
                .wait_timeout(over, WITHDRAW_EVERY)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Asks on a thread of its own, since a prompt blocks until a key comes,
/// with the keys taken from the listener for as long as it is open.
async fn ask(shared: &Arc<Shared>, prompt: ChoicePrompt) -> Answer {
    let asking = Arc::new(Asking::default());
    let _withdraw = Withdraw {
        asking: Arc::clone(&asking),
        shared,
    };
    let ending = Ending(Arc::clone(&asking));
    let on_thread = Arc::clone(shared);
    let answered = tokio::task::spawn_blocking(move || {
        let _ending = ending;
        let _keys = on_thread.keyboard.prompt();
        if asking.withdrawn.load(Ordering::SeqCst) {
            Answer::no(Reason::Dismissed(Dismissed::Interrupted))
        } else {
            prompt.ask(&on_thread.term)
        }
    })
    .await;
    // A prompt that panicked gave no answer.
    answered.unwrap_or(Answer::no(Reason::Dismissed(Dismissed::EndOfInput)))
}
