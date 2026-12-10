use std::path::PathBuf;

use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Translate a source file into another programming language",
    long_about = "Translate a source file into another programming language, written the way that \
                  language is usually written. The source language is detected from the file.",
    after_help = examples(&[
        "gpterminal translate main.py go",
        "gpterminal translate server.js typescript",
        "gpterminal translate utils.go rust --output utils.rs",
    ])
)]
pub struct TranslateArgs {
    /// Source file to translate
    pub file: PathBuf,

    /// Language to translate into
    #[arg(required = true, value_name = "TARGET_LANGUAGE")]
    pub target_language: Vec<String>,

    /// File to write [default: the source name with the target language's extension]
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Write the file without asking
    #[arg(short, long)]
    pub yes: bool,
}

impl TranslateArgs {
    pub fn target_language(&self) -> String {
        super::joined(&self.target_language)
    }
}
