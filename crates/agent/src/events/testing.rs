//! What the tests of the conversation modules share: a scripted client, a
//! tool layer that records what it was asked, and a sink that keeps events.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use gpterminal_ai::fake::FakeProvider;
use gpterminal_ai::{Client, ToolCall, ToolDef};
use gpterminal_core::settings::{ApprovalMode, Overrides, Settings};
use gpterminal_core::system::{Clock, SystemInfo, Timestamp};
use gpterminal_core::usage::NoUsage;
use gpterminal_core::{MapEnv, Paths};
use gpterminal_exec::Interpreter;
use serde_json::json;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::{Event, EventSink};
use crate::engine::Setup;
use crate::snapshot::Undo;
use crate::toolbox::{ToolOutcome, ToolProgress, ToolStatus, Toolbox};

/// Settings read from `yaml`, as a config file would give them.
pub(crate) fn settings_from(yaml: &str) -> Settings {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.yaml"), yaml).unwrap();
    Settings::load(
        &Paths::at(dir.path()),
        &MapEnv::new(),
        &Overrides::default(),
    )
    .unwrap()
}

pub(crate) fn settings() -> Settings {
    settings_from("model: test-model\n")
}

pub(crate) fn client(fake: &FakeProvider, settings: &Settings) -> Client {
    Client::new(Arc::new(fake.clone()), settings, Arc::new(NoUsage))
}

pub(crate) fn clock() -> Clock {
    Clock::fixed(Timestamp::parse("2026-12-09T12:00:00Z").unwrap()).with_utc_offset(0)
}

pub(crate) fn system_info() -> SystemInfo {
    SystemInfo {
        os: "TestOS 1.0".to_owned(),
        arch: "aarch64".to_owned(),
        shell: "bash".to_owned(),
        shell_version: None,
        package_managers: Vec::new(),
        cpu: String::new(),
        cpu_cores: 0,
        memory_bytes: None,
        gpu: String::new(),
        locale: Some("en_US.UTF-8".to_owned()),
        work_dir: "/work/project".to_owned(),
    }
}

pub(crate) fn setup(
    fake: &FakeProvider,
    settings: &Settings,
    toolbox: Option<Arc<FakeToolbox>>,
) -> Setup {
    Setup {
        client: client(fake, settings),
        settings: settings.clone(),
        toolbox: toolbox.map(|toolbox| toolbox as Arc<dyn Toolbox>),
        system: system_info(),
        interpreter: Interpreter::for_model(None),
        memory: String::new(),
        project: String::new(),
        clock: clock(),
    }
}

pub(crate) fn tool(name: &str) -> ToolDef {
    ToolDef::new(
        name,
        format!("the {name} tool"),
        json!({"type": "object", "properties": {}}),
    )
}

/// Keeps every event, and can cancel a token when the model speaks.
#[derive(Default)]
pub(crate) struct Recorder {
    events: Mutex<Vec<Event>>,
    cancel_on_text: Mutex<Option<CancellationToken>>,
}

impl Recorder {
    /// Cancels `token` as soon as the model has said something.
    pub(crate) fn cancelling_on_text(token: &CancellationToken) -> Recorder {
        Recorder {
            events: Mutex::default(),
            cancel_on_text: Mutex::new(Some(token.clone())),
        }
    }

    pub(crate) fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    /// One short line per event, for comparing whole sequences.
    pub(crate) fn lines(&self) -> Vec<String> {
        self.events().iter().map(line).collect()
    }

    pub(crate) fn text(&self) -> String {
        self.events()
            .iter()
            .filter_map(|event| match event {
                Event::Text { delta } => Some(delta.as_str()),
                _ => None,
            })
            .collect()
    }
}

fn line(event: &Event) -> String {
    match event {
        Event::Thinking { delta } => format!("thinking {delta}"),
        Event::Text { delta } => format!("text {delta}"),
        Event::ToolStarted { id, name, .. } => format!("start {id} {name}"),
        Event::ToolOutput { id, chunk } => format!("output {id} {chunk}"),
        Event::ToolFinished { id, outcome, .. } => format!("finish {id} {:?}", outcome.status),
        Event::Retry(notice) => format!("retry {}", notice.attempt),
        Event::Usage(report) => format!("usage {}", report.call.total()),
        Event::Notice(notice) => format!("notice {notice}"),
        Event::Finished { end } => format!("finished {}", end.as_str()),
    }
}

impl EventSink for Recorder {
    fn emit(&self, event: Event) {
        if matches!(event, Event::Text { .. })
            && let Some(token) = self.cancel_on_text.lock().unwrap().as_ref()
        {
            token.cancel();
        }
        self.events.lock().unwrap().push(event);
    }
}

/// A tool layer that runs nothing: it records each call and answers `ran
/// <name>`, or what the test scripted for that tool.
#[derive(Default)]
pub(crate) struct FakeToolbox {
    calls: Mutex<Vec<(String, ApprovalMode)>>,
    scripted: Mutex<Vec<(String, ToolOutcome)>>,
    cancels: Mutex<Option<(String, CancellationToken)>>,
    hangs: Mutex<Option<(String, Arc<Notify>)>>,
    turns: Mutex<usize>,
    undone: Mutex<Option<Undo>>,
}

impl FakeToolbox {
    pub(crate) fn new() -> Arc<FakeToolbox> {
        Arc::new(FakeToolbox::default())
    }

    /// The tool `name` answers with `status` and `text` from now on.
    pub(crate) fn answers(&self, name: &str, status: ToolStatus, text: &str) {
        self.scripted.lock().unwrap().push((
            name.to_owned(),
            ToolOutcome {
                status,
                text: text.to_owned(),
                duration: Duration::ZERO,
                exit_code: None,
            },
        ));
    }

    /// The user cancels while the tool `name` runs.
    pub(crate) fn cancels_during(&self, name: &str, token: &CancellationToken) {
        *self.cancels.lock().unwrap() = Some((name.to_owned(), token.clone()));
    }

    /// The tool `name` never returns. The signal that comes back fires
    /// once a call of it has begun.
    pub(crate) fn hangs_during(&self, name: &str) -> Arc<Notify> {
        let begun = Arc::new(Notify::new());
        *self.hangs.lock().unwrap() = Some((name.to_owned(), begun.clone()));
        begun
    }

    /// What `undo_last_turn` restores, once.
    pub(crate) fn restores(&self, paths: &[&str]) {
        let paths = paths.iter().map(PathBuf::from).collect();
        *self.undone.lock().unwrap() = Some(Undo::Restored(paths));
    }

    /// What `undo_last_turn` finds changed, once.
    pub(crate) fn finds_changed(&self, paths: &[&str]) {
        let paths = paths.iter().map(PathBuf::from).collect();
        *self.undone.lock().unwrap() = Some(Undo::Changed(paths));
    }

    /// The names of the tools that ran, in order.
    pub(crate) fn ran(&self) -> Vec<String> {
        let calls = self.calls.lock().unwrap();
        calls.iter().map(|(name, _)| name.clone()).collect()
    }

    /// The approval mode each call ran under.
    pub(crate) fn modes(&self) -> Vec<ApprovalMode> {
        let calls = self.calls.lock().unwrap();
        calls.iter().map(|(_, mode)| *mode).collect()
    }

    pub(crate) fn turns(&self) -> usize {
        *self.turns.lock().unwrap()
    }
}

#[async_trait]
impl Toolbox for FakeToolbox {
    fn definitions(&self, mode: ApprovalMode) -> Vec<ToolDef> {
        match mode {
            ApprovalMode::Plan => vec![tool("read_file")],
            _ => vec![tool("read_file"), tool("run_command"), tool("write_file")],
        }
    }

    async fn call(
        &self,
        call: &ToolCall,
        mode: ApprovalMode,
        progress: &dyn ToolProgress,
        _cancel: &CancellationToken,
    ) -> ToolOutcome {
        self.calls.lock().unwrap().push((call.name.clone(), mode));
        progress.output(&call.id, "working");
        let hangs = self.hangs.lock().unwrap().clone();
        if let Some((name, begun)) = hangs
            && name == call.name
        {
            begun.notify_one();
            std::future::pending::<()>().await;
        }
        if let Some((name, token)) = self.cancels.lock().unwrap().as_ref()
            && *name == call.name
        {
            token.cancel();
            return ToolOutcome {
                status: ToolStatus::Cancelled,
                text: "Error: cancelled.".to_owned(),
                duration: Duration::ZERO,
                exit_code: None,
            };
        }
        let scripted = self.scripted.lock().unwrap();
        match scripted.iter().rev().find(|(name, _)| *name == call.name) {
            Some((_, outcome)) => outcome.clone(),
            None => ToolOutcome {
                status: ToolStatus::Ok,
                text: format!("ran {}", call.name),
                duration: Duration::ZERO,
                exit_code: None,
            },
        }
    }

    fn begin_turn(&self) {
        *self.turns.lock().unwrap() += 1;
    }

    fn undo_last_turn(&self) -> std::io::Result<Undo> {
        let undone = self.undone.lock().unwrap().take();
        Ok(undone.unwrap_or(Undo::Restored(Vec::new())))
    }
}
