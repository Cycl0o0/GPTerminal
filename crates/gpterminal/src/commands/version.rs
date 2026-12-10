use std::process::ExitCode;

use gpterminal_ui::Term;

use crate::cli::{DISPLAY_NAME, VERSION};

/// `GPTerminal v<version>`, the line scripts and the 3.x updater read.
pub fn line() -> String {
    format!("{DISPLAY_NAME} {VERSION}")
}

pub fn run(term: &Term) -> anyhow::Result<ExitCode> {
    term.out().line(line())?;
    Ok(ExitCode::SUCCESS)
}
