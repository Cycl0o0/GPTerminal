//! The slash commands, carried out against the conversation.
//!
//! The catalog and the reading of a line are the agent crate's, what each
//! command does is [`crate::slash`]'s; this is when it runs here and where
//! its outcome is shown.

use gpterminal_agent::slash::Command;
use gpterminal_ui::components::{ErrorBlock, KeyValues, Status};

use super::runtime::{App, Report};
use super::state::Msg;
use super::transcript::Entry;
use crate::slash::attachment::{self, Attachment};
use crate::slash::{self, Immediate, Refused, Shown, clipboard, git};

impl App {
    pub(super) fn run_command(&mut self, command: Command) {
        match command {
            // One page, so that it opens at its first row when it is taller
            // than the screen.
            Command::Help => self.tell(Msg::Show(vec![
                Entry::Table(slash::help()),
                Entry::KeyValues(keys()),
            ])),
            Command::Diff => self.git_view(GitView::Diff),
            Command::Status => self.git_view(GitView::Status),
            Command::Mcp => {
                let servers = (self.mcp_servers)();
                self.show(slash::mcp(&servers).into());
            }
            Command::Quit => self.leave(),
            Command::Clear => {
                if !self.conversation_is_free("/clear") {
                    return;
                }
                // What the cleared conversation leaves behind takes the
                // place of the kept one, so one with anything in it is
                // asked about first, as Ctrl+N asks.
                let holds_something = self.engine.as_ref().is_some_and(|engine| {
                    engine.history().len() > 1 || !engine.transcript().is_empty()
                });
                if holds_something {
                    self.tell(Msg::ConfirmNewConversation);
                } else {
                    self.start_afresh("conversation cleared");
                }
            }
            Command::Compact => {
                if self.conversation_is_free("/compact") {
                    self.start_compaction();
                }
            }
            Command::Save(name) => self.save(name),
            Command::Copy => self.copy(),
            Command::Model(None) => self.at_once("/model", Immediate::Model),
            Command::Model(Some(id)) => self.check_model(id),
            Command::Effort(effort) => self.at_once("/effort", Immediate::Effort(effort)),
            Command::Approval(mode) => self.at_once("/approval", Immediate::Approval(mode)),
            Command::Tokens => self.at_once("/tokens", Immediate::Tokens),
            Command::Undo => self.at_once("/undo", Immediate::Undo),
            Command::Add(path) => self.read_for_add(path),
        }
    }

    /// Carries out a command that needs nothing but the engine, and shows
    /// what came of it.
    fn at_once(&mut self, name: &str, command: Immediate) {
        if !self.conversation_is_free(name) {
            return;
        }
        let Some(engine) = &mut self.engine else {
            return;
        };
        let done = slash::against_engine(engine, command);
        self.unsaved |= done.changed;
        let facts = self.facts();
        self.tell(Msg::Facts(facts));
        self.tell(Msg::Show(done.shown.into_iter().map(Entry::from).collect()));
    }

    /// Whether the engine is here to take a command. While a turn has it,
    /// or a message waits for its turn, `command` is refused with the way
    /// out.
    fn conversation_is_free(&mut self, command: &str) -> bool {
        if self.engine.is_some() && self.held_message.is_none() {
            return true;
        }
        self.show(Entry::Status(Status::caution(format!(
            "`{command}` has to wait for the running turn: esc cancels it"
        ))));
        false
    }

    /// Writes the session, as [`slash::save`] says.
    pub(super) fn save(&mut self, name: Option<String>) {
        if !self.conversation_is_free("save") {
            return;
        }
        let Some(engine) = &mut self.engine else {
            return;
        };
        match slash::save(engine, &self.sessions, &self.clock, name) {
            Ok(name) => {
                self.saved_as = Some(name.clone());
                self.unsaved = false;
                self.save_failure = None;
                self.show(Entry::Status(Status::success(format!(
                    "saved session {name}"
                ))));
            }
            Err(Refused::Taken(block)) => {
                self.show(Entry::Failure(block));
                return;
            }
            Err(Refused::Failed(error)) => self.show_failure(&error),
        }
        let facts = self.facts();
        self.tell(Msg::Facts(facts));
    }

    /// Reads the file `/add` names. Off the UI's task: a file can be slow,
    /// and the keyboard must not wait for it.
    fn read_for_add(&mut self, path: String) {
        if !self.conversation_is_free("/add") {
            return;
        }
        self.reads_pending += 1;
        let work_dir = self.work_dir.clone();
        let reports = self.reports.clone();
        self.side.spawn_blocking(move || {
            let outcome = attachment::read(&work_dir, &path);
            let _ = reports.send(Report::Read { path, outcome });
        });
    }

    /// Puts the file that was read for `/add` before the model, in the
    /// words 3.x used.
    pub(super) fn attach(&mut self, path: &str, outcome: Result<Attachment, String>) {
        let attachment = match outcome {
            Ok(attachment) => attachment,
            Err(reason) => {
                self.show(Entry::Failure(ErrorBlock::new(reason)));
                return;
            }
        };
        // A message waits for the file, so no turn has it; a compaction
        // started meanwhile can.
        let Some(engine) = &mut self.engine else {
            self.show(Entry::Status(Status::caution(format!(
                "{path} was not added: the conversation was in use when it had been read; \
                 `/add` it again"
            ))));
            return;
        };
        let added = attachment::attach(engine, attachment);
        self.unsaved = true;
        self.show(Entry::Status(added));
    }

    /// Asks the provider for its models before `/model <id>` changes
    /// anything: an id it does not have would only fail at the next
    /// message.
    fn check_model(&mut self, id: String) {
        if !self.conversation_is_free("/model") {
            return;
        }
        let Some(explainer) = self.explainer.clone() else {
            self.model_listed(
                &id,
                Err("this conversation cannot list the provider's models".to_owned()),
            );
            return;
        };
        self.tell(Msg::Flash(format!(
            "checking {id} against the provider's models"
        )));
        let reports = self.reports.clone();
        let cancel = self.side_cancel.child_token();
        self.side.spawn(async move {
            let client = explainer
                .client
                .clone()
                .with_deadline(slash::MODELS_DEADLINE);
            let listed = client
                .list_models(&cancel)
                .await
                .map_err(|error| format!("the provider's models could not be listed: {error}"));
            let _ = reports.send(Report::Models { id, listed });
        });
    }

    /// Changes the model to `id` as [`slash::switch_model`] says, now that
    /// the provider's models are known or could not be.
    pub(super) fn model_listed(&mut self, id: &str, listed: Result<Vec<String>, String>) {
        if !self.conversation_is_free("/model") {
            return;
        }
        let Some(engine) = &mut self.engine else {
            return;
        };
        let shown = slash::switch_model(engine, id, listed);
        let facts = self.facts();
        self.tell(Msg::Facts(facts));
        self.tell(Msg::Show(shown.into_iter().map(Entry::from).collect()));
    }

    fn copy(&mut self) {
        if !self.conversation_is_free("/copy") {
            return;
        }
        let answer = self.engine.as_ref().and_then(clipboard::last_answer);
        let Some(answer) = answer else {
            self.show(Entry::Status(Status::info(
                "there is no answer to copy yet",
            )));
            return;
        };
        let reports = self.reports.clone();
        let cancel = self.side_cancel.child_token();
        self.side.spawn(async move {
            let report = if clipboard::copy_with_tool(&answer, &cancel).await {
                Report::Msg(Msg::Show(vec![Entry::Status(clipboard::copied(&answer))]))
            } else {
                Report::CopyThroughTerminal(answer)
            };
            let _ = reports.send(report);
        });
    }

    fn git_view(&mut self, view: GitView) {
        let work_dir = self.work_dir.clone();
        let reports = self.reports.clone();
        let cancel = self.side_cancel.child_token();
        self.side.spawn(async move {
            let shown = match view {
                GitView::Diff => git::diff(&work_dir, &cancel).await,
                GitView::Status => git::status(&work_dir, &cancel).await,
            };
            let _ = reports.send(Report::Msg(Msg::Show(vec![shown.into()])));
        });
    }

    /// Asks git which branch a code conversation's project is on, for the
    /// header. The answer arrives as new facts.
    pub(super) fn refresh_branch(&mut self) {
        if self.project.is_none() {
            return;
        }
        let work_dir = self.work_dir.clone();
        let reports = self.reports.clone();
        let cancel = self.side_cancel.child_token();
        let known = self.branch.clone();
        self.side.spawn(async move {
            let branch = git::branch(&work_dir, &cancel).await;
            if branch != known {
                let _ = reports.send(Report::Branch(branch));
            }
        });
    }
}

fn keys() -> KeyValues {
    let mut list = KeyValues::new();
    for (key, action) in [
        ("enter", "send the message"),
        ("alt+enter, ctrl+j", "start a new line"),
        (
            "esc, ctrl+x",
            "cancel the running turn, declining what it asks",
        ),
        (
            "ctrl+c",
            "cancel the turn, else clear the input, else quit on a second press",
        ),
        (
            "tab",
            "complete from the list; turn to a question that was typed over",
        ),
        ("ctrl+d", "quit when the input is empty"),
        (
            "pgup, pgdn, ctrl+u, ctrl+d",
            "scroll, as does the mouse wheel",
        ),
        (
            "up, down",
            "earlier and later inputs, from the first and last line",
        ),
        ("ctrl+o", "show or hide what tools were given and returned"),
        ("ctrl+t", "show or hide the model's reasoning"),
        ("ctrl+s", "save the session"),
        ("ctrl+n", "start a new conversation"),
        ("@", "complete a path of the workspace"),
    ] {
        list.entry(key, action.to_owned());
    }
    list
}

#[derive(Debug, Clone, Copy)]
enum GitView {
    Diff,
    Status,
}

impl From<Shown> for Entry {
    fn from(shown: Shown) -> Entry {
        match shown {
            Shown::Status(status) => Entry::Status(status),
            Shown::Failure(block) => Entry::Failure(block),
            Shown::Table(table) => Entry::Table(table),
            Shown::KeyValues(list) => Entry::KeyValues(list),
            Shown::Output(text) => Entry::Output(text),
            Shown::Diff(files) => Entry::Diff(files),
        }
    }
}
