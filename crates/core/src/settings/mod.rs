//! Settings: an immutable snapshot built once from four layers.
//!
//! Lowest to highest: built-in defaults, `config.yaml`, the environment,
//! command-line overrides. Nothing reads a setting from anywhere else, and a
//! changed setting is a new snapshot (`with_model` and friends), never a
//! mutation someone else can observe.

mod keys;
mod store;

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use serde_yaml_ng::{Mapping, Value as Yaml};

pub use gpterminal_exec::hooks::{HookEvent, Hooks};
pub use keys::{KEYS, KeyDef, KeyKind, Value, lookup};
pub use store::{ConfigFile, Saved, SettingsStore};

use crate::env::Env;
use crate::error::Explain;
use crate::paths::Paths;
use crate::redact::Redactor;

pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
pub const GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";

const OPENAI_HOST: &str = "api.openai.com";
const ANTHROPIC_HOST: &str = "api.anthropic.com";
const GEMINI_HOST: &str = "generativelanguage.googleapis.com";

/// Disables redaction of outbound model requests when set to `0`, `false`,
/// `off` or `no`.
pub const REDACT_VAR: &str = "GPTERMINAL_REDACT";
/// Turns `needs_confirm` into `allowed` when set to `0`, `false`, `off` or
/// `no`. Denied commands stay denied.
pub const EXEC_POLICY_VAR: &str = "GPTERMINAL_EXEC_POLICY";
/// A bearer token for Anthropic or a gateway in front of it. It is sent as
/// `Authorization: Bearer` beside the API key, not in its place: 3.x always
/// had a key and its SDK sent both headers, and gateways rely on that.
pub const ANTHROPIC_AUTH_TOKEN_VAR: &str = "ANTHROPIC_AUTH_TOKEN";

macro_rules! choice_enum {
    ($(#[$meta:meta])* $name:ident, $names:path { $($(#[$vmeta:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize)]
        pub enum $name {
            $($(#[$vmeta])* #[serde(rename = $text)] $variant),+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];
            /// The accepted spellings, as the registry lists them.
            pub const NAMES: &'static [&'static str] = $names;

            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }

            /// Exact, lower-case match.
            pub fn parse(text: &str) -> Option<$name> {
                match text {
                    $($text => Some($name::$variant),)+
                    _ => None,
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

choice_enum!(
    /// Which service answers chat requests.
    ProviderKind, keys::PROVIDERS {
        #[default]
        OpenAi => "openai",
        Anthropic => "anthropic",
        Gemini => "gemini",
        OpenClaw => "openclaw",
    }
);

choice_enum!(
    /// Reasoning effort. `None` sends nothing and leaves the choice to the model.
    Effort, keys::EFFORTS {
        #[default]
        None => "none",
        Minimal => "minimal",
        Low => "low",
        Medium => "medium",
        High => "high",
        Max => "max",
    }
);

choice_enum!(
    /// What tools may do without asking.
    ApprovalMode, keys::APPROVAL_MODES {
        Plan => "plan",
        #[default]
        Default => "default",
        AutoEdit => "auto-edit",
        Yolo => "yolo",
    }
);

choice_enum!(
    /// The terminal background the colours are tuned for.
    ThemeMode, keys::THEMES {
        #[default]
        Auto => "auto",
        Dark => "dark",
        Light => "light",
    }
);

choice_enum!(
    /// Whether chat and code open the full-screen interface.
    TuiMode, keys::TUI_MODES {
        #[default]
        Auto => "auto",
        On => "on",
        Off => "off",
    }
);

choice_enum!(
    /// Which OpenAI wire format to speak.
    OpenAiApi, keys::OPENAI_APIS {
        #[default]
        Auto => "auto",
        Responses => "responses",
        Chat => "chat",
    }
);

choice_enum!(
    /// What `gptsh` does when a command fails.
    ShellAutofix, keys::SHELL_AUTOFIX_MODES {
        Off => "off",
        #[default]
        Hint => "hint",
        Auto => "auto",
    }
);

/// Whose service an endpoint is. The vendors' limits, model lists, retired
/// models and prices are known for their own service only; a gateway or a
/// local server that speaks the same protocol follows rules of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EndpointKind {
    /// The service of the vendor whose protocol is spoken.
    Vendor,
    /// A gateway, a proxy or a local server.
    Other,
}

impl EndpointKind {
    pub fn is_vendor(self) -> bool {
        self == EndpointKind::Vendor
    }

    fn of(url: &str, vendor_host: &str) -> EndpointKind {
        match host_of(url) {
            Some(host) if host == vendor_host => EndpointKind::Vendor,
            _ => EndpointKind::Other,
        }
    }
}

impl ProviderKind {
    /// The model used when `model` is not set anywhere. OpenClaw's gateway
    /// picks the model itself, so its entry is only a label for usage records
    /// and status lines.
    pub fn default_model(self) -> &'static str {
        match self {
            ProviderKind::OpenAi => "gpt-6.2-sol",
            ProviderKind::Anthropic => "claude-sonnet-5-5",
            ProviderKind::Gemini => "gemini-4-hydrogen",
            ProviderKind::OpenClaw => "openclaw",
        }
    }
}

/// A credential. Neither `Debug` nor `Display` shows any of it; `expose` is
/// the one way to the value, so every use is easy to find.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Secret(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    /// A form that tells two keys apart without giving either away: the
    /// first and last four characters of a secret of at least twenty, a fixed
    /// mask for anything shorter (3.x revealed eight characters of a
    /// nine-character token). Meant for API keys and tokens, whose ends are
    /// a vendor prefix and noise; never for a password a person chose.
    pub fn masked(&self) -> String {
        let chars: Vec<char> = self.0.chars().collect();
        if chars.len() < 20 {
            return SECRET_MASK.to_string();
        }
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}...{tail}")
    }
}

const SECRET_MASK: &str = "****";

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secret({SECRET_MASK})")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(SECRET_MASK)
    }
}

/// How the stored value of a secret setting may be shown.
fn shown_secret(key: &KeyDef, value: &str) -> String {
    if key.name.ends_with("password") {
        SECRET_MASK.to_string()
    } else {
        Secret::new(value).masked()
    }
}

/// The address of an endpoint. Its `Debug` form goes through the redactor,
/// because such an address can carry a password or a key in its query.
#[derive(Clone, PartialEq, Eq)]
struct Endpoint(String);

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", Redactor::new().redact_url(&self.0))
    }
}

/// Where the effective value of a setting came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Default,
    File,
    /// The named environment variable.
    Env(&'static str),
    /// A global command-line option.
    Flag,
    /// Changed for the running session only (`/model`, a serve request).
    Session,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Default => f.write_str("default"),
            Source::File => f.write_str("config file"),
            Source::Env(var) => write!(f, "{var}"),
            Source::Flag => f.write_str("command line"),
            Source::Session => f.write_str("session"),
        }
    }
}

/// Where a rejected value was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// Typed by the user just now (`config set`, setup, a serve request).
    Input,
    File(PathBuf),
    Env(&'static str),
    /// The named global option, without its dashes.
    Flag(&'static str),
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("cannot read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{} is not a valid settings file: {message}", path.display())]
    Parse {
        path: PathBuf,
        line: Option<usize>,
        message: String,
    },
    #[error("unknown setting {key:?}")]
    UnknownKey { key: String },
    #[error("{}{message}", origin_prefix(origin))]
    Invalid {
        key: &'static str,
        origin: Origin,
        message: String,
    },
    #[error("cannot write {}: {source}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

fn origin_prefix(origin: &Origin) -> String {
    match origin {
        Origin::Input => String::new(),
        Origin::File(path) => format!("{}: ", path.display()),
        Origin::Env(var) => format!("{var}: "),
        Origin::Flag(flag) => format!("--{flag}: "),
    }
}

impl Explain for SettingsError {
    fn hint(&self) -> Option<String> {
        match self {
            SettingsError::Parse { path, line, .. } => Some(match line {
                Some(line) => format!(
                    "fix line {line} of {}; nothing is written to it until it parses",
                    path.display()
                ),
                None => format!(
                    "fix {}; nothing is written to it until it parses",
                    path.display()
                ),
            }),
            SettingsError::UnknownKey { .. } => {
                Some("run `gpterminal config list` to see every setting".to_string())
            }
            SettingsError::Invalid { key, origin, .. } => match origin {
                Origin::Input | Origin::Flag(_) => None,
                Origin::File(_) => Some(format!(
                    "run `gpterminal config set {key} <value>` or `gpterminal config unset {key}`"
                )),
                Origin::Env(var) => Some(format!("unset {var} or give it a valid value")),
            },
            SettingsError::Read { .. } | SettingsError::Write { .. } => None,
        }
    }
}

/// A stored value that was skipped, or a file that is being ignored. The
/// program keeps running on the next lower layer; `doctor` and `config show`
/// print these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsWarning {
    /// The setting, as a path for nested data (`hooks.pre_command[1]`).
    pub key: String,
    pub origin: Origin,
    pub message: String,
}

impl fmt::Display for SettingsWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}{} (ignored)",
            origin_prefix(&self.origin),
            self.message
        )
    }
}

/// Global command-line options that override settings for one invocation.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<Secret>,
    pub api_base_url: Option<String>,
}

/// One MCP server to start. Names of servers and of environment variables
/// keep the case they have in the file.
#[derive(Clone, PartialEq, Eq)]
pub struct McpServer {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Limit for one tool call; the default applies when unset.
    pub timeout: Option<Duration>,
}

impl fmt::Debug for McpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The environment of a server routinely holds its credentials, and
        // an argument can be a connection string with a password in it.
        let redactor = Redactor::new();
        let args: Vec<_> = self.args.iter().map(|arg| redactor.redact(arg)).collect();
        f.debug_struct("McpServer")
            .field("command", &self.command)
            .field("args", &args)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// USD per million tokens. A class without its own price is billed as input.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    pub cached_input: Option<f64>,
    pub cache_write: Option<f64>,
}

/// One line of `config list`.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub key: &'static KeyDef,
    /// The effective value as it may be shown: secrets masked, nested data
    /// summarised. `None` when the setting is unset.
    pub value: Option<String>,
    pub source: Source,
}

#[derive(Debug, Clone, PartialEq)]
struct Resolved {
    value: Value,
    source: Source,
}

/// The validated value of every scalar setting that has one.
#[derive(Clone, Default, PartialEq)]
struct ResolvedValues(BTreeMap<&'static str, Resolved>);

impl fmt::Debug for ResolvedValues {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Secrets sit in here in the clear: show where each value came from,
        // never the value.
        f.debug_map()
            .entries(self.0.iter().map(|(name, found)| (name, found.source)))
            .finish()
    }
}

/// The immutable settings snapshot. Every value is read through a method;
/// a changed setting is a new snapshot from one of the `with_` methods.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    provider: ProviderKind,
    model: String,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    effort: Effort,
    approval_mode: ApprovalMode,
    theme: ThemeMode,
    tui: TuiMode,
    max_tool_rounds: u32,
    auto_compact: bool,
    cost_limit: f64,
    warn_threshold: f64,
    api_base_url: Endpoint,
    anthropic_base_url: Option<Endpoint>,
    gemini_base_url: Option<Endpoint>,
    openai_api: OpenAiApi,
    api_key: Option<Secret>,
    anthropic_api_key: Option<Secret>,
    anthropic_auth_token: Option<Secret>,
    gemini_api_key: Option<Secret>,
    image_model: String,
    image_size: String,
    image_base_url: Option<Endpoint>,
    s2t_model: String,
    s2t_base_url: Option<Endpoint>,
    t2s_model: String,
    t2s_voice: String,
    t2s_base_url: Option<Endpoint>,
    realtime_model: String,
    realtime_url: Option<Endpoint>,
    openclaw_url: Option<Endpoint>,
    openclaw_token: Option<Secret>,
    openclaw_agent: Option<String>,
    openclaw_password: Option<Secret>,
    command_timeout_secs: u64,
    mouse: bool,
    shell_guard: bool,
    shell_autofix: ShellAutofix,
    mcp_allowlist: Vec<String>,
    mcp_servers: BTreeMap<String, McpServer>,
    hooks: Hooks,
    model_prices: BTreeMap<String, ModelPrice>,
    redact_requests: bool,
    exec_policy_relaxed: bool,
    resolved: ResolvedValues,
    warnings: Vec<SettingsWarning>,
}

fn address(endpoint: &Option<Endpoint>) -> Option<&str> {
    endpoint.as_ref().map(|endpoint| endpoint.0.as_str())
}

/// The values, one method per setting.
impl Settings {
    pub fn provider(&self) -> ProviderKind {
        self.provider
    }

    /// The model to use: the configured one, or the provider's default.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Unset unless configured. Providers send it only where it is accepted.
    pub fn temperature(&self) -> Option<f64> {
        self.temperature
    }

    /// Budget of visible output tokens; unset means the provider default.
    pub fn max_tokens(&self) -> Option<u32> {
        self.max_tokens
    }

    pub fn effort(&self) -> Effort {
        self.effort
    }

    pub fn approval_mode(&self) -> ApprovalMode {
        self.approval_mode
    }

    pub fn theme(&self) -> ThemeMode {
        self.theme
    }

    pub fn tui(&self) -> TuiMode {
        self.tui
    }

    /// 0 leaves the limit to the tool loop's own default.
    pub fn max_tool_rounds(&self) -> u32 {
        self.max_tool_rounds
    }

    pub fn auto_compact(&self) -> bool {
        self.auto_compact
    }

    /// Monthly limit in USD; 0 means unlimited.
    pub fn cost_limit(&self) -> f64 {
        self.cost_limit
    }

    /// Percentage of `cost_limit` at which a warning is shown.
    pub fn warn_threshold(&self) -> f64 {
        self.warn_threshold
    }

    /// As configured. Use [`Settings::base_url`] for the endpoint to call.
    pub fn api_base_url(&self) -> &str {
        &self.api_base_url.0
    }

    /// As configured. Use [`Settings::base_url`] for the endpoint to call.
    pub fn anthropic_base_url(&self) -> Option<&str> {
        address(&self.anthropic_base_url)
    }

    /// As configured. Use [`Settings::base_url`] for the endpoint to call.
    pub fn gemini_base_url(&self) -> Option<&str> {
        address(&self.gemini_base_url)
    }

    pub fn openai_api(&self) -> OpenAiApi {
        self.openai_api
    }

    /// The OpenAI key, also used for images and speech.
    pub fn api_key(&self) -> Option<&Secret> {
        self.api_key.as_ref()
    }

    /// Sent to Anthropic as `x-api-key`.
    pub fn anthropic_api_key(&self) -> Option<&Secret> {
        self.anthropic_api_key.as_ref()
    }

    /// From `ANTHROPIC_AUTH_TOKEN` only, never stored. Sent to Anthropic as
    /// `Authorization: Bearer`, together with the API key when both are set.
    pub fn anthropic_auth_token(&self) -> Option<&Secret> {
        self.anthropic_auth_token.as_ref()
    }

    pub fn gemini_api_key(&self) -> Option<&Secret> {
        self.gemini_api_key.as_ref()
    }

    pub fn image_model(&self) -> &str {
        &self.image_model
    }

    pub fn image_size(&self) -> &str {
        &self.image_size
    }

    /// As configured. Use [`Settings::image_endpoint`] for the one to call.
    pub fn image_base_url(&self) -> Option<&str> {
        address(&self.image_base_url)
    }

    pub fn s2t_model(&self) -> &str {
        &self.s2t_model
    }

    /// As configured. Use [`Settings::s2t_endpoint`] for the one to call.
    pub fn s2t_base_url(&self) -> Option<&str> {
        address(&self.s2t_base_url)
    }

    pub fn t2s_model(&self) -> &str {
        &self.t2s_model
    }

    pub fn t2s_voice(&self) -> &str {
        &self.t2s_voice
    }

    /// As configured. Use [`Settings::t2s_endpoint`] for the one to call.
    pub fn t2s_base_url(&self) -> Option<&str> {
        address(&self.t2s_base_url)
    }

    pub fn realtime_model(&self) -> &str {
        &self.realtime_model
    }

    /// As configured. Use [`Settings::realtime_endpoint`] for the one to
    /// call.
    pub fn realtime_url(&self) -> Option<&str> {
        address(&self.realtime_url)
    }

    pub fn openclaw_url(&self) -> Option<&str> {
        address(&self.openclaw_url)
    }

    /// Sent to the OpenClaw gateway as `auth.token`.
    pub fn openclaw_token(&self) -> Option<&Secret> {
        self.openclaw_token.as_ref()
    }

    pub fn openclaw_agent(&self) -> Option<&str> {
        self.openclaw_agent.as_deref()
    }

    /// Sent to the OpenClaw gateway as `auth.password`.
    pub fn openclaw_password(&self) -> Option<&Secret> {
        self.openclaw_password.as_ref()
    }

    /// The limit for a command run on the model's behalf; `None` for no limit.
    pub fn command_timeout(&self) -> Option<Duration> {
        match self.command_timeout_secs {
            0 => None,
            secs => Some(Duration::from_secs(secs)),
        }
    }

    pub fn mouse(&self) -> bool {
        self.mouse
    }

    pub fn shell_guard(&self) -> bool {
        self.shell_guard
    }

    pub fn shell_autofix(&self) -> ShellAutofix {
        self.shell_autofix
    }

    /// From the file and `GPTERMINAL_MCP_ALLOWLIST` together. Empty means
    /// any command may start an MCP server.
    pub fn mcp_allowlist(&self) -> &[String] {
        &self.mcp_allowlist
    }

    pub fn mcp_servers(&self) -> &BTreeMap<String, McpServer> {
        &self.mcp_servers
    }

    pub fn hooks(&self) -> &Hooks {
        &self.hooks
    }

    pub fn model_prices(&self) -> &BTreeMap<String, ModelPrice> {
        &self.model_prices
    }

    /// False when `GPTERMINAL_REDACT` turns off redaction of model requests.
    pub fn redact_requests(&self) -> bool {
        self.redact_requests
    }

    /// True when `GPTERMINAL_EXEC_POLICY` asks to run `needs_confirm`
    /// commands without confirmation.
    pub fn exec_policy_relaxed(&self) -> bool {
        self.exec_policy_relaxed
    }
}

impl Default for Settings {
    /// The built-in defaults alone: no file, no environment, no overrides.
    fn default() -> Self {
        let defaults = KEYS
            .iter()
            .filter_map(|key| Some((key.name, default_of(key)?)))
            .collect();
        Settings::assemble(ResolvedValues(defaults))
    }
}

impl Settings {
    /// Reads `config.yaml` and layers the environment and `overrides` on top.
    pub fn load(
        paths: &Paths,
        env: &dyn Env,
        overrides: &Overrides,
    ) -> Result<Settings, SettingsError> {
        let store = SettingsStore::new(paths);
        let file = store.read()?;
        let settings = Settings::resolve(&file, env, overrides)?;
        Ok(settings.noting_ignored_files(&store))
    }

    /// Like [`Settings::load`], for the commands that run whatever the file
    /// and the environment hold: a file that cannot be read or parsed, a
    /// value in it that is not valid and an environment variable with an
    /// invalid value are left out instead of failing, and the first of them
    /// is returned beside the settings made from the rest. A bad value of a
    /// command-line option is still an error.
    pub fn load_leaving_out(
        paths: &Paths,
        env: &dyn Env,
        overrides: &Overrides,
    ) -> Result<(Settings, Option<SettingsError>), SettingsError> {
        let store = SettingsStore::new(paths);
        let (mut file, mut problem) = match store.read() {
            Ok(file) => (file, None),
            Err(error @ (SettingsError::Read { .. } | SettingsError::Parse { .. })) => {
                (ConfigFile::default(), Some(error))
            }
            Err(error) => return Err(error),
        };
        let mut hidden = Vec::new();
        // Each round leaves out one more file value or variable, so this
        // ends: a value that cannot be left out is returned as the error.
        let settings = loop {
            let visible = Hiding {
                env,
                hidden: &hidden,
            };
            let error = match Settings::resolve(&file, &visible, overrides) {
                Ok(settings) => break settings,
                Err(error) => error,
            };
            let left_out = match &error {
                SettingsError::Invalid {
                    key,
                    origin: Origin::File(_),
                    ..
                } => file.remove(key),
                SettingsError::Invalid {
                    origin: Origin::Env(var),
                    ..
                } if !hidden.contains(var) => {
                    hidden.push(*var);
                    true
                }
                _ => false,
            };
            if !left_out {
                return Err(error);
            }
            problem.get_or_insert(error);
        };
        Ok((settings.noting_ignored_files(&store), problem))
    }

    fn noting_ignored_files(mut self, store: &SettingsStore) -> Settings {
        for path in store.ignored_files() {
            self.warnings.push(SettingsWarning {
                key: String::new(),
                origin: Origin::File(path),
                message: format!(
                    "3.x read this file; settings now live in {} only",
                    store.path().display()
                ),
            });
        }
        self
    }

    /// Layers the environment and `overrides` over an already parsed file.
    pub fn resolve(
        file: &ConfigFile,
        env: &dyn Env,
        overrides: &Overrides,
    ) -> Result<Settings, SettingsError> {
        let mut warnings = Vec::new();
        let mut resolved = BTreeMap::new();
        for key in KEYS {
            if key.kind == KeyKind::Structured {
                continue;
            }
            if let Some(found) = resolve_key(key, file, env, overrides, &mut warnings)? {
                resolved.insert(key.name, found);
            }
        }

        let file_origin = || Origin::File(file.path().to_path_buf());
        let mcp_servers = parse_mcp_servers(file.get("mcp_servers"), &file_origin, &mut warnings);
        let hooks = parse_hooks(file.get("hooks"), &file_origin, &mut warnings);
        let model_prices = parse_model_prices(file.get("model_prices"), &file_origin)?;

        let mut settings = Settings::assemble(ResolvedValues(resolved));
        settings.mcp_servers = mcp_servers;
        settings.hooks = hooks;
        settings.model_prices = model_prices;
        settings.anthropic_auth_token = env.get(ANTHROPIC_AUTH_TOKEN_VAR).map(Secret::new);
        settings.redact_requests = !switched_off(env, REDACT_VAR);
        settings.exec_policy_relaxed = switched_off(env, EXEC_POLICY_VAR);
        settings.warnings = warnings;
        Ok(settings)
    }

    /// Fills the typed fields from the resolved values. The fields that do
    /// not come from the registry are left empty for the caller.
    fn assemble(resolved: ResolvedValues) -> Settings {
        let values = &resolved.0;
        let text = |name: &str| match values.get(name).map(|r| &r.value) {
            Some(Value::Text(text)) => Some(text.clone()),
            _ => None,
        };
        let int = |name: &str| match values.get(name).map(|r| &r.value) {
            Some(Value::Int(n)) => Some(*n),
            _ => None,
        };
        let float = |name: &str| match values.get(name).map(|r| &r.value) {
            Some(Value::Float(x)) => Some(*x),
            _ => None,
        };
        let flag =
            |name: &str| matches!(values.get(name).map(|r| &r.value), Some(Value::Bool(true)));
        let secret = |name: &str| text(name).map(Secret::new);
        let endpoint = |name: &str| text(name).map(Endpoint);
        let unsigned = |name: &str| int(name).and_then(|n| u64::try_from(n).ok()).unwrap_or(0);

        let provider = text("provider")
            .and_then(|name| ProviderKind::parse(&name))
            .unwrap_or_default();
        Settings {
            provider,
            model: text("model").unwrap_or_else(|| provider.default_model().to_string()),
            temperature: float("temperature"),
            max_tokens: int("max_tokens").and_then(|n| u32::try_from(n).ok()),
            effort: text("effort")
                .and_then(|s| Effort::parse(&s))
                .unwrap_or_default(),
            approval_mode: text("approval_mode")
                .and_then(|s| ApprovalMode::parse(&s))
                .unwrap_or_default(),
            theme: text("theme")
                .and_then(|s| ThemeMode::parse(&s))
                .unwrap_or_default(),
            tui: text("tui")
                .and_then(|s| TuiMode::parse(&s))
                .unwrap_or_default(),
            max_tool_rounds: u32::try_from(unsigned("max_tool_rounds")).unwrap_or(u32::MAX),
            auto_compact: flag("auto_compact"),
            cost_limit: float("cost_limit").unwrap_or(0.0),
            warn_threshold: float("warn_threshold").unwrap_or(0.0),
            api_base_url: endpoint("api_base_url")
                .unwrap_or_else(|| Endpoint(OPENAI_BASE_URL.to_string())),
            anthropic_base_url: endpoint("anthropic_base_url"),
            gemini_base_url: endpoint("gemini_base_url"),
            openai_api: text("openai_api")
                .and_then(|s| OpenAiApi::parse(&s))
                .unwrap_or_default(),
            api_key: secret("api_key"),
            anthropic_api_key: secret("anthropic_api_key"),
            anthropic_auth_token: None,
            gemini_api_key: secret("gemini_api_key"),
            image_model: text("image_model").unwrap_or_default(),
            image_size: text("image_size").unwrap_or_default(),
            image_base_url: endpoint("image_base_url"),
            s2t_model: text("s2t_model").unwrap_or_default(),
            s2t_base_url: endpoint("s2t_base_url"),
            t2s_model: text("t2s_model").unwrap_or_default(),
            t2s_voice: text("t2s_voice").unwrap_or_default(),
            t2s_base_url: endpoint("t2s_base_url"),
            realtime_model: text("realtime_model").unwrap_or_default(),
            realtime_url: endpoint("realtime_url"),
            openclaw_url: endpoint("openclaw_url"),
            openclaw_token: secret("openclaw_token"),
            openclaw_agent: text("openclaw_agent"),
            openclaw_password: secret("openclaw_password"),
            command_timeout_secs: unsigned("command_timeout"),
            mouse: flag("mouse"),
            shell_guard: flag("shell_guard"),
            shell_autofix: text("shell_autofix")
                .and_then(|s| ShellAutofix::parse(&s))
                .unwrap_or_default(),
            mcp_allowlist: match values.get("mcp_allowlist").map(|r| &r.value) {
                Some(Value::List(items)) => items.clone(),
                _ => Vec::new(),
            },
            mcp_servers: BTreeMap::new(),
            hooks: Hooks::default(),
            model_prices: BTreeMap::new(),
            redact_requests: true,
            exec_policy_relaxed: false,
            resolved,
            warnings: Vec::new(),
        }
    }

    /// A copy with one scalar setting replaced for this session.
    fn with_value(&self, name: &'static str, value: Value) -> Settings {
        let mut resolved = self.resolved.clone();
        resolved.0.insert(
            name,
            Resolved {
                value,
                source: Source::Session,
            },
        );
        let mut next = Settings::assemble(resolved);
        next.anthropic_auth_token = self.anthropic_auth_token.clone();
        next.mcp_servers = self.mcp_servers.clone();
        next.hooks = self.hooks.clone();
        next.model_prices = self.model_prices.clone();
        next.redact_requests = self.redact_requests;
        next.exec_policy_relaxed = self.exec_policy_relaxed;
        next.warnings = self.warnings.clone();
        next
    }

    /// A snapshot that uses `model` for the rest of the session. Surrounding
    /// space is dropped; an empty name changes nothing.
    pub fn with_model(&self, model: &str) -> Settings {
        match model.trim() {
            "" => self.clone(),
            model => self.with_value("model", Value::Text(model.to_string())),
        }
    }

    pub fn with_effort(&self, effort: Effort) -> Settings {
        self.with_value("effort", Value::Text(effort.as_str().to_string()))
    }

    pub fn with_approval_mode(&self, mode: ApprovalMode) -> Settings {
        self.with_value("approval_mode", Value::Text(mode.as_str().to_string()))
    }

    /// A snapshot for another provider. A model that was never chosen
    /// explicitly follows to the new provider's default.
    pub fn with_provider(&self, provider: ProviderKind) -> Settings {
        self.with_value("provider", Value::Text(provider.as_str().to_string()))
    }

    /// Stored values that were skipped while loading, and ignored files.
    pub fn warnings(&self) -> &[SettingsWarning] {
        &self.warnings
    }

    /// Every setting with its effective value and where that came from, in
    /// registry order.
    pub fn entries(&self) -> Vec<Entry> {
        KEYS.iter().map(|key| self.entry_for(key)).collect()
    }

    /// One setting by name (case and surrounding space are ignored).
    pub fn entry(&self, name: &str) -> Result<Entry, SettingsError> {
        lookup(name)
            .map(|key| self.entry_for(key))
            .ok_or_else(|| SettingsError::UnknownKey {
                key: name.trim().to_string(),
            })
    }

    fn entry_for(&self, key: &'static KeyDef) -> Entry {
        if key.kind == KeyKind::Structured {
            let summary = match key.name {
                "mcp_servers" => join_names(self.mcp_servers.keys()),
                "model_prices" => join_names(self.model_prices.keys()),
                _ => hooks_summary(&self.hooks),
            };
            return Entry {
                key,
                source: if summary.is_some() {
                    Source::File
                } else {
                    Source::Default
                },
                value: summary,
            };
        }
        match self.resolved.0.get(key.name) {
            Some(found) => Entry {
                key,
                value: Some(match (&found.value, key.kind) {
                    (Value::Text(text), KeyKind::Secret) => shown_secret(key, text),
                    (Value::Text(text), KeyKind::Url { .. }) => Redactor::new().redact_url(text),
                    (Value::List(items), _) if items.is_empty() => {
                        return Entry {
                            key,
                            value: None,
                            source: Source::Default,
                        };
                    }
                    (value, _) => value.to_string(),
                }),
                source: found.source,
            },
            // `model` is the one setting whose default is computed.
            None if key.name == "model" => Entry {
                key,
                value: Some(self.model.clone()),
                source: Source::Default,
            },
            None => Entry {
                key,
                value: None,
                source: Source::Default,
            },
        }
    }

    /// Where requests for `provider` go, without a trailing slash. The OpenAI
    /// URL includes its version segment (`.../v1`); the Anthropic and Gemini
    /// URLs are roots to which the provider appends `/v1/...` or
    /// `/v1beta/...`. `None` only for OpenClaw without a configured gateway.
    ///
    /// Anthropic uses `anthropic_base_url` when set. For configurations made
    /// with 3.x it otherwise falls back to `api_base_url` when that points at
    /// a gateway (neither OpenAI's nor Anthropic's own host). Either way one
    /// trailing `/v1` is removed.
    ///
    /// A Gemini URL given with its version loses it: `/v1beta` anywhere,
    /// and `/v1`, the API's other route, at Google's own host only, because
    /// a gateway may be rooted at a `/v1` of its own.
    pub fn base_url(&self, provider: ProviderKind) -> Option<String> {
        match provider {
            ProviderKind::OpenAi => Some(trim_slashes(self.api_base_url()).to_string()),
            ProviderKind::Anthropic => {
                let is_version = |_: &reqwest::Url, segment: &str| segment == "v1";
                Some(match self.anthropic_base_url() {
                    Some(url) => without_version(url, is_version),
                    None if is_gateway(self.api_base_url()) => {
                        without_version(self.api_base_url(), is_version)
                    }
                    None => ANTHROPIC_BASE_URL.to_string(),
                })
            }
            ProviderKind::Gemini => Some(match self.gemini_base_url() {
                Some(url) => without_version(url, |url, segment| match segment {
                    "v1beta" => true,
                    "v1" => url.host_str() == Some(GEMINI_HOST),
                    _ => false,
                }),
                None => GEMINI_BASE_URL.to_string(),
            }),
            ProviderKind::OpenClaw => self.openclaw_url().map(str::to_string),
        }
    }

    /// Whose service the chat requests of `provider` go to. An OpenClaw
    /// gateway is never a vendor's.
    pub fn endpoint_kind(&self, provider: ProviderKind) -> EndpointKind {
        let vendor_host = match provider {
            ProviderKind::OpenAi => OPENAI_HOST,
            ProviderKind::Anthropic => ANTHROPIC_HOST,
            ProviderKind::Gemini => GEMINI_HOST,
            ProviderKind::OpenClaw => return EndpointKind::Other,
        };
        match self.base_url(provider) {
            Some(url) => EndpointKind::of(&url, vendor_host),
            None => EndpointKind::Other,
        }
    }

    /// True when `provider` talks to its vendor's own service rather than to
    /// a gateway or a local server.
    pub fn uses_vendor_endpoint(&self, provider: ProviderKind) -> bool {
        self.endpoint_kind(provider).is_vendor()
    }

    /// Whether any credential for `provider` is configured: its API key; for
    /// Anthropic the key or the bearer token; for OpenClaw the token or the
    /// password. How each one is sent is the provider's business, which
    /// reads them through their own methods: Anthropic sends key and bearer
    /// token together when both are set, OpenClaw sends token and password
    /// in different fields.
    pub fn has_credential(&self, provider: ProviderKind) -> bool {
        match provider {
            ProviderKind::OpenAi => self.api_key.is_some(),
            ProviderKind::Anthropic => {
                self.anthropic_api_key.is_some() || self.anthropic_auth_token.is_some()
            }
            ProviderKind::Gemini => self.gemini_api_key.is_some(),
            ProviderKind::OpenClaw => {
                self.openclaw_token.is_some() || self.openclaw_password.is_some()
            }
        }
    }

    /// Whether `provider` can be used as configured. A gateway or local
    /// server needs no key; OpenClaw needs its URL and a credential.
    pub fn is_usable(&self, provider: ProviderKind) -> bool {
        match provider {
            ProviderKind::OpenClaw => self.openclaw_url.is_some() && self.has_credential(provider),
            _ => self.has_credential(provider) || !self.uses_vendor_endpoint(provider),
        }
    }

    pub fn image_endpoint(&self) -> String {
        self.media_endpoint(self.image_base_url())
    }

    pub fn s2t_endpoint(&self) -> String {
        self.media_endpoint(self.s2t_base_url())
    }

    pub fn t2s_endpoint(&self) -> String {
        self.media_endpoint(self.t2s_base_url())
    }

    fn media_endpoint(&self, own: Option<&str>) -> String {
        trim_slashes(own.unwrap_or(self.api_base_url())).to_string()
    }

    /// Whether images are made by OpenAI's own service.
    pub fn image_endpoint_kind(&self) -> EndpointKind {
        EndpointKind::of(&self.image_endpoint(), OPENAI_HOST)
    }

    /// Whether files are transcribed by OpenAI's own service.
    pub fn s2t_endpoint_kind(&self) -> EndpointKind {
        EndpointKind::of(&self.s2t_endpoint(), OPENAI_HOST)
    }

    /// Whether speech is made by OpenAI's own service, over HTTP and over
    /// the realtime socket alike: both are on the host of
    /// [`Settings::t2s_endpoint`].
    pub fn t2s_endpoint_kind(&self) -> EndpointKind {
        EndpointKind::of(&self.t2s_endpoint(), OPENAI_HOST)
    }

    /// The WebSocket URL for live transcription: `realtime_url` when set,
    /// otherwise the realtime endpoint of `api_base_url`.
    pub fn realtime_endpoint(&self) -> String {
        match self.realtime_url() {
            Some(url) => url.to_string(),
            None => realtime_of(self.api_base_url()),
        }
    }

    /// Whether live transcription is done by OpenAI's own service.
    pub fn realtime_endpoint_kind(&self) -> EndpointKind {
        EndpointKind::of(&self.realtime_endpoint(), OPENAI_HOST)
    }

    /// The WebSocket URL for speech made over the Realtime API. It is the
    /// realtime endpoint of where the other speech requests go
    /// (`t2s_base_url`, or else `api_base_url`): `realtime_url` is the
    /// address for live transcription only, and a text to read aloud is not
    /// sent to it.
    pub fn t2s_realtime_endpoint(&self) -> String {
        realtime_of(&self.t2s_endpoint())
    }

    /// Every configured credential, for the redactor to mask verbatim.
    pub fn secret_values(&self) -> Vec<&str> {
        [
            &self.api_key,
            &self.anthropic_api_key,
            &self.anthropic_auth_token,
            &self.gemini_api_key,
            &self.openclaw_token,
            &self.openclaw_password,
        ]
        .into_iter()
        .flatten()
        .map(Secret::expose)
        .collect()
    }
}

fn hooks_summary(hooks: &Hooks) -> Option<String> {
    let parts: Vec<String> = HookEvent::ALL
        .into_iter()
        .filter(|event| !hooks.commands(*event).is_empty())
        .map(|event| format!("{event}: {}", hooks.commands(event).len()))
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

fn join_names<'a>(names: impl Iterator<Item = &'a String>) -> Option<String> {
    let names: Vec<&str> = names.map(String::as_str).collect();
    (!names.is_empty()).then(|| names.join(", "))
}

/// The environment without the variables whose values were left out.
struct Hiding<'a> {
    env: &'a dyn Env,
    hidden: &'a [&'static str],
}

impl Env for Hiding<'_> {
    fn var(&self, name: &str) -> Option<String> {
        if self.hidden.contains(&name) {
            return None;
        }
        self.env.var(name)
    }

    fn vars(&self) -> Vec<(String, String)> {
        let mut vars = self.env.vars();
        vars.retain(|(name, _)| !self.hidden.contains(&name.as_str()));
        vars
    }
}

fn switched_off(env: &dyn Env, var: &str) -> bool {
    // Exact and case-sensitive, as in 3.x: anything else keeps the safe default.
    matches!(env.var(var).as_deref(), Some("0" | "false" | "off" | "no"))
}

fn trim_slashes(url: &str) -> &str {
    url.trim_end_matches('/')
}

/// `url` without a trailing slash and without its last path segment when
/// `is_version` takes that segment for an API version, which the provider
/// appends itself. The address is read as a URL, so a query a gateway needs
/// is neither taken for the path nor lost.
fn without_version(url: &str, is_version: impl Fn(&reqwest::Url, &str) -> bool) -> String {
    let trimmed = trim_slashes(url);
    let Ok(mut parsed) = reqwest::Url::parse(trimmed) else {
        return trimmed.to_string();
    };
    let versioned = parsed
        .path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        .is_some_and(|last| is_version(&parsed, last));
    if !versioned {
        return trimmed.to_string();
    }
    if let Ok(mut segments) = parsed.path_segments_mut() {
        segments.pop_if_empty().pop();
    }
    trim_slashes(parsed.as_str()).to_string()
}

/// The realtime endpoint of an OpenAI-style base URL: the same address with
/// a WebSocket scheme and `/realtime` as its last segment, whether or not
/// the base was given with it.
fn realtime_of(base_url: &str) -> String {
    let base = trim_slashes(base_url);
    let base = base.strip_suffix("/realtime").unwrap_or(base);
    let base = match base.split_once("://") {
        Some(("https", rest)) => format!("wss://{rest}"),
        Some(("http", rest)) => format!("ws://{rest}"),
        _ => base.to_string(),
    };
    format!("{base}/realtime")
}

fn host_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_lowercase))
}

/// Whether `api_base_url` names a third-party gateway that 3.x would have
/// used for Anthropic too.
fn is_gateway(api_base_url: &str) -> bool {
    match host_of(api_base_url) {
        Some(host) => {
            host != OPENAI_HOST && host != "anthropic.com" && !host.ends_with(".anthropic.com")
        }
        None => false,
    }
}

fn resolve_key(
    key: &'static KeyDef,
    file: &ConfigFile,
    env: &dyn Env,
    overrides: &Overrides,
    warnings: &mut Vec<SettingsWarning>,
) -> Result<Option<Resolved>, SettingsError> {
    // A bad value is fatal where no 3.x installation can hold one, and for
    // the provider and every endpoint, where falling back to the default
    // would send a key and a conversation to a service the user did not
    // choose. (3.x failed every request on such a value.)
    let strict = !key.legacy || key.name == "provider" || matches!(key.kind, KeyKind::Url { .. });
    let mut reject = |origin: Origin, message: String| -> Result<(), SettingsError> {
        if strict {
            return Err(SettingsError::Invalid {
                key: key.name,
                origin,
                message,
            });
        }
        warnings.push(SettingsWarning {
            key: key.name.to_string(),
            origin,
            message,
        });
        Ok(())
    };

    let flag = match key.name {
        "provider" => overrides.provider.as_deref(),
        "model" => overrides.model.as_deref(),
        "api_key" => overrides.api_key.as_ref().map(Secret::expose),
        "api_base_url" => overrides.api_base_url.as_deref(),
        _ => None,
    };
    if let Some(raw) = flag {
        let flag_name = match key.name {
            "api_key" => "api-key",
            "api_base_url" => "api-base-url",
            name => name,
        };
        let value = key.parse(raw).map_err(|message| SettingsError::Invalid {
            key: key.name,
            origin: Origin::Flag(flag_name),
            message,
        })?;
        return Ok(Some(Resolved {
            value,
            source: Source::Flag,
        }));
    }

    let from_file = match file.get(key.name) {
        Some(yaml) => match file_text(key, yaml).and_then(|raw| match raw {
            Some(raw) => key.parse(&raw).map(Some),
            None => Ok(None),
        }) {
            Ok(value) => value,
            Err(message) => {
                reject(Origin::File(file.path().to_path_buf()), message)?;
                None
            }
        },
        None => None,
    };

    for var in key.env {
        let Some(raw) = env.get(var) else { continue };
        match key.parse(&raw) {
            Ok(Value::List(mut items)) => {
                // The allowlist is the one setting where the environment
                // adds to the file instead of replacing it.
                if let Some(Value::List(stored)) = &from_file {
                    let extra: Vec<String> = items
                        .drain(..)
                        .filter(|item| !stored.contains(item))
                        .collect();
                    items = stored.iter().cloned().chain(extra).collect();
                }
                return Ok(Some(Resolved {
                    value: Value::List(items),
                    source: Source::Env(var),
                }));
            }
            // 3.x took this variable only when it was positive; 0 leaves the
            // decision to the file.
            Ok(Value::Int(0)) if key.name == "max_tool_rounds" => {}
            Ok(value) => {
                return Ok(Some(Resolved {
                    value,
                    source: Source::Env(var),
                }));
            }
            Err(message) => reject(Origin::Env(var), message)?,
        }
    }

    if let Some(value) = from_file {
        return Ok(Some(Resolved {
            value,
            source: Source::File,
        }));
    }
    Ok(default_of(key))
}

fn default_of(key: &KeyDef) -> Option<Resolved> {
    let value = key.parse(key.default?).ok()?;
    Some(Resolved {
        value,
        source: Source::Default,
    })
}

/// The text of a stored value, read as leniently as 3.x did: numbers and
/// booleans are accepted where text is expected and the other way round.
/// `Ok(None)` means the key is present but empty (`model:`), which is unset.
fn file_text(key: &KeyDef, yaml: &Yaml) -> Result<Option<String>, String> {
    let name = key.name;
    match yaml {
        Yaml::Null => Ok(None),
        Yaml::String(text) if text.trim().is_empty() => Ok(None),
        Yaml::String(text) => Ok(Some(text.clone())),
        Yaml::Number(n) => Ok(Some(n.to_string())),
        Yaml::Bool(b) => {
            // YAML 1.1 writers turn a bare `on` / `off` into a boolean.
            let choices = key.choices();
            let text = match b {
                true if choices.contains(&"on") => "on",
                false if choices.contains(&"off") => "off",
                true => "true",
                false => "false",
            };
            Ok(Some(text.to_string()))
        }
        Yaml::Sequence(items) if key.kind == KeyKind::List => {
            let mut names = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Yaml::String(text) => names.push(text.clone()),
                    Yaml::Number(n) => names.push(n.to_string()),
                    _ => return Err(format!("{name} must be a list of names")),
                }
            }
            Ok(Some(names.join(",")))
        }
        _ => Err(format!("{name} must be a single value")),
    }
}

fn yaml_text(yaml: &Yaml) -> Option<String> {
    match yaml {
        Yaml::String(text) => Some(text.clone()),
        Yaml::Number(n) => Some(n.to_string()),
        Yaml::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// The value of a key inside a server or hook entry. 3.x lower-cased every
/// key of the file, so `Command:` is `command:`.
fn field<'a>(mapping: &'a Mapping, name: &str) -> Option<&'a Yaml> {
    mapping
        .iter()
        .find(|(key, _)| {
            key.as_str()
                .is_some_and(|key| key.eq_ignore_ascii_case(name))
        })
        .map(|(_, value)| value)
}

/// Reads `mcp_servers` as leniently as 3.x did. Only an entry without a
/// command is dropped; anything else that is malformed is reported and left
/// out, and the server still starts.
fn parse_mcp_servers(
    yaml: Option<&Yaml>,
    origin: &dyn Fn() -> Origin,
    warnings: &mut Vec<SettingsWarning>,
) -> BTreeMap<String, McpServer> {
    let mut servers = BTreeMap::new();
    let mut warn = |key: &str, message: String| {
        warnings.push(SettingsWarning {
            message: format!("{key}: {message}"),
            key: key.to_string(),
            origin: origin(),
        });
    };
    let entries = match yaml {
        None | Some(Yaml::Null) => return servers,
        Some(Yaml::Mapping(entries)) => entries,
        Some(_) => {
            warn(
                "mcp_servers",
                "expected a mapping of server names".to_string(),
            );
            return servers;
        }
    };
    for (name, spec) in entries {
        let Some(name) = yaml_text(name) else {
            warn("mcp_servers", "server names must be text".to_string());
            continue;
        };
        let path = format!("mcp_servers.{name}");
        let Yaml::Mapping(spec) = spec else {
            warn(&path, "expected `command`, `args` and `env`".to_string());
            continue;
        };
        let Some(command) = field(spec, "command")
            .and_then(yaml_text)
            .filter(|c| !c.trim().is_empty())
        else {
            warn(&path, "`command` is missing".to_string());
            continue;
        };
        let args = match field(spec, "args") {
            None | Some(Yaml::Null) => Vec::new(),
            Some(Yaml::Sequence(items)) if items.iter().all(|item| yaml_text(item).is_some()) => {
                items.iter().filter_map(yaml_text).collect()
            }
            Some(_) => {
                warn(
                    &path,
                    "`args` is not a list of values; the server starts without arguments"
                        .to_string(),
                );
                Vec::new()
            }
        };
        let mut env = BTreeMap::new();
        match field(spec, "env") {
            None | Some(Yaml::Null) => {}
            Some(Yaml::Mapping(vars)) => {
                for (variable, value) in vars {
                    let value = match value {
                        Yaml::Null => Some(String::new()),
                        value => yaml_text(value),
                    };
                    match (yaml_text(variable), value) {
                        (Some(variable), Some(value)) => {
                            env.insert(variable, value);
                        }
                        (Some(variable), None) => {
                            warn(&path, format!("`env.{variable}` is not a single value"));
                        }
                        (None, _) => warn(&path, "a name in `env` is not text".to_string()),
                    }
                }
            }
            Some(_) => warn(
                &path,
                "`env` does not map variable names to values".to_string(),
            ),
        }
        let timeout = match field(spec, "timeout") {
            None | Some(Yaml::Null) => None,
            Some(value) => match yaml_text(value).and_then(|t| t.parse::<u64>().ok()) {
                Some(secs) if secs > 0 => Some(Duration::from_secs(secs)),
                _ => {
                    warn(
                        &path,
                        "`timeout` is not a positive number of seconds; the default applies"
                            .to_string(),
                    );
                    None
                }
            },
        };
        servers.insert(
            name,
            McpServer {
                command,
                args,
                env,
                timeout,
            },
        );
    }
    servers
}

fn parse_hooks(
    yaml: Option<&Yaml>,
    origin: &dyn Fn() -> Origin,
    warnings: &mut Vec<SettingsWarning>,
) -> Hooks {
    let mut hooks = Hooks::default();
    let mut warn = |key: String, message: &str| {
        warnings.push(SettingsWarning {
            message: format!("{key}: {message}"),
            key,
            origin: origin(),
        });
    };
    let events = match yaml {
        None | Some(Yaml::Null) => return hooks,
        Some(Yaml::Mapping(events)) => events,
        Some(_) => {
            warn("hooks".to_string(), "expected a mapping of events");
            return hooks;
        }
    };
    for (name, entries) in events {
        let name = yaml_text(name).unwrap_or_default();
        let Some(event) = HookEvent::parse(&name) else {
            warn(
                format!("hooks.{name}"),
                "unknown event; the events are pre_command, post_command, pre_tool and post_tool",
            );
            continue;
        };
        let Yaml::Sequence(entries) = entries else {
            warn(
                format!("hooks.{event}"),
                "expected a list of `- command: ...` entries",
            );
            continue;
        };
        for (index, entry) in entries.iter().enumerate() {
            let command = match entry {
                Yaml::Mapping(entry) => match field(entry, "command") {
                    Some(Yaml::String(command)) if !command.trim().is_empty() => Some(command),
                    _ => None,
                },
                _ => None,
            };
            match command {
                Some(command) => hooks.commands_mut(event).push(command.clone()),
                None => warn(
                    format!("hooks.{event}[{index}]"),
                    "expected a `command` holding a shell command line",
                ),
            }
        }
    }
    hooks
}

/// Prices are new in 4.0 and decide what a request is billed, so a malformed
/// entry is an error rather than a silently unpriced model.
fn parse_model_prices(
    yaml: Option<&Yaml>,
    origin: &dyn Fn() -> Origin,
) -> Result<BTreeMap<String, ModelPrice>, SettingsError> {
    let invalid = |message: String| SettingsError::Invalid {
        key: "model_prices",
        origin: origin(),
        message,
    };
    let mut prices = BTreeMap::new();
    let entries = match yaml {
        None | Some(Yaml::Null) => return Ok(prices),
        Some(Yaml::Mapping(entries)) => entries,
        Some(_) => {
            return Err(invalid(
                "model_prices must map model ids to prices".to_string(),
            ));
        }
    };
    for (model, spec) in entries {
        let model = yaml_text(model)
            .ok_or_else(|| invalid("model_prices: model ids must be text".to_string()))?;
        let Yaml::Mapping(spec) = spec else {
            return Err(invalid(format!(
                "model_prices.{model} must hold `input` and `output` prices"
            )));
        };
        let price = |field: &str| -> Result<Option<f64>, SettingsError> {
            match spec.get(field) {
                None | Some(Yaml::Null) => Ok(None),
                Some(value) => yaml_text(value)
                    .and_then(|text| text.parse::<f64>().ok())
                    .filter(|price| price.is_finite() && *price >= 0.0)
                    .map(Some)
                    .ok_or_else(|| {
                        invalid(format!(
                            "model_prices.{model}.{field} must be a price in USD per million tokens"
                        ))
                    }),
            }
        };
        let required = |field: &str| {
            price(field)?.ok_or_else(|| invalid(format!("model_prices.{model}.{field} is missing")))
        };
        prices.insert(
            model.clone(),
            ModelPrice {
                input: required("input")?,
                output: required("output")?,
                cached_input: price("cached_input")?,
                cache_write: price("cache_write")?,
            },
        );
    }
    Ok(prices)
}

#[cfg(test)]
mod tests;
