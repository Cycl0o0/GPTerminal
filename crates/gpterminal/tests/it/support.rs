use std::path::PathBuf;

use assert_cmd::Command;
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::settings::{ANTHROPIC_AUTH_TOKEN_VAR, EXEC_POLICY_VAR, KEYS, REDACT_VAR};
use tempfile::TempDir;

/// Variables that would change what the binary does, how its output looks
/// or where it connects. The settings' own variables are taken from the
/// registry.
const OTHER_VARIABLES: [&str; 14] = [
    ANTHROPIC_AUTH_TOKEN_VAR,
    EXEC_POLICY_VAR,
    REDACT_VAR,
    "GPTERMINAL_SHELL",
    "NO_COLOR",
    "CLICOLOR_FORCE",
    "WT_SESSION",
    "COLUMNS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

/// A state directory of its own for one test.
pub struct Sandbox {
    dir: TempDir,
}

impl Sandbox {
    pub fn new() -> Sandbox {
        Sandbox {
            dir: tempfile::tempdir().expect("temporary directory"),
        }
    }

    pub fn config_dir(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir().join("config.yaml")
    }

    pub fn templates_dir(&self) -> PathBuf {
        self.config_dir().join("templates")
    }

    pub fn write_config(&self, text: &str) {
        std::fs::create_dir_all(self.config_dir()).expect("state directory");
        std::fs::write(self.config_file(), text).expect("write config");
    }

    pub fn read_config(&self) -> String {
        std::fs::read_to_string(self.config_file()).expect("read config")
    }

    pub fn write_template(&self, file: &str, text: &str) {
        std::fs::create_dir_all(self.templates_dir()).expect("templates directory");
        std::fs::write(self.templates_dir().join(file), text).expect("write template");
    }

    /// The variables every run of the binary gets, and those it must not see.
    /// The C locale makes the glyphs the ASCII ones (`ok`, `!`, `-`) on
    /// every machine.
    pub fn environment(&self) -> (Vec<(String, String)>, Vec<&'static str>) {
        let set = vec![
            (
                CONFIG_DIR_VAR.to_string(),
                self.config_dir().to_string_lossy().into_owned(),
            ),
            ("LC_ALL".to_string(), "C".to_string()),
        ];
        let removed = KEYS
            .iter()
            .flat_map(|key| key.env.iter().copied())
            .chain(OTHER_VARIABLES)
            .collect();
        (set, removed)
    }

    /// The binary with `args`, in this sandbox.
    pub fn run(&self, args: &[&str]) -> Command {
        let mut command = Command::cargo_bin("gpterminal").expect("the gpterminal binary");
        let (set, removed) = self.environment();
        for name in removed {
            command.env_remove(name);
        }
        command.envs(set).current_dir(self.dir.path()).args(args);
        command
    }
}

/// What a finished run printed and how it ended.
pub struct Finished {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

pub fn finish(command: &mut Command) -> Finished {
    let output = command.output().expect("run the binary");
    Finished {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).expect("stdout is UTF-8"),
        stderr: String::from_utf8(output.stderr).expect("stderr is UTF-8"),
    }
}
