//! Every location GPTerminal reads or writes on disk.
//!
//! The state directory is `<home>/.config/gpterminal` on every operating
//! system, exactly where 3.x kept it, so an upgrade finds its files.

use std::path::{Path, PathBuf};

use crate::env::Env;

/// Overrides the state directory.
pub const CONFIG_DIR_VAR: &str = "GPTERMINAL_CONFIG_DIR";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PathsError {
    #[error("cannot find the home directory: {var} is not set")]
    NoHome { var: &'static str },
}

/// The variable that names the home directory. 3.x used `USERPROFILE` on
/// Windows for everything under the home, and so does this.
const HOME_VAR: &str = if cfg!(windows) { "USERPROFILE" } else { "HOME" };

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    config_dir: PathBuf,
    home_dir: Option<PathBuf>,
}

impl Paths {
    /// `GPTERMINAL_CONFIG_DIR` when set, otherwise `.config/gpterminal` under
    /// the home directory. There is no fallback to the working directory:
    /// 3.x silently wrote keys and sessions there when the home was unknown.
    pub fn resolve(env: &dyn Env) -> Result<Self, PathsError> {
        let home_dir = env.get(HOME_VAR).map(PathBuf::from);
        let config_dir = match (env.get(CONFIG_DIR_VAR), &home_dir) {
            (Some(dir), _) => {
                let dir = PathBuf::from(dir);
                // Later directory changes must not move the state directory.
                std::path::absolute(&dir).unwrap_or(dir)
            }
            (None, Some(home)) => home.join(".config").join("gpterminal"),
            (None, None) => return Err(PathsError::NoHome { var: HOME_VAR }),
        };
        Ok(Paths {
            config_dir,
            home_dir,
        })
    }

    /// A state directory at an explicit location, with no home directory.
    pub fn at(config_dir: impl Into<PathBuf>) -> Self {
        Paths {
            config_dir: config_dir.into(),
            home_dir: None,
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn with_home(mut self, home_dir: impl Into<PathBuf>) -> Self {
        self.home_dir = Some(home_dir.into());
        self
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// The user's home directory, for the files of other programs that live
    /// under it: shell history, shell rc files. `None` when the state
    /// directory was given explicitly and the home is unknown; whoever needs
    /// one of those files then does without it.
    pub fn home_dir(&self) -> Option<&Path> {
        self.home_dir.as_deref()
    }

    /// `config.yaml`, the file settings are written to.
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.yaml")
    }

    /// `config.yml`, read (and then written back) only when `config.yaml`
    /// does not exist.
    pub fn config_file_alternate(&self) -> PathBuf {
        self.config_dir.join("config.yml")
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.config_dir.join("sessions")
    }

    pub fn memory_file(&self) -> PathBuf {
        self.config_dir.join("memory.json")
    }

    pub fn usage_file(&self) -> PathBuf {
        self.config_dir.join("usage.json")
    }

    pub fn templates_dir(&self) -> PathBuf {
        self.config_dir.join("templates")
    }

    /// `chat_history.json`: the transcript of the last unnamed chat, as 3.x
    /// stored it. Not the input history, whatever its name suggests.
    pub fn chat_transcript_file(&self) -> PathBuf {
        self.config_dir.join("chat_history.json")
    }

    /// `history_chat`: what was typed at the chat prompt, for recall.
    pub fn chat_input_history_file(&self) -> PathBuf {
        self.config_dir.join("history_chat")
    }

    /// `history_code`: what was typed at the code prompt (a 3.x file).
    pub fn code_input_history_file(&self) -> PathBuf {
        self.config_dir.join("history_code")
    }

    /// One JSON file per lesson.
    pub fn learn_dir(&self) -> PathBuf {
        self.config_dir.join("learn")
    }

    /// Where the stderr of MCP servers is kept (`mcp-<server>.log`).
    pub fn logs_dir(&self) -> PathBuf {
        self.config_dir.join("logs")
    }

    /// Cached results of slow system probes.
    pub fn system_cache_file(&self) -> PathBuf {
        self.config_dir.join("system.json")
    }

    pub fn shell_dir(&self) -> PathBuf {
        self.config_dir.join("shell")
    }

    /// Sourced by every interactive `gptsh`.
    pub fn shell_rc_file(&self) -> PathBuf {
        self.shell_dir().join("rc")
    }

    /// Sourced by a login `gptsh` after the system and user profiles.
    pub fn shell_profile_file(&self) -> PathBuf {
        self.shell_dir().join("profile")
    }

    pub fn shell_history_file(&self) -> PathBuf {
        self.shell_dir().join("history")
    }

    pub fn shell_state_file(&self) -> PathBuf {
        self.shell_dir().join("state.json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MapEnv;

    #[test]
    fn the_state_directory_is_dot_config_under_home() {
        let home = std::env::temp_dir().join("home");
        let env = MapEnv::new().with(HOME_VAR, home.to_string_lossy());
        let paths = Paths::resolve(&env).unwrap();
        assert_eq!(paths.config_dir(), home.join(".config").join("gpterminal"));
        assert_eq!(paths.home_dir(), Some(home.as_path()));
    }

    #[test]
    fn the_home_is_known_beside_an_override_and_optional_with_one() {
        let home = std::env::temp_dir().join("home");
        let state = std::env::temp_dir().join("state");
        let env = MapEnv::new()
            .with(HOME_VAR, home.to_string_lossy())
            .with(CONFIG_DIR_VAR, state.to_string_lossy());
        let paths = Paths::resolve(&env).unwrap();
        assert_eq!(paths.config_dir(), state);
        assert_eq!(paths.home_dir(), Some(home.as_path()));

        let env = MapEnv::new().with(CONFIG_DIR_VAR, state.to_string_lossy());
        let paths = Paths::resolve(&env).unwrap();
        assert_eq!(paths.config_dir(), state);
        assert_eq!(paths.home_dir(), None);

        assert_eq!(Paths::at(&state).home_dir(), None);
        assert_eq!(
            Paths::at(&state).with_home(&home).home_dir(),
            Some(home.as_path())
        );
    }

    #[test]
    fn the_override_wins_and_becomes_absolute() {
        let env = MapEnv::new()
            .with(HOME_VAR, "/somewhere/else")
            .with(CONFIG_DIR_VAR, "relative-state");
        let paths = Paths::resolve(&env).unwrap();
        assert!(paths.config_dir().is_absolute());
        assert!(paths.config_dir().ends_with("relative-state"));
    }

    #[test]
    fn an_empty_override_is_ignored() {
        let home = std::env::temp_dir().join("home");
        let env = MapEnv::new()
            .with(HOME_VAR, home.to_string_lossy())
            .with(CONFIG_DIR_VAR, "");
        assert_eq!(
            Paths::resolve(&env).unwrap().config_dir(),
            home.join(".config").join("gpterminal")
        );
    }

    #[test]
    fn an_unknown_home_is_an_error_not_the_working_directory() {
        assert_eq!(
            Paths::resolve(&MapEnv::new()),
            Err(PathsError::NoHome { var: HOME_VAR })
        );
    }

    #[test]
    fn file_names_match_the_3x_layout() {
        let root = Path::new("state");
        let paths = Paths::at(root);
        let expected: [(PathBuf, &[&str]); 16] = [
            (paths.config_file(), &["config.yaml"]),
            (paths.config_file_alternate(), &["config.yml"]),
            (paths.sessions_dir(), &["sessions"]),
            (paths.memory_file(), &["memory.json"]),
            (paths.usage_file(), &["usage.json"]),
            (paths.templates_dir(), &["templates"]),
            (paths.chat_transcript_file(), &["chat_history.json"]),
            (paths.chat_input_history_file(), &["history_chat"]),
            (paths.code_input_history_file(), &["history_code"]),
            (paths.learn_dir(), &["learn"]),
            (paths.logs_dir(), &["logs"]),
            (paths.system_cache_file(), &["system.json"]),
            (paths.shell_rc_file(), &["shell", "rc"]),
            (paths.shell_profile_file(), &["shell", "profile"]),
            (paths.shell_history_file(), &["shell", "history"]),
            (paths.shell_state_file(), &["shell", "state.json"]),
        ];
        for (path, parts) in expected {
            let mut want = root.to_path_buf();
            want.extend(parts);
            assert_eq!(path, want);
        }
    }
}
