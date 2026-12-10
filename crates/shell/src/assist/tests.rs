use std::sync::atomic::AtomicUsize;

use crossterm::event::{KeyCode as Key, KeyEvent};
use gpterminal_ai::fake::{FakeProvider, Reply};
use gpterminal_core::MapEnv;
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::redact::MASK;
use gpterminal_ui::Capture;
use tempfile::TempDir;

use super::*;
use crate::interactive::interrupt::Interrupt;

/// A provider that needs no key, so the settings count as usable.
const CONFIGURED: &str = "api_base_url: http://127.0.0.1:9/v1\nmodel: test-model\n";

const TOKEN: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyzAB";

struct Fixture {
    dir: TempDir,
    runtime: tokio::runtime::Runtime,
    capture: Capture,
    provider: FakeProvider,
    interrupt: Interrupt,
    session: Session,
    hook: Hook,
    /// How often what was typed ahead was thrown away.
    discarded: Arc<AtomicUsize>,
}

impl Fixture {
    /// An assistant on `config`, answered by a scripted provider, at a
    /// terminal where `keys` are pressed.
    fn new(config: &str, keys: &[char]) -> Fixture {
        let provider = FakeProvider::new();
        let answering = provider.clone();
        Fixture::with_dial(
            config,
            keys,
            provider,
            Box::new(move |settings, redactor, usage| {
                Ok(Client::new(Arc::new(answering.clone()), settings, usage)
                    .with_redactor(redactor))
            }),
        )
    }

    fn with_dial(config: &str, keys: &[char], provider: FakeProvider, dial: Dial) -> Fixture {
        let dir = tempfile::tempdir().expect("a state directory");
        std::fs::write(dir.path().join("config.yaml"), config).expect("write the config");
        let env = MapEnv::new().with(CONFIG_DIR_VAR, dir.path().to_string_lossy());
        // Standard output as a pipe, so an answer reads back as plain lines;
        // standard error as the terminal the prompts need.
        let pipe = Caps::new(ColorLevel::None, true, None, false);
        let terminal = Caps::new(ColorLevel::None, true, Some(100), true);
        let capture = Capture::with_keys(
            pipe,
            terminal,
            keys.iter().map(|key| {
                KeyEvent::from(match key {
                    '\n' => Key::Enter,
                    key => Key::Char(*key),
                })
            }),
        );
        let discarded = Arc::new(AtomicUsize::new(0));
        let assistant = Assistant {
            env: Arc::new(env),
            overrides: Overrides::default(),
            term: capture.term().clone(),
            clock: Clock::system(),
            dial,
            system: OnceCell::new_with(Some(machine())),
            discard_typed_ahead: Box::new({
                let discarded = Arc::clone(&discarded);
                move || {
                    discarded.fetch_add(1, Ordering::SeqCst);
                }
            }),
            proposals: Mutex::default(),
        };
        let interrupt = Interrupt::default();
        Fixture {
            dir,
            runtime: tokio::runtime::Runtime::new().expect("a runtime"),
            capture,
            provider,
            session: Session::new(interrupt.clone()),
            interrupt,
            hook: Hook {
                assistant: Arc::new(assistant),
            },
            discarded,
        }
    }

    /// What the hook does once `ran` has run.
    fn after(&mut self, ran: &Ran) {
        let _context = self.runtime.enter();
        self.hook.after_line(ran, &self.session);
    }

    fn discarded(&self) -> usize {
        self.discarded.load(Ordering::SeqCst)
    }

    /// What the hook makes of a typed line.
    fn enter(&mut self, line: &str) -> LineAction {
        self.enter_as(line, line)
    }

    fn enter_as(&mut self, text: &str, expanded: &str) -> LineAction {
        let _context = self.runtime.enter();
        self.hook
            .before_line(Typed { text, expanded }, &self.session)
    }

    /// What was written to standard error, without the styling.
    fn said(&self) -> String {
        let styled = self.capture.err();
        let mut plain = String::with_capacity(styled.len());
        let mut chars = styled.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                chars.by_ref().find(|c| c.is_ascii_alphabetic());
            } else {
                plain.push(c);
            }
        }
        plain
    }

    /// The system prompt and the user message of the request numbered
    /// `index`.
    fn sent(&self, index: usize) -> (String, String) {
        let requests = self.provider.requests();
        let request = requests.get(index).expect("a request");
        let user = request
            .messages
            .last()
            .map(|message| message.text().into_owned())
            .unwrap_or_default();
        (request.system_text().unwrap_or_default(), user)
    }
}

fn machine() -> SystemInfo {
    SystemInfo {
        os: String::from("TestOS 1.0"),
        arch: String::from("aarch64"),
        shell: String::from("zsh"),
        shell_version: None,
        package_managers: vec!["brew"],
        cpu: String::new(),
        cpu_cores: 0,
        memory_bytes: None,
        gpu: String::new(),
        locale: Some(String::from("en_US.UTF-8")),
        work_dir: String::new(),
    }
}

fn command(command: &str, explanation: &str) -> Reply {
    Reply::new()
        .text(serde_json::json!({ "command": command, "explanation": explanation }).to_string())
}

fn ran(line: &str, status: u8) -> Ran {
    Ran {
        line: line.to_owned(),
        status,
        duration: Duration::from_millis(3),
    }
}

#[test]
fn a_request_is_told_from_shell_code_by_its_first_character() {
    assert_eq!(request_in("? how do I"), Some(Request::Ask("how do I")));
    assert_eq!(request_in("?what's up\n"), Some(Request::Ask("what's up")));
    assert_eq!(request_in("?"), Some(Request::Ask("")));
    assert_eq!(
        request_in("# list the containers"),
        Some(Request::Generate("list the containers"))
    );
    assert_eq!(
        request_in("#undo that"),
        Some(Request::Generate("undo that"))
    );

    // A bare comment, an escaped or indented mark, and anything of several
    // lines stay with the shell.
    for shell_code in [
        "#",
        "#   ",
        " ? glob",
        "\\?",
        " # comment",
        "ls # trailing",
        "# a pasted script\nrm -rf build",
        "? one\ntwo",
        "echo hi",
    ] {
        assert_eq!(request_in(shell_code), None, "{shell_code:?}");
    }
}

#[test]
fn a_question_is_answered_on_standard_output_and_leaves_no_status() {
    let mut fixture = Fixture::new(CONFIGURED, &[]);
    fixture.provider.reply(
        Reply::new()
            .text("Use `du`.\n\n")
            .text("It adds sizes up.\n"),
    );

    assert_eq!(
        fixture.enter("? what takes the space here"),
        LineAction::Handled(None)
    );
    // Standard output is a pipe here, which gets the text as it is.
    assert_eq!(fixture.capture.out(), "Use `du`.\n\nIt adds sizes up.\n");

    let (system, user) = fixture.sent(0);
    assert!(
        system.contains("[System Context]\nOS: TestOS 1.0"),
        "{system}"
    );
    // The shell is this one, whatever started it, and the commands are to
    // be in the grammar it reads, without what it lacks.
    assert!(system.contains("Shell: gptsh "), "{system}");
    assert!(
        system.contains("The shell is gptsh (bash syntax; no namerefs, select, coproc"),
        "{system}"
    );
    assert_eq!(user, "Question:\n```\nwhat takes the space here\n```");
}

#[test]
fn a_question_alone_says_how_it_is_asked_and_sends_nothing() {
    let mut fixture = Fixture::new(CONFIGURED, &[]);
    assert_eq!(fixture.enter("?"), LineAction::Handled(None));
    assert!(fixture.capture.err().contains("usage: ? <question>"));
    assert!(fixture.provider.requests().is_empty());
}

#[test]
fn a_question_carries_the_last_lines_with_their_statuses_and_none_of_the_requests() {
    let mut recent: Vec<Ran> = (1..=4).map(|n| ran(&format!("echo {n}"), 0)).collect();
    recent.push(ran("? an earlier question", 1));
    recent.push(ran("# an earlier request", 126));
    recent.push(ran("ai what now", 0));
    recent.push(ran("fix", 0));
    recent.push(ran("make\ntest", 2));
    recent.push(ran("gti status", 127));
    assert_eq!(
        question_data("why", &recent),
        "Recent commands:\n```\nexit 0\techo 2\nexit 0\techo 3\nexit 0\techo 4\nexit 2\tmake test\nexit 127\tgti status\n```\n\nQuestion:\n```\nwhy\n```"
    );

    let long = "x".repeat(RECENT_LINE_CHARS + 50);
    let data = question_data("why", &[ran(&long, 0)]);
    assert!(
        data.contains(&format!("exit 0\t{} ...\n", "x".repeat(RECENT_LINE_CHARS))),
        "{data}"
    );
}

#[test]
fn a_secret_in_a_recent_line_is_masked_before_it_is_sent() {
    let fixture = Fixture::new(CONFIGURED, &[]);
    fixture.provider.reply(Reply::new().text("Yes."));
    let assistant = &fixture.hook.assistant;
    let scene = Scene {
        work_dir: PathBuf::from("/work"),
        recent: vec![ran(&format!("export GITHUB_TOKEN={TOKEN}"), 0)],
    };
    let connected = assistant.connect().expect("settings");
    fixture
        .runtime
        .block_on(assistant.answer(
            &connected,
            "is my token set",
            &scene,
            &CancellationToken::new(),
            |_| {},
        ))
        .expect("an answer");

    let (system, user) = fixture.sent(0);
    assert!(!user.contains(TOKEN), "{user}");
    assert!(user.contains(MASK), "{user}");
    assert!(system.contains("Working directory: /work"), "{system}");
}

#[test]
fn a_proposed_command_goes_to_the_edit_buffer_with_what_the_policy_makes_of_it() {
    let mut fixture = Fixture::new(CONFIGURED, &[]);
    fixture
        .provider
        .reply(command("ls -la", "lists everything in this directory"));

    assert_eq!(
        fixture.enter("# list the files here"),
        LineAction::Edit(String::from("ls -la"))
    );
    let said = fixture.said();
    assert!(
        said.contains("lists everything in this directory\nallowed, read-only\n"),
        "{said:?}"
    );
    let (system, user) = fixture.sent(0);
    // What runs the command is named as it is: gptsh, which reads bash.
    assert!(
        system.contains("`gptsh (bash syntax; no namerefs, select, coproc or recursive ** globs)` will run the command"),
        "{system}"
    );
    assert!(user.contains("list the files here"), "{user}");
    // Keys pressed while the model was asked do not reach the offer.
    assert_eq!(fixture.discarded(), 1);
}

#[test]
fn what_is_typed_ahead_is_thrown_away_only_when_a_command_goes_to_the_buffer() {
    let mut fixture = Fixture::new(&format!("{CONFIGURED}shell_autofix: auto\n"), &[]);
    let _context = fixture.runtime.enter();

    fixture.provider.reply(command("rm -rf /", "frees space"));
    fixture.enter("# free some space");
    fixture.provider.reply(Reply::new().text("Use `du`."));
    fixture.enter("? what takes the space");
    assert_eq!(fixture.discarded(), 0, "nothing was offered");

    fixture
        .provider
        .reply(Reply::new().text(r#"{"command": "git status"}"#));
    let completed = fixture
        .hook
        .assistant
        .complete_line("git sta", &fixture.session);
    assert_eq!(completed.as_deref(), Some("git status"));
    assert_eq!(fixture.discarded(), 1);

    fixture
        .provider
        .reply(command("git status", "the subcommand was misspelt"));
    fixture
        .hook
        .after_line(&ran("gti status", 127), &fixture.session);
    assert_eq!(fixture.discarded(), 2);
}

#[test]
fn a_command_that_refers_to_the_history_is_not_offered() {
    let mut fixture = Fixture::new(CONFIGURED, &[]);
    fixture
        .provider
        .reply(command("!rm", "runs the last rm again"));
    assert_eq!(
        fixture.enter("# do that again"),
        LineAction::Handled(Some(REFUSED))
    );
    let said = fixture.said();
    assert!(said.contains("$ !rm"), "{said:?}");
    assert!(
        said.contains("blocked: `!` in it would be replaced from the history"),
        "{said:?}"
    );
    assert_eq!(fixture.discarded(), 0);
}

#[test]
fn a_history_reference_is_read_as_the_editor_reads_it() {
    for expanded in [
        "!rm",
        "sudo !!",
        "echo !$",
        "!42",
        "ls !-2",
        "cd /tmp && !make",
        "git commit -m \"fix !important\"",
        "echo !",
    ] {
        assert!(refers_to_history(expanded), "{expanded}");
    }
    for literal in [
        "[ ! -f x ] && touch x",
        "find . ! -name '*.o'",
        "echo 'hi !x'",
        "echo \\!x",
        "git commit -m \"done!\"",
        "echo hi!",
        "ls",
    ] {
        assert!(!refers_to_history(literal), "{literal}");
    }
}

// The hooks are POSIX shell lines; on Windows hooks run in PowerShell or cmd.
#[cfg(unix)]
#[test]
fn hooks_fire_around_the_models_command_when_it_runs_as_offered() {
    let dir = tempfile::tempdir().expect("a directory for the hooks");
    let log = dir.path().join("hooks.log");
    let config = format!(
        "{CONFIGURED}hooks:\n  pre_command:\n    - command: 'echo \"pre $GPT_COMMAND\" >> {log}'\n  post_command:\n    - command: 'echo \"post $GPT_COMMAND $GPT_EXIT_CODE\" >> {log}'\n    - command: exit 3\n",
        log = log.display()
    );
    let mut fixture = Fixture::new(&config, &[]);
    fixture.provider.reply(command("ls -la", "lists the files"));
    assert_eq!(
        fixture.enter("# list the files"),
        LineAction::Edit(String::from("ls -la"))
    );
    assert!(!log.exists(), "a hook fired before Enter");

    assert_eq!(fixture.enter("ls -la"), LineAction::Run);
    assert_eq!(
        std::fs::read_to_string(&log).unwrap_or_default(),
        "pre ls -la\n"
    );
    fixture.after(&ran("ls -la", 2));
    assert_eq!(
        std::fs::read_to_string(&log).unwrap_or_default(),
        "pre ls -la\npost ls -la 2\n"
    );
    // A hook that fails is said so, and stops nothing.
    assert!(
        fixture
            .said()
            .contains("hook post_command #2 exited with status 3"),
        "{}",
        fixture.said()
    );

    // The same line typed again is the user's own, and so is an offer the
    // user changed.
    fixture.enter("ls -la");
    fixture.after(&ran("ls -la", 0));
    fixture.provider.reply(command("ls -la", "lists the files"));
    fixture.enter("# list the files");
    fixture.enter("ls -la /tmp");
    fixture.after(&ran("ls -la /tmp", 0));
    assert_eq!(
        std::fs::read_to_string(&log).unwrap_or_default(),
        "pre ls -la\npost ls -la 2\n"
    );
}

#[test]
fn the_ai_builtin_writes_the_answer_with_its_control_characters_made_visible() {
    let mut out = Vec::new();
    let mut plain = PlainText::default();
    for piece in [
        "x \u{1b}]0;TITLE\u{7} \u{1b}[31mRED\u{1b}[0m\r",
        "\nnext\tcolumn\r\n",
        "last\r",
    ] {
        plain.write(&mut out, piece);
    }
    plain.finish(&mut out);
    let out = String::from_utf8(out).expect("text");
    assert!(
        !out.contains(['\u{1b}', '\u{7}', '\r']),
        "a control character went out raw: {out:?}"
    );
    assert!(out.starts_with("x \\u{1b}]0;TITLE"), "{out:?}");
    assert!(out.contains("RED"), "{out:?}");
    // Line breaks and tabs stay what they are; a lone carriage return at
    // the end is shown, and the line is ended.
    assert!(out.contains("\nnext\tcolumn\nlast"), "{out:?}");
    assert!(out.ends_with("\n"), "{out:?}");

    let mut nothing = Vec::new();
    PlainText::default().finish(&mut nothing);
    assert!(nothing.is_empty());
}

#[test]
fn a_command_that_needs_confirmation_is_offered_and_says_why() {
    let mut fixture = Fixture::new(CONFIGURED, &[]);
    fixture
        .provider
        .reply(command("sudo ls /root", "lists root's home"));

    assert_eq!(
        fixture.enter("# show root's home"),
        LineAction::Edit(String::from("sudo ls /root"))
    );
    let said = fixture.said();
    assert!(said.contains("needs confirmation: "), "{said:?}");
    assert!(said.contains("sudo"), "{said:?}");
}

#[test]
fn a_denied_command_is_shown_as_blocked_and_not_offered() {
    let mut fixture = Fixture::new(CONFIGURED, &[]);
    fixture.provider.reply(command("rm -rf /", "frees space"));

    assert_eq!(
        fixture.enter("# free some space"),
        LineAction::Handled(Some(REFUSED))
    );
    let said = fixture.said();
    assert!(said.contains("$ rm -rf /"), "{said:?}");
    assert!(said.contains("blocked: "), "{said:?}");
}

#[test]
fn the_relaxed_policy_switch_does_not_let_a_denied_command_through() {
    let provider = FakeProvider::new();
    let answering = provider.clone();
    let dir = tempfile::tempdir().expect("a state directory");
    std::fs::write(dir.path().join("config.yaml"), CONFIGURED).expect("write the config");
    let env = MapEnv::new()
        .with(CONFIG_DIR_VAR, dir.path().to_string_lossy())
        .with(gpterminal_core::settings::EXEC_POLICY_VAR, "0");
    let capture = Capture::plain();
    let assistant = Assistant {
        env: Arc::new(env),
        overrides: Overrides::default(),
        term: capture.term().clone(),
        clock: Clock::system(),
        dial: Box::new(move |settings, _, usage| {
            Ok(Client::new(Arc::new(answering.clone()), settings, usage))
        }),
        system: OnceCell::new_with(Some(machine())),
        discard_typed_ahead: Box::new(|| {}),
        proposals: Mutex::default(),
    };
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let connected = assistant.connect().expect("settings");
    assert!(connected.settings.exec_policy_relaxed());
    let scene = Scene {
        work_dir: PathBuf::from("/work"),
        recent: Vec::new(),
    };
    let cancel = CancellationToken::new();

    provider.reply(command("rm -rf /", ""));
    let told = runtime.block_on(assistant.propose(&connected, "free space", &scene, &cancel));
    assert!(matches!(told.offer, Offer::Blocked { .. }));
    assert_eq!(told.command(), None);

    // What the switch does change: a line that needed confirmation is
    // plainly allowed.
    provider.reply(command("sudo ls /root", ""));
    let told = runtime.block_on(assistant.propose(&connected, "look", &scene, &cancel));
    assert!(
        matches!(&told.offer, Offer::Command { verdict, .. } if verdict.is_allowed()),
        "{}",
        told.describe(&capture.term().err().look())
    );
}

#[test]
fn a_model_that_knows_no_command_fails_the_line_with_its_reason() {
    let mut fixture = Fixture::new(CONFIGURED, &[]);
    fixture
        .provider
        .reply(command("", "that needs a person at the machine"));

    assert_eq!(
        fixture.enter("# press the power button"),
        LineAction::Handled(Some(1))
    );
    assert!(
        fixture
            .capture
            .err()
            .contains("no command: that needs a person at the machine")
    );
}

#[test]
fn without_a_provider_a_request_says_what_is_missing_and_how_to_fix_it() {
    let mut fixture = Fixture::with_dial("", &[], FakeProvider::new(), Box::new(dial));

    assert_eq!(fixture.enter("# anything"), LineAction::Handled(Some(1)));
    assert_eq!(fixture.enter("? anything"), LineAction::Handled(Some(1)));
    let said = fixture.said();
    assert_eq!(
        said.matches("no API key configured for openai").count(),
        2,
        "{said:?}"
    );
    assert!(said.contains("run `gpterminal setup` or set "), "{said:?}");
    assert!(fixture.provider.requests().is_empty());
}

#[test]
fn settings_changed_during_the_session_count_at_the_next_request() {
    let mut fixture = Fixture::with_dial("", &[], FakeProvider::new(), Box::new(dial));
    assert_eq!(fixture.enter("# anything"), LineAction::Handled(Some(1)));

    // Unusable for another reason now: the request got as far as the new
    // settings.
    std::fs::write(
        fixture.dir.path().join("config.yaml"),
        "provider: openclaw\n",
    )
    .expect("rewrite the config");
    assert_eq!(fixture.enter("# anything"), LineAction::Handled(Some(1)));
    let said = fixture.said();
    assert!(said.contains("openclaw"), "{said:?}");
}

#[test]
fn ctrl_c_cancels_a_request_and_the_line_ends_as_interrupted() {
    let mut fixture = Fixture::new(CONFIGURED, &[]);
    fixture.provider.reply(Reply::new().hangs());
    fixture.interrupt.begin();
    fixture.interrupt.request();

    assert_eq!(
        fixture.enter("# anything"),
        LineAction::Handled(Some(INTERRUPTED))
    );
    assert_eq!(fixture.provider.cancellations(), 1);
    assert!(fixture.capture.err().contains("cancelled"));
}

#[test]
fn the_guard_asks_before_a_typed_line_the_policy_denies() {
    let mut declined = Fixture::new(CONFIGURED, &['n']);
    assert_eq!(
        declined.enter("rm -rf /"),
        LineAction::Handled(Some(INTERRUPTED))
    );
    let said = declined.said();
    assert!(said.contains("Run it anyway?"), "{said:?}");
    assert!(said.contains("rm -rf /"), "{said:?}");

    let mut approved = Fixture::new(CONFIGURED, &['y']);
    assert_eq!(approved.enter("rm -rf /"), LineAction::Run);

    // Enter is not a yes, and neither is the end of the keys.
    let mut unanswered = Fixture::new(CONFIGURED, &[]);
    assert_eq!(
        unanswered.enter("rm -rf /"),
        LineAction::Handled(Some(INTERRUPTED))
    );
    let mut entered = Fixture::new(CONFIGURED, &['\n']);
    assert_eq!(
        entered.enter("rm -rf /"),
        LineAction::Handled(Some(INTERRUPTED))
    );
}

#[test]
fn the_guard_reads_the_line_with_its_aliases_written_out() {
    let mut fixture = Fixture::new(CONFIGURED, &[]);
    assert_eq!(
        fixture.enter_as("spring-clean", "rm -rf /"),
        LineAction::Handled(Some(INTERRUPTED))
    );
}

#[test]
fn the_guard_leaves_every_other_line_alone() {
    let mut fixture = Fixture::new(CONFIGURED, &[]);
    for line in [
        "ls -la",
        "sudo apt install neovim",
        "git push --force",
        "echo 'rm -rf /'",
    ] {
        assert_eq!(fixture.enter(line), LineAction::Run, "{line}");
    }
    assert_eq!(fixture.capture.err(), "");
    assert!(fixture.provider.requests().is_empty());
}

#[test]
fn the_guard_can_be_switched_off() {
    let mut fixture = Fixture::new("shell_guard: false\n", &[]);
    assert_eq!(fixture.enter("rm -rf /"), LineAction::Run);
    assert_eq!(fixture.capture.err(), "");
}

#[test]
fn the_guard_stays_on_when_the_settings_cannot_be_read() {
    let mut fixture = Fixture::new("shell_guard: [not, a, switch\n", &[]);
    assert_eq!(
        fixture.enter("rm -rf /"),
        LineAction::Handled(Some(INTERRUPTED))
    );
}

#[test]
fn ctrl_g_replaces_the_line_with_the_models_completion() {
    let fixture = Fixture::new(CONFIGURED, &[]);
    fixture
        .provider
        .reply(Reply::new().text(r#"{"command": "git status --short"}"#));
    let _context = fixture.runtime.enter();

    assert_eq!(
        fixture
            .hook
            .assistant
            .complete_line("git sta", &fixture.session),
        Some(String::from("git status --short"))
    );
    let (system, user) = fixture.sent(0);
    assert!(system.contains("You complete command lines"), "{system}");
    assert!(user.contains("git sta"), "{user}");
    // Nothing to remark on: the editor only gets the line.
    assert_eq!(fixture.capture.err().trim(), "");
}

#[test]
fn ctrl_g_on_an_empty_line_asks_nothing() {
    let fixture = Fixture::new(CONFIGURED, &[]);
    let _context = fixture.runtime.enter();
    assert_eq!(
        fixture.hook.assistant.complete_line("  ", &fixture.session),
        None
    );
    assert!(fixture.provider.requests().is_empty());
    assert_eq!(fixture.capture.err(), "");
}

#[test]
fn ctrl_g_keeps_the_line_when_the_completion_is_denied_and_remarks_on_one_to_confirm() {
    let fixture = Fixture::new(CONFIGURED, &[]);
    let _context = fixture.runtime.enter();
    let assistant = &fixture.hook.assistant;

    fixture
        .provider
        .reply(Reply::new().text(r#"{"command": "rm -rf /"}"#));
    assert_eq!(assistant.complete_line("rm -rf", &fixture.session), None);
    assert!(fixture.said().contains("blocked: "));

    fixture
        .provider
        .reply(Reply::new().text(r#"{"command": "sudo reboot now"}"#));
    let completed = assistant.complete_line("sudo reb", &fixture.session);
    let said = fixture.said();
    match completed {
        // Whether a reboot is denied or only confirmed is the policy's to
        // say; either way the user is told.
        Some(line) => {
            assert_eq!(line, "sudo reboot now");
            assert!(said.contains("needs confirmation: "), "{said:?}");
        }
        None => assert_eq!(said.matches("blocked: ").count(), 2, "{said:?}"),
    }
}

#[test]
fn only_real_failures_count_as_failures() {
    // `ssh` that could not connect ends with 255.
    for status in [1, 2, 126, 127, 128, 193, 255] {
        assert!(is_failure(status), "{status}");
    }
    // Ctrl-C, Ctrl-Z, SIGHUP, SIGKILL, SIGPIPE, SIGTERM, the last real-time
    // signal on Linux.
    for status in [0, 130, 148, 129, 137, 141, 143, 192] {
        assert!(!is_failure(status), "{status}");
    }

    // Status 1 from a command that answers a question is its answer.
    for answer in [
        "grep zzzz /etc/hosts",
        "[ -f nothing-here ]",
        "[[ -d build ]]",
        "test -d build && cd build",
        "cat notes | grep todo",
        "/usr/bin/grep -q x f",
        "diff a b",
        "cmp a b",
        "rg pattern",
    ] {
        assert!(!failed_for_real(&ran(answer, 1)), "{answer}");
        // Any other status is an error there too: `grep` that cannot read.
        assert!(failed_for_real(&ran(answer, 2)), "{answer}");
    }
    for failure in ["make", "grep x f | sort", "echo grep", "false"] {
        assert!(failed_for_real(&ran(failure, 1)), "{failure}");
    }
    for request in ["? why", "# undo", "fix", "ai why"] {
        assert!(!failed_for_real(&ran(request, 1)), "{request}");
    }
}

#[test]
fn fix_repairs_the_last_line_that_ran_when_it_failed() {
    assert_eq!(
        last_failure(&[]),
        Err("nothing to fix: no command has run in this session")
    );
    assert_eq!(
        last_failure(&[ran("gti status", 127), ran("ls", 0)]),
        Err("nothing to fix: the last command did not fail")
    );
    assert_eq!(
        last_failure(&[ran("make", 2), ran("sleep 100", 130)]),
        Err("nothing to fix: the last command did not fail")
    );
    // The shell's own requests in between are not what failed.
    let recent = [
        ran("ls", 0),
        ran("gti status", 127),
        ran("? what is gti", 1),
        ran("# undo", 126),
        ran("fix", 1),
        ran("ai why", 1),
    ];
    assert_eq!(last_failure(&recent), Ok(&recent[1]));
}

#[test]
fn a_repair_is_asked_with_the_line_and_its_status_and_nothing_is_run_again() {
    let fixture = Fixture::new(CONFIGURED, &[]);
    fixture
        .provider
        .reply(command("git status", "the subcommand was misspelt"));
    let assistant = &fixture.hook.assistant;
    let connected = assistant.connect().expect("settings");
    let scene = Scene {
        work_dir: PathBuf::from("/work"),
        recent: Vec::new(),
    };

    let told = fixture.runtime.block_on(assistant.repair(
        &connected,
        &ran("gti status", 127),
        &scene,
        &CancellationToken::new(),
    ));
    assert_eq!(told.command(), Some("git status"));
    assert_eq!(told.status(), 0);

    let (system, user) = fixture.sent(0);
    assert!(system.contains("You repair shell commands"), "{system}");
    assert!(user.contains("Failed command (exit status 127):"), "{user}");
    assert!(user.contains("gti status"), "{user}");
    assert!(!user.contains("What it printed"), "{user}");
}

#[test]
fn the_setting_decides_what_follows_a_failure_and_needs_a_usable_provider() {
    let settings = |config: &str| {
        let fixture = Fixture::new(config, &[]);
        fixture.hook.assistant.settings().expect("settings")
    };
    assert_eq!(autofix(&settings(CONFIGURED)), ShellAutofix::Hint);
    assert_eq!(
        autofix(&settings(&format!("{CONFIGURED}shell_autofix: auto\n"))),
        ShellAutofix::Auto
    );
    assert_eq!(
        autofix(&settings(&format!("{CONFIGURED}shell_autofix: off\n"))),
        ShellAutofix::Off
    );
    // No key for the vendor's endpoint: nothing could answer.
    assert_eq!(
        autofix(&settings("shell_autofix: auto\n")),
        ShellAutofix::Off
    );
}

#[test]
fn an_automatic_repair_is_asked_for_a_failure_only() {
    let mut fixture = Fixture::new(&format!("{CONFIGURED}shell_autofix: auto\n"), &[]);
    fixture
        .provider
        .reply(command("git status", "the subcommand was misspelt"));
    let _context = fixture.runtime.enter();

    for not_a_failure in [
        ran("ls", 0),
        ran("sleep 100", 130),
        ran("vim notes", 148),
        ran("fix", 1),
        ran("ai why", 1),
        ran("grep zzzz /etc/hosts", 1),
        ran("[ -f nothing-here ]", 1),
    ] {
        fixture.hook.after_line(&not_a_failure, &fixture.session);
    }
    assert!(fixture.provider.requests().is_empty());

    fixture
        .hook
        .after_line(&ran("gti status", 127), &fixture.session);
    assert_eq!(fixture.provider.requests().len(), 1);
    let said = fixture.said();
    assert!(
        said.contains("the subcommand was misspelt\nallowed"),
        "{said:?}"
    );
}
