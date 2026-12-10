//! What `doctor` looks at without the network. Each check reads the
//! settings snapshot, the environment or the file system and says in one
//! line what it found and, where something is wrong, what to run.

use std::path::{Path, PathBuf};

use gpterminal_agent::mcp::allowlist;
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::settings::{ApprovalMode, EXEC_POLICY_VAR, ProviderKind, REDACT_VAR, Source};
use gpterminal_core::system::SHELL_VAR;
use gpterminal_core::{Env, Paths, Redactor, Settings};

use super::{Check, Level};
use crate::commands::config;
use crate::commands::setup::shell_rc::{self, Integration};
use crate::commands::setup::state_dir::{self, Probe};
use crate::context::ConfigProblem;
use crate::overview::{Readiness, readiness};

/// Everything the offline checks read.
pub(super) struct Scene<'a> {
    pub settings: &'a Settings,
    pub paths: &'a Paths,
    pub env: &'a dyn Env,
    /// The config file that is read, whether or not it exists.
    pub config_file: PathBuf,
    pub config_problem: Option<&'a ConfigProblem>,
    pub work_dir: Option<PathBuf>,
    /// The shell the user sits in, as `user_shell` names it.
    pub shell: &'a str,
    /// Whether a program of this name can be started.
    pub has_program: &'a dyn Fn(&str) -> bool,
}

/// The checks in report order: the eight 3.x had, under their names, then
/// the ones 4.0 adds.
pub(super) fn offline(scene: &Scene<'_>) -> Vec<Check> {
    let settings = scene.settings;
    let mut checks = vec![
        provider(settings),
        model(settings),
        config_file(scene),
        exec_policy(settings),
        redaction(settings),
        mcp_allowlist(settings),
        git(scene),
    ];
    checks.extend(scene.work_dir.as_deref().map(workspace));
    checks.push(endpoints(settings));
    checks.extend(temperature(settings));
    checks.push(approval_mode(settings));
    #[cfg(unix)]
    checks.push(permissions(scene));
    checks.push(state_dir(scene.paths));
    checks.push(mcp_servers(scene));
    checks.push(shell_integration(scene));
    checks
}

/// The rule is the client's own, through the same function the overview
/// asks. 3.x had a second rule here, which failed a keyless local server
/// and passed an OpenClaw setup without a gateway URL.
fn provider(settings: &Settings) -> Check {
    let provider = settings.provider();
    match readiness(settings) {
        Readiness::Ready(_) if settings.has_credential(provider) => {
            Check::ok("provider", format!("{provider}, credential configured"))
        }
        Readiness::Ready(_) => {
            let endpoint = settings
                .base_url(provider)
                .map(|url| Redactor::new().redact_url(&url))
                .unwrap_or_default();
            Check::ok(
                "provider",
                format!(
                    "{provider}, no credential: {endpoint} is not the vendor's own service and may need none"
                ),
            )
        }
        Readiness::Missing { what, hint } => Check::fail("provider", format!("{what}; {hint}")),
    }
}

/// Which provider's models carry an id that starts like `model`.
fn family_of(model: &str) -> Option<ProviderKind> {
    const FAMILIES: [(ProviderKind, &[&str]); 3] = [
        (
            ProviderKind::OpenAi,
            &["gpt-", "chatgpt-", "o1", "o3", "o4"],
        ),
        (ProviderKind::Anthropic, &["claude-"]),
        (ProviderKind::Gemini, &["gemini-", "models/gemini-"]),
    ];
    FAMILIES
        .iter()
        .find(|(_, prefixes)| prefixes.iter().any(|prefix| model.starts_with(prefix)))
        .map(|(provider, _)| *provider)
}

/// A model id that belongs to another provider is the usual leftover of a
/// changed `provider` setting, and the vendor answers it with "no such
/// model". A gateway or a local server may serve any id, so nothing is said
/// about one.
fn model(settings: &Settings) -> Check {
    let provider = settings.provider();
    let model = settings.model();
    let is_default = settings
        .entry("model")
        .is_ok_and(|entry| entry.source == Source::Default);
    if provider == ProviderKind::OpenClaw {
        return Check::ok("model", "chosen by the gateway's agent");
    }
    match family_of(model) {
        Some(other) if other != provider && settings.uses_vendor_endpoint(provider) => Check::warn(
            "model",
            format!(
                "{model} looks like one of {other}'s models, and the provider is {provider}; \
                 run `gpterminal config unset model` for the default ({}) or `gpterminal config set model <id>`",
                provider.default_model()
            ),
        ),
        _ if is_default => Check::ok("model", format!("{model} (the default for {provider})")),
        _ => Check::ok("model", model),
    }
}

/// A file that does not parse fails the report: every command that talks
/// to a provider refuses to run on it. 3.x called such a file fine and ran
/// on defaults.
fn config_file(scene: &Scene<'_>) -> Check {
    if let Some(problem) = scene.config_problem {
        let detail = match &problem.hint {
            Some(hint) => format!("{}; {hint}", problem.message),
            None => problem.message.clone(),
        };
        return Check::fail("config_file", detail);
    }
    let file = scene.config_file.display();
    let place = if scene.config_file.is_file() {
        file.to_string()
    } else {
        format!("none yet ({file}); the defaults and the environment apply")
    };
    let mut skipped: Vec<String> = scene
        .settings
        .warnings()
        .iter()
        .map(ToString::to_string)
        .collect();
    // `config.yml` stands in for a missing `config.yaml` and is passed over
    // beside one. 3.x made that pair itself, by writing a new `config.yaml`
    // for the user of a `config.yml`.
    let alternate = scene.paths.config_file_alternate();
    if scene.config_file != alternate && scene.config_file.is_file() && alternate.exists() {
        skipped.push(format!(
            "{}: read only when there is no config.yaml, so its settings are not in use; \
             move the ones you want over (ignored)",
            alternate.display()
        ));
    }
    if skipped.is_empty() {
        Check::ok("config_file", place)
    } else {
        Check::warn("config_file", format!("{place}; {}", skipped.join("; ")))
    }
}

fn exec_policy(settings: &Settings) -> Check {
    if settings.exec_policy_relaxed() {
        Check::warn(
            "exec_policy",
            format!(
                "{EXEC_POLICY_VAR} is off: commands that would need a confirmation run without one \
                 (denied commands stay denied); unset the variable"
            ),
        )
    } else {
        Check::ok("exec_policy", "the command-safety policy is enforced")
    }
}

fn redaction(settings: &Settings) -> Check {
    if settings.redact_requests() {
        Check::ok("redaction", "secrets are masked before anything is sent")
    } else {
        Check::warn(
            "redaction",
            format!("{REDACT_VAR} is off: secrets reach the provider unmasked; unset the variable"),
        )
    }
}

/// Without a list every configured server command may start. That is worth
/// a warning only where a server is configured: 3.x warned on every
/// installation, which taught users to read past the line.
fn mcp_allowlist(settings: &Settings) -> Check {
    let allowed = settings.mcp_allowlist();
    let servers = settings.mcp_servers().len();
    if !allowed.is_empty() {
        Check::ok("mcp_allowlist", format!("enforced: {}", allowed.join(", ")))
    } else if servers == 0 {
        Check::ok("mcp_allowlist", "not set; no MCP server is configured")
    } else {
        Check::warn(
            "mcp_allowlist",
            "not set: whatever command a configured MCP server names may start; \
             run `gpterminal config set mcp_allowlist <commands>` to name the ones that may",
        )
    }
}

fn git(scene: &Scene<'_>) -> Check {
    if (scene.has_program)("git") {
        Check::ok("git", "found on PATH")
    } else {
        Check::warn(
            "git",
            "not found on PATH; `commit`, `explain-diff` and `review --staged` need it",
        )
    }
}

fn workspace(dir: &Path) -> Check {
    Check::ok("workspace", dir.display().to_string())
}

/// Where each provider's requests go. A key that would be sent to a host
/// configured for another provider is the one thing warned about: Anthropic
/// without an endpoint of its own inherits a gateway named by
/// `api_base_url`, as it did in the last 3.x.
fn endpoints(settings: &Settings) -> Check {
    let redactor = Redactor::new();
    let listed: Vec<String> = ProviderKind::ALL
        .iter()
        .map(|provider| match settings.base_url(*provider) {
            Some(url) => format!("{provider} {}", redactor.redact_url(&url)),
            None => format!("{provider} not configured"),
        })
        .collect();
    let listed = listed.join(", ");
    match config::gateway_inherited(settings) {
        Some(inherited) => Check::warn(
            "endpoints",
            format!(
                "{listed}; {inherited}; run `gpterminal config set anthropic_base_url <url>` to \
                 send them elsewhere"
            ),
        ),
        None => Check::ok("endpoints", listed),
    }
}

/// Present only when a temperature is configured: whether requests carry
/// it. Nothing says so per request, so this and `config show` are where
/// the user finds out.
fn temperature(settings: &Settings) -> Option<Check> {
    let temperature = settings.temperature()?;
    Some(match config::temperature_without_effect(settings) {
        Some(unsent) => Check::warn("temperature", unsent),
        None => Check::ok("temperature", format!("{temperature}, sent with requests")),
    })
}

fn approval_mode(settings: &Settings) -> Check {
    let mode = settings.approval_mode();
    match mode {
        ApprovalMode::Yolo => Check::warn(
            "approval_mode",
            "yolo: commands and file changes run without asking (denied commands stay denied); \
             run `gpterminal config set approval_mode default` to be asked again",
        ),
        ApprovalMode::AutoEdit => Check::ok(
            "approval_mode",
            "auto-edit: file changes are made without asking, commands are asked about",
        ),
        ApprovalMode::Plan => Check::ok("approval_mode", "plan: nothing is changed or run"),
        ApprovalMode::Default => Check::ok(
            "approval_mode",
            "default: changes and commands are asked about",
        ),
    }
}

/// The state directory and what holds secrets or conversations belong to
/// the owner alone. This build writes them that way; a directory made by
/// hand, or files copied from another machine, may not be.
#[cfg(unix)]
fn permissions(scene: &Scene<'_>) -> Check {
    use std::os::unix::fs::PermissionsExt;

    let paths = scene.paths;
    let private = [
        paths.config_dir().to_path_buf(),
        scene.config_file.clone(),
        paths.sessions_dir(),
        paths.memory_file(),
        paths.chat_transcript_file(),
    ];
    let open: Vec<String> = private
        .iter()
        .filter_map(|path| {
            let mode = std::fs::metadata(path).ok()?.permissions().mode() & 0o777;
            (mode & 0o077 != 0).then(|| format!("{} (mode {mode:03o})", path.display()))
        })
        .collect();
    if open.is_empty() {
        Check::ok(
            "permissions",
            "the state directory, the config file and the saved conversations are the owner's alone",
        )
    } else {
        Check::warn(
            "permissions",
            format!(
                "open to other users of this machine: {}; run `chmod -R go-rwx {}`",
                open.join(", "),
                shell_word(&paths.config_dir().to_string_lossy())
            ),
        )
    }
}

/// `text` as one word of a POSIX shell command line.
pub(in crate::commands) fn shell_word(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+:@%".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// Whether sessions, usage and settings can be saved.
fn state_dir(paths: &Paths) -> Check {
    const UNSAVED: &str = "sessions, usage and settings will not be saved";
    let dir = paths.config_dir();
    let shown = dir.display();
    match state_dir::probe(dir) {
        Probe::Writable => Check::ok("state_dir", format!("{shown} is writable")),
        Probe::Creatable => Check::ok(
            "state_dir",
            format!("{shown} does not exist yet and can be created"),
        ),
        Probe::NotADirectory(found) if found == dir => Check::warn(
            "state_dir",
            format!(
                "{shown} is not a directory; {UNSAVED} until it is moved away or {CONFIG_DIR_VAR} names another place"
            ),
        ),
        Probe::NotADirectory(found) => Check::warn(
            "state_dir",
            format!(
                "{shown} cannot be created, because {} is not a directory; {UNSAVED} until {CONFIG_DIR_VAR} names another place",
                found.display()
            ),
        ),
        Probe::Refused { at, error } => Check::warn(
            "state_dir",
            format!("{} cannot be written to ({error}); {UNSAVED}", at.display()),
        ),
    }
}

/// Every configured server command must be startable and, where a list
/// limits them, be on it. A server that fails either test is skipped with
/// a warning when a conversation starts; here it is found beforehand.
fn mcp_servers(scene: &Scene<'_>) -> Check {
    let settings = scene.settings;
    let servers = settings.mcp_servers();
    if servers.is_empty() {
        return Check::ok("mcp_servers", "none configured");
    }
    let unusable: Vec<String> = servers
        .iter()
        .filter_map(|(name, server)| {
            if let Err(refused) = allowlist::check(settings.mcp_allowlist(), &server.command) {
                Some(format!(
                    "{name}: `{}` is not on the allowlist",
                    refused.base
                ))
            } else if !(scene.has_program)(&server.command) {
                Some(format!("{name}: `{}` was not found", server.command))
            } else {
                None
            }
        })
        .collect();
    if unusable.is_empty() {
        let names: Vec<&str> = servers.keys().map(String::as_str).collect();
        Check::ok("mcp_servers", names.join(", "))
    } else {
        Check::warn("mcp_servers", unusable.join("; "))
    }
}

/// Whether the shell the user sits in gets the aliases, the Ctrl+G binding
/// and the hook `fix` relies on.
fn shell_integration(scene: &Scene<'_>) -> Check {
    const NAME: &str = "shell_integration";
    let shell = scene.shell;
    let startup = match shell_rc::inspect(shell, scene.paths, scene.env) {
        Integration::BuiltIn => return Check::ok(NAME, format!("built into {shell}")),
        Integration::Unsupported => {
            return Check::warn(
                NAME,
                format!(
                    "none for the shell {shell}; `gpterminal init --help` lists the shells that have one"
                ),
            );
        }
        Integration::Loadable(startup) => startup,
    };
    let init_name = shell_rc::name_of(startup.shell);
    // The script exports the name of the shell it was loaded into.
    if scene.env.get(SHELL_VAR).as_deref() == Some(init_name) {
        return Check::ok(NAME, format!("loaded in this {shell} session"));
    }
    if let Some(file) = &startup.loaded_by {
        return Check::ok(
            NAME,
            format!(
                "{shell} loads it from {}",
                shell_rc::shown(file, scene.paths)
            ),
        );
    }
    let line = shell_rc::line(startup.shell);
    let place = match &startup.file {
        Some(file) => shell_rc::shown(file, scene.paths),
        None => "the file `$PROFILE` names".to_string(),
    };
    Check::warn(
        NAME,
        format!("not loaded by {shell}; run `gpterminal setup`, or add `{line}` to {place}"),
    )
}

impl Check {
    pub(super) fn ok(name: &'static str, detail: impl Into<String>) -> Check {
        Check::new(name, Level::Ok, detail)
    }

    pub(super) fn warn(name: &'static str, detail: impl Into<String>) -> Check {
        Check::new(name, Level::Warn, detail)
    }

    pub(super) fn fail(name: &'static str, detail: impl Into<String>) -> Check {
        Check::new(name, Level::Fail, detail)
    }

    fn new(name: &'static str, status: Level, detail: impl Into<String>) -> Check {
        Check {
            name,
            status,
            detail: detail.into(),
        }
    }
}
