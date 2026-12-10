//! The command line: every command, option and positional as clap types.
//!
//! Each command has a file of its own holding its argument type. The names,
//! aliases, flags and positionals of 3.3 are kept; what 4.0 adds sits beside
//! them. Values with a fixed set of spellings are checked here, so a typo in
//! `--approval` or `--effort` is a usage error and never a silent default.

use clap::builder::{BoolishValueParser, PossibleValuesParser, TypedValueParser};
use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use gpterminal_core::settings::{ApprovalMode, Effort, Overrides, ProviderKind};
use gpterminal_core::{Secret, integration};
use gpterminal_ui::ColorChoice;

pub mod abort;
pub mod agent;
pub mod chat;
pub mod code;
pub mod commit;
pub mod complete;
pub mod completion;
pub mod config;
pub mod doctor;
pub mod edit;
pub mod eval;
pub mod explain_diff;
pub mod fix;
pub mod gptdo;
pub mod help;
pub mod imagine;
pub mod init;
pub mod learn;
pub mod literal;
pub mod memory;
pub mod read;
pub mod resume;
pub mod review;
pub mod risk;
pub mod run;
pub mod s2t;
pub mod serve;
pub mod sessions;
pub mod setup;
pub mod shell;
pub mod stats;
pub mod suggest;
pub mod t2s;
pub mod template;
pub mod translate;
pub mod update;
pub mod vibe;

#[cfg(test)]
mod tests;

/// What `gpterminal --version` and `gpterminal version` print after the name.
pub const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// The name shown to people, as opposed to the name typed.
pub const DISPLAY_NAME: &str = "GPTerminal";

const GLOBAL_OPTIONS: &str = "Global options";

// `args_override_self`: an option given twice takes its last value, as it
// did in 3.x, where scripts append options to a line that may hold them.
// `bin_name` keeps help and errors on the name users type: clap would take
// it from the executable, which is `gpterminal.exe` on Windows.
#[derive(Debug, Parser)]
#[command(
    name = integration::BINARY,
    bin_name = integration::BINARY,
    display_name = DISPLAY_NAME,
    version = VERSION,
    about = "AI assistant for the terminal: ask, run and fix commands, write and review code",
    styles = help::STYLES,
    max_term_width = 100,
    subcommand_value_name = "COMMAND",
    args_override_self = true
)]
pub struct Cli {
    #[command(flatten)]
    pub globals: GlobalArgs,
    #[command(subcommand)]
    pub command: Option<Command>,
}

// Options every command takes. They override the environment and the config
// file for one invocation and are never written anywhere. (Not a doc comment:
// clap would take it for the program's description.)
#[derive(Debug, Clone, Default, Args)]
pub struct GlobalArgs {
    /// Model to use for this invocation
    #[arg(long, global = true, value_name = "MODEL", help_heading = GLOBAL_OPTIONS)]
    pub model: Option<String>,

    /// Provider to use for this invocation
    #[arg(
        long,
        global = true,
        value_name = "NAME",
        value_parser = PossibleValuesParser::new(ProviderKind::NAMES),
        ignore_case = true,
        help_heading = GLOBAL_OPTIONS
    )]
    pub provider: Option<String>,

    /// OpenAI API key for this invocation (other processes can see arguments; prefer OPENAI_API_KEY)
    #[arg(long, global = true, value_name = "KEY", help_heading = GLOBAL_OPTIONS)]
    pub api_key: Option<String>,

    /// Base URL of an OpenAI-compatible API, for example http://localhost:11434/v1
    #[arg(long, global = true, value_name = "URL", help_heading = GLOBAL_OPTIONS)]
    pub api_base_url: Option<String>,

    /// When to use colour
    #[arg(
        long,
        global = true,
        value_name = "WHEN",
        value_enum,
        default_value_t,
        help_heading = GLOBAL_OPTIONS
    )]
    pub color: ColorWhen,
}

impl GlobalArgs {
    /// The settings these options replace for this invocation.
    pub fn overrides(&self) -> Overrides {
        Overrides {
            provider: self.provider.clone(),
            model: self.model.clone(),
            api_key: self.api_key.clone().map(Secret::new),
            api_base_url: self.api_base_url.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum ColorWhen {
    #[default]
    Auto,
    Always,
    Never,
}

impl From<ColorWhen> for ColorChoice {
    fn from(when: ColorWhen) -> ColorChoice {
        match when {
            ColorWhen::Auto => ColorChoice::Auto,
            ColorWhen::Always => ColorChoice::Always,
            ColorWhen::Never => ColorChoice::Never,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    #[command(flatten)]
    Standalone(Standalone),
    #[command(flatten)]
    Configured(Configured),
}

// Commands that neither read the settings nor touch saved state. They must
// work with a broken config file (`init` runs at every shell start) and the
// shell must not pay for reading one. (Not doc comments, here and below: clap
// would take them for the program's description.)
#[derive(Debug, Subcommand)]
pub enum Standalone {
    Shell(shell::ShellArgs),
    Init(init::InitArgs),
    Completion(completion::CompletionArgs),
    /// Print the version
    #[command(after_help = help::examples(&["gpterminal version"]))]
    Version,

    #[command(name = complete::WITH_DESCRIPTIONS, hide = true, disable_help_flag = true)]
    Complete(complete::CompleteArgs),
    #[command(name = complete::WITHOUT_DESCRIPTIONS, hide = true, disable_help_flag = true)]
    CompleteNoDesc(complete::CompleteArgs),
}

// Commands that run on the loaded settings.
#[derive(Debug, Subcommand)]
pub enum Configured {
    Chat(chat::ChatArgs),
    #[command(visible_alias = "gptlearn")]
    Learn(learn::LearnArgs),

    Vibe(vibe::VibeArgs),
    Run(run::RunArgs),
    #[command(visible_alias = "fuck")]
    Fix(fix::FixArgs),
    #[command(visible_alias = "do")]
    Gptdo(gptdo::GptdoArgs),
    Agent(agent::AgentArgs),
    Risk(risk::RiskArgs),
    Suggest(suggest::SuggestArgs),

    Code(code::CodeArgs),
    Edit(edit::EditArgs),
    Review(review::ReviewArgs),
    Commit(commit::CommitArgs),
    #[command(name = "explain-diff")]
    ExplainDiff(explain_diff::ExplainDiffArgs),
    Translate(translate::TranslateArgs),

    Read(read::ReadArgs),
    Imagine(imagine::ImagineArgs),
    S2t(s2t::S2tArgs),
    T2s(t2s::T2sArgs),

    Sessions(sessions::SessionsArgs),
    Resume(resume::ResumeArgs),
    Abort(abort::AbortArgs),
    Memory(memory::MemoryArgs),
    Stats(stats::StatsArgs),

    Setup(setup::SetupArgs),
    Config(config::ConfigArgs),
    Doctor(doctor::DoctorArgs),
    Template(template::TemplateArgs),
    Update(update::UpdateArgs),
    Eval(eval::EvalArgs),
    Serve(serve::ServeArgs),
}

impl Configured {
    /// Whether `--model` on this command names a model of the command's own
    /// (an image or a speech model) instead of the chat model.
    pub fn has_its_own_model(&self) -> bool {
        matches!(
            self,
            Configured::Imagine(_) | Configured::S2t(_) | Configured::T2s(_)
        )
    }
}

/// What clap appends to the name of a switch of the [`reading`] tree when it
/// names the switch in an error.
pub(crate) const SWITCH_VALUE: &str = "[=<BOOL>]";

/// `tree` as command lines are read with it: every switch also takes its
/// value in the same word (`--yes=false`, `-y=true`), which 3.x's flag
/// parser allowed and scripts written for it use. Help and the completion
/// scripts come from the tree as declared: a `[=<BOOL>]` beside every switch
/// would tell nobody anything, and a shell would offer `true` and `false`
/// where the next word goes.
///
/// A switch written with `=false` is off, but it has been given: clap's
/// rules about what goes together (`stats --tui=false --json`) still see
/// it, and refuse the line as they would refuse `--tui --json`.
pub fn reading(tree: clap::Command) -> clap::Command {
    tree.mut_args(|arg| {
        // A switch that declares its own values (`serve --stdio`) keeps them.
        if matches!(arg.get_action(), ArgAction::SetTrue) && arg.get_num_args().is_none() {
            arg.num_args(0..=1)
                .require_equals(true)
                .default_missing_value("true")
                .value_name("BOOL")
                .value_parser(BoolishValueParser::new())
                .hide_default_value(true)
                .hide_possible_values(true)
        } else {
            arg
        }
    })
    .mut_subcommands(reading)
}

/// Accepts the spellings of `--approval`. The argument is declared with
/// `ignore_case`, so the name arrives as typed and is lower-cased here.
pub(crate) fn approval_mode() -> impl TypedValueParser<Value = ApprovalMode> {
    PossibleValuesParser::new(ApprovalMode::NAMES).try_map(|name| {
        ApprovalMode::parse(&name.to_ascii_lowercase())
            .ok_or_else(|| format!("unknown approval mode {name}"))
    })
}

/// Accepts the spellings of `--effort`, in any letter case like `--approval`.
pub(crate) fn effort() -> impl TypedValueParser<Value = Effort> {
    PossibleValuesParser::new(Effort::NAMES).try_map(|name| {
        Effort::parse(&name.to_ascii_lowercase()).ok_or_else(|| format!("unknown effort {name}"))
    })
}

/// A count that must be at least one (`--max-steps`, `--n`). The options
/// that take it allow a negative number as their value, so that `-1` is
/// refused here, by what it is, and not as an option nobody knows.
pub(crate) fn at_least_one(raw: &str) -> Result<u32, String> {
    match raw.trim().parse::<u32>() {
        Ok(count) if count >= 1 => Ok(count),
        _ => Err("it must be a whole number, 1 or greater".to_string()),
    }
}

/// The words of a free-text positional as the one text they stand for. 3.x
/// joined them with single spaces, so `gptdo list the files` needs no quotes.
pub(crate) fn joined(words: &[String]) -> String {
    words.join(" ")
}
