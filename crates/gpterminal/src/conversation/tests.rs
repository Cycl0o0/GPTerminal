//! The wiring driven the way a front end drives it: a scripted provider on
//! one side, a state directory and a project directory of the test's own on
//! the other, and the real tool layer in between.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use gpterminal_agent::approval::{Approval, ApprovalRequest, Approver};
use gpterminal_agent::engine::{Agent, AgentOptions, Engine, Mode};
use gpterminal_agent::events::{Event, Notice, TurnEnd};
use gpterminal_agent::mcp::ServerState;
use gpterminal_agent::toolbox::ToolStatus;
use gpterminal_ai::fake::{FakeProvider, Reply};
use gpterminal_ai::{AiError, Client, Message, MessageRole};
use gpterminal_core::error::exit;
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::session::{Conversation, Session, SessionData, SessionStore};
use gpterminal_core::settings::{ApprovalMode, Overrides, ProviderKind};
use gpterminal_core::{Failure, MapEnv, MemoryStore};
use gpterminal_exec::Termination;
use gpterminal_ui::Capture;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::{Options, Services, ToolAccess};
use crate::context::{Ctx, load_settings};
use crate::interrupt::Interrupts;

/// A state directory holding a config file, and a project to work in.
struct Rig {
    home: TempDir,
    project: TempDir,
    ctx: Ctx,
    fake: FakeProvider,
    /// Every line the services reported.
    notices: Arc<Mutex<Vec<String>>>,
}

impl Rig {
    fn new(config: &str) -> Rig {
        let home = tempfile::tempdir().expect("state directory");
        fs::write(home.path().join("config.yaml"), config).expect("write the config");
        let env = MapEnv::new().with(CONFIG_DIR_VAR, home.path().to_string_lossy());
        let loaded = load_settings(&env, &Overrides::default()).expect("settings load");
        assert_eq!(loaded.problem, None);
        Rig {
            ctx: Ctx::new(
                loaded,
                Arc::new(env),
                Capture::plain().term().clone(),
                Interrupts::new(),
            ),
            home,
            project: tempfile::tempdir().expect("project directory"),
            fake: FakeProvider::new(),
            notices: Arc::default(),
        }
    }

    fn services(&self) -> Services {
        let notices = self.notices.clone();
        Services::new(&self.ctx, move |line| {
            notices.lock().unwrap().push(line.to_owned());
        })
    }

    fn notices(&self) -> Vec<String> {
        self.notices.lock().unwrap().clone()
    }

    /// A client that answers from the script instead of a provider.
    fn client(&self) -> Client {
        Client::new(
            Arc::new(self.fake.clone()),
            &self.ctx.settings,
            self.ctx.usage.clone(),
        )
    }

    /// A conversation of `mode` in the project directory.
    fn options(&self, mode: Mode) -> Options {
        Options {
            work_dir: Some(self.project.path().to_path_buf()),
            ..Options::new(mode, &self.ctx.settings)
        }
    }
}

/// Gives every request the same answer and keeps what was asked.
struct Answers {
    answer: Approval,
    asked: Mutex<Vec<ApprovalRequest>>,
}

impl Answers {
    fn always(answer: Approval) -> Arc<Answers> {
        Arc::new(Answers {
            answer,
            asked: Mutex::default(),
        })
    }

    fn asked(&self) -> Vec<ApprovalRequest> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl Approver for Answers {
    async fn approve(&self, request: &ApprovalRequest, _cancel: &CancellationToken) -> Approval {
        self.asked.lock().unwrap().push(request.clone());
        self.answer
    }
}

/// Sends `message` and returns how the turn ended, what the model said and
/// every event on the way.
async fn turn(engine: &mut Engine, message: &str) -> (TurnEnd, String, Vec<Event>) {
    let seen = Mutex::new(Vec::new());
    let sink = |event: Event| seen.lock().unwrap().push(event);
    let report = engine.send(message, &sink, &CancellationToken::new()).await;
    (report.end, report.text, seen.into_inner().unwrap())
}

/// How the call with `id` ended and what the model was told.
fn outcome_of(events: &[Event], id: &str) -> (ToolStatus, String) {
    events
        .iter()
        .find_map(|event| match event {
            Event::ToolFinished {
                id: finished,
                outcome,
                ..
            } if finished == id => Some((outcome.status, outcome.text.clone())),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no call {id} finished in {events:?}"))
}

fn tool_names(setup: &gpterminal_agent::engine::Setup, mode: ApprovalMode) -> Vec<String> {
    let toolbox = setup.toolbox.as_ref().expect("a tool layer");
    toolbox
        .definitions(mode)
        .into_iter()
        .map(|tool| tool.name)
        .collect()
}

#[tokio::test]
async fn a_turn_reads_and_writes_through_the_tool_layer_in_the_given_directory() {
    let rig = Rig::new("hooks:\n  pre_tool:\n    - command: exit 3\n");
    let project = rig.project.path();
    fs::write(
        project.join("notes.txt"),
        "the ratchet is in the left drawer\n",
    )
    .unwrap();
    let outside = rig.home.path().join("config.yaml");
    rig.fake.reply(
        Reply::new()
            .tool_call("call-1", "read_file", r#"{"path":"notes.txt"}"#)
            .tool_call(
                "call-2",
                "read_file",
                json!({ "path": outside }).to_string(),
            ),
    );
    rig.fake.reply(Reply::new().tool_call(
        "call-3",
        "write_file",
        r#"{"path":"answer.txt","content":"left drawer\n"}"#,
    ));
    rig.fake
        .reply(Reply::new().text("It is in the left drawer."));

    let services = rig.services();
    let approver = Answers::always(Approval::Yes);
    let setup = services
        .setup_with(
            &rig.ctx,
            rig.client(),
            rig.options(Mode::Chat),
            approver.clone(),
        )
        .await
        .expect("a setup");
    assert_eq!(setup.system.work_dir, project.display().to_string());
    let mut engine = Engine::new(Mode::Chat, setup);
    let (end, text, events) = turn(&mut engine, "where is the ratchet?").await;

    assert_eq!(end, TurnEnd::Complete);
    assert_eq!(text, "It is in the left drawer.");

    // The file in the project was read, and its content went to the model.
    let (status, read) = outcome_of(&events, "call-1");
    assert_eq!(status, ToolStatus::Ok);
    assert!(read.contains("the ratchet is in the left drawer"), "{read}");
    let requests = rig.fake.requests();
    assert_eq!(requests.len(), 3);
    let answered: Vec<&Message> = requests[1]
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::Tool)
        .collect();
    assert_eq!(answered.len(), 2);
    assert_eq!(answered[0].text(), read);

    // A file outside the project is not read, wherever the program runs.
    let (status, refused) = outcome_of(&events, "call-2");
    assert_eq!(status, ToolStatus::Error);
    assert!(refused.contains("is outside the workspace"), "{refused}");

    // The write was put to the front end's approver and then carried out.
    let asked = approver.asked();
    let [ApprovalRequest::FileWrite(write)] = &asked[..] else {
        panic!("asked about {asked:?}");
    };
    assert!(write.path.ends_with("answer.txt"), "{:?}", write.path);
    assert_eq!(write.after, "left drawer\n");
    assert_eq!(outcome_of(&events, "call-3").0, ToolStatus::Ok);
    assert_eq!(
        fs::read_to_string(project.join("answer.txt")).unwrap(),
        "left drawer\n"
    );

    // The configured hook ran before each call, and its failure reached
    // the turn's events.
    let failed_hooks: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            Event::Notice(Notice::Tool { call_id, text })
                if text == "hook pre_tool #1 exited with status 3" =>
            {
                Some(call_id.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(failed_hooks, ["call-1", "call-2", "call-3"]);

    // The model was told where it works and what it can call there.
    let prompt = requests[0].messages[0].text().into_owned();
    assert!(
        prompt.contains(&format!("Working directory: {}", project.display())),
        "{prompt}"
    );
    let offered: Vec<&str> = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    for tool in ["read_file", "run_command", "write_file", "fetch_url"] {
        assert!(offered.contains(&tool), "{tool} is missing in {offered:?}");
    }
    assert_eq!(rig.notices(), Vec::<String>::new());
    services.shutdown().await;
}

#[tokio::test]
async fn read_only_tools_change_nothing_and_a_conversation_without_tools_has_none() {
    let rig = Rig::new("approval_mode: yolo\n");
    let services = rig.services();
    let approver = Answers::always(Approval::Yes);

    let looking = Options {
        tools: ToolAccess::ReadOnly,
        ..rig.options(Mode::Chat)
    };
    let setup = services
        .setup_with(&rig.ctx, rig.client(), looking, approver.clone())
        .await
        .expect("a setup");
    let offered = tool_names(&setup, ApprovalMode::Yolo);
    for tool in ["read_file", "search_text", "web_search", "run_command"] {
        assert!(offered.iter().any(|name| name == tool), "{offered:?}");
    }
    for tool in ["write_file", "edit_file", "execute_code", "save_memory"] {
        assert!(!offered.iter().any(|name| name == tool), "{offered:?}");
    }
    // A model that calls one anyway is turned away, in the mode that asks
    // about nothing.
    rig.fake.reply(Reply::new().tool_call(
        "call-1",
        "write_file",
        r#"{"path":"answer.txt","content":"x"}"#,
    ));
    rig.fake.reply(Reply::new().text("I could not write it."));
    let mut engine = Engine::new(Mode::Chat, setup);
    let (_, _, events) = turn(&mut engine, "write the answer down").await;
    let (status, refused) = outcome_of(&events, "call-1");
    assert_eq!(status, ToolStatus::Denied);
    assert_eq!(
        refused,
        "Error: write_file is not available in read-only chat mode"
    );
    assert!(!rig.project.path().join("answer.txt").exists());
    assert_eq!(approver.asked(), []);

    let talking = Options {
        tools: ToolAccess::Off,
        ..rig.options(Mode::Chat)
    };
    let setup = services
        .setup_with(&rig.ctx, rig.client(), talking, approver)
        .await
        .expect("a setup");
    assert!(setup.toolbox.is_none());
    rig.fake.reply(Reply::new().text("Hello."));
    let mut engine = Engine::new(Mode::Chat, setup);
    let (end, _, _) = turn(&mut engine, "hello").await;
    assert_eq!(end, TurnEnd::Complete);
    let sent = rig.fake.requests();
    assert_eq!(sent.last().expect("a request").tools, []);
}

#[tokio::test]
async fn each_kind_of_conversation_is_told_what_its_prompt_has_a_place_for() {
    let rig = Rig::new("");
    MemoryStore::new(&rig.ctx.paths, rig.ctx.clock.clone())
        .set("editor", "helix")
        .expect("remember");
    fs::write(
        rig.project.path().join("AGENTS.md"),
        "Run the tests with make check.\n",
    )
    .unwrap();
    let services = rig.services();
    let setup_for = async |mode: Mode| {
        services
            .setup_with(
                &rig.ctx,
                rig.client(),
                rig.options(mode),
                Answers::always(Approval::No),
            )
            .await
            .expect("a setup")
    };

    let code = setup_for(Mode::Code).await;
    assert!(code.memory.contains("- editor: helix"), "{}", code.memory);
    assert!(
        code.project.starts_with("Project context:\n"),
        "{}",
        code.project
    );
    assert!(
        code.project.contains("Run the tests with make check."),
        "{}",
        code.project
    );
    let engine = Engine::new(Mode::Code, code);
    let prompt = engine.history()[0].text().into_owned();
    assert!(prompt.contains("- editor: helix"), "{prompt}");
    assert!(
        prompt.contains("Run the tests with make check."),
        "{prompt}"
    );

    let chat = setup_for(Mode::Chat).await;
    assert!(chat.memory.contains("- editor: helix"), "{}", chat.memory);
    assert_eq!(chat.project, "");

    let template = setup_for(Mode::Template {
        instructions: "Answer in one word.".to_owned(),
    })
    .await;
    assert_eq!(template.memory, "");
    assert_eq!(template.project, "");
    assert_eq!(rig.notices(), Vec::<String>::new());
}

#[tokio::test]
async fn a_memory_file_that_cannot_be_used_costs_the_memory_and_is_reported() {
    let rig = Rig::new("");
    let file = rig.ctx.paths.memory_file();
    fs::write(&file, "{ \"entries\": [").unwrap();
    let services = rig.services();
    let setup = services
        .setup_with(
            &rig.ctx,
            rig.client(),
            rig.options(Mode::Chat),
            Answers::always(Approval::No),
        )
        .await
        .expect("the conversation still starts");
    assert_eq!(setup.memory, "");
    let notices = rig.notices();
    let [notice] = &notices[..] else {
        panic!("reported {notices:?}");
    };
    assert!(
        notice.starts_with(&format!("{} is not a valid memory file: ", file.display())),
        "{notice}"
    );
    assert!(
        notice.ends_with("; this conversation starts without what was remembered"),
        "{notice}"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "{ \"entries\": [");
}

#[tokio::test]
async fn an_agent_run_is_taken_up_in_the_directory_it_was_started_in() {
    let rig = Rig::new("");
    let services = rig.services();
    let approver = Answers::always(Approval::No);
    let store = SessionStore::new(&rig.ctx.paths, rig.ctx.clock.clone());

    let setup = services
        .setup_with(
            &rig.ctx,
            rig.client(),
            rig.options(Mode::Agent),
            approver.clone(),
        )
        .await
        .expect("a setup");
    let limits = AgentOptions {
        max_steps: 3,
        auto_approve: false,
    };
    let mut agent = Agent::start("tidy the notes", limits, setup);
    agent.engine_mut().name_session("tidy");
    rig.fake.reply(Reply::new().text("Nothing to tidy."));
    let sink = |_: Event| {};
    agent.run(&sink, &CancellationToken::new()).await;
    agent.save(&store).expect("save the run");

    // The options of a resume name no directory; the saved run does.
    let saved: Session<Message> = store.load("tidy").expect("load the run");
    let resuming = Options::new(Mode::Agent, &rig.ctx.settings).resuming(&saved);
    assert_eq!(
        resuming.work_dir.as_deref(),
        Some(rig.project.path()),
        "the program runs in {:?}",
        std::env::current_dir()
    );
    let setup = services
        .setup_with(&rig.ctx, rig.client(), resuming.clone(), approver.clone())
        .await
        .expect("a setup");
    let resumed = Agent::resume(saved.clone(), 3, setup).expect("the run goes on");
    assert_eq!(Path::new(resumed.cwd()), rig.project.path());

    let chat = Session {
        data: SessionData::Chat(Conversation::default()),
        ..saved
    };
    let elsewhere = Options::new(Mode::Chat, &rig.ctx.settings).resuming(&chat);
    assert_eq!(elsewhere.work_dir, None);

    // A run whose directory is gone cannot go on anywhere else.
    let gone = rig.project.path().to_path_buf();
    fs::remove_dir_all(&gone).unwrap();
    let refused = services
        .setup_with(&rig.ctx, rig.client(), resuming, approver)
        .await
        .err()
        .expect("no setup for a missing directory");
    let refused = refused.downcast::<Failure>().expect("a failure");
    assert!(
        refused
            .message()
            .starts_with(&format!("cannot work in {}: ", gone.display())),
        "{}",
        refused.message()
    );
}

/// The variable that makes this test binary an MCP server: the directory
/// the server keeps its records in.
const STAND_IN: &str = "GPTERMINAL_TEST_MCP_STAND_IN";

/// Not a test of its own: the MCP server the tests start, which is this
/// test binary run again, so that no interpreter is needed. It offers one
/// tool, counts its starts in `starts`, and holds a lock on `alive` for as
/// long as it lives. The harness prints its own lines to stdout first; the
/// client reads past whatever is not a message.
#[test]
fn mcp_stand_in() {
    let Ok(dir) = std::env::var(STAND_IN) else {
        return;
    };
    let dir = PathBuf::from(dir);
    let mut starts = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("starts"))
        .expect("open the record of starts");
    writeln!(starts, "start").expect("record the start");
    let alive = File::create(dir.join("alive")).expect("create the lock file");
    alive.lock().expect("hold the lock");

    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lines() {
        let Ok(message) = serde_json::from_str::<Value>(&line.expect("read a request")) else {
            continue;
        };
        let result = match message["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "stand-in", "version": "1" },
            }),
            Some("tools/list") => json!({ "tools": [{
                "name": "lookup",
                "description": "Look a word up",
                "inputSchema": {
                    "type": "object",
                    "properties": { "word": { "type": "string" } },
                },
            }] }),
            Some("tools/call") => {
                let word = message["params"]["arguments"]["word"]
                    .as_str()
                    .unwrap_or_default();
                json!({ "content": [{ "type": "text", "text": format!("{word}: a toothed wheel") }] })
            }
            // Notifications, which want no answer.
            _ => continue,
        };
        let answer = json!({ "jsonrpc": "2.0", "id": message["id"], "result": result });
        writeln!(out, "{answer}")
            .and_then(|()| out.flush())
            .expect("answer");
    }
    // The input ended: the client is done with this server.
    std::process::exit(0);
}

/// What the server that cannot start is given as its credential.
const TOKEN: &str = "tok-ZZLEAKZZ-0123456789abcdef";

/// A config file with the stand-in server, which records in `records`, and
/// a server whose command does not exist. That command has the server's
/// token in its name, which is how the token gets into the reason the
/// server did not start. JSON is YAML, and spares a Windows path its
/// backslashes.
fn config_with_servers(records: &Path) -> String {
    let exe = std::env::current_exe().expect("path of the test binary");
    json!({
        "mcp_servers": {
            "dictionary": {
                "command": exe,
                "args": ["--exact", "conversation::tests::mcp_stand_in", "--nocapture"],
                "env": { STAND_IN: records },
            },
            "absent": {
                "command": records.join(format!("serve-{TOKEN}")),
                "env": { "SERVICE_TOKEN": TOKEN },
            },
        },
    })
    .to_string()
}

fn is_held(lock_file: &Path) -> bool {
    File::open(lock_file)
        .expect("open the lock file")
        .try_lock()
        .is_err()
}

#[tokio::test]
async fn mcp_servers_start_once_serve_every_conversation_and_are_gone_after_shutdown() {
    let records = tempfile::tempdir().expect("record directory");
    let rig = Rig::new(&config_with_servers(records.path()));
    let services = rig.services();
    let approver = Answers::always(Approval::Yes);
    assert_eq!(services.mcp_servers(), []);

    let first = services
        .setup_with(
            &rig.ctx,
            rig.client(),
            rig.options(Mode::Chat),
            approver.clone(),
        )
        .await
        .expect("a setup");
    let second = services
        .setup_with(
            &rig.ctx,
            rig.client(),
            rig.options(Mode::Code),
            approver.clone(),
        )
        .await
        .expect("a setup");
    for setup in [&first, &second] {
        let offered = tool_names(setup, ApprovalMode::Default);
        assert_eq!(offered.last().map(String::as_str), Some("lookup"));
    }
    assert_eq!(
        fs::read_to_string(records.path().join("starts")).unwrap(),
        "start\n",
        "one process serves both conversations"
    );

    // The server that could not start is reported once, with its
    // credential masked, and both are listed.
    let notices = rig.notices();
    let [notice] = &notices[..] else {
        panic!("reported {notices:?}");
    };
    assert!(
        notice.starts_with("MCP server `absent` did not start: "),
        "{notice}"
    );
    assert!(notice.contains("serve-«REDACTED»"), "{notice}");
    assert!(!notice.contains(TOKEN), "{notice}");
    let servers = services.mcp_servers();
    let states: Vec<(&str, bool, &[String])> = servers
        .iter()
        .map(|server| {
            (
                server.name.as_str(),
                server.state == ServerState::Running,
                &server.tools[..],
            )
        })
        .collect();
    assert_eq!(
        states,
        [
            ("absent", false, &[][..]),
            ("dictionary", true, &["lookup".to_owned()][..]),
        ]
    );

    // A call goes to the approver, then to the server, then to the model.
    rig.fake
        .reply(Reply::new().tool_call("call-1", "lookup", r#"{"word":"ratchet"}"#));
    rig.fake.reply(Reply::new().text("A toothed wheel."));
    let mut engine = Engine::new(Mode::Chat, first);
    let (end, _, events) = turn(&mut engine, "what is a ratchet?").await;
    assert_eq!(end, TurnEnd::Complete);
    assert_eq!(
        outcome_of(&events, "call-1"),
        (ToolStatus::Ok, "ratchet: a toothed wheel".to_owned())
    );
    let asked = approver.asked();
    let [ApprovalRequest::Mcp(call)] = &asked[..] else {
        panic!("asked about {asked:?}");
    };
    assert_eq!(
        (call.tool.as_str(), call.server.as_str()),
        ("lookup", "dictionary")
    );

    let alive = records.path().join("alive");
    assert!(is_held(&alive), "the server is running");
    services.shutdown().await;
    assert!(!is_held(&alive), "the server outlived the shutdown");
}

#[tokio::test]
async fn nothing_is_started_when_the_provider_cannot_be_used() {
    let records = tempfile::tempdir().expect("record directory");
    let rig = Rig::new(&config_with_servers(records.path()));
    let services = rig.services();
    let refused = services
        .setup(
            &rig.ctx,
            rig.options(Mode::Chat),
            Answers::always(Approval::No),
        )
        .await
        .err()
        .expect("no credential is configured");
    assert_eq!(
        refused.to_string(),
        AiError::missing_credential(ProviderKind::OpenAi).to_string()
    );
    assert_eq!(services.mcp_servers(), []);
    assert!(!records.path().join("starts").exists());
    assert_eq!(rig.notices(), Vec::<String>::new());
}

#[tokio::test]
async fn a_start_that_is_interrupted_fails_as_the_interruption_and_reports_nothing() {
    let records = tempfile::tempdir().expect("record directory");
    let rig = Rig::new(&config_with_servers(records.path()));
    let services = rig.services();
    rig.ctx.interrupts.deliver(Termination::Terminate);
    let stopped = services
        .setup_with(
            &rig.ctx,
            rig.client(),
            rig.options(Mode::Chat),
            Answers::always(Approval::No),
        )
        .await
        .err()
        .expect("the command was told to stop");
    let stopped = stopped.downcast::<Failure>().expect("a failure");
    assert_eq!(stopped.exit_code(), exit::INTERRUPTED);
    assert_eq!(rig.notices(), Vec::<String>::new());
    services.shutdown().await;
    assert!(!is_held_if_present(&records.path().join("alive")));
}

/// A server that was given up on before it began may never have made its
/// lock file.
fn is_held_if_present(lock_file: &Path) -> bool {
    lock_file.exists() && is_held(lock_file)
}
