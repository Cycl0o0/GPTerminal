use clap::{Args, Subcommand};

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Show and change settings",
    long_about = "Without a subcommand, show the configuration in effect. `get`, `set`, `unset` and \
                  `list` work on every setting by name; `set` validates the value before anything is written.",
    after_help = examples(&[
        "gpterminal config",
        "gpterminal config set provider anthropic",
        "gpterminal config set anthropic_api_key      # asks for the key without echoing it",
        "gpterminal config get model",
    ])
)]
pub struct ConfigArgs {
    /// List the models the provider offers (same as `config models`)
    #[arg(long)]
    pub list_models: bool,

    #[command(subcommand)]
    pub command: Option<ConfigCommand>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ConfigCommand {
    /// Print the value of a setting
    #[command(after_help = examples(&["gpterminal config get model"]))]
    Get(KeyArgs),
    /// Change a setting
    #[command(
        long_about = "Validate a value and store it in the config file. For a secret (an API key, a \
                      token, a password) leave the value out: it is then asked for without being \
                      echoed, or read from standard input, and stays out of the shell history.",
        after_help = examples(&[
            "gpterminal config set model gpt-6.2-sol",
            "gpterminal config set approval_mode auto-edit",
            "gpterminal config set api_key",
            "printf %s \"$KEY\" | gpterminal config set gemini_api_key",
        ])
    )]
    Set(SetArgs),
    /// Remove a setting from the config file so its default applies again
    #[command(after_help = examples(&["gpterminal config unset temperature"]))]
    Unset(KeyArgs),
    /// List every setting with its value and description
    #[command(after_help = examples(&["gpterminal config list", "gpterminal config list --json"]))]
    List(ListArgs),
    /// Show the configuration in effect and where each value comes from
    #[command(after_help = examples(&["gpterminal config show"]))]
    Show,
    /// Show this month's usage and cost
    #[command(after_help = examples(&["gpterminal config usage", "gpterminal config usage --daily"]))]
    Usage(UsageArgs),
    /// List the models the provider offers
    #[command(after_help = examples(&["gpterminal config models"]))]
    Models,

    #[command(flatten)]
    Legacy(LegacySet),
}

// The `set-*` commands of 3.x. They are kept for scripts and old instructions,
// hidden from help, and behave exactly as `config set <key> [value]`. (Not a
// doc comment: clap would take it for the description of `config`.)
#[derive(Debug, Clone, Subcommand)]
pub enum LegacySet {
    /// Same as `config set api_key`
    #[command(name = "set-key", hide = true, after_help = examples(&["gpterminal config set-key        # asks for the key without echoing it"]))]
    Key(ValueArgs),
    /// Same as `config set api_base_url`
    #[command(name = "set-base-url", hide = true, after_help = examples(&["gpterminal config set-base-url http://localhost:11434/v1"]))]
    BaseUrl(ValueArgs),
    /// Same as `config set provider`
    #[command(name = "set-provider", hide = true, after_help = examples(&["gpterminal config set-provider anthropic"]))]
    Provider(ValueArgs),
    /// Same as `config set anthropic_api_key`
    #[command(name = "set-anthropic-key", hide = true, after_help = examples(&["gpterminal config set-anthropic-key        # asks for the key without echoing it"]))]
    AnthropicKey(ValueArgs),
    /// Same as `config set gemini_api_key`
    #[command(name = "set-gemini-key", hide = true, after_help = examples(&["gpterminal config set-gemini-key        # asks for the key without echoing it"]))]
    GeminiKey(ValueArgs),
    /// Same as `config set model`
    #[command(name = "set-model", hide = true, after_help = examples(&["gpterminal config set-model gpt-6.2-sol"]))]
    Model(ValueArgs),
    /// Same as `config set s2t_model`
    #[command(name = "set-s2t-model", hide = true, after_help = examples(&["gpterminal config set-s2t-model gpt-transcribe"]))]
    S2tModel(ValueArgs),
    /// Same as `config set t2s_model`
    #[command(name = "set-t2s-model", hide = true, after_help = examples(&["gpterminal config set-t2s-model gpt-4o-mini-tts"]))]
    T2sModel(ValueArgs),
    /// Same as `config set t2s_voice`
    #[command(name = "set-t2s-voice", hide = true, after_help = examples(&["gpterminal config set-t2s-voice marin"]))]
    T2sVoice(ValueArgs),
    /// Same as `config set image_model`
    #[command(name = "set-image-model", hide = true, after_help = examples(&["gpterminal config set-image-model gpt-image-2.6-flare"]))]
    ImageModel(ValueArgs),
    /// Same as `config set realtime_model`
    #[command(name = "set-realtime-model", hide = true, after_help = examples(&["gpterminal config set-realtime-model gpt-live-transcribe"]))]
    RealtimeModel(ValueArgs),
    /// Same as `config set s2t_base_url`
    #[command(name = "set-s2t-url", hide = true, after_help = examples(&["gpterminal config set-s2t-url http://localhost:8000/v1"]))]
    S2tUrl(ValueArgs),
    /// Same as `config set t2s_base_url`
    #[command(name = "set-t2s-url", hide = true, after_help = examples(&["gpterminal config set-t2s-url http://localhost:8000/v1"]))]
    T2sUrl(ValueArgs),
    /// Same as `config set image_base_url`
    #[command(name = "set-image-url", hide = true, after_help = examples(&["gpterminal config set-image-url http://localhost:8000/v1"]))]
    ImageUrl(ValueArgs),
    /// Same as `config set realtime_url`
    #[command(name = "set-realtime-url", hide = true, after_help = examples(&["gpterminal config set-realtime-url ws://localhost:8000/v1/realtime"]))]
    RealtimeUrl(ValueArgs),
    /// Same as `config set openclaw_url`
    #[command(name = "set-openclaw-url", hide = true, after_help = examples(&["gpterminal config set-openclaw-url ws://localhost:18789"]))]
    OpenclawUrl(ValueArgs),
    /// Same as `config set openclaw_token`
    #[command(name = "set-openclaw-token", hide = true, after_help = examples(&["gpterminal config set-openclaw-token        # asks for the token without echoing it"]))]
    OpenclawToken(ValueArgs),
    /// Same as `config set openclaw_agent`
    #[command(name = "set-openclaw-agent", hide = true, after_help = examples(&["gpterminal config set-openclaw-agent main"]))]
    OpenclawAgent(ValueArgs),
    /// Same as `config set openclaw_password`
    #[command(name = "set-openclaw-password", hide = true, after_help = examples(&["gpterminal config set-openclaw-password        # asks for the password without echoing it"]))]
    OpenclawPassword(ValueArgs),
}

impl LegacySet {
    /// The setting the command writes and the value it was given.
    pub fn target(&self) -> (&'static str, Option<&str>) {
        let (key, args) = match self {
            LegacySet::Key(args) => ("api_key", args),
            LegacySet::BaseUrl(args) => ("api_base_url", args),
            LegacySet::Provider(args) => ("provider", args),
            LegacySet::AnthropicKey(args) => ("anthropic_api_key", args),
            LegacySet::GeminiKey(args) => ("gemini_api_key", args),
            LegacySet::Model(args) => ("model", args),
            LegacySet::S2tModel(args) => ("s2t_model", args),
            LegacySet::T2sModel(args) => ("t2s_model", args),
            LegacySet::T2sVoice(args) => ("t2s_voice", args),
            LegacySet::ImageModel(args) => ("image_model", args),
            LegacySet::RealtimeModel(args) => ("realtime_model", args),
            LegacySet::S2tUrl(args) => ("s2t_base_url", args),
            LegacySet::T2sUrl(args) => ("t2s_base_url", args),
            LegacySet::ImageUrl(args) => ("image_base_url", args),
            LegacySet::RealtimeUrl(args) => ("realtime_url", args),
            LegacySet::OpenclawUrl(args) => ("openclaw_url", args),
            LegacySet::OpenclawToken(args) => ("openclaw_token", args),
            LegacySet::OpenclawAgent(args) => ("openclaw_agent", args),
            LegacySet::OpenclawPassword(args) => ("openclaw_password", args),
        };
        (key, args.value.as_deref())
    }
}

#[derive(Debug, Clone, Args)]
pub struct KeyArgs {
    /// Name of the setting (see `gpterminal config list`)
    pub key: String,
}

#[derive(Debug, Clone, Args)]
pub struct SetArgs {
    /// Name of the setting (see `gpterminal config list`)
    pub key: String,

    /// New value; leave it out for a secret to be asked for it
    #[arg(allow_hyphen_values = true)]
    pub value: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct ValueArgs {
    /// New value; leave it out for a secret to be asked for it
    #[arg(allow_hyphen_values = true)]
    pub value: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct ListArgs {
    /// Print the settings as a JSON array
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct UsageArgs {
    /// Cost per day
    #[arg(long, conflicts_with = "weekly")]
    pub daily: bool,

    /// Cost per week
    #[arg(long)]
    pub weekly: bool,
}
