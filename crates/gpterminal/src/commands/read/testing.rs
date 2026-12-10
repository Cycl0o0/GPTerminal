//! What the tests of the text commands stand on: a state directory and a
//! working directory of the test's own, a terminal that writes into memory,
//! and a provider that answers from a script.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::KeyCode;
use gpterminal_ai::fake::{FakeProvider, Reply};
use gpterminal_ai::{ChatRequest, Client};
use gpterminal_core::MapEnv;
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::settings::Overrides;
use gpterminal_ui::{Caps, Capture, ColorLevel};
use tempfile::TempDir;

use crate::context::{Ctx, load_settings};
use crate::interrupt::Interrupts;

pub(in crate::commands) struct Rig {
    _home: TempDir,
    pub dir: TempDir,
    pub ctx: Ctx,
    pub fake: FakeProvider,
    capture: Capture,
}

impl Rig {
    /// Output into pipes and nobody to answer a question: how a script
    /// runs the command.
    pub(in crate::commands) fn piped() -> Rig {
        Rig::build(Capture::plain(), "")
    }

    /// Like [`Rig::piped`], with `config` as the config file.
    pub(in crate::commands) fn configured(config: &str) -> Rig {
        Rig::build(Capture::plain(), config)
    }

    /// At a terminal 80 columns wide without colour, where `keys` are
    /// pressed at the questions asked.
    pub(in crate::commands) fn at_terminal(keys: &[KeyCode]) -> Rig {
        let caps = Caps::new(ColorLevel::None, false, Some(80), true);
        Rig::build(Capture::with_keys(caps, caps, keys.iter().copied()), "")
    }

    /// Like [`Rig::at_terminal`], with standard output redirected into a
    /// file.
    pub(in crate::commands) fn redirected(keys: &[KeyCode]) -> Rig {
        let pipe = Caps::new(ColorLevel::None, true, None, false);
        let terminal = Caps::new(ColorLevel::None, false, Some(80), true);
        Rig::build(Capture::with_keys(pipe, terminal, keys.iter().copied()), "")
    }

    fn build(capture: Capture, config: &str) -> Rig {
        let home = tempfile::tempdir().expect("state directory");
        fs::write(home.path().join("config.yaml"), config).expect("write the config");
        let env = MapEnv::new().with(CONFIG_DIR_VAR, home.path().to_string_lossy());
        let loaded = load_settings(&env, &Overrides::default()).expect("settings load");
        assert_eq!(loaded.problem, None);
        Rig {
            ctx: Ctx::new(
                loaded,
                Arc::new(env),
                capture.term().clone(),
                Interrupts::new(),
            ),
            _home: home,
            dir: tempfile::tempdir().expect("working directory"),
            fake: FakeProvider::new(),
            capture,
        }
    }

    /// A client that answers from the script, without masking.
    pub(in crate::commands) fn client(&self) -> Client {
        Client::new(
            Arc::new(self.fake.clone()),
            &self.ctx.settings,
            self.ctx.usage.clone(),
        )
    }

    /// Queues the text of the next answer.
    pub(in crate::commands) fn answers(&self, text: &str) {
        self.fake.reply(Reply::new().text(text));
    }

    /// The one request that was sent, as its system prompt and the text of
    /// its user message.
    pub(in crate::commands) fn sent(&self) -> (String, String, ChatRequest) {
        let mut requests = self.fake.requests();
        assert_eq!(requests.len(), 1, "one request was expected");
        let request = requests.remove(0);
        let system = request.system_text().expect("a system prompt");
        let user = request
            .messages
            .last()
            .expect("a user message")
            .text()
            .into_owned();
        (system, user, request)
    }

    /// What was written to standard output, as a reader sees it.
    pub(in crate::commands) fn out(&self) -> String {
        visible(&self.capture.out())
    }

    /// What was written to standard output, control sequences and all.
    pub(in crate::commands) fn out_exact(&self) -> String {
        self.capture.out()
    }

    /// What was written to standard error, as a reader sees it.
    pub(in crate::commands) fn err(&self) -> String {
        visible(&self.capture.err())
    }

    pub(in crate::commands) fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub(in crate::commands) fn write(&self, name: &str, content: impl AsRef<[u8]>) {
        fs::write(self.path(name), content).expect("write the file");
    }

    pub(in crate::commands) fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).expect("read the file")
    }
}

/// `written` without the control sequences a terminal acts on: styles, and
/// the cursor movements that redraw a prompt or a streamed answer. What a
/// redraw replaced stays in the text, before what replaced it.
pub(in crate::commands) fn visible(written: &str) -> String {
    let mut text = String::with_capacity(written.len());
    let mut chars = written.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            text.push(c);
            continue;
        }
        if chars.next() == Some('[') {
            // A control sequence ends with a byte from `@` to `~`.
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    text
}
