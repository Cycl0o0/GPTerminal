//! What the tests of the command-running commands share: a context on a
//! captured terminal with a state directory of its own, a scripted model,
//! and a scratch directory for the commands to leave their marks in.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use crossterm::event::KeyCode;
use gpterminal_ai::Client;
use gpterminal_ai::fake::{FakeProvider, Reply};
use gpterminal_core::MapEnv;
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::settings::Overrides;
use gpterminal_ui::Capture;
use gpterminal_ui::style::{Caps, ColorLevel};
use tempfile::TempDir;

use super::executor::Executor;
use crate::context::{Ctx, load_settings};
use crate::interrupt::Interrupts;

pub(crate) struct Bench {
    pub(crate) ctx: Ctx,
    pub(crate) fake: FakeProvider,
    capture: Capture,
    dir: TempDir,
}

/// A stream that is a terminal: plain glyphs, no colour, 100 columns.
pub(crate) fn terminal() -> Caps {
    Caps::new(ColorLevel::None, false, Some(100), true)
}

/// A stream that is a pipe.
pub(crate) fn pipe() -> Caps {
    Caps::new(ColorLevel::None, false, None, false)
}

impl Bench {
    /// A person at a terminal who presses `keys`.
    pub(crate) fn at_terminal(keys: &[KeyCode]) -> Bench {
        Bench::on(Capture::with_keys(
            terminal(),
            terminal(),
            keys.iter().copied(),
        ))
    }

    /// No terminal anywhere: a script, a cron job, a CI step.
    pub(crate) fn unattended() -> Bench {
        Bench::on(Capture::new(pipe(), pipe()))
    }

    pub(crate) fn on(capture: Capture) -> Bench {
        Bench::with(capture, |env| env)
    }

    /// Nobody at the terminal, and `config` as the config file.
    pub(crate) fn configured(config: &str) -> Bench {
        Bench::build(Capture::new(pipe(), pipe()), config, |env| env)
    }

    /// `adjust` adds to the environment the commands see: the state
    /// directory and `sh` as the user's shell are already in it.
    pub(crate) fn with(capture: Capture, adjust: impl FnOnce(MapEnv) -> MapEnv) -> Bench {
        Bench::build(capture, "", adjust)
    }

    fn build(capture: Capture, config: &str, adjust: impl FnOnce(MapEnv) -> MapEnv) -> Bench {
        let dir = tempfile::tempdir().expect("temporary directory");
        let state = dir.path().join("state");
        if !config.is_empty() {
            std::fs::create_dir_all(&state).expect("state directory");
            std::fs::write(state.join("config.yaml"), config).expect("config file");
        }
        let env = adjust(
            MapEnv::new()
                .with(CONFIG_DIR_VAR, state.to_string_lossy())
                .with("SHELL", "/bin/sh"),
        );
        let loaded = load_settings(&env, &Overrides::default()).expect("settings load");
        let ctx = Ctx::new(
            loaded,
            Arc::new(env),
            capture.term().clone(),
            Interrupts::new(),
        );
        Bench {
            ctx,
            fake: FakeProvider::new(),
            capture,
            dir,
        }
    }

    pub(crate) fn client(&self) -> Client {
        Client::new(
            Arc::new(self.fake.clone()),
            &self.ctx.settings,
            self.ctx.usage.clone(),
        )
        .with_redactor(self.ctx.redactor.clone())
    }

    pub(crate) fn executor(&self) -> Executor {
        Executor::new(&self.ctx)
    }

    /// Queues the model's next answer.
    pub(crate) fn replies(&self, text: impl Into<String>) {
        self.fake.reply(Reply::new().text(text));
    }

    /// A directory for the commands of a test to work in.
    pub(crate) fn scratch_dir(&self) -> PathBuf {
        let scratch = self.dir.path().join("scratch");
        std::fs::create_dir_all(&scratch).expect("scratch directory");
        // The canonical form, so that a `cd` into it reports the same path.
        scratch.canonicalize().expect("scratch path")
    }

    /// A path in the scratch directory.
    pub(crate) fn scratch(&self, name: &str) -> PathBuf {
        self.scratch_dir().join(name)
    }

    pub(crate) fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// What standard output was sent, without styling.
    pub(crate) fn out(&self) -> String {
        unstyled(&self.capture.out())
    }

    /// What standard output was sent, styling included.
    pub(crate) fn styled_out(&self) -> String {
        self.capture.out()
    }

    /// What standard error was sent, without the control sequences that
    /// style it and redraw the prompts.
    pub(crate) fn err(&self) -> String {
        unstyled(&self.capture.err())
    }

    /// The text of the last user message the model was sent.
    pub(crate) fn last_question(&self) -> String {
        let requests = self.fake.requests();
        let last = requests.last().expect("a request was made");
        last.messages
            .last()
            .expect("the request has messages")
            .text()
            .into_owned()
    }
}

fn unstyled(raw: &str) -> String {
    let mut text = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            text.push(c);
        } else if chars.next() == Some('[') {
            // A control sequence ends at its first letter.
            chars.find(char::is_ascii_alphabetic);
        }
    }
    text
}

/// A line the policy denies that would do no harm if it ran all the same,
/// and would leave `marker` behind to show that it had. A test of a denial
/// runs the real runner: should the denial ever be lost, the test has to
/// fail without the line having done what it is denied for.
pub(crate) fn denied_line(marker: &Path) -> String {
    format!("touch {}; mkfs.ext4 /nonexistent-device", marker.display())
}

/// The reply of a model that proposes `command`.
pub(crate) fn proposing(command: &str) -> String {
    serde_json::json!({ "command": command, "explanation": "does what was asked" }).to_string()
}

/// An exit status as a number: `ExitCode` cannot be compared.
pub(crate) fn status(code: ExitCode) -> String {
    format!("{code:?}")
}

pub(crate) fn exit(code: u8) -> String {
    status(ExitCode::from(code))
}
