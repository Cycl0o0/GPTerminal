use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Ask about a file, a URL or piped text",
    long_about = "Ask a question about a text file, an image (png, jpg, gif, webp), a PDF, a web page \
                  or piped text. A file or URL named on the command line is what gets read; piped \
                  input is used only when no source is named.",
    after_help = examples(&[
        "gpterminal read ./server.log \"summarize the main errors\"",
        "gpterminal read ./diagram.png \"describe this image\"",
        "gpterminal read https://example.com/docs \"summarize this page\"",
        "cat server.log | gpterminal read \"summarize the main failures\"",
    ])
)]
pub struct ReadArgs {
    /// File or URL to read; with piped input, the first word of the question
    #[arg(value_name = "SOURCE")]
    pub source: Option<String>,

    /// What to ask about it
    #[arg(value_name = "QUESTION")]
    pub question: Vec<String>,
}

impl ReadArgs {
    pub fn question(&self) -> String {
        super::joined(&self.question)
    }
}
