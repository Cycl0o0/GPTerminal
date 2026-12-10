//! What a command is handed: the settings snapshot, where files live, the
//! terminal, the usage tracker, and the way to a model client. It is built
//! once per invocation from the global options and passed down by reference;
//! nothing in it changes afterwards.

use std::path::PathBuf;
use std::sync::Arc;

use gpterminal_ai::Client;
use gpterminal_core::settings::{Origin, Overrides, SettingsError};
use gpterminal_core::{
    Clock, Env, Explain, Failure, Paths, Redactor, Settings, SettingsStore, SystemInfo,
    UsageTracker,
};
use gpterminal_ui::Term;
use tokio::sync::OnceCell;

use crate::interrupt::Interrupts;

/// The settings of an invocation. They are read before the terminal is set
/// up, because the terminal's theme is one of them.
#[derive(Debug)]
pub struct LoadedSettings {
    pub paths: Paths,
    pub settings: Settings,
    /// Set when the config file, a value in it or an environment variable
    /// could not be used. `settings` then holds what the rest gives.
    pub problem: Option<ConfigProblem>,
}

/// Why a setting is being ignored, in the words shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigProblem {
    pub message: String,
    pub hint: Option<String>,
    caution: String,
}

impl ConfigProblem {
    fn of(error: &SettingsError) -> ConfigProblem {
        let (ignored, detail) = match error {
            SettingsError::Invalid {
                key,
                origin: Origin::File(path),
                message,
            } => (format!("{key} in {}", path.display()), message.clone()),
            SettingsError::Invalid {
                origin: Origin::Env(var),
                message,
                ..
            } => ((*var).to_string(), message.clone()),
            other => ("the config file".to_string(), other.to_string()),
        };
        ConfigProblem {
            message: error.to_string(),
            hint: error.hint(),
            caution: format!("ignoring {ignored}: {detail}"),
        }
    }

    /// The error for a command that cannot work without the settings the
    /// user chose.
    pub fn failure(&self) -> Failure {
        let failure = Failure::new(self.message.clone());
        match &self.hint {
            Some(hint) => failure.with_hint(hint.clone()),
            None => failure,
        }
    }

    /// The caution a command that runs anyway shows: what it ignores and why.
    pub fn caution(&self) -> &str {
        &self.caution
    }
}

/// Reads the config file and layers the environment and `overrides` on top.
///
/// A file that cannot be read or parsed, a value in it that is not valid
/// and an environment variable with an invalid value do not stop the
/// program here: `doctor`, `config`, `risk` and the commands
/// that only touch saved state must still run, so the first problem is kept
/// beside settings made without the offending value. Every command that
/// talks to a provider refuses to run on them. A bad value on the command
/// line is an error at once, since it is a mistake in what was just typed.
pub fn load_settings(env: &dyn Env, overrides: &Overrides) -> Result<LoadedSettings, Failure> {
    let paths = Paths::resolve(env)?;
    let (settings, problem) =
        Settings::load_leaving_out(&paths, env, overrides).map_err(settings_failure)?;
    Ok(LoadedSettings {
        paths,
        settings,
        problem: problem.as_ref().map(ConfigProblem::of),
    })
}

/// A bad value of a global option is a mistake on the command line, and
/// exits like any other.
fn settings_failure(error: SettingsError) -> Failure {
    let from_flag = matches!(
        error,
        SettingsError::Invalid {
            origin: Origin::Flag(_),
            ..
        }
    );
    let failure = Failure::from(error);
    if from_flag {
        failure.with_exit_code(gpterminal_core::error::exit::USAGE)
    } else {
        failure
    }
}

pub struct Ctx {
    pub paths: Paths,
    pub env: Arc<dyn Env>,
    pub clock: Clock,
    pub term: Term,
    /// The snapshot for this invocation: file, environment and global
    /// options merged. A session that changes a setting (`/model`) makes its
    /// own snapshot from this one.
    pub settings: Settings,
    /// Where `config set` and the setup flow write.
    pub store: SettingsStore,
    pub usage: Arc<UsageTracker>,
    /// Masks the secrets of the settings and the environment. Model requests
    /// are masked by the client; this is for reports and logs.
    pub redactor: Redactor,
    pub interrupts: Interrupts,
    config_problem: Option<ConfigProblem>,
    system: OnceCell<SystemInfo>,
}

// Commands hold `&Ctx` across awaits and share it with the tasks they start,
// so it must stay usable from any thread; this fails to compile when a field
// is added that is not.
const _: fn() = || {
    fn usable_from_any_thread<T: Send + Sync>() {}
    usable_from_any_thread::<Ctx>();
};

impl Ctx {
    pub fn new(
        loaded: LoadedSettings,
        env: Arc<dyn Env>,
        term: Term,
        interrupts: Interrupts,
    ) -> Ctx {
        let LoadedSettings {
            paths,
            settings,
            problem,
        } = loaded;
        let clock = Clock::system();
        Ctx {
            store: SettingsStore::new(&paths),
            usage: Arc::new(UsageTracker::new(&paths, &settings, clock.clone())),
            redactor: Redactor::for_session(env.as_ref(), &settings),
            paths,
            env,
            clock,
            term,
            settings,
            interrupts,
            config_problem: problem,
            system: OnceCell::new(),
        }
    }

    /// Why a setting is being ignored, when one is.
    pub fn config_problem(&self) -> Option<&ConfigProblem> {
        self.config_problem.as_ref()
    }

    /// Fails when a setting could not be used. Anything that talks to a
    /// provider goes through here first: running without it would send a
    /// conversation to a service the user may not have chosen.
    pub fn require_config(&self) -> Result<(), Failure> {
        match &self.config_problem {
            Some(problem) => Err(problem.failure()),
            None => Ok(()),
        }
    }

    /// The chat client for this invocation's settings.
    pub fn client(&self) -> anyhow::Result<Client> {
        self.client_for(&self.settings)
    }

    /// The chat client for a snapshot changed during a session.
    pub fn client_for(&self, settings: &Settings) -> anyhow::Result<Client> {
        self.require_config()?;
        let http = gpterminal_core::http::client()?;
        Ok(gpterminal_ai::connect(
            settings,
            http,
            self.redactor.clone(),
            self.usage.clone(),
        )?)
    }

    /// What this machine is, for system prompts. Detected on first use: a
    /// cold cache starts a few helper processes, which commands that never
    /// talk to a model should not pay for.
    pub async fn system(&self) -> &SystemInfo {
        self.system
            .get_or_init(|| async {
                let work_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let (paths, env, clock) =
                    (self.paths.clone(), self.env.clone(), self.clock.clone());
                let dir = work_dir.clone();
                let probe = tokio::task::spawn_blocking(move || {
                    SystemInfo::detect(&paths, env.as_ref(), &clock, &dir)
                });
                match probe.await {
                    Ok(info) => info,
                    Err(error) => match error.try_into_panic() {
                        Ok(panic) => std::panic::resume_unwind(panic),
                        // The runtime is shutting down and never started the
                        // probe: run it here.
                        Err(_) => SystemInfo::detect(
                            &self.paths,
                            self.env.as_ref(),
                            &self.clock,
                            &work_dir,
                        ),
                    },
                }
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpterminal_ai::AiError;
    use gpterminal_core::MapEnv;
    use gpterminal_core::paths::CONFIG_DIR_VAR;
    use gpterminal_core::settings::{Effort, ProviderKind};
    use gpterminal_ui::Capture;

    use super::*;

    fn env_in(home: &Path) -> MapEnv {
        MapEnv::new().with(CONFIG_DIR_VAR, home.to_string_lossy())
    }

    fn ctx(env: MapEnv) -> Ctx {
        let loaded = load_settings(&env, &Overrides::default()).expect("settings load");
        Ctx::new(
            loaded,
            Arc::new(env),
            Capture::plain().term().clone(),
            Interrupts::new(),
        )
    }

    #[test]
    fn a_broken_file_is_kept_as_a_problem_while_environment_and_options_apply() {
        let home = tempfile::tempdir().expect("tempdir");
        std::fs::write(home.path().join("config.yaml"), "model: [unclosed\n").expect("write");
        let env = env_in(home.path()).with("GPTERMINAL_EFFORT", "high");
        let overrides = Overrides {
            model: Some("from-flag".into()),
            ..Overrides::default()
        };

        let loaded = load_settings(&env, &overrides).expect("the file does not stop loading");
        let problem = loaded.problem.expect("the file is reported");
        assert!(problem.message.contains("is not a valid settings file"));
        assert!(
            problem
                .hint
                .is_some_and(|hint| hint.starts_with("fix line"))
        );
        assert_eq!(loaded.settings.model(), "from-flag");
        assert_eq!(loaded.settings.effort(), Effort::High);
        assert_eq!(loaded.settings.provider(), ProviderKind::OpenAi);
    }

    #[test]
    fn a_bad_value_in_the_file_is_left_out_and_the_rest_of_the_file_applies() {
        let home = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            home.path().join("config.yaml"),
            "model: kept\ncommand_timeout: soon\n",
        )
        .expect("write");
        let loaded = load_settings(&env_in(home.path()), &Overrides::default()).expect("loads");
        let problem = loaded.problem.expect("the value is reported");
        assert!(
            problem.message.contains("command_timeout"),
            "{}",
            problem.message
        );
        assert!(
            problem
                .caution()
                .starts_with("ignoring command_timeout in "),
            "{}",
            problem.caution()
        );
        assert_eq!(loaded.settings.model(), "kept");
        assert_eq!(
            loaded.settings.command_timeout(),
            Some(std::time::Duration::from_secs(120))
        );
    }

    #[test]
    fn a_bad_global_option_is_a_usage_failure_and_a_bad_variable_a_problem() {
        let home = tempfile::tempdir().expect("tempdir");
        let from_flag = load_settings(
            &env_in(home.path()),
            &Overrides {
                api_base_url: Some("notaurl".into()),
                ..Overrides::default()
            },
        )
        .expect_err("the option is rejected");
        assert_eq!(from_flag.exit_code(), 2);
        assert!(from_flag.message().starts_with("--api-base-url: "));

        let from_env = load_settings(
            &env_in(home.path()).with("GPTERMINAL_PROVIDER", "claude"),
            &Overrides::default(),
        )
        .expect("the variable is left out");
        let problem = from_env.problem.expect("the variable is reported");
        assert!(problem.message.starts_with("GPTERMINAL_PROVIDER: "));
        assert!(
            problem
                .caution()
                .starts_with("ignoring GPTERMINAL_PROVIDER: provider must be one of"),
            "{}",
            problem.caution()
        );
        assert_eq!(
            problem.failure().hint(),
            Some("unset GPTERMINAL_PROVIDER or give it a valid value")
        );
        assert_eq!(from_env.settings.provider(), ProviderKind::OpenAi);
    }

    #[test]
    fn no_client_is_made_on_a_broken_config_or_without_a_credential() {
        let home = tempfile::tempdir().expect("tempdir");
        let missing = ctx(env_in(home.path()))
            .client()
            .expect_err("no key is configured");
        let missing = missing
            .downcast_ref::<AiError>()
            .expect("the provider's own error");
        assert_eq!(
            missing.to_string(),
            AiError::missing_credential(ProviderKind::OpenAi).to_string()
        );

        std::fs::write(home.path().join("config.yaml"), "api_key: [unclosed\n").expect("write");
        let with_key = env_in(home.path()).with("OPENAI_API_KEY", "sk-test-0123456789abcdefghij");
        let broken = ctx(with_key.clone());
        assert!(broken.config_problem().is_some());
        let refused = broken.client().expect_err("the file must be fixed first");
        assert!(
            refused.to_string().contains("is not a valid settings file"),
            "{refused}"
        );

        std::fs::remove_file(home.path().join("config.yaml")).expect("remove");
        let usable = ctx(with_key);
        assert!(usable.config_problem().is_none());
        assert_eq!(
            usable.client().expect("a client").kind(),
            ProviderKind::OpenAi
        );
        let local = env_in(home.path()).with("OPENAI_API_BASE_URL", "http://localhost:11434/v1");
        assert!(ctx(local).client().is_ok(), "a local server needs no key");
    }

    #[tokio::test]
    async fn the_system_is_probed_once_and_then_remembered() {
        let home = tempfile::tempdir().expect("tempdir");
        let ctx = ctx(env_in(home.path()));
        let first = ctx.system().await;
        assert!(!first.os.is_empty());
        let second = ctx.system().await;
        assert!(std::ptr::eq(first, second));
    }
}
