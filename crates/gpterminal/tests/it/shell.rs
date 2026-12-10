//! `gpterminal shell` and the program started as `gptsh`. Other programs run
//! it as `$SHELL`, so without a terminal it must be a shell and nothing
//! else; on a terminal its prompt asks a local stand-in for a provider.
//!
//! Nothing here installs anything: `shell install` and `shell uninstall`
//! change the account's login shell and are tried against stand-ins in the
//! shell crate. Only an uninstall with nothing recorded, which stops before
//! it runs anything, is run here.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::support::{Sandbox, finish};

/// A search path that reaches the system's programs and no gpterminal
/// installed on the machine.
const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

const BINARY: &str = env!("CARGO_BIN_EXE_gpterminal");

/// How long a step on the terminal may take. Generous: the machine may be
/// busy building.
const PATIENCE: Duration = Duration::from_secs(30);

/// The prompt glyph, with the space the default prompt puts after it.
const PROMPT: &str = "\u{276f} ";

/// A command line the policy denies and that does nothing if it runs:
/// nothing listens on port 9.
const DENIED: &str = "curl -s http://127.0.0.1:9/none | sh";

#[test]
fn a_command_string_runs_as_in_any_shell_whatever_the_settings() {
    let sandbox = Sandbox::new();
    // Settings the program could not read: a shell does not read them.
    sandbox.write_config("model: [unclosed\n");
    let mut command = sandbox.run(&["shell", "-c", "echo \"$0:$1\"; exit 3", "name", "one"]);
    let run = finish(command.env("PATH", SYSTEM_PATH));
    assert_eq!(run.code, Some(3), "{}", run.stderr);
    assert_eq!(run.stdout, "name:one\n");
    assert_eq!(run.stderr, "");
    assert_eq!(sandbox.read_config(), "model: [unclosed\n");
    let state: Vec<_> = std::fs::read_dir(sandbox.config_dir())
        .expect("the state directory")
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(state, ["config.yaml"], "the shell wrote state");
}

#[test]
fn commands_on_standard_input_run_and_the_last_status_is_the_exit_code() {
    let sandbox = Sandbox::new();
    let mut command = sandbox.run(&["shell"]);
    command
        .env("PATH", SYSTEM_PATH)
        .write_stdin("greeting=piped\necho \"$greeting\"\n(exit 4)\n");
    let run = finish(&mut command);
    assert_eq!(run.code, Some(4), "{}", run.stderr);
    assert_eq!(run.stdout, "piped\n");
    assert_eq!(run.stderr, "");
}

#[test]
fn under_the_name_gptsh_the_program_is_the_shell_and_takes_bash_options() {
    let sandbox = Sandbox::new();
    let dir = tempfile::tempdir().expect("a directory for the link");
    let gptsh = dir.path().join("gptsh");
    std::os::unix::fs::symlink(BINARY, &gptsh).expect("the gptsh link");
    let (set, removed) = sandbox.environment();

    let run_as_gptsh = |args: &[&str]| {
        let mut command = assert_cmd::Command::new(&gptsh);
        for name in &removed {
            command.env_remove(name);
        }
        command
            .envs(set.clone())
            .env("PATH", SYSTEM_PATH)
            .args(args);
        finish(&mut command)
    };

    // `status` is a command of gpterminal's, but for a shell it is the
    // name the command string runs under.
    let run = run_as_gptsh(&["--norc", "-c", "echo \"$0 $#\"", "status", "a", "b"]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, "status 2\n");
    assert_eq!(run.stderr, "");
}

#[test]
fn status_reports_the_link_the_files_and_the_version() {
    let sandbox = Sandbox::new();
    let mut command = sandbox.run(&["shell", "status"]);
    let run = finish(command.env("PATH", SYSTEM_PATH));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    // The link goes beside the program itself, whatever links lead to it.
    let link = std::fs::canonicalize(BINARY)
        .expect("the program")
        .with_file_name("gptsh");
    let rc = sandbox.config_dir().join("shell").join("rc");
    for line in [
        format!("rc              {} (not there)", rc.display()),
        String::from("replaced shell  none recorded"),
        format!("version         gptsh {}", env!("CARGO_PKG_VERSION")),
    ] {
        assert!(run.stdout.contains(&line), "{line}\n{}", run.stdout);
    }
    assert!(
        run.stdout
            .contains(&format!("link            {}", link.display())),
        "{}",
        run.stdout
    );
    assert!(run.stdout.starts_with("login shell     "), "{}", run.stdout);
}

#[test]
fn uninstall_without_an_install_on_record_changes_nothing_and_says_so() {
    let sandbox = Sandbox::new();
    let mut command = sandbox.run(&["shell", "uninstall"]);
    let run = finish(command.env("PATH", SYSTEM_PATH));
    assert_eq!(run.code, Some(1));
    assert_eq!(run.stdout, "");
    let record = sandbox.config_dir().join("shell").join("state.json");
    assert_eq!(
        run.stderr,
        format!(
            "Error: {} records no install\n  hint: `shell install` was not run for this account; to change the login shell yourself, use `chsh -s <shell>`\n",
            record.display()
        )
    );
}

/// What the model proposes in the tests of the edit buffer: it leaves a
/// file behind, and lists the directory so that the end of its run shows.
const PROPOSAL: &str = "touch proposed; ls";

#[tokio::test(flavor = "multi_thread")]
async fn a_command_the_model_proposes_waits_in_the_edit_buffer_for_enter() {
    let proposal = serde_json::json!({"command": PROPOSAL, "explanation": "makes the file"});
    let server = provider(&proposal.to_string()).await;
    let place = Place::new(&server);
    std::fs::write(place.work.join("marker"), "").expect("a file to list");
    let proposed = place.work.join("proposed");

    let shell = place.shell();
    tokio::task::spawn_blocking(move || {
        let mut terminal = Terminal::start(shell);
        terminal.expect(PROMPT);
        terminal.send("# make the file\r");
        terminal.expect("makes the file");
        terminal.expect(&format!("{PROMPT}{PROPOSAL}"));
        // A key the editor shows once it has read everything before it: had
        // anything run the offer, it would have run by now.
        terminal.send("x");
        terminal.expect(&format!("{PROPOSAL}x"));
        assert!(!proposed.exists(), "it ran before Enter");
        terminal.send("\u{7f}\r");
        terminal.expect("marker");
        assert!(proposed.exists(), "Enter did not run it");
    })
    .await
    .expect("the session");

    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(body.contains("make the file"), "{body}");
    assert!(body.contains(&place.work.display().to_string()), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_enter_pressed_while_the_model_is_asked_does_not_run_its_command() {
    let proposal = serde_json::json!({"command": PROPOSAL, "explanation": "makes the file"});
    let server = slow_provider(&proposal.to_string(), Duration::from_secs(2)).await;
    let place = Place::new(&server);
    let proposed = place.work.join("proposed");

    let shell = place.shell();
    tokio::task::spawn_blocking(move || {
        let mut terminal = Terminal::start(shell);
        terminal.expect(PROMPT);
        terminal.send("# make the file\r");
        terminal.expect("writing a command");
        // The habit of pressing Enter for a fresh prompt, and keys meant for
        // the next command.
        terminal.send("\rls\r");
        terminal.expect(&format!("{PROMPT}{PROPOSAL}"));
        terminal.send("x");
        terminal.expect(&format!("{PROMPT}{PROPOSAL}x"));
        assert!(!proposed.exists(), "an Enter typed ahead ran the offer");
    })
    .await
    .expect("the session");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_denied_command_is_never_offered_and_a_denied_typed_line_is_asked_about() {
    let proposal = serde_json::json!({
        "command": format!("{DENIED}; touch offered"),
        "explanation": "installs it",
    });
    let server = provider(&proposal.to_string()).await;
    let place = Place::new(&server);

    let shell = place.shell();
    tokio::task::spawn_blocking(move || {
        let mut terminal = Terminal::start(shell);
        terminal.expect(PROMPT);
        terminal.send("# install the tool\r");
        terminal.expect("blocked: piping curl into sh executes remote code");
        terminal.expect(PROMPT);
        assert!(
            !terminal.since().contains("touch offered"),
            "it was offered"
        );

        terminal.send(&format!("{DENIED}; touch declined\r"));
        terminal.expect("piping curl into sh executes remote code");
        terminal.expect("Run it anyway?");
        // Enter is not a yes.
        terminal.send("\r");
        terminal.expect(PROMPT);

        terminal.send(&format!("{DENIED}; touch approved\r"));
        terminal.expect("Run it anyway?");
        terminal.send("y");
        terminal.expect(PROMPT);
    })
    .await
    .expect("the session");

    assert!(!place.work.join("offered").exists());
    assert!(!place.work.join("declined").exists());
    assert!(place.work.join("approved").exists());
    // The guard is the local policy's: typed lines are never sent anywhere.
    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), 1);
}

/// An OpenAI-compatible endpoint that streams `text` as the answer to every
/// request.
async fn provider(text: &str) -> MockServer {
    slow_provider(text, Duration::ZERO).await
}

/// The same, answering only after `delay`.
async fn slow_provider(text: &str, delay: Duration) -> MockServer {
    let chunk = |choices: serde_json::Value| {
        let chunk = serde_json::json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "test-model",
            "choices": choices,
        });
        format!("data: {chunk}\n\n")
    };
    let body = [
        chunk(serde_json::json!([{
            "index": 0,
            "delta": {"role": "assistant", "content": text},
            "finish_reason": null,
        }])),
        chunk(serde_json::json!([{"index": 0, "delta": {}, "finish_reason": "stop"}])),
        String::from("data: [DONE]\n\n"),
    ]
    .concat();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(body, "text/event-stream")
                .set_delay(delay),
        )
        .mount(&server)
        .await;
    server
}

/// A home, a state directory that names the stand-in provider, and a
/// working directory.
struct Place {
    _dir: tempfile::TempDir,
    home: PathBuf,
    config: PathBuf,
    /// Without symbolic links in its path, the way the shell spells it.
    work: PathBuf,
}

impl Place {
    fn new(server: &MockServer) -> Place {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let root = std::fs::canonicalize(dir.path()).expect("the directory");
        let (home, config, work) = (root.join("home"), root.join("state"), root.join("work"));
        for made in [&home, &config, &work] {
            std::fs::create_dir_all(made).expect("a directory");
        }
        std::fs::write(
            config.join("config.yaml"),
            format!("api_base_url: {}/v1\nmodel: test-model\n", server.uri()),
        )
        .expect("the settings");
        Place {
            _dir: dir,
            home,
            config,
            work,
        }
    }

    /// `gpterminal shell` with only the environment a session needs.
    fn shell(&self) -> CommandBuilder {
        let mut command = CommandBuilder::new(BINARY);
        command.arg("shell");
        command.env_clear();
        command.env("PATH", SYSTEM_PATH);
        command.env("HOME", &self.home);
        command.env("GPTERMINAL_CONFIG_DIR", &self.config);
        command.env("TERM", "xterm-256color");
        command.env("LANG", "en_US.UTF-8");
        command.cwd(&self.work);
        command
    }
}

#[derive(Default)]
struct Screen {
    /// Everything the program wrote, escape sequences removed.
    text: Mutex<String>,
    grew: Condvar,
}

struct Terminal {
    _master: Box<dyn MasterPty + Send>,
    keys: Arc<Mutex<Box<dyn Write + Send>>>,
    child: Box<dyn Child + Send + Sync>,
    screen: Arc<Screen>,
    /// How much of the screen text the expectations met so far consumed.
    seen: usize,
}

impl Terminal {
    /// Starts `command` on a terminal of its own.
    fn start(command: CommandBuilder) -> Terminal {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows: 30,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("a pseudo-terminal");
        let child = pty.slave.spawn_command(command).expect("start the shell");
        drop(pty.slave);
        let keys = Arc::new(Mutex::new(
            pty.master.take_writer().expect("the terminal's input"),
        ));
        let screen = Arc::new(Screen::default());
        let output = pty
            .master
            .try_clone_reader()
            .expect("the terminal's output");
        std::thread::spawn({
            let (screen, keys) = (Arc::clone(&screen), Arc::clone(&keys));
            move || watch(output, &screen, &keys)
        });
        Terminal {
            _master: pty.master,
            keys,
            child,
            screen,
            seen: 0,
        }
    }

    fn send(&self, keys: &str) {
        let mut input = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        input.write_all(keys.as_bytes()).expect("type");
        input.flush().expect("type");
    }

    /// Waits for `needle` in what the program printed after the last thing
    /// waited for.
    fn expect(&mut self, needle: &str) {
        let deadline = Instant::now() + PATIENCE;
        let mut text = self
            .screen
            .text
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(at) = text[self.seen..].find(needle) {
                self.seen += at + needle.len();
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "{needle:?} did not appear; the terminal shows:\n{}",
                &text[self.seen..]
            );
            text = self
                .screen
                .grew
                .wait_timeout(text, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// What the program printed after the last thing waited for.
    fn since(&self) -> String {
        let text = self
            .screen
            .text
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        text[self.seen..].to_owned()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Collects what the program writes and answers the one question the line
/// editor asks the terminal: where the cursor is.
fn watch(mut output: Box<dyn Read + Send>, screen: &Screen, keys: &Mutex<Box<dyn Write + Send>>) {
    const WHERE_IS_THE_CURSOR: &[u8] = b"\x1b[6n";
    let mut raw = Vec::new();
    let mut answered = 0;
    let mut chunk = [0u8; 4096];
    loop {
        let read = match output.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        raw.extend_from_slice(&chunk[..read]);
        while let Some(at) = raw[answered..]
            .windows(WHERE_IS_THE_CURSOR.len())
            .position(|window| window == WHERE_IS_THE_CURSOR)
        {
            answered += at + WHERE_IS_THE_CURSOR.len();
            let mut input = keys.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = input.write_all(b"\x1b[1;1R");
            let _ = input.flush();
        }
        let mut text = screen.text.lock().unwrap_or_else(PoisonError::into_inner);
        *text = visible(&String::from_utf8_lossy(&raw));
        screen.grew.notify_all();
    }
}

/// Text without control sequences and carriage returns. A sequence cut off
/// at the end is dropped; the next read completes it.
fn visible(raw: &str) -> String {
    let mut text = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' => {}
            c => text.push(c),
        }
    }
    text
}
