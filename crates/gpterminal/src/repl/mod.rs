//! The inline REPL: chat and code in the terminal's own scrollback, for
//! when the full-screen UI is off (`tui: off`, `--inline`) or cannot run.
//!
//! A line is a message for the model, or one of the slash commands of
//! `gpterminal_agent::slash` when it starts with `/`, carried out against
//! the conversation's engine by `gpterminal_tui::slash`, as the full-screen
//! UI carries them out. Each turn is drawn by
//! [`crate::inline`]. Lines come from the line editor on a terminal and
//! from standard input otherwise, one message a line, as when `code`
//! reads a script.
//!
//! The conversation is kept after every turn and every command that
//! changed it, as the full-screen UI keeps it: a named one in its session
//! file, an unnamed chat through the command's keeper. Ctrl-C ends the
//! running turn, also at an approval prompt, clears a line being typed
//! and, at an empty prompt pressed twice, ends the REPL; Esc ends the
//! running turn only.

use std::path::PathBuf;
use std::process::ExitCode;

use gpterminal_agent::engine::Engine;
use gpterminal_agent::events::TurnEnd;
use gpterminal_agent::slash;
use gpterminal_ai::Client;
use gpterminal_core::error::exit;
use gpterminal_core::settings::{ApprovalMode, Effort};
use gpterminal_core::{Failure, SessionStore};
use gpterminal_tui::conversation::KeepUnnamed;
use gpterminal_tui::slash::REMOTE_AGENT;
use gpterminal_ui::components::{ErrorBlock, KeyHints, Status};
use gpterminal_ui::style::Role;
use ratatui::text::{Line, Span};

use crate::context::Ctx;
use crate::conversation::Services;
use crate::inline::{Inline, Stop};
use crate::report;

mod commands;
mod editor;
mod history;
mod lines;

#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;

pub(crate) use editor::Terminal;
pub(crate) use lines::{Lines, Piped, Read};

/// One conversation in the scrollback.
pub(crate) struct Repl<'a> {
    ctx: &'a Ctx,
    inline: &'a Inline,
    services: &'a Services,
    engine: Engine,
    /// Writes a conversation that has no session name, for a front end
    /// that keeps one (chat); `None` keeps only named ones (code).
    keep_unnamed: Option<KeepUnnamed>,
    sessions: SessionStore,
    work_dir: PathBuf,
    /// The conversation's client, which `/model <id>` asks for the
    /// provider's models.
    models: Client,
    /// Why the conversation could not be kept the last time it was tried.
    unsaved: Option<Failure>,
}

/// What follows a slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Continue,
    Quit,
}

impl<'a> Repl<'a> {
    /// `models` is the client the conversation's engine was set up with;
    /// `work_dir` the directory its tools were confined to.
    pub(crate) fn new(
        ctx: &'a Ctx,
        inline: &'a Inline,
        services: &'a Services,
        engine: Engine,
        models: Client,
        work_dir: PathBuf,
        keep_unnamed: Option<KeepUnnamed>,
    ) -> Repl<'a> {
        Repl {
            ctx,
            inline,
            services,
            engine,
            keep_unnamed,
            sessions: SessionStore::new(&ctx.paths, ctx.clock.clone()),
            work_dir,
            models,
            unsaved: None,
        }
    }

    /// Says what the conversation is, then reads and answers lines until
    /// the user leaves, the input ends or the command is told to stop.
    /// `opening` is a line about where the conversation comes from;
    /// `keys` says whether the lines are typed at a terminal, where the
    /// keys are worth naming.
    ///
    /// A `q` at an approval prompt ends the REPL with status 1 (ruling
    /// G8); Ctrl-C there ends the turn only. A conversation that could not
    /// be kept when the REPL ended is its error.
    pub(crate) async fn run(
        mut self,
        lines: &mut dyn Lines,
        opening: Option<String>,
        keys: bool,
    ) -> anyhow::Result<ExitCode> {
        self.greet(opening, keys)?;
        let stop = self.ctx.interrupts.token();
        // A first Ctrl-C at an empty prompt; the second one leaves.
        let mut leaving = false;
        let status = loop {
            if stop.is_cancelled() {
                break ExitCode::SUCCESS;
            }
            let line = match lines.next(self.inline.take_typed()).await {
                Read::Line(line) => line,
                Read::Interrupted if leaving => break ExitCode::SUCCESS,
                Read::Interrupted => {
                    leaving = true;
                    self.ctx
                        .term
                        .err()
                        .styled(Role::Dim, "press ctrl+c again or ctrl+d to leave")?;
                    continue;
                }
                Read::End => break ExitCode::SUCCESS,
            };
            leaving = false;
            if line.trim().is_empty() {
                continue;
            }
            match slash::parse(&line) {
                Some(Ok(command)) => {
                    if self.command(command).await? == Flow::Quit {
                        break ExitCode::SUCCESS;
                    }
                }
                Some(Err(error)) => {
                    self.ctx
                        .term
                        .err()
                        .show(&ErrorBlock::new(error.to_string()).hint(error.hint()))?;
                }
                None => {
                    if let Some(status) = self.turn(line).await {
                        break status;
                    }
                }
            }
        };
        match self.unsaved {
            Some(failure) => Err(failure.into()),
            None => Ok(status),
        }
    }

    /// The line that says what the conversation is, the keys, and what
    /// the user should know before the first message.
    fn greet(&self, opening: Option<String>, keys: bool) -> anyhow::Result<()> {
        let err = self.ctx.term.err();
        let look = err.look();
        let settings = self.engine.settings();
        let mut facts = vec![self.engine.mode().as_str().to_owned()];
        if let Some(name) = self.work_dir.file_name() {
            facts.push(name.to_string_lossy().into_owned());
        }
        if let Some(session) = self.engine.session_name() {
            facts.push(format!("session {session}"));
        }
        facts.push(settings.model().to_owned());
        if settings.effort() != Effort::None {
            facts.push(format!("effort {}", settings.effort().as_str()));
        }
        if settings.approval_mode() != ApprovalMode::Default {
            facts.push(format!("approval {}", settings.approval_mode().as_str()));
        }
        let separator = format!(" {} ", look.glyphs.info);
        err.line(Line::from(Span::styled(
            facts.join(&separator),
            look.style(Role::Dim),
        )))?;
        if keys {
            err.show(&KeyHints::new([
                ("enter", "send"),
                ("alt+enter", "newline"),
                ("/help", "commands"),
                ("esc", "cancel a turn"),
                ("ctrl+d", "leave"),
            ]))?;
        }
        if let Some(opening) = opening {
            err.show(&Status::info(opening))?;
        }
        if self.engine.runs_own_tools() {
            err.show(&Status::caution(REMOTE_AGENT))?;
        }
        Ok(())
    }

    /// Sends `message` and shows the turn. `Some` is the status the REPL
    /// ends with because of how the turn was stopped.
    async fn turn(&mut self, message: String) -> Option<ExitCode> {
        // The first Ctrl-C ends this turn, and nothing else.
        let scope = self.ctx.interrupts.scope();
        let report = self
            .inline
            .send(&mut self.engine, message, &scope.token())
            .await;
        drop(scope);
        // A turn that stored nothing left the conversation as it was.
        if report.stored {
            self.keep();
        }
        match report.end {
            TurnEnd::Failed(error) => {
                let failure = report::failure_of(error.into());
                report::print(&self.ctx.term, &self.ctx.redactor, &failure);
                None
            }
            TurnEnd::Cancelled => match self.inline.stopped_by() {
                Some(Stop::Quit) => Some(ExitCode::from(exit::FAILURE)),
                // Ctrl-C at an approval prompt arrives as a key, where
                // during the answer it is a signal the turn's scope takes:
                // either way it ends the turn and nothing else (decision
                // E2), and the conversation is not lost to it.
                Some(Stop::Interrupt | Stop::Escape | Stop::NobodyToAsk) | None => None,
            },
            TurnEnd::Complete
            | TurnEnd::Stopped { .. }
            | TurnEnd::RoundCap { .. }
            | TurnEnd::StepLimit { .. }
            | TurnEnd::EmptyMessage => None,
        }
    }

    /// Writes the conversation: a named one to its session, one without a
    /// name through the keeper, if there is one. A failure is said once;
    /// the same failure after every turn would bury the conversation.
    fn keep(&mut self) {
        let named = self.engine.session_name().is_some();
        let kept = match (named, &mut self.keep_unnamed) {
            (true, _) => self.engine.save(&self.sessions).map_err(Failure::from),
            (false, Some(keep)) => keep(&self.engine),
            (false, None) => return,
        };
        match kept {
            Ok(()) => self.unsaved = None,
            Err(failure) => {
                if self.unsaved.is_none() {
                    let what = if named { "session" } else { "conversation" };
                    let mut block = ErrorBlock::new(format!(
                        "the {what} could not be saved: {}",
                        self.ctx.redactor.redact(failure.message())
                    ));
                    if let Some(hint) = failure.hint() {
                        block = block.hint(hint.to_owned());
                    }
                    let _ = self.ctx.term.err().show(&block);
                }
                self.unsaved = Some(failure);
            }
        }
    }
}
