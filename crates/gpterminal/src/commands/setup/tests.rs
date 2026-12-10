//! The whole flow, with the keys a person would press and a provider on
//! this machine. Nothing here reaches a real service: every endpoint a
//! check goes to is a local server.

use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gpterminal_core::MapEnv;
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_ui::{Caps, Capture, ColorLevel};
use tempfile::TempDir;
use wiremock::matchers::{header, method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::context::load_settings;
use crate::interrupt::Interrupts;
use crate::report::failure_of;

const GOOD_KEY: &str = "sk-ant-good-0123456789abcdefghij";
const BAD_KEY: &str = "sk-ant-wrong-0123456789abcdefghij";

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn typed(text: &str) -> Vec<KeyEvent> {
    text.chars().map(|c| key(KeyCode::Char(c))).collect()
}

fn enter() -> Vec<KeyEvent> {
    vec![key(KeyCode::Enter)]
}

fn down(times: usize) -> Vec<KeyEvent> {
    vec![key(KeyCode::Down); times]
}

fn escape() -> Vec<KeyEvent> {
    vec![key(KeyCode::Esc)]
}

/// Ctrl+U: empties an input line that came filled in.
fn cleared() -> Vec<KeyEvent> {
    vec![KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)]
}

fn interrupt() -> Vec<KeyEvent> {
    vec![KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)]
}

/// A user's machine: a home directory with the state directory inside and
/// an environment.
struct Desk {
    home: TempDir,
    env: MapEnv,
    shell: &'static str,
    /// The global options of the command line.
    options: Overrides,
}

impl Desk {
    fn new() -> Desk {
        let home = tempfile::tempdir().expect("tempdir");
        let env = MapEnv::new()
            .with(CONFIG_DIR_VAR, home.path().join("state").to_string_lossy())
            .with("HOME", home.path().to_string_lossy())
            .with("USERPROFILE", home.path().to_string_lossy());
        Desk {
            home,
            env,
            shell: "zsh",
            options: Overrides::default(),
        }
    }

    fn with(mut self, name: &str, value: &str) -> Desk {
        self.env = self.env.with(name, value);
        self
    }

    fn config_file(&self) -> PathBuf {
        self.home.path().join("state").join("config.yaml")
    }

    fn write_config(&self, yaml: &str) {
        std::fs::create_dir_all(self.home.path().join("state")).expect("state directory");
        std::fs::write(self.config_file(), yaml).expect("write config");
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.config_file()).expect("read config")
    }

    fn startup_file(&self) -> PathBuf {
        self.home.path().join(".zshrc")
    }

    /// Runs the flow with `keys` pressed in order. The questions go to a
    /// terminal; standard output is a pipe, so that what is printed there
    /// can be compared as it is.
    async fn setup(&self, keys: Vec<Vec<KeyEvent>>) -> (anyhow::Result<ExitCode>, Capture) {
        let terminal = Caps::new(ColorLevel::None, true, Some(100), true);
        let pipe = Caps::new(ColorLevel::None, true, None, false);
        let capture = Capture::with_keys(pipe, terminal, keys.into_iter().flatten());
        let loaded = load_settings(&self.env, &self.options).expect("settings load");
        let ctx = Ctx::new(
            loaded,
            Arc::new(self.env.clone()),
            capture.term().clone(),
            Interrupts::new(),
        );
        let http = gpterminal_core::http::client_without_proxy().expect("client");
        let flow = Flow::new(&ctx, http, self.shell.to_string());
        let outcome = guided(&ctx, flow).await;
        (outcome, capture)
    }
}

fn status(code: u8) -> String {
    format!("{:?}", ExitCode::from(code))
}

/// What was written to the terminal as a person reads it: without the
/// escape sequences that style and redraw it, and with wrapped lines
/// joined.
fn asked(capture: &Capture) -> String {
    let written = capture.err();
    let mut text = String::with_capacity(written.len());
    let mut chars = written.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // `ESC [`, parameters, and the letter that ends the sequence.
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            text.push(c);
        }
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A server that speaks OpenAI's API and lists two models to anyone.
async fn local_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": "list",
            "data": [{"id": "local-large"}, {"id": "local-small"}],
        })))
        .mount(&server)
        .await;
    server
}

/// Anthropic's API as far as listing models goes: [`GOOD_KEY`] is
/// accepted, anything else refused.
async fn anthropic() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("x-api-key", GOOD_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                {"type": "model", "id": "claude-sonnet-5-5"},
                {"type": "model", "id": "claude-haiku-5-5"},
            ],
            "has_more": false,
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "type": "error",
            "error": {"type": "authentication_error", "message": "invalid x-api-key"},
        })))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn a_local_server_is_set_up_without_a_key_and_the_startup_line_added_on_y() {
    let server = local_server().await;
    let url = format!("{}/v1", server.uri());
    let desk = Desk::new();
    std::fs::write(desk.startup_file(), "export EDITOR=vi\n").expect("write");

    let (outcome, capture) = desk
        .setup(vec![
            enter(), // provider: openai, where the list starts
            down(1), // server: another one
            enter(),
            cleared(), // base URL: not the suggestion
            typed(&url),
            enter(),
            enter(), // no key
            down(1), // model: the second one listed
            enter(),
            typed("y"), // add the line
        ])
        .await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));
    assert_eq!(
        desk.config(),
        format!("provider: openai\napi_base_url: {url}\nmodel: local-small\n")
    );
    assert_eq!(
        std::fs::read_to_string(desk.startup_file()).expect("read"),
        "export EDITOR=vi\n\n# GPTerminal shell integration\neval \"$(gpterminal init zsh)\"\n"
    );

    // `~/.zshrc`, with the separator of the platform.
    let startup_file = std::path::Path::new("~").join(".zshrc");
    let startup_file = startup_file.display();
    let shown = capture.out();
    assert_eq!(
        shown,
        format!(
            "✓ saved provider, api_base_url, model to {}\n\
             ✓ openai is configured, model local-small, at {url}\n\
             ✓ added the shell integration to {startup_file}; a new terminal loads it\n\
             · try `gpterminal chat`\n",
            desk.config_file().display(),
        )
    );
    let said = asked(&capture);
    assert!(said.contains("enter alone goes on without a key"), "{said}");
    assert!(
        said.contains("the server answered and lists 2 models"),
        "{said}"
    );
    assert!(
        said.contains(&format!("Add the line to {startup_file}? yes")),
        "{said}"
    );
    assert!(
        capture
            .err()
            .contains("\n    eval \"$(gpterminal init zsh)\"\n"),
        "the line is shown on a line of its own"
    );
}

#[tokio::test]
async fn a_refused_key_is_shown_and_can_be_entered_again() {
    let server = anthropic().await;
    let desk = Desk::new().with("ANTHROPIC_BASE_URL", &server.uri());

    let (outcome, capture) = desk
        .setup(vec![
            down(1), // provider: anthropic
            enter(),
            typed(BAD_KEY),
            enter(),
            down(1), // the check failed: go back
            enter(),
            typed(GOOD_KEY),
            enter(),
            enter(),    // model: the provider's default, where the list starts
            typed("n"), // leave the startup file alone
        ])
        .await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));
    assert_eq!(
        desk.config(),
        format!("provider: anthropic\nanthropic_api_key: {GOOD_KEY}\nmodel: claude-sonnet-5-5\n")
    );
    assert!(!desk.startup_file().exists());

    let said = asked(&capture);
    assert!(said.contains("401"), "{said}");
    assert!(said.contains("The check failed"), "{said}");
    assert!(
        said.contains("enter alone keeps the one entered before (sk-a"),
        "{said}"
    );
    assert!(
        said.contains("anthropic accepted the key and lists 2 models"),
        "{said}"
    );
    for stream in [said, capture.err(), capture.out()] {
        assert!(
            !stream.contains(BAD_KEY) && !stream.contains(GOOD_KEY),
            "{stream}"
        );
    }
    assert!(
        capture
            .out()
            .starts_with("✓ saved provider, anthropic_api_key, model to "),
        "{}",
        capture.out()
    );
}

#[tokio::test]
async fn what_is_configured_is_the_default_and_a_key_of_the_environment_is_not_written() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex("/models$"))
        .and(header("x-goog-api-key", "AIza-test-0123456789abcdefghij"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "models": [
                {"name": "models/gemini-4-hydrogen", "supportedGenerationMethods": ["generateContent"]},
                {"name": "models/gemini-4-neon", "supportedGenerationMethods": ["generateContent"]},
                {"name": "models/embedding-9", "supportedGenerationMethods": ["embedContent"]},
            ],
        })))
        .expect(1)
        .mount(&server)
        .await;
    let desk = Desk {
        shell: "tcsh",
        ..Desk::new()
            .with("GEMINI_API_KEY", "AIza-test-0123456789abcdefghij")
            .with("GEMINI_BASE_URL", &server.uri())
    };
    desk.write_config("provider: gemini\nmodel: gemini-4-neon\nkept_for_a_plugin: 7\n");

    // Enter at every step: the provider, the key and the model in force.
    let (outcome, capture) = desk.setup(vec![enter(), enter(), enter()]).await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));
    assert_eq!(
        desk.config(),
        "provider: gemini\nmodel: gemini-4-neon\nkept_for_a_plugin: 7\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(desk.config_file())
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "the file holds keys");
    }

    let said = asked(&capture);
    assert!(
        said.contains("enter alone keeps the one in GEMINI_API_KEY (AIza"),
        "{said}"
    );
    assert!(
        said.contains("there is no shell integration for tcsh"),
        "{said}"
    );
    assert!(!said.contains("Add the line"), "{said}");
    assert!(
        capture
            .out()
            .contains("✓ gemini is configured, model gemini-4-neon"),
        "{}",
        capture.out()
    );
}

#[tokio::test]
async fn a_key_that_would_go_to_another_providers_host_is_announced_before_it_is_asked_for() {
    // `api_base_url` names a gateway, and Anthropic has no endpoint of its
    // own: its requests, and its key, go to that gateway.
    let gateway = anthropic().await;
    let desk = Desk {
        shell: "gptsh",
        ..Desk::new().with("OPENAI_API_BASE_URL", &format!("{}/v1", gateway.uri()))
    };
    let (outcome, capture) = desk
        .setup(vec![
            down(1), // provider: anthropic
            enter(),
            typed(GOOD_KEY),
            enter(),
            enter(), // model
        ])
        .await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));

    let said = asked(&capture);
    let warning = format!(
        "! anthropic requests, with the Anthropic key, will go to {} because api_base_url points there",
        gateway.uri()
    );
    let (warned, asked_for_key) = (
        said.find(&warning).expect("the warning"),
        said.find("Anthropic API key").expect("the question"),
    );
    assert!(warned < asked_for_key, "{said}");
    assert!(
        said.contains("anthropic accepted the key and lists 2 models"),
        "the check went where the requests will go: {said}"
    );
}

#[tokio::test]
async fn a_gateway_is_set_up_without_being_contacted() {
    let desk = Desk {
        shell: "gptsh",
        ..Desk::new().with("OPENCLAW_AGENT", "ops")
    };
    let (outcome, capture) = desk
        .setup(vec![
            down(3), // provider: openclaw
            enter(),
            typed("gateway.example.test"),
            enter(), // not a URL: asked again, with what was typed
            cleared(),
            typed("ws://gateway.example.test:18789"),
            enter(),
            enter(), // no token: asked again
            typed("a-gateway-token"),
            enter(),
            cleared(), // agent: not the one of the environment
            typed("main"),
            enter(),
        ])
        .await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));
    assert_eq!(
        desk.config(),
        "provider: openclaw\nopenclaw_url: ws://gateway.example.test:18789\n\
         openclaw_token: a-gateway-token\nopenclaw_agent: main\n"
    );

    let said = asked(&capture);
    assert!(said.contains("openclaw_url must be a URL"), "{said}");
    assert!(
        said.contains("openclaw cannot be used without it"),
        "{said}"
    );
    assert!(
        said.contains("the agent to talk to; empty leaves it to OPENCLAW_AGENT, which names ops"),
        "{said}"
    );
    assert!(
        said.contains("! OPENCLAW_AGENT is set in the environment and takes precedence over the saved openclaw_agent"),
        "{said}"
    );
    assert!(
        said.contains("the gateway is contacted when the first message is sent"),
        "{said}"
    );
    assert!(
        said.contains("gptsh has the shell integration built in"),
        "{said}"
    );
    assert!(!said.contains("a-gateway-token"), "{said}");
}

/// A URL of `server` that carries a password.
fn with_password(server: &MockServer) -> (String, String) {
    let url = format!("http://user:hunter2secret@{}/v1", server.address());
    let masked = format!("http://user:«REDACTED»@{}/v1", server.address());
    (url, masked)
}

#[tokio::test]
async fn a_url_of_the_environment_is_named_without_its_password_and_not_written() {
    let server = local_server().await;
    let (url, masked) = with_password(&server);
    let desk = Desk::new().with("OPENAI_API_BASE_URL", &url);

    // Enter at every step. The URL stood in the line in the clear, and
    // confirming it wrote it, password and all, to the file.
    let (outcome, capture) = desk
        .setup(vec![
            enter(), // provider: openai
            enter(), // server: another one, where the variable points
            enter(), // base URL: left to the variable
            enter(), // no key
            enter(), // model: the first one listed
            typed("n"),
        ])
        .await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));
    assert_eq!(desk.config(), "provider: openai\nmodel: local-large\n");

    let said = asked(&capture);
    assert!(
        said.contains(&format!(
            "OPENAI_API_BASE_URL sets {masked}; enter alone leaves it at that and saves no URL"
        )),
        "{said}"
    );
    assert!(
        said.contains("the server answered and lists 2 models"),
        "the check went where the variable points: {said}"
    );
    for stream in [capture.err(), capture.out()] {
        assert!(!stream.contains("hunter2secret"), "{stream}");
    }
    assert!(
        capture.out().contains(&format!(
            "openai is configured, model local-large, at {masked}"
        )),
        "{}",
        capture.out()
    );
}

#[tokio::test]
async fn a_saved_url_is_the_default_and_one_with_a_password_is_kept_unseen() {
    let server = local_server().await;
    let plain = format!("{}/v1", server.uri());
    let keys = || {
        vec![
            enter(), // provider: openai
            enter(), // server: another one, as saved
            enter(), // base URL: the saved one
            enter(), // no key
            enter(), // model: the first one listed
            typed("n"),
        ]
    };

    // Without a password it stands in the line, to be confirmed or edited.
    let desk = Desk::new();
    desk.write_config(&format!("api_base_url: {plain}\n"));
    let (outcome, capture) = desk.setup(keys()).await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));
    assert_eq!(
        desk.config(),
        format!("api_base_url: {plain}\nprovider: openai\nmodel: local-large\n")
    );
    let said = asked(&capture);
    assert!(said.contains(&format!("Base URL {plain}")), "{said}");
    assert!(
        !said.contains("enter alone keeps the one that is saved (http"),
        "{said}"
    );

    let (secret, masked) = with_password(&server);
    let desk = Desk::new();
    desk.write_config(&format!("api_base_url: {secret}\n"));
    let (outcome, capture) = desk.setup(keys()).await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));
    assert_eq!(
        desk.config(),
        format!("api_base_url: {secret}\nprovider: openai\nmodel: local-large\n"),
        "the file keeps what it had"
    );
    let said = asked(&capture);
    assert!(
        said.contains(&format!(
            "enter alone keeps the one that is saved ({masked})"
        )),
        "{said}"
    );
    for stream in [capture.err(), capture.out()] {
        assert!(!stream.contains("hunter2secret"), "{stream}");
    }
}

#[tokio::test]
async fn what_an_option_sets_holds_for_the_run_and_is_written_only_when_typed() {
    let server = local_server().await;
    let url = format!("{}/v1", server.uri());
    let desk = || Desk {
        options: Overrides {
            api_base_url: Some(url.clone()),
            ..Overrides::default()
        },
        ..Desk::new()
    };

    let kept = desk();
    let (outcome, capture) = kept
        .setup(vec![
            enter(), // provider: openai
            enter(), // server: another one, where the option points
            enter(), // base URL: left to the option
            enter(), // no key
            enter(), // model: the first one listed
            typed("n"),
        ])
        .await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));
    assert_eq!(kept.config(), "provider: openai\nmodel: local-large\n");
    let said = asked(&capture);
    assert!(
        said.contains(&format!(
            "--api-base-url sets {url}; enter alone leaves it at that and saves no URL"
        )),
        "{said}"
    );
    assert!(
        said.contains("the server answered and lists 2 models"),
        "the check went where this run's requests go: {said}"
    );
    // The next command has no such option, and the summary is about it.
    assert!(
        !capture.out().contains("openai is configured"),
        "{}",
        capture.out()
    );

    let typed_in = desk();
    let (outcome, _) = typed_in
        .setup(vec![
            enter(),
            enter(),
            typed(&url),
            enter(),
            enter(),
            enter(),
            typed("n"),
        ])
        .await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));
    assert_eq!(
        typed_in.config(),
        format!("provider: openai\napi_base_url: {url}\nmodel: local-large\n")
    );
}

#[tokio::test]
async fn a_url_with_a_password_typed_before_is_kept_unseen_on_the_way_back() {
    let server = local_server().await;
    let (url, masked) = with_password(&server);
    let desk = Desk::new();
    let (outcome, capture) = desk
        .setup(vec![
            enter(), // provider: openai
            down(1), // server: another one
            enter(),
            cleared(), // base URL: not the suggestion
            typed(&url),
            enter(),
            escape(), // at the key: back to the URL
            enter(),  // which is kept
            enter(),  // no key
            enter(),  // model: the first one listed
            typed("n"),
        ])
        .await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));
    assert_eq!(
        desk.config(),
        format!("provider: openai\napi_base_url: {url}\nmodel: local-large\n")
    );
    let said = asked(&capture);
    assert!(
        said.contains(&format!(
            "enter alone keeps the one entered before ({masked})"
        )),
        "{said}"
    );
    // Esc leaves the flow at its first step and goes back at every other.
    assert!(said.contains("type to filter · esc cancel"), "{said}");
    assert!(said.contains("enter confirm · esc back"), "{said}");
    assert!(!said.contains("enter confirm · esc cancel"), "{said}");
    // On screen while it is typed; its record and everything after it, the
    // way back included, show it masked.
    assert!(
        said.contains(&format!("Base URL {masked}")),
        "the record masks it: {said}"
    );
    let (_, after_going_back) = said
        .split_once("OpenAI API key back")
        .expect("the key step was left with esc");
    assert!(!after_going_back.contains("hunter2secret"), "{said}");
}

#[tokio::test]
async fn a_gateway_of_the_environment_is_kept_without_its_password_or_a_write() {
    let desk = Desk {
        shell: "gptsh",
        ..Desk::new()
            .with(
                "OPENCLAW_URL",
                "ws://ops:hunter2secret@gateway.example.test:18789",
            )
            .with("OPENCLAW_TOKEN", "a-gateway-token")
    };
    let (outcome, capture) = desk
        .setup(vec![
            down(3), // provider: openclaw
            enter(),
            enter(), // gateway URL: left to the variable
            enter(), // token: the one of the environment
            enter(), // agent: the gateway's choice
        ])
        .await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));
    assert_eq!(desk.config(), "provider: openclaw\n");

    let said = asked(&capture);
    assert!(
        said.contains(
            "OPENCLAW_URL sets ws://ops:«REDACTED»@gateway.example.test:18789; \
             enter alone leaves it at that and saves no URL"
        ),
        "{said}"
    );
    for stream in [capture.err(), capture.out()] {
        assert!(!stream.contains("hunter2secret"), "{stream}");
    }
}

#[tokio::test]
async fn a_failed_check_can_be_passed_over_and_the_summary_says_so() {
    let server = anthropic().await;
    let desk = Desk::new().with("ANTHROPIC_BASE_URL", &server.uri());
    std::fs::write(desk.startup_file(), "eval \"$(gpterminal init zsh)\"\n").expect("write");

    let (outcome, capture) = desk
        .setup(vec![
            down(1), // provider: anthropic
            enter(),
            typed(BAD_KEY),
            enter(),
            enter(), // the check failed: try again
            down(2), // it failed again: go on
            enter(),
            enter(), // model: nothing was listed, so type one
            typed("claude-next"),
            enter(),
        ])
        .await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));
    assert_eq!(
        desk.config(),
        format!("provider: anthropic\nanthropic_api_key: {BAD_KEY}\nmodel: claude-next\n")
    );
    let said = asked(&capture);
    assert!(said.matches("The check failed").count() >= 2, "{said}");
    assert!(
        said.contains("! the credential was not checked; `gpterminal doctor --online` checks it"),
        "{said}"
    );
    assert!(
        said.contains(".zshrc already loads the shell integration"),
        "{said}"
    );
}

#[tokio::test]
async fn esc_goes_back_a_step_and_leaving_saves_nothing() {
    let server = local_server().await;
    let url = format!("{}/v1", server.uri());

    // Back from the key to the server question, and on from there.
    let desk = Desk::new();
    let (outcome, _) = desk
        .setup(vec![
            enter(),  // provider: openai
            enter(),  // server: OpenAI's own
            escape(), // at the key: back
            down(1),  // server: another one after all
            enter(),
            cleared(),
            typed(&url),
            enter(),
            enter(),  // no key
            enter(),  // model: the first one listed
            escape(), // at the startup line: back to the model
            down(1),
            enter(),
            enter(), // the startup line again: Enter is not a yes
        ])
        .await;
    assert_eq!(format!("{:?}", outcome.expect("setup")), status(0));
    assert_eq!(
        desk.config(),
        format!("provider: openai\napi_base_url: {url}\nmodel: local-small\n")
    );
    assert!(
        !desk.startup_file().exists(),
        "3.x appended to the startup file on Enter"
    );

    for (keys, code) in [
        (vec![escape()], 1),
        (vec![enter(), enter(), interrupt()], 130),
        // The keys end where a person would have closed the terminal.
        (vec![enter(), enter()], 1),
    ] {
        let desk = Desk::new();
        let (outcome, capture) = desk.setup(keys).await;
        let failure = failure_of(outcome.expect_err("left"));
        assert_eq!(failure.exit_code(), code);
        let said = asked(&capture);
        assert!(said.ends_with("· nothing was saved"), "{said}");
        assert_eq!(capture.out(), "");
        assert!(!desk.config_file().exists());
    }
}

#[tokio::test]
async fn setup_refuses_where_nobody_can_answer_or_nothing_could_be_saved() {
    let desk = Desk::new();
    let ctx_for = |capture: &Capture| {
        let loaded = load_settings(&desk.env, &Overrides::default()).expect("settings load");
        Ctx::new(
            loaded,
            Arc::new(desk.env.clone()),
            capture.term().clone(),
            Interrupts::new(),
        )
    };

    let piped = Capture::plain();
    let refused = run(&ctx_for(&piped), &SetupArgs {})
        .await
        .expect_err("3.x failed with `could not open a new TTY`");
    let failure = failure_of(refused);
    assert_eq!(
        failure.message(),
        "setup asks questions and needs a terminal"
    );
    assert_eq!(failure.exit_code(), 2);
    assert!(
        failure
            .hint()
            .is_some_and(|hint| hint.contains("gpterminal config set"))
    );
    assert_eq!(piped.err(), "");

    desk.write_config("model: [unclosed\n");
    let terminal = Caps::new(ColorLevel::None, true, Some(100), true);
    let at_a_terminal = Capture::with_keys(terminal, terminal, enter());
    let refused = run(&ctx_for(&at_a_terminal), &SetupArgs {})
        .await
        .expect_err("the file has to be fixed first");
    assert!(
        failure_of(refused)
            .message()
            .contains("is not a valid settings file"),
    );
    assert_eq!(at_a_terminal.err(), "", "nothing is asked");
    assert_eq!(desk.config(), "model: [unclosed\n");
}

#[tokio::test]
async fn setup_asks_nothing_when_the_settings_could_not_be_written() {
    let ctx_for = |desk: &Desk, capture: &Capture| {
        let loaded = load_settings(&desk.env, &Overrides::default()).expect("settings load");
        Ctx::new(
            loaded,
            Arc::new(desk.env.clone()),
            capture.term().clone(),
            Interrupts::new(),
        )
    };
    let terminal = Caps::new(ColorLevel::None, true, Some(100), true);

    // A file where the state directory belongs: found when the settings
    // are read, which is before the first question too.
    let desk = Desk::new();
    let state = desk.home.path().join("state");
    std::fs::write(&state, "").expect("write");
    let capture = Capture::with_keys(terminal, terminal, enter());
    let failure = failure_of(
        run(&ctx_for(&desk, &capture), &SetupArgs {})
            .await
            .expect_err("nothing could be saved"),
    );
    assert!(
        failure.message().contains(&state.display().to_string()),
        "{}",
        failure.message()
    );
    assert_eq!(capture.err(), "", "nothing is asked");

    // A link to nothing in its place reads as "no settings yet".
    #[cfg(unix)]
    {
        let desk = Desk::new();
        let state = desk.home.path().join("state");
        std::os::unix::fs::symlink(desk.home.path().join("gone"), &state).expect("link");
        let capture = Capture::with_keys(terminal, terminal, enter());
        let failure = failure_of(
            run(&ctx_for(&desk, &capture), &SetupArgs {})
                .await
                .expect_err("nothing could be saved"),
        );
        assert_eq!(
            failure.message(),
            format!(
                "the settings cannot be saved: {} is not a directory",
                state.display()
            )
        );
        assert_eq!(
            failure.hint(),
            Some("move it away, or name another directory with GPTERMINAL_CONFIG_DIR")
        );
        assert_eq!(capture.err(), "", "nothing is asked");
    }

    // A state directory that takes no file: every question was asked, the
    // key typed and the models listed, before the write failed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let desk = Desk::new();
        let state = desk.home.path().join("state");
        std::fs::create_dir(&state).expect("mkdir");
        let allow = |mode| {
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(mode)).expect("chmod");
        };
        allow(0o500);
        if tempfile::tempfile_in(&state).is_ok() {
            // Root writes wherever it likes; there is nothing to refuse.
            allow(0o700);
            return;
        }
        let capture = Capture::with_keys(terminal, terminal, enter());
        let refused = run(&ctx_for(&desk, &capture), &SetupArgs {}).await;
        allow(0o700);
        let failure = failure_of(refused.expect_err("nothing could be saved"));
        assert_eq!(
            failure.message(),
            format!(
                "the settings cannot be saved: {} cannot be written to",
                state.display()
            )
        );
        assert_eq!(
            failure.hint(),
            Some(
                "give yourself write access to that directory, or name another directory with GPTERMINAL_CONFIG_DIR"
            )
        );
        assert_eq!(capture.err(), "", "nothing is asked");
    }
}
