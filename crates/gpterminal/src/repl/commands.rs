//! The slash commands, carried out against the REPL's conversation. The
//! catalog and the reading of a line are the agent crate's, what each
//! command does is `gpterminal_tui::slash`'s, shared with the full-screen
//! UI; this is when it runs here and where its outcome is shown.
//!
//! What a command shows goes to standard error, beside the prompt, except
//! the output of `/diff` and `/status`: that is the project's own text, on
//! standard output as in 3.x.

use gpterminal_agent::events::Event;
use gpterminal_agent::slash::Command;
use gpterminal_tui::slash::attachment;
use gpterminal_tui::slash::{self, Immediate, Refused, Shown, clipboard, git};
use gpterminal_ui::components::{Choice, ChoicePrompt, ErrorBlock, KeyValues, Spinner, Status};
use gpterminal_ui::diff::{self, Gutter};
use ratatui::text::Text;

use super::{Flow, Repl};
use crate::report;

impl Repl<'_> {
    pub(super) async fn command(&mut self, command: Command) -> anyhow::Result<Flow> {
        let err = self.ctx.term.err();
        let immediate = match command {
            Command::Help => {
                err.show(&slash::help())?;
                err.show(&keys())?;
                return Ok(Flow::Continue);
            }
            Command::Quit => return Ok(Flow::Quit),
            Command::Clear => {
                self.clear().await?;
                return Ok(Flow::Continue);
            }
            Command::Compact => {
                self.compact().await?;
                return Ok(Flow::Continue);
            }
            Command::Model(Some(id)) => {
                self.switch_model(&id).await?;
                return Ok(Flow::Continue);
            }
            Command::Diff | Command::Status => {
                let scope = self.ctx.interrupts.scope();
                let shown = if command == Command::Diff {
                    git::diff(&self.work_dir, &scope.token()).await
                } else {
                    git::status(&self.work_dir, &scope.token()).await
                };
                drop(scope);
                self.show(shown)?;
                return Ok(Flow::Continue);
            }
            Command::Add(path) => {
                self.add(path).await?;
                return Ok(Flow::Continue);
            }
            Command::Save(name) => {
                self.save(name)?;
                return Ok(Flow::Continue);
            }
            Command::Copy => {
                self.copy().await?;
                return Ok(Flow::Continue);
            }
            Command::Mcp => {
                self.show(slash::mcp(&self.services.mcp_servers()))?;
                return Ok(Flow::Continue);
            }
            Command::Model(None) => Immediate::Model,
            Command::Effort(effort) => Immediate::Effort(effort),
            Command::Approval(mode) => Immediate::Approval(mode),
            Command::Tokens => Immediate::Tokens,
            Command::Undo => Immediate::Undo,
        };
        let done = slash::against_engine(&mut self.engine, immediate);
        if done.changed {
            self.keep();
        }
        for shown in done.shown {
            self.show(shown)?;
        }
        Ok(Flow::Continue)
    }

    /// Prints what a command shows: the project's own text on standard
    /// output, the rest beside the prompt.
    fn show(&self, shown: Shown) -> anyhow::Result<()> {
        let err = self.ctx.term.err();
        match shown {
            Shown::Status(status) => err.show(&status)?,
            Shown::Failure(block) => err.show(&block)?,
            Shown::Table(table) => err.show(&table)?,
            Shown::KeyValues(list) => err.show(&list)?,
            Shown::Output(text) => self.ctx.term.out().text(text.trim_end())?,
            Shown::Diff(files) => {
                let out = self.ctx.term.out();
                let lines = diff::render(
                    &files,
                    &out.caps(),
                    self.ctx.term.theme_mode(),
                    Gutter::Signs,
                );
                out.text(Text::from(lines))?;
            }
        }
        Ok(())
    }

    /// Starts the conversation afresh, after asking when there is
    /// something to lose: what is kept of it is replaced.
    async fn clear(&mut self) -> anyhow::Result<()> {
        let holds_something =
            self.engine.history().len() > 1 || !self.engine.transcript().is_empty();
        if holds_something {
            let question = ChoicePrompt::new("Clear the conversation?")
                .option(Choice::Yes)
                .option(Choice::No);
            let term = self.ctx.term.clone();
            let answer = tokio::task::spawn_blocking(move || question.ask(&term)).await?;
            if !answer.is_yes() {
                return Ok(());
            }
        }
        self.engine.clear();
        self.keep();
        self.ctx
            .term
            .err()
            .show(&Status::success("conversation cleared"))?;
        Ok(())
    }

    async fn compact(&mut self) -> anyhow::Result<()> {
        let scope = self.ctx.interrupts.scope();
        let spinner = Spinner::start(&self.ctx.term, "summarising the conversation");
        // The usage of the summary reaches the session's totals through
        // the engine; nothing else of its events is shown.
        let compacted = self.engine.compact(&|_: Event| {}, &scope.token()).await;
        drop(spinner);
        drop(scope);
        let err = self.ctx.term.err();
        match compacted {
            Ok(done) => {
                self.keep();
                err.show(&slash::compacted(done.replaced))?;
            }
            Err(error) if error.is_cancelled() => err.show(&slash::compaction_cancelled())?,
            Err(error) => {
                let failure = report::failure_of(error.into());
                report::print(&self.ctx.term, &self.ctx.redactor, &failure);
            }
        }
        Ok(())
    }

    /// Asks the provider for its models, then changes the model as
    /// [`slash::switch_model`] says: an id the provider does not have would
    /// only fail at the next message.
    async fn switch_model(&mut self, id: &str) -> anyhow::Result<()> {
        let scope = self.ctx.interrupts.scope();
        let spinner = Spinner::start(
            &self.ctx.term,
            format!("checking {id} against the provider's models"),
        );
        let listed = self
            .models
            .clone()
            .with_deadline(slash::MODELS_DEADLINE)
            .list_models(&scope.token())
            .await
            .map_err(|error| {
                format!(
                    "the provider's models could not be listed: {}",
                    self.ctx.redactor.redact(&error.to_string())
                )
            });
        drop(spinner);
        drop(scope);
        for shown in slash::switch_model(&mut self.engine, id, listed) {
            self.show(shown)?;
        }
        Ok(())
    }

    /// Puts a file of the workspace before the model, without asking for
    /// an answer.
    async fn add(&mut self, path: String) -> anyhow::Result<()> {
        let work_dir = self.work_dir.clone();
        let read = tokio::task::spawn_blocking(move || attachment::read(&work_dir, &path)).await?;
        let shown = match read {
            Ok(read) => {
                let added = attachment::attach(&mut self.engine, read);
                self.keep();
                added
            }
            Err(reason) => {
                self.ctx.term.err().show(&ErrorBlock::new(reason))?;
                return Ok(());
            }
        };
        self.ctx.term.err().show(&shown)?;
        Ok(())
    }

    /// Writes the session, as [`slash::save`] says.
    fn save(&mut self, name: Option<String>) -> anyhow::Result<()> {
        match slash::save(&mut self.engine, &self.sessions, &self.ctx.clock, name) {
            Ok(name) => {
                self.unsaved = None;
                self.ctx
                    .term
                    .err()
                    .show(&Status::success(format!("saved session {name}")))?;
            }
            Err(Refused::Taken(block)) => self.ctx.term.err().show(&block)?,
            Err(Refused::Failed(error)) => {
                let failure = report::failure_of(error.into());
                report::print(&self.ctx.term, &self.ctx.redactor, &failure);
            }
        }
        Ok(())
    }

    /// Copies the last answer with the desktop's clipboard program, or, where
    /// there is none, asks the terminal to with the OSC 52 sequence, which
    /// many terminals honour, also over a remote connection.
    async fn copy(&self) -> anyhow::Result<()> {
        let err = self.ctx.term.err();
        let Some(answer) = clipboard::last_answer(&self.engine) else {
            err.show(&Status::info("there is no answer to copy yet"))?;
            return Ok(());
        };
        let scope = self.ctx.interrupts.scope();
        if clipboard::copy_with_tool(&answer, &scope.token()).await {
            err.show(&clipboard::copied(&answer))?;
        } else if err.caps().tty {
            err.raw_bytes(&clipboard::osc52(&answer))?;
            err.show(&clipboard::asked_the_terminal(&answer))?;
        } else {
            err.show(
                &ErrorBlock::new("the answer could not be copied").hint(format!(
                    "install one of {} to copy from here",
                    clipboard::tool_names()
                )),
            )?;
        }
        Ok(())
    }
}

fn keys() -> KeyValues {
    let mut list = KeyValues::new();
    for (key, action) in [
        ("enter", "send the message"),
        (
            "alt+enter, ctrl+j",
            "start a new line; so does a line that ends in \\",
        ),
        ("esc, ctrl+x", "cancel the running turn"),
        (
            "ctrl+c",
            "cancel the running turn, else clear the line, else leave on a second press",
        ),
        ("ctrl+d", "leave, on an empty line"),
        ("ctrl+s", "save the conversation, as `/save` does"),
        ("ctrl+n", "start a new conversation, as `/clear` does"),
        ("up, down", "earlier and later lines"),
        ("ctrl+r", "search earlier lines"),
        ("tab", "complete a command, a value or the path of `/add`"),
    ] {
        list.entry(key, action.to_owned());
    }
    list
}
