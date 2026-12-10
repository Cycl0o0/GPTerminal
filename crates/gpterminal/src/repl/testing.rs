//! What the tests of the conversational commands share: a state directory
//! and a project of the test's own, a scripted provider, a captured
//! terminal, and the `Setup` `conversation` would build around them.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use gpterminal_agent::approval::Approver;
use gpterminal_agent::engine::Setup;
use gpterminal_agent::tools::Tools;
use gpterminal_ai::fake::FakeProvider;
use gpterminal_ai::{AiError, ApiError, Client, MessageRole, ProviderKind};
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::settings::Overrides;
use gpterminal_core::{MapEnv, SessionStore, SystemInfo};
use gpterminal_exec::Workspace;
use gpterminal_ui::{Caps, Capture, ColorLevel};
use tempfile::TempDir;

use crate::context::{Ctx, load_settings};
use crate::interrupt::Interrupts;

/// A model no price is known for.
const CONFIG: &str = "model: test-model\n";

/// A terminal without colour or Unicode, wide enough that nothing wraps.
pub(crate) fn terminal() -> Caps {
    Caps::new(ColorLevel::None, false, Some(200), true)
}

pub(crate) fn pipe() -> Caps {
    Caps::new(ColorLevel::None, false, None, false)
}

/// A failure the client does not try again.
pub(crate) fn refused() -> AiError {
    AiError::Api(ApiError::new(
        ProviderKind::OpenAi,
        400,
        "the request was refused",
    ))
}

pub(crate) struct Rig {
    _home: TempDir,
    pub(crate) project: TempDir,
    pub(crate) ctx: Ctx,
    pub(crate) capture: Capture,
    pub(crate) fake: FakeProvider,
}

impl Rig {
    pub(crate) fn new(capture: Capture) -> Rig {
        let home = tempfile::tempdir().expect("state directory");
        fs::write(home.path().join("config.yaml"), CONFIG).expect("config");
        let env = MapEnv::new().with(CONFIG_DIR_VAR, home.path().to_string_lossy());
        let loaded = load_settings(&env, &Overrides::default()).expect("settings");
        Rig {
            ctx: Ctx::new(
                loaded,
                Arc::new(env),
                capture.term().clone(),
                Interrupts::new(),
            ),
            _home: home,
            project: tempfile::tempdir().expect("project"),
            capture,
            fake: FakeProvider::new().with_models(["test-model", "test-large"]),
        }
    }

    /// The project directory as the tool layer names it: links resolved,
    /// and on Windows without the `\\?\` prefix canonical paths carry.
    pub(crate) fn root(&self) -> PathBuf {
        Workspace::new(self.project.path())
            .expect("the project directory")
            .root()
            .to_path_buf()
    }

    /// Every tool, confined to the project, asking `approver`; the system
    /// described by hand, so that no test probes the machine.
    pub(crate) fn setup(&self, approver: Arc<dyn Approver>) -> Setup {
        let settings = self.ctx.settings.clone();
        let tools = Tools::new(
            Workspace::new(self.project.path()).expect("workspace"),
            &self.ctx.paths,
            &settings,
            self.ctx.env.as_ref(),
            approver,
        );
        let interpreter = tools.interpreter().clone();
        Setup {
            client: Client::new(
                Arc::new(self.fake.clone()),
                &settings,
                self.ctx.usage.clone(),
            ),
            settings,
            toolbox: Some(Arc::new(tools)),
            system: SystemInfo {
                os: "TestOS 1".to_owned(),
                arch: "test".to_owned(),
                shell: "sh".to_owned(),
                shell_version: None,
                package_managers: Vec::new(),
                cpu: String::new(),
                cpu_cores: 1,
                memory_bytes: None,
                gpu: String::new(),
                locale: None,
                work_dir: self.root().display().to_string(),
            },
            interpreter,
            memory: String::new(),
            project: String::new(),
            clock: self.ctx.clock.clone(),
        }
    }

    pub(crate) fn sessions(&self) -> SessionStore {
        SessionStore::new(&self.ctx.paths, self.ctx.clock.clone())
    }

    /// What was written to stderr, without the sequences that style it or
    /// move the cursor.
    pub(crate) fn err(&self) -> String {
        let written = self.capture.err();
        let mut text = String::with_capacity(written.len());
        let mut chars = written.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                text.push(c);
            }
        }
        text
    }

    /// The text of the latest user message of each request the provider
    /// was sent.
    pub(crate) fn asked(&self) -> Vec<String> {
        self.fake
            .requests()
            .iter()
            .map(|request| {
                request
                    .messages
                    .iter()
                    .rev()
                    .find(|message| message.role == MessageRole::User)
                    .map(|message| message.text().into_owned())
                    .unwrap_or_default()
            })
            .collect()
    }
}
