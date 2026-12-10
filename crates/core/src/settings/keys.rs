//! The registry of settings: one entry per key of `config.yaml`, with its
//! type, default, environment variables and validation. `config get`, `set`,
//! `unset` and `list`, the setup flow, serve's `config_*` requests and the
//! loader all go through it, so a value is checked the same way everywhere.

use std::fmt;

/// What a setting holds and what a valid value looks like.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum KeyKind {
    /// Any non-empty text.
    Text,
    /// Text that is never shown in full.
    Secret,
    Url {
        schemes: &'static [&'static str],
    },
    Int {
        min: i64,
    },
    /// A finite number in `min..=max`.
    Float {
        min: f64,
        max: f64,
    },
    Bool,
    Choice(&'static [&'static str]),
    /// A list of names; written on the command line separated by commas.
    List,
    /// Nested data (`mcp_servers`, `hooks`, `model_prices`) that is edited in
    /// the file itself.
    Structured,
}

/// A validated value of a scalar or list setting.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Text(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    List(Vec<String>),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Text(text) => f.write_str(text),
            Value::Int(n) => write!(f, "{n}"),
            Value::Float(x) => write!(f, "{x}"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::List(items) => f.write_str(&items.join(", ")),
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct KeyDef {
    pub name: &'static str,
    pub kind: KeyKind,
    /// The built-in value, in the form `config set` accepts. `None` means the
    /// setting is unset by default (`model` then follows the provider).
    pub default: Option<&'static str>,
    /// Environment variables that override the file, first match wins.
    pub env: &'static [&'static str],
    pub description: &'static str,
    /// The key existed in 3.x, which never validated what it read. A bad
    /// value found in a file or the environment is then reported and skipped
    /// instead of stopping the program. Keys new in 4.0 are strict.
    pub legacy: bool,
}

impl KeyDef {
    pub fn is_secret(&self) -> bool {
        self.kind == KeyKind::Secret
    }

    /// The accepted values of a choice setting.
    pub fn choices(&self) -> &'static [&'static str] {
        match self.kind {
            KeyKind::Choice(choices) => choices,
            _ => &[],
        }
    }

    /// Validates text as typed by a user and returns the value to store.
    /// The error is a complete message naming the key.
    pub fn parse(&self, raw: &str) -> Result<Value, String> {
        let name = self.name;
        let text = raw.trim();
        match self.kind {
            KeyKind::Text | KeyKind::Secret => {
                if text.is_empty() {
                    return Err(format!("{name} must not be empty"));
                }
                Ok(Value::Text(text.to_string()))
            }
            KeyKind::Url { schemes } => {
                let valid = reqwest::Url::parse(text).is_ok_and(|url| {
                    schemes.contains(&url.scheme()) && url.host_str().is_some_and(|h| !h.is_empty())
                });
                if !valid {
                    return Err(format!(
                        "{name} must be a URL starting with {}",
                        any_of(schemes, "://")
                    ));
                }
                Ok(Value::Text(text.to_string()))
            }
            KeyKind::Int { min } => {
                let n: i64 = text
                    .parse()
                    .map_err(|_| format!("{name} must be an integer"))?;
                if n < min {
                    return Err(format!("{name} must be {min} or greater"));
                }
                Ok(Value::Int(n))
            }
            KeyKind::Float { min, max } => {
                let x: f64 = text
                    .parse()
                    .map_err(|_| format!("{name} must be a number"))?;
                if !x.is_finite() || x < min || x > max {
                    return Err(if max.is_finite() {
                        format!("{name} must be between {min} and {max}")
                    } else {
                        format!("{name} must be a number, {min} or greater")
                    });
                }
                Ok(Value::Float(x))
            }
            KeyKind::Bool => match text {
                // The spellings Go's strconv.ParseBool took in 3.x.
                "1" | "t" | "T" | "true" | "TRUE" | "True" => Ok(Value::Bool(true)),
                "0" | "f" | "F" | "false" | "FALSE" | "False" => Ok(Value::Bool(false)),
                _ => Err(format!("{name} must be true or false")),
            },
            KeyKind::Choice(choices) => {
                let lower = text.to_lowercase();
                if !choices.contains(&lower.as_str()) {
                    return Err(format!("{name} must be one of: {}", choices.join(", ")));
                }
                Ok(Value::Text(lower))
            }
            KeyKind::List => Ok(Value::List(
                text.split(',')
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_string)
                    .collect(),
            )),
            KeyKind::Structured => Err(format!(
                "{name} holds nested data; edit it in the config file"
            )),
        }
    }
}

fn any_of(items: &[&str], suffix: &str) -> String {
    let items: Vec<String> = items.iter().map(|item| format!("{item}{suffix}")).collect();
    match items.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => items.concat(),
    }
}

pub const PROVIDERS: &[&str] = &["openai", "anthropic", "gemini", "openclaw"];
pub const EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "max"];
pub const APPROVAL_MODES: &[&str] = &["plan", "default", "auto-edit", "yolo"];
pub const THEMES: &[&str] = &["auto", "dark", "light"];
pub const TUI_MODES: &[&str] = &["auto", "on", "off"];
pub const OPENAI_APIS: &[&str] = &["auto", "responses", "chat"];
pub const SHELL_AUTOFIX_MODES: &[&str] = &["off", "hint", "auto"];

const HTTP: KeyKind = KeyKind::Url {
    schemes: &["http", "https"],
};
const HTTP_OR_WS: KeyKind = KeyKind::Url {
    schemes: &["http", "https", "ws", "wss"],
};

const fn key(
    name: &'static str,
    kind: KeyKind,
    default: Option<&'static str>,
    env: &'static [&'static str],
    description: &'static str,
    legacy: bool,
) -> KeyDef {
    KeyDef {
        name,
        kind,
        default,
        env,
        description,
        legacy,
    }
}

/// Every setting, in the order `config list` prints them. The first eighteen
/// are the 3.x registry in its original order, which scripts and GUI clients
/// of `config list` and serve's `config_list` have seen for a long time.
pub const KEYS: &[KeyDef] = &[
    key(
        "provider",
        KeyKind::Choice(PROVIDERS),
        Some("openai"),
        &["GPTERMINAL_PROVIDER"],
        "AI provider",
        true,
    ),
    key(
        "model",
        KeyKind::Text,
        None,
        &["GPTERMINAL_MODEL", "OPENAI_MODEL"],
        "Chat model (default depends on the provider)",
        true,
    ),
    key(
        "temperature",
        KeyKind::Float { min: 0.0, max: 2.0 },
        None,
        &[],
        "Sampling temperature, 0 to 2 (sent only where the model accepts it)",
        true,
    ),
    key(
        "max_tokens",
        KeyKind::Int { min: 1 },
        None,
        &[],
        "Cap on visible output tokens per reply (unset = provider default)",
        true,
    ),
    key(
        "effort",
        KeyKind::Choice(EFFORTS),
        Some("none"),
        &["GPTERMINAL_EFFORT"],
        "Reasoning effort",
        true,
    ),
    key(
        "approval_mode",
        KeyKind::Choice(APPROVAL_MODES),
        Some("default"),
        &["GPTERMINAL_APPROVAL_MODE"],
        "What tools may do without asking",
        true,
    ),
    key(
        "theme",
        KeyKind::Choice(THEMES),
        Some("auto"),
        &["GPTERMINAL_THEME"],
        "Terminal background the colours are tuned for",
        true,
    ),
    key(
        "tui",
        KeyKind::Choice(TUI_MODES),
        Some("auto"),
        &["GPTERMINAL_TUI"],
        "Full-screen interface for chat and code",
        true,
    ),
    key(
        "max_tool_rounds",
        KeyKind::Int { min: 0 },
        Some("0"),
        &["GPTERMINAL_MAX_TOOL_ROUNDS"],
        "Tool rounds allowed per turn (0 = 200)",
        true,
    ),
    key(
        "auto_compact",
        KeyKind::Bool,
        Some("false"),
        &[],
        "Summarise the conversation when the context window fills up",
        true,
    ),
    key(
        "cost_limit",
        KeyKind::Float {
            min: 0.0,
            max: f64::INFINITY,
        },
        Some("0"),
        &[],
        "Monthly cost limit in USD (0 = unlimited)",
        true,
    ),
    key(
        "warn_threshold",
        KeyKind::Float {
            min: 0.0,
            max: 100.0,
        },
        Some("80"),
        &[],
        "Warn at this percentage of the cost limit",
        true,
    ),
    key(
        "api_base_url",
        HTTP,
        Some(super::OPENAI_BASE_URL),
        &["OPENAI_API_BASE_URL"],
        "Base URL of the OpenAI or OpenAI-compatible API",
        true,
    ),
    key(
        "api_key",
        KeyKind::Secret,
        None,
        &["OPENAI_API_KEY"],
        "OpenAI API key",
        true,
    ),
    key(
        "anthropic_api_key",
        KeyKind::Secret,
        None,
        &["ANTHROPIC_API_KEY"],
        "Anthropic API key",
        true,
    ),
    key(
        "gemini_api_key",
        KeyKind::Secret,
        None,
        &["GEMINI_API_KEY"],
        "Gemini API key",
        true,
    ),
    key(
        "image_model",
        KeyKind::Text,
        Some("gpt-image-2.6-flare"),
        &[],
        "Image generation model",
        true,
    ),
    key(
        "image_size",
        KeyKind::Text,
        Some("1024x1024"),
        &[],
        "Image size",
        true,
    ),
    key(
        "anthropic_base_url",
        HTTP,
        None,
        &["ANTHROPIC_BASE_URL"],
        "Base URL of the Anthropic API or a compatible gateway",
        false,
    ),
    key(
        "gemini_base_url",
        HTTP,
        None,
        &["GEMINI_BASE_URL"],
        "Base URL of the Gemini API",
        false,
    ),
    key(
        "openai_api",
        KeyKind::Choice(OPENAI_APIS),
        Some("auto"),
        &[],
        "OpenAI wire format (auto = Responses for api.openai.com, Chat Completions elsewhere)",
        false,
    ),
    key(
        "image_base_url",
        HTTP,
        None,
        &[],
        "Base URL for image generation (default: api_base_url)",
        true,
    ),
    key(
        "s2t_model",
        KeyKind::Text,
        Some("gpt-transcribe"),
        &[],
        "Speech-to-text model",
        true,
    ),
    key(
        "s2t_base_url",
        HTTP,
        None,
        &[],
        "Base URL for speech-to-text (default: api_base_url)",
        true,
    ),
    key(
        "t2s_model",
        KeyKind::Text,
        Some("gpt-4o-mini-tts"),
        &[],
        "Text-to-speech model",
        true,
    ),
    key(
        "t2s_voice",
        KeyKind::Text,
        Some("marin"),
        &[],
        "Text-to-speech voice",
        true,
    ),
    key(
        "t2s_base_url",
        HTTP,
        None,
        &[],
        "Base URL for text-to-speech (default: api_base_url)",
        true,
    ),
    key(
        "realtime_model",
        KeyKind::Text,
        Some("gpt-live-transcribe"),
        &[],
        "Live transcription model",
        true,
    ),
    key(
        "realtime_url",
        HTTP_OR_WS,
        None,
        &[],
        "WebSocket URL for live transcription (default: derived from api_base_url)",
        true,
    ),
    key(
        "openclaw_url",
        HTTP_OR_WS,
        None,
        &["OPENCLAW_URL"],
        "OpenClaw gateway URL",
        true,
    ),
    key(
        "openclaw_token",
        KeyKind::Secret,
        None,
        &["OPENCLAW_TOKEN"],
        "OpenClaw gateway token",
        true,
    ),
    key(
        "openclaw_agent",
        KeyKind::Text,
        None,
        &["OPENCLAW_AGENT"],
        "OpenClaw agent name",
        true,
    ),
    key(
        "openclaw_password",
        KeyKind::Secret,
        None,
        &["OPENCLAW_PASSWORD"],
        "OpenClaw password",
        true,
    ),
    key(
        "command_timeout",
        KeyKind::Int { min: 0 },
        Some("120"),
        &[],
        "Seconds a command run for the model may take (0 = no limit)",
        false,
    ),
    key(
        "mouse",
        KeyKind::Bool,
        Some("true"),
        &[],
        "Scroll the full-screen interface with the mouse wheel",
        false,
    ),
    key(
        "shell_guard",
        KeyKind::Bool,
        Some("true"),
        &[],
        "Ask before gptsh runs a typed command the policy would deny",
        false,
    ),
    key(
        "shell_autofix",
        KeyKind::Choice(SHELL_AUTOFIX_MODES),
        Some("hint"),
        &[],
        "What gptsh does when a command fails",
        false,
    ),
    key(
        "mcp_allowlist",
        KeyKind::List,
        None,
        &["GPTERMINAL_MCP_ALLOWLIST"],
        "Commands MCP servers may be started with (empty = any)",
        false,
    ),
    key(
        "mcp_servers",
        KeyKind::Structured,
        None,
        &[],
        "MCP servers to start",
        true,
    ),
    key(
        "hooks",
        KeyKind::Structured,
        None,
        &[],
        "Commands to run around commands and tools",
        true,
    ),
    key(
        "model_prices",
        KeyKind::Structured,
        None,
        &[],
        "Prices per million tokens for models missing from the built-in table",
        false,
    ),
];

/// Finds a setting by name; surrounding space and letter case are ignored.
pub fn lookup(name: &str) -> Option<&'static KeyDef> {
    let name = name.trim().to_lowercase();
    KEYS.iter().find(|key| key.name == name)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn the_3x_registry_comes_first_in_its_original_order() {
        let first: Vec<_> = KEYS.iter().take(18).map(|key| key.name).collect();
        assert_eq!(
            first,
            [
                "provider",
                "model",
                "temperature",
                "max_tokens",
                "effort",
                "approval_mode",
                "theme",
                "tui",
                "max_tool_rounds",
                "auto_compact",
                "cost_limit",
                "warn_threshold",
                "api_base_url",
                "api_key",
                "anthropic_api_key",
                "gemini_api_key",
                "image_model",
                "image_size",
            ]
        );
    }

    #[test]
    fn names_are_unique_lower_case_and_defaults_are_valid() {
        let mut seen = BTreeSet::new();
        for key in KEYS {
            assert!(seen.insert(key.name), "{} is listed twice", key.name);
            assert_eq!(key.name, key.name.to_lowercase());
            assert!(!key.description.is_empty());
            if let Some(default) = key.default {
                let value = key.parse(default).unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(
                    value.to_string(),
                    default,
                    "default of {} is not canonical",
                    key.name
                );
            }
        }
    }

    #[test]
    fn lookup_ignores_case_and_surrounding_space() {
        assert_eq!(lookup(" Theme ").map(|key| key.name), Some("theme"));
        assert_eq!(lookup("API_KEY").map(|key| key.name), Some("api_key"));
        assert_eq!(lookup("no_such_key"), None);
    }

    fn parse(name: &str, raw: &str) -> Result<Value, String> {
        lookup(name).unwrap().parse(raw)
    }

    #[test]
    fn choices_are_lower_cased_and_checked() {
        assert_eq!(
            parse("provider", " Anthropic "),
            Ok(Value::Text("anthropic".into()))
        );
        assert_eq!(
            parse("approval_mode", "AUTO-EDIT"),
            Ok(Value::Text("auto-edit".into()))
        );
        assert_eq!(
            parse("provider", "claude"),
            Err("provider must be one of: openai, anthropic, gemini, openclaw".into())
        );
        assert_eq!(
            parse("shell_autofix", "always"),
            Err("shell_autofix must be one of: off, hint, auto".into())
        );
    }

    #[test]
    fn numbers_are_range_checked() {
        assert_eq!(parse("temperature", "0"), Ok(Value::Float(0.0)));
        assert_eq!(parse("temperature", "2"), Ok(Value::Float(2.0)));
        for bad in ["9", "-0.1", "NaN", "inf"] {
            assert_eq!(
                parse("temperature", bad),
                Err("temperature must be between 0 and 2".into()),
                "{bad}"
            );
        }
        assert_eq!(
            parse("temperature", "hot"),
            Err("temperature must be a number".into())
        );
        for bad in ["NaN", "-inf", "inf", "-1"] {
            assert_eq!(
                parse("cost_limit", bad),
                Err("cost_limit must be a number, 0 or greater".into()),
                "{bad}"
            );
        }
        assert_eq!(
            parse("warn_threshold", "101"),
            Err("warn_threshold must be between 0 and 100".into())
        );
        assert_eq!(parse("max_tokens", "4096"), Ok(Value::Int(4096)));
        assert_eq!(
            parse("max_tokens", "0"),
            Err("max_tokens must be 1 or greater".into())
        );
        assert_eq!(
            parse("max_tokens", "-5"),
            Err("max_tokens must be 1 or greater".into())
        );
        assert_eq!(
            parse("max_tokens", "4k"),
            Err("max_tokens must be an integer".into())
        );
        assert_eq!(parse("command_timeout", "0"), Ok(Value::Int(0)));
    }

    #[test]
    fn booleans_take_the_3x_spellings_only() {
        for yes in ["1", "t", "T", "true", "TRUE", "True"] {
            assert_eq!(parse("auto_compact", yes), Ok(Value::Bool(true)), "{yes}");
        }
        for no in ["0", "f", "F", "false", "FALSE", "False"] {
            assert_eq!(parse("auto_compact", no), Ok(Value::Bool(false)), "{no}");
        }
        assert_eq!(
            parse("mouse", "yes"),
            Err("mouse must be true or false".into())
        );
    }

    #[test]
    fn urls_need_an_allowed_scheme_and_a_host() {
        assert_eq!(
            parse("api_base_url", " http://localhost:11434/v1 "),
            Ok(Value::Text("http://localhost:11434/v1".into()))
        );
        for bad in [
            "notaurl",
            "ftp://example.com",
            "http://",
            "wss://gw.example",
        ] {
            assert_eq!(
                parse("api_base_url", bad),
                Err("api_base_url must be a URL starting with http:// or https://".into()),
                "{bad}"
            );
        }
        assert_eq!(
            parse("openclaw_url", "wss://gw.example:18789"),
            Ok(Value::Text("wss://gw.example:18789".into()))
        );
        assert_eq!(
            parse("openclaw_url", "gw.example"),
            Err(
                "openclaw_url must be a URL starting with http://, https://, ws:// or wss://"
                    .into()
            )
        );
    }

    #[test]
    fn text_is_trimmed_and_must_not_be_empty() {
        assert_eq!(
            parse("model", "  gpt-6-luna "),
            Ok(Value::Text("gpt-6-luna".into()))
        );
        assert_eq!(parse("model", "   "), Err("model must not be empty".into()));
        assert_eq!(
            parse("api_key", ""),
            Err("api_key must not be empty".into())
        );
    }

    #[test]
    fn lists_split_on_commas() {
        assert_eq!(
            parse("mcp_allowlist", " npx, uvx ,,node"),
            Ok(Value::List(vec!["npx".into(), "uvx".into(), "node".into()]))
        );
        assert_eq!(parse("mcp_allowlist", ""), Ok(Value::List(vec![])));
    }

    #[test]
    fn structured_keys_are_not_settable_from_text() {
        assert_eq!(
            parse("mcp_servers", "x"),
            Err("mcp_servers holds nested data; edit it in the config file".into())
        );
    }
}
