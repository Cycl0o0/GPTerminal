use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Set up a provider, a model and shell integration step by step",
    long_about = "Choose a provider, enter its credential (hidden, and checked by listing models), \
                  pick a model and decide about shell integration. Esc goes back a step; nothing is \
                  written until the last one.",
    after_help = examples(&["gpterminal setup"])
)]
pub struct SetupArgs {}
