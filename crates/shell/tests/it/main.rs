//! Tests of the shell as a program: `examples/gptsh.rs` run with `-c`, with
//! scripts, with commands on standard input, and on a pseudo-terminal.
//!
//! Unix only. The scripts use Unix programs and are compared with bash, and
//! the terminal tests need a pty. On Windows the shell is a preview that
//! has only been type-checked.
#![cfg(unix)]

use std::path::PathBuf;

mod scripts;
mod terminal;

/// The example program, which cargo builds next to the tests.
fn gptsh() -> PathBuf {
    // The test binary sits somewhere below the profile directory
    // (`target/debug`); how deep depends on the cargo version.
    let test_binary = std::env::current_exe().expect("the test's own path");
    let name = format!("gptsh{}", std::env::consts::EXE_SUFFIX);
    test_binary
        .ancestors()
        .map(|dir| dir.join("examples").join(&name))
        .find(|shell| shell.is_file())
        .unwrap_or_else(|| {
            panic!(
                "no examples/{name} above {}: run the whole suite (`cargo test -p gpterminal-shell`), which builds the examples",
                test_binary.display()
            )
        })
}

/// A home and a configuration directory of the test's own, so nothing of
/// the user's is read or written.
struct Sandbox {
    _dir: tempfile::TempDir,
    /// The directory without symbolic links in its path, so that the
    /// shell's working directory is spelled the way `HOME` is.
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Sandbox {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical temp dir");
        std::fs::create_dir_all(root.join("home")).expect("home");
        std::fs::create_dir_all(root.join("config/shell")).expect("config");
        Sandbox { _dir: dir, root }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn config(&self) -> PathBuf {
        self.root.join("config")
    }

    /// The environment every shell under test gets, and nothing else.
    fn env(&self) -> Vec<(String, String)> {
        let path = std::env::var("PATH").unwrap_or_else(|_| String::from("/usr/bin:/bin"));
        vec![
            (String::from("PATH"), path),
            (String::from("HOME"), self.home().display().to_string()),
            (
                String::from("GPTERMINAL_CONFIG_DIR"),
                self.config().display().to_string(),
            ),
            (String::from("TERM"), String::from("xterm-256color")),
            (String::from("LANG"), String::from("en_US.UTF-8")),
        ]
    }
}
