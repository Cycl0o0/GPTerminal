//! Tab completion: the engine's candidates as the line editor's
//! suggestions.

use std::time::Duration;

use gpterminal_ui::style::line_editor_style;
use gpterminal_ui::{Role, Theme};
use reedline::{Completer, CompletionResult, Span, Suggestion};
use tokio::runtime::Handle;

use super::terminal;
use crate::engine::SharedEngine;

/// A completion function is shell code and may hang (a network lookup, a
/// huge repository). While the editor waits the terminal is in raw mode, so
/// Ctrl-C is a key nobody reads: the wait must end by itself.
///
/// The wait can only end where the function waits itself, for a program or
/// for input. The engine runs no trap inside a completion function, so one
/// that loops without ever starting a program cannot be stopped.
const PATIENCE: Duration = Duration::from_secs(5);

pub(crate) struct LineCompleter {
    runtime: Handle,
    engine: SharedEngine,
    directory: nu_ansi_term::Style,
}

impl LineCompleter {
    pub(crate) fn new(runtime: Handle, engine: SharedEngine, theme: Theme) -> LineCompleter {
        LineCompleter {
            runtime,
            engine,
            directory: line_editor_style(theme.style(Role::Strong)),
        }
    }
}

impl Completer for LineCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        let candidates = self.runtime.block_on(async {
            let mut engine = self.engine.lock().await;
            // What a completion function starts stays in the shell's
            // process group. Given the terminal, a program that outlived
            // the wait would leave the shell stopped behind it.
            let job_control = engine.job_control();
            engine.set_job_control(false);
            let children = engine.children();
            let before = children.running();
            let finished = tokio::time::timeout(PATIENCE, engine.complete(line, pos)).await;
            engine.set_job_control(job_control);
            finished.unwrap_or_else(|_| {
                let abandoned: Vec<i32> = children
                    .running()
                    .into_iter()
                    .filter(|child| !before.contains(child))
                    .collect();
                terminal::terminate(&abandoned);
                Vec::new()
            })
        });
        let suggestions: Vec<Suggestion> = candidates
            .into_iter()
            .map(|candidate| Suggestion {
                value: candidate.text,
                display_override: None,
                description: None,
                style: candidate.directory.then_some(self.directory),
                extra: None,
                span: Span::new(candidate.start, candidate.end),
                append_whitespace: candidate.append_space,
                match_indices: None,
            })
            .collect();
        CompletionResult::fresh(suggestions)
    }
}
