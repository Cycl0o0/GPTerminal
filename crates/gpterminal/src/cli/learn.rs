use clap::{Args, ValueEnum};

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Learn a command or a task with a hands-on lesson",
    long_about = "Teach a command or a task with a short lesson built for this machine: the installed \
                  version of the tool, this system's userland, this shell. Each step explains, shows an \
                  example and lets you practise in a scratch directory.",
    after_help = examples(&[
        "gpterminal learn tar",
        "gpterminal learn \"undo my last git commit\" --level intermediate",
        "gpterminal learn --list",
        "gpterminal learn --resume",
    ])
)]
pub struct LearnArgs {
    /// Command or task to learn; asked for when omitted
    #[arg(value_name = "TOPIC")]
    pub topic: Vec<String>,

    /// How much the lesson assumes you know
    #[arg(long, value_enum, default_value_t)]
    pub level: Level,

    /// Number of steps [default: the tutor picks 4 to 8]
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u8).range(3..=12),
        allow_negative_numbers = true
    )]
    pub steps: Option<u8>,

    /// Print the lesson as a document, without practice
    #[arg(long)]
    pub no_practice: bool,

    /// List saved lessons with their progress
    #[arg(long, conflicts_with_all = ["topic", "resume"])]
    pub list: bool,

    /// Continue an unfinished lesson: the named one, or the latest
    #[arg(long, value_name = "NAME", num_args = 0..=1, conflicts_with = "topic")]
    pub resume: Option<Option<String>>,

    /// Keep the practice directory afterwards
    #[arg(long)]
    pub keep: bool,
}

impl LearnArgs {
    pub fn topic(&self) -> String {
        super::joined(&self.topic)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum Level {
    #[default]
    Beginner,
    Intermediate,
    Advanced,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Beginner => "beginner",
            Level::Intermediate => "intermediate",
            Level::Advanced => "advanced",
        }
    }
}
