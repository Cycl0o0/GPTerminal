//! The line editor of the inline REPL and of `learn`: reedline in the
//! theme's colours, with a menu of completions that Tab opens and walks,
//! pastes taken whole, and a history held in memory.

use crossterm::event::DisableBracketedPaste;
use crossterm::{cursor, execute, terminal};
use gpterminal_ui::style::line_editor_style;
use gpterminal_ui::{Role, Theme};
use reedline::{
    ColumnarMenu, Completer, EditCommand, Emacs, FileBackedHistory, History as _, HistoryItem,
    KeyCode, KeyModifiers, Keybindings, MenuBuilder as _, Reedline, ReedlineEvent, ReedlineMenu,
    default_emacs_keybindings,
};

const COMPLETION_MENU: &str = "completion";

/// Emacs keys, with Tab opening the menu of completions and then walking
/// it (a single candidate is completed at once), and Shift+Tab walking
/// back.
pub(crate) fn keybindings() -> Keybindings {
    let mut keys = default_emacs_keybindings();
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
    keys
}

/// An editor that completes with `completer`, reads `keys`, and recalls
/// `recalled`, oldest first, keeping at most `limit` entries.
pub(crate) fn editor(
    theme: Theme,
    completer: Box<dyn Completer + Send>,
    keys: Keybindings,
    recalled: &[String],
    limit: usize,
) -> Reedline {
    let menu = ColumnarMenu::default()
        .with_name(COMPLETION_MENU)
        .with_marker("")
        .with_text_style(line_editor_style(theme.style(Role::Body)))
        .with_selected_text_style(line_editor_style(theme.style(Role::Accent)).reverse())
        .with_description_text_style(line_editor_style(theme.style(Role::Dim)));
    let line = Reedline::create()
        .with_completer(completer)
        .with_menu(ReedlineMenu::EngineCompleter(Box::new(menu)))
        .with_edit_mode(Box::new(Emacs::new(keys)))
        .with_quick_completions(true)
        .with_partial_completions(true)
        // Pasted text arrives as one event, so a pasted line break does not
        // send half a paste.
        .use_bracketed_paste(true)
        .with_ansi_colors(theme.color().has_color());
    match FileBackedHistory::new(limit) {
        Ok(mut history) => {
            for entry in recalled {
                // An entry the history refuses is one less to recall.
                let _ = history.save(HistoryItem::from_command_line(entry));
            }
            line.with_history(Box::new(history))
        }
        Err(_) => line,
    }
}

/// Puts the terminal back from an editor that was given up on while it
/// read: bracketed paste off, the cursor shown, raw mode left.
pub(crate) fn release_terminal() {
    let _ = execute!(std::io::stderr(), DisableBracketedPaste, cursor::Show);
    let _ = terminal::disable_raw_mode();
}
