//! Copying the last answer out of the conversation (`/copy`).
//!
//! The clipboard belongs to the desktop, and each desktop has its own
//! program to fill it. Where none is installed, or the conversation runs on
//! another machine than the user's, the terminal is asked instead with the
//! OSC 52 sequence, which many terminals honour and the rest ignore.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use gpterminal_agent::engine::Engine;
use gpterminal_exec::{Program, Stdin, find_program};
use gpterminal_ui::components::Status;
use tokio_util::sync::CancellationToken;

use gpterminal_ui::units::counted;

/// A clipboard program that takes longer than this is not going to work.
const TOOL_TIMEOUT: Duration = Duration::from_secs(5);

/// The programs that put their standard input on the clipboard, in the
/// order to try them.
#[cfg(target_os = "macos")]
const TOOLS: &[(&str, &[&str])] = &[("pbcopy", &[])];
#[cfg(windows)]
const TOOLS: &[(&str, &[&str])] = &[("clip", &[])];
#[cfg(all(unix, not(target_os = "macos")))]
const TOOLS: &[(&str, &[&str])] = &[
    ("wl-copy", &[]),
    ("xclip", &["-selection", "clipboard"]),
    ("xsel", &["--clipboard", "--input"]),
];

/// The answer `/copy` copies: the model's last one.
pub fn last_answer(engine: &Engine) -> Option<String> {
    engine
        .transcript()
        .iter()
        .rev()
        .find(|message| message.role == "assistant")
        .map(|message| message.content.clone())
}

/// What is said once a clipboard program took `answer`.
pub fn copied(answer: &str) -> Status {
    Status::success(format!(
        "copied the last answer ({})",
        counted(answer.chars().count(), "character", "characters")
    ))
}

/// What is said once the terminal was asked to copy `answer`.
pub fn asked_the_terminal(answer: &str) -> Status {
    Status::info(format!(
        "asked the terminal to copy the last answer ({}), as no clipboard program took it \
         ({}); not every terminal does",
        counted(answer.chars().count(), "character", "characters"),
        tool_names()
    ))
}

/// The names of [`TOOLS`], for the message that says none of them worked.
pub fn tool_names() -> String {
    let names: Vec<&str> = TOOLS.iter().map(|(name, _)| *name).collect();
    names.join(", ")
}

/// `text` as the clipboard program reads it.
fn payload(text: &str) -> Vec<u8> {
    if cfg!(windows) {
        // `clip` reads bytes in the console's code page unless they start
        // with the UTF-16 byte-order mark.
        std::iter::once(0xFEFF)
            .chain(text.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect()
    } else {
        text.as_bytes().to_vec()
    }
}

/// Puts `text` on the clipboard with the first program that manages to.
/// `false` when none is installed or none worked.
pub async fn copy_with_tool(text: &str, cancel: &CancellationToken) -> bool {
    for (name, arguments) in TOOLS {
        let Some(program) = find_program(name) else {
            continue;
        };
        let ran = Program::new(program)
            .args(arguments.iter())
            .stdin(Stdin::Bytes(payload(text)))
            .timeout(TOOL_TIMEOUT)
            .cancel(cancel.clone())
            .output()
            .await;
        if ran.is_ok_and(|output| output.success()) {
            return true;
        }
    }
    false
}

/// The sequence that asks the terminal to put `text` on the clipboard.
pub fn osc52(text: &str) -> Vec<u8> {
    format!("\u{1b}]52;c;{}\u{7}", STANDARD.encode(text)).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_terminal_is_asked_with_the_text_in_base64() {
        assert_eq!(osc52("hi there"), b"\x1b]52;c;aGkgdGhlcmU=\x07");
        assert_eq!(osc52(""), b"\x1b]52;c;\x07");
    }

    #[cfg(not(windows))]
    #[test]
    fn a_clipboard_program_is_given_the_text_as_it_is() {
        assert_eq!(payload("naïve\n"), "naïve\n".as_bytes());
    }

    #[cfg(windows)]
    #[test]
    fn clip_is_given_utf16_with_its_mark() {
        assert_eq!(payload("é"), [0xFF, 0xFE, 0xE9, 0x00]);
    }
}
