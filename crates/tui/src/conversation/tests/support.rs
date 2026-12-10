//! What the tests share: a state on a screen of a given size, keys, the
//! screen as text, and a whole conversation on a scripted model with the
//! real tool layer in a temporary workspace.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gpterminal_agent::engine::{Engine, Mode, Setup};
use gpterminal_agent::events::{ContextFill, Totals};
use gpterminal_agent::tools::Tools;
use gpterminal_ai::Client;
use gpterminal_ai::fake::FakeProvider;
use gpterminal_core::session::TranscriptMessage;
use gpterminal_core::settings::{ApprovalMode, Effort, Overrides, ThemeMode};
use gpterminal_core::system::{Clock, Timestamp};
use gpterminal_core::usage::NoUsage;
use gpterminal_core::{MapEnv, Paths, SessionStore, Settings, SystemInfo};
use gpterminal_exec::{Interpreter, Workspace};
use gpterminal_ui::components::Render;
use gpterminal_ui::style::{Caps, ColorLevel};
use gpterminal_ui::term::Capture;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::text::Line;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use crate::conversation::runtime::App;
use crate::conversation::state::{Effect, Facts, Msg, State};
use crate::conversation::transcript::{Entry, Paint};
use crate::conversation::{Explainer, KeepUnnamed, Launch, Link, view};

pub(crate) fn caps(width: u16) -> Caps {
    Caps::new(ColorLevel::Ansi16, true, Some(width), true)
}

pub(crate) fn paint(width: u16) -> Paint {
    Paint {
        caps: caps(width),
        mode: ThemeMode::Dark,
        tool_detail: false,
        thinking: false,
    }
}

pub(crate) fn facts() -> Facts {
    Facts {
        mode: "code",
        project: Some("myproject".to_owned()),
        branch: Some("main".to_owned()),
        session: None,
        model: "test-model".to_owned(),
        effort: Effort::High,
        approval: ApprovalMode::Default,
        totals: Totals::default(),
        context: ContextFill::default(),
    }
}

/// A state on a screen of the given size, at the returned time.
pub(crate) fn state(width: u16, height: u16) -> (State, Instant) {
    let now = Instant::now();
    let mut state = State::new(facts(), paint(width), Vec::new(), true, now);
    state.update(Msg::Resize(width, height), now);
    (state, now)
}

pub(crate) fn key(code: KeyCode) -> Msg {
    Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

pub(crate) fn typed(character: char) -> Msg {
    key(KeyCode::Char(character))
}

pub(crate) fn ctrl(character: char) -> Msg {
    Msg::Key(KeyEvent::new(
        KeyCode::Char(character),
        KeyModifiers::CONTROL,
    ))
}

pub(crate) fn alt(code: KeyCode) -> Msg {
    Msg::Key(KeyEvent::new(code, KeyModifiers::ALT))
}

/// Types `text` a key at a time and returns every effect that caused.
pub(crate) fn type_text(state: &mut State, text: &str, now: Instant) -> Vec<Effect> {
    text.chars()
        .flat_map(|character| state.update(typed(character), now))
        .collect()
}

pub(crate) fn text_of(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// The rows of the transcript that are on screen, as text.
pub(crate) fn body(state: &State) -> Vec<String> {
    state.body_rows().iter().map(text_of).collect()
}

/// One line per entry of the transcript: its kind and what it says.
pub(crate) fn entries(state: &State) -> Vec<String> {
    let look = state.transcript.paint().look();
    let said = |text: ratatui::text::Text<'_>| {
        text.lines
            .iter()
            .map(text_of)
            .collect::<Vec<_>>()
            .join(" / ")
    };
    state
        .transcript
        .entries()
        .map(|entry| match entry {
            Entry::User(text) => format!("user: {text}"),
            Entry::Answer(answer) => format!("answer: {}", answer.source()),
            Entry::Thought(thought) => format!("thought: {}", thought.text),
            Entry::Tool(call) => format!(
                "tool {}: {}",
                call.name,
                call.outcome
                    .as_ref()
                    .map_or("running".to_owned(), |outcome| format!(
                        "{:?}",
                        outcome.status
                    ))
            ),
            Entry::Status(status) => format!("status: {}", said(status.render(&look))),
            Entry::Failure(block) => format!("failure: {}", said(block.render(&look))),
            Entry::Table(table) => format!("table: {}", said(table.render(&look))),
            Entry::KeyValues(list) => format!("list: {}", said(list.render(&look))),
            Entry::Diff(files) => format!("diff: {} files", files.len()),
            Entry::Output(text) => format!("output: {text}"),
            Entry::Record(line) => format!("record: {}", text_of(line).trim()),
        })
        .collect()
}

/// The screen a terminal of this size would show, row by row.
pub(crate) fn screen(state: &State, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| view::draw(frame, state)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..height)
        .map(|row| {
            let mut text = String::new();
            for column in 0..width {
                text.push_str(buffer[(column, row)].symbol());
            }
            text.trim_end().to_owned()
        })
        .collect()
}

/// Where the terminal's cursor is after drawing, as column and row.
pub(crate) fn cursor(state: &State, width: u16, height: u16) -> (u16, u16) {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| view::draw(frame, state)).unwrap();
    let position = terminal.get_cursor_position().unwrap();
    (position.x, position.y)
}

pub(crate) fn clock() -> Clock {
    Clock::fixed(Timestamp::parse("2026-12-09T12:00:00Z").unwrap()).with_utc_offset(0)
}

/// A conversation with everything real but the model and the terminal.
pub(crate) struct Fixture {
    pub(crate) app: App,
    pub(crate) fake: FakeProvider,
    pub(crate) paths: Paths,
    pub(crate) work_dir: PathBuf,
    /// What was written to the terminal outside a frame.
    pub(crate) terminal: Arc<Mutex<Vec<u8>>>,
    /// What the unnamed conversation showed each time it was kept.
    pub(crate) kept: Arc<Mutex<Vec<Vec<String>>>>,
    pub(crate) stop: CancellationToken,
    _dir: TempDir,
}

pub(crate) struct Options {
    pub(crate) mode: Mode,
    pub(crate) config: &'static str,
    pub(crate) session: Option<&'static str>,
    pub(crate) first_message: Option<&'static str>,
    pub(crate) opening_notice: Option<&'static str>,
    /// Role and text of what was shown before: the conversation continues
    /// from it.
    pub(crate) earlier: Vec<(&'static str, String)>,
    /// The UI has a client of its own, for `?` on a card and `/model`.
    pub(crate) explains: bool,
    /// The command keeps the conversation while it has no name.
    pub(crate) keeps_unnamed: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            mode: Mode::Code,
            config: "",
            session: None,
            first_message: None,
            opening_notice: None,
            earlier: Vec::new(),
            explains: false,
            keeps_unnamed: false,
        }
    }
}

pub(crate) fn fixture(options: Options) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    // The workspace is compared with resolved paths, spelled as the tool
    // layer spells them: the temporary directory of some systems is reached
    // through a link, and a canonical path on Windows carries a `\\?\`
    // prefix the program does not show.
    let root = Workspace::new(dir.path()).unwrap().root().to_path_buf();
    let work_dir = root.join("project");
    std::fs::create_dir_all(&work_dir).unwrap();
    let paths = Paths::at(root.join("state"));
    std::fs::create_dir_all(paths.config_dir()).unwrap();
    std::fs::write(
        paths.config_file(),
        format!("model: test-model\n{}", options.config),
    )
    .unwrap();
    let env = MapEnv::new();
    let settings = Settings::load(&paths, &env, &Overrides::default()).unwrap();
    let fake = FakeProvider::new();
    let client = Client::new(Arc::new(fake.clone()), &settings, Arc::new(NoUsage));
    let link = Link::new();
    let tools = Tools::new(
        Workspace::new(&work_dir).unwrap(),
        &paths,
        &settings,
        &env,
        link.approver(),
    );
    let system = SystemInfo {
        os: "TestOS 1.0".to_owned(),
        arch: "aarch64".to_owned(),
        shell: "sh".to_owned(),
        shell_version: None,
        package_managers: Vec::new(),
        cpu: String::new(),
        cpu_cores: 0,
        memory_bytes: None,
        gpu: String::new(),
        locale: None,
        work_dir: work_dir.display().to_string(),
    };
    let interpreter = Interpreter::for_model(None);
    let setup = Setup {
        client: client.clone(),
        settings,
        toolbox: Some(Arc::new(tools)),
        system: system.clone(),
        interpreter: interpreter.clone(),
        memory: String::new(),
        project: String::new(),
        clock: clock(),
    };
    let mut engine = if options.earlier.is_empty() {
        Engine::new(options.mode.clone(), setup)
    } else {
        let earlier = options
            .earlier
            .iter()
            .map(|(role, text)| TranscriptMessage::new(role, text.clone(), &clock()))
            .collect();
        Engine::with_transcript(options.mode.clone(), earlier, setup)
    };
    if let Some(name) = options.session {
        engine.name_session(name);
    }
    let screen_caps = caps(100);
    let capture = Capture::new(screen_caps, screen_caps);
    let stop = CancellationToken::new();
    let terminal = Arc::new(Mutex::new(Vec::new()));
    let written = Arc::clone(&terminal);
    let kept = Arc::new(Mutex::new(Vec::new()));
    let keeping = Arc::clone(&kept);
    let keep_unnamed: KeepUnnamed = Box::new(move |engine: &Engine| {
        let shown = engine
            .transcript()
            .iter()
            .map(|message| message.content.clone())
            .collect();
        keeping.lock().unwrap().push(shown);
        Ok(())
    });
    let launch = Launch {
        engine,
        link,
        term: capture.term().clone(),
        sessions: SessionStore::new(&paths, clock()),
        input_history: match options.mode {
            Mode::Chat => paths.chat_input_history_file(),
            _ => paths.code_input_history_file(),
        },
        mcp_servers: Box::new(Vec::new),
        opening_notice: options.opening_notice.map(str::to_owned),
        first_message: options.first_message.map(str::to_owned),
        work_dir: work_dir.clone(),
        clock: clock(),
        stop: stop.clone(),
        explainer: options.explains.then(|| Explainer {
            client,
            system,
            interpreter: interpreter.name().to_owned(),
        }),
        keep_unnamed: options.keeps_unnamed.then_some(keep_unnamed),
    };
    let mut app = App::new(
        launch,
        (100, 30),
        Box::new(move |bytes: &[u8]| {
            written.lock().unwrap().extend_from_slice(bytes);
            Ok(())
        }),
    )
    .unwrap();
    app.begin();
    Fixture {
        app,
        fake,
        paths,
        work_dir,
        terminal,
        kept,
        stop,
        _dir: dir,
    }
}

impl Fixture {
    /// Types a line and presses Enter.
    pub(crate) fn enter(&mut self, line: &str) {
        for character in line.chars() {
            self.app.dispatch(typed(character));
        }
        self.app.dispatch(key(KeyCode::Enter));
    }

    /// Presses a key long enough after the last one for a card to take it.
    pub(crate) fn answer(&mut self, character: char) {
        self.app
            .dispatch_at(typed(character), Instant::now() + Duration::from_secs(2));
    }

    /// Takes what the conversation sends until `done` holds.
    pub(crate) async fn until(&mut self, what: &str, done: impl Fn(&App) -> bool) {
        while !done(&self.app) {
            let incoming = tokio::time::timeout(Duration::from_secs(20), self.app.incoming())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
            self.app.handle(incoming);
        }
    }

    pub(crate) async fn until_idle(&mut self) {
        self.until("the turn has ended", |app| app.state.busy.is_none())
            .await;
    }

    pub(crate) async fn until_asked(&mut self) {
        self.until("a card is open", |app| app.state.card().is_some())
            .await;
    }

    pub(crate) fn entries(&self) -> Vec<String> {
        entries(&self.app.state)
    }

    pub(crate) fn sessions(&self) -> SessionStore {
        SessionStore::new(&self.paths, clock())
    }
}
