//! The line editor: reedline, set up with the engine behind every helper.
//!
//! The editor calls its helpers (completion, highlighting, validation,
//! history) from inside `read_line`, on the thread that reads. Each takes
//! the engine's lock for the length of one call; the loop never holds the
//! lock while a line is being read.

use gpterminal_ui::style::line_editor_style;
use gpterminal_ui::{Role, Theme};
use reedline::{
    ColumnarMenu, DefaultHinter, EditCommand, EditMode, Emacs, InputMode, KeyCode, KeyModifiers,
    Keybindings, MenuBuilder as _, Prompt, Reedline, ReedlineEvent, ReedlineMenu, Signal,
    ValidationResult, Validator, Vi, default_emacs_keybindings, default_vi_insert_keybindings,
    default_vi_normal_keybindings, default_vi_visual_keybindings,
};
use tokio::runtime::Handle;

use super::completer::LineCompleter;
use super::highlighter::LineHighlighter;
use super::history::EngineHistory;
use super::{SharedHook, lock};
use crate::engine::SharedEngine;

const COMPLETION_MENU: &str = "completion";
/// What a host key binding makes `read_line` return, followed by the
/// binding's index.
const HOST_KEY: &str = "gptsh:key:";

/// What the user did at the prompt.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Input {
    /// Enter on a complete program.
    Line(String),
    /// Ctrl-C.
    Interrupted,
    /// Ctrl-D on an empty line.
    End,
    /// A key the host bound; the edit buffer is kept.
    HostKey(usize),
    /// Nothing the loop acts on; read again.
    Nothing,
    Failed(String),
}

pub(crate) struct Editor {
    line: Option<Reedline>,
    vi: bool,
    host_keys: Vec<(KeyModifiers, KeyCode)>,
}

impl Editor {
    pub(crate) fn new(
        runtime: &Handle,
        engine: &SharedEngine,
        theme: Theme,
        host_keys: Vec<(KeyModifiers, KeyCode)>,
        hook: Option<SharedHook>,
    ) -> Editor {
        let menu = ColumnarMenu::default()
            .with_name(COMPLETION_MENU)
            .with_marker("")
            // The completer gets the whole line, not only what is before
            // the cursor.
            .with_input_mode(InputMode::FullBuffer)
            .with_text_style(line_editor_style(theme.style(Role::Body)))
            .with_selected_text_style(line_editor_style(theme.style(Role::Accent)).reverse())
            .with_description_text_style(line_editor_style(theme.style(Role::Dim)));
        let line = Reedline::create()
            .with_history(Box::new(EngineHistory::new(
                runtime.clone(),
                engine.clone(),
            )))
            .with_completer(Box::new(LineCompleter::new(
                runtime.clone(),
                engine.clone(),
                theme,
            )))
            .with_highlighter(Box::new(LineHighlighter::new(
                runtime.clone(),
                engine.clone(),
                theme,
                hook.clone(),
            )))
            .with_hinter(Box::new(
                DefaultHinter::default().with_style(line_editor_style(theme.style(Role::Dim))),
            ))
            .with_validator(Box::new(Completeness {
                runtime: runtime.clone(),
                engine: engine.clone(),
                hook,
            }))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(menu)))
            .with_edit_mode(edit_mode(false, &host_keys))
            .with_quick_completions(true)
            .with_partial_completions(true)
            // Pasted text arrives as one event instead of key by key, so a
            // pasted line break does not run half a paste.
            .use_bracketed_paste(true)
            .with_ansi_colors(theme.color().has_color());
        Editor {
            line: Some(line),
            vi: false,
            host_keys,
        }
    }

    /// Switches between emacs and vi keys (`set -o vi`, `set -o emacs`).
    pub(crate) fn set_vi(&mut self, vi: bool) {
        if vi != self.vi
            && let Some(line) = self.line.take()
        {
            self.line = Some(line.with_edit_mode(edit_mode(vi, &self.host_keys)));
            self.vi = vi;
        }
    }

    /// The text being edited, kept across a host key.
    pub(crate) fn buffer(&self) -> String {
        self.line
            .as_ref()
            .map(|line| line.current_buffer_contents().to_owned())
            .unwrap_or_default()
    }

    /// Puts `text` in the edit buffer, cursor at its end, for the next read.
    pub(crate) fn set_buffer(&mut self, text: &str) {
        if let Some(line) = &mut self.line {
            line.run_edit_commands(&[
                EditCommand::Clear,
                EditCommand::InsertString(text.to_owned()),
            ]);
        }
    }

    pub(crate) fn read(&mut self, prompt: &dyn Prompt) -> Input {
        let Some(line) = &mut self.line else {
            return Input::Failed(String::from("the line editor is gone"));
        };
        match line.read_line(prompt) {
            Ok(Signal::Success(text)) => Input::Line(text),
            Ok(Signal::CtrlC(_)) => Input::Interrupted,
            Ok(Signal::CtrlD) => Input::End,
            Ok(Signal::HostCommand(command)) => command
                .strip_prefix(HOST_KEY)
                .and_then(|index| index.parse().ok())
                .map_or(Input::Nothing, Input::HostKey),
            Ok(_) => Input::Nothing,
            Err(error) => Input::Failed(error.to_string()),
        }
    }
}

fn edit_mode(vi: bool, host_keys: &[(KeyModifiers, KeyCode)]) -> Box<dyn EditMode> {
    if vi {
        let mut insert = default_vi_insert_keybindings();
        let mut normal = default_vi_normal_keybindings();
        bind(&mut insert, host_keys);
        bind_host_keys(&mut normal, host_keys);
        Box::new(Vi::new(insert, normal, default_vi_visual_keybindings()))
    } else {
        let mut keys = default_emacs_keybindings();
        bind(&mut keys, host_keys);
        Box::new(Emacs::new(keys))
    }
}

fn bind(keys: &mut Keybindings, host_keys: &[(KeyModifiers, KeyCode)]) {
    // Tab opens the completion menu, then walks it; with one candidate it
    // completes at once.
    keys.add_binding(
        KeyModifiers::NONE,
        KeyCode::Tab,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::Menu(COMPLETION_MENU.to_owned()),
            ReedlineEvent::MenuNext,
            ReedlineEvent::Edit(vec![EditCommand::Complete]),
        ]),
    );
    keys.add_binding(
        KeyModifiers::SHIFT,
        KeyCode::BackTab,
        ReedlineEvent::MenuPrevious,
    );
    bind_host_keys(keys, host_keys);
}

fn bind_host_keys(keys: &mut Keybindings, host_keys: &[(KeyModifiers, KeyCode)]) {
    for (index, (modifiers, code)) in host_keys.iter().enumerate() {
        keys.add_binding(
            *modifiers,
            *code,
            ReedlineEvent::ExecuteHostCommand(format!("{HOST_KEY}{index}")),
        );
    }
}

/// Enter runs a complete program and continues an unfinished one on the
/// next line.
struct Completeness {
    runtime: Handle,
    engine: SharedEngine,
    hook: Option<SharedHook>,
}

impl Validator for Completeness {
    fn validate(&self, line: &str) -> ValidationResult {
        // A line the hook takes is not shell code: an apostrophe in a
        // question opens no quote.
        if self
            .hook
            .as_ref()
            .is_some_and(|hook| lock(hook).claims(line))
        {
            return ValidationResult::Complete;
        }
        if self
            .runtime
            .block_on(self.engine.lock())
            .needs_more_input(line)
        {
            ValidationResult::Incomplete
        } else {
            ValidationResult::Complete
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_keys_are_bound_in_every_mode_and_tab_completes() {
        let host = [(KeyModifiers::CONTROL, KeyCode::Char('g'))];
        let mut emacs = default_emacs_keybindings();
        bind(&mut emacs, &host);
        assert_eq!(
            emacs.find_binding(KeyModifiers::CONTROL, KeyCode::Char('g')),
            Some(ReedlineEvent::ExecuteHostCommand(String::from(
                "gptsh:key:0"
            )))
        );
        assert!(matches!(
            emacs.find_binding(KeyModifiers::NONE, KeyCode::Tab),
            Some(ReedlineEvent::UntilFound(_))
        ));

        let mut normal = default_vi_normal_keybindings();
        bind_host_keys(&mut normal, &host);
        assert!(
            normal
                .find_binding(KeyModifiers::CONTROL, KeyCode::Char('g'))
                .is_some()
        );
    }
}
