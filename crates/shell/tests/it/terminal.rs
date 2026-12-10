//! The interactive shell on a pseudo-terminal: what a user sees and types.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use gpterminal_exec::Program;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::{Sandbox, gptsh};

/// How long a step may take before the test fails. Generous: the machine
/// may be busy building.
const PATIENCE: Duration = Duration::from_secs(30);

const ENTER: &str = "\r";
const CTRL_C: &str = "\x03";
const CTRL_D: &str = "\x04";
const CTRL_G: &str = "\x07";
const CTRL_Z: &str = "\x1a";
const TAB: &str = "\t";
const UP: &str = "\x1b[A";
const RIGHT: &str = "\x1b[C";
/// The prompt glyph, with the space the default prompt puts after it.
const PROMPT: &str = "\u{276f} ";

#[derive(Default)]
struct Screen {
    /// Everything the shell wrote, escape sequences removed.
    text: Mutex<String>,
    grew: Condvar,
}

struct Terminal {
    sandbox: Sandbox,
    master: Box<dyn MasterPty + Send>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    child: Box<dyn Child + Send + Sync>,
    screen: Arc<Screen>,
    /// How much of the screen text earlier expectations consumed.
    seen: usize,
}

impl Terminal {
    fn start(sandbox: Sandbox, args: &[&str]) -> Terminal {
        Terminal::start_program(sandbox, &gptsh(), args, &[])
    }

    /// Starts `program` on a terminal of its own, with the sandbox's
    /// environment and `more` on top.
    fn start_program(
        sandbox: Sandbox,
        program: &Path,
        args: &[&str],
        more: &[(&str, &str)],
    ) -> Terminal {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows: 30,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a pty");
        let mut command = CommandBuilder::new(program);
        command.args(args);
        command.env_clear();
        for (name, value) in sandbox.env() {
            command.env(name, value);
        }
        for (name, value) in more {
            command.env(name, value);
        }
        command.cwd(sandbox.home());
        let child = pty.slave.spawn_command(command).expect("start the shell");
        drop(pty.slave);

        let writer = Arc::new(Mutex::new(pty.master.take_writer().expect("pty writer")));
        let screen = Arc::new(Screen::default());
        let reader = pty.master.try_clone_reader().expect("pty reader");
        std::thread::spawn({
            let screen = screen.clone();
            let writer = writer.clone();
            move || watch(reader, &screen, &writer)
        });
        Terminal {
            sandbox,
            master: pty.master,
            writer,
            child,
            screen,
            seen: 0,
        }
    }

    /// A shell with the default prompt showing.
    fn ready() -> Terminal {
        let mut terminal = Terminal::start(Sandbox::new(), &[]);
        terminal.expect(PROMPT);
        terminal
    }

    fn send(&mut self, keys: &str) {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        writer.write_all(keys.as_bytes()).expect("write to the pty");
        writer.flush().expect("flush the pty");
    }

    /// Types a line and presses Enter.
    fn line(&mut self, text: &str) {
        self.send(text);
        self.send(ENTER);
    }

    /// Waits until `needle` shows up in what the shell printed after the
    /// last thing that was waited for.
    fn expect(&mut self, needle: &str) {
        let deadline = Instant::now() + PATIENCE;
        let mut text = self
            .screen
            .text
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(found) = text[self.seen..].find(needle) {
                self.seen += found + needle.len();
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "{needle:?} did not appear; the shell last printed:\n{}",
                tail(&text[self.seen..])
            );
            text = self
                .screen
                .grew
                .wait_timeout(text, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Runs a line and waits for its output, then for the next prompt.
    fn run(&mut self, line: &str, output: &str) {
        self.line(line);
        self.expect(output);
        self.expect(PROMPT);
    }

    /// Everything printed after the last thing that was waited for.
    fn unseen(&self) -> String {
        let text = self
            .screen
            .text
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        text[self.seen..].to_owned()
    }

    fn exit_code(mut self) -> u32 {
        self.child.wait().expect("wait for the shell").exit_code()
    }

    /// The process id a command wrote to `name` in the home directory, once
    /// it is there.
    fn pid_in(&self, name: &str) -> Pid {
        let file = self.sandbox.home().join(name);
        let deadline = Instant::now() + PATIENCE;
        loop {
            let written = std::fs::read_to_string(&file).unwrap_or_default();
            if let Some(pid) = written.strip_suffix('\n').and_then(|pid| pid.parse().ok()) {
                return Pid::from_raw(pid);
            }
            assert!(Instant::now() < deadline, "{name} was never written");
            std::thread::yield_now();
        }
    }

    /// Like [`Terminal::pid_in`], for a [`sleeper`] that a key is about to
    /// signal: waits until the process is the `sleep` it turns into. It
    /// writes its id before that, and a Ctrl-Z typed in between was seen to
    /// be echoed by the terminal and to stop nothing (macOS 26).
    fn sleeping_pid_in(&self, name: &str) -> Pid {
        let pid = self.pid_in(name);
        let deadline = Instant::now() + PATIENCE;
        loop {
            let program = Program::new("ps")
                .args(["-o", "comm=", "-p", &pid.to_string()])
                .output_blocking()
                .expect("run ps")
                .stdout_text();
            if program.trim().ends_with("sleep") {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "the process of {name} never became sleep; it is {program:?}"
            );
            std::thread::yield_now();
        }
    }
}

/// Waits for a process to be gone. A process that has ended but has not
/// been reaped by its parent still counts as there, so the parent matters:
/// the tests ask only about processes whose parent reaps them or is gone.
fn ends(pid: Pid) -> bool {
    let deadline = Instant::now() + PATIENCE;
    while kill(pid, None).is_ok() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::yield_now();
    }
    true
}

/// A command that records its process id in `name` and then sleeps.
fn sleeper(name: &str) -> String {
    format!("sh -c 'echo $$ > {name}; exec sleep 1000'")
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Collects what the shell writes and answers the one question the line
/// editor asks the terminal: where the cursor is.
fn watch(mut reader: Box<dyn Read + Send>, screen: &Screen, writer: &Mutex<Box<dyn Write + Send>>) {
    const WHERE_IS_THE_CURSOR: &[u8] = b"\x1b[6n";
    let mut raw = Vec::new();
    let mut answered = 0;
    let mut chunk = [0u8; 4096];
    loop {
        let read = match reader.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        raw.extend_from_slice(&chunk[..read]);
        while let Some(at) = find(&raw[answered..], WHERE_IS_THE_CURSOR) {
            answered += at + WHERE_IS_THE_CURSOR.len();
            let mut writer = writer.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = writer.write_all(b"\x1b[1;1R");
            let _ = writer.flush();
        }
        let mut text = screen.text.lock().unwrap_or_else(PoisonError::into_inner);
        *text = visible(&String::from_utf8_lossy(&raw));
        screen.grew.notify_all();
    }
}

/// The end of `text`, enough to see where a session stopped. The editor
/// repaints the line at every key, so the whole text is long.
fn tail(text: &str) -> &str {
    const SHOWN: usize = 600;
    let mut start = text.len().saturating_sub(SHOWN);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Text without escape sequences and carriage returns. An unfinished
/// sequence at the end is dropped; the next read completes it.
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

#[test]
fn the_prompt_appears_and_a_command_runs() {
    let mut terminal = Terminal::ready();
    terminal.run("echo $((40 + 2))", "42");
    terminal.line("exit 3");
    assert_eq!(terminal.exit_code(), 3);
}

#[test]
fn a_failure_shows_its_status_and_turns_nothing_else_red() {
    let mut terminal = Terminal::ready();
    terminal.line("(exit 4)");
    terminal.expect("\u{2717} 4");
    terminal.run("echo recovered-$?", "recovered-4");
    assert!(
        !terminal.unseen().contains('\u{2717}'),
        "a command that worked leaves no failure mark"
    );
}

#[test]
fn ctrl_c_stops_a_loop_of_builtins() {
    let mut terminal = Terminal::ready();
    // What is waited for differs from what is typed: the echo of the typed
    // line must not be taken for the command's output.
    terminal.line("echo started-$((1 + 1)); while :; do :; done; echo not-reached");
    terminal.expect("started-2");
    terminal.send(CTRL_C);
    terminal.expect(PROMPT);
    terminal.run("echo status=$?", "status=130");
}

#[test]
fn ctrl_c_stops_a_foreground_program_and_the_rest_of_the_line() {
    let mut terminal = Terminal::ready();
    terminal.line("sh -c 'echo child-$((1 + 1))-up; sleep 100'; echo not-$((2 - 1))-reached");
    terminal.expect("child-2-up");
    terminal.send(CTRL_C);
    terminal.expect(PROMPT);
    terminal.run("echo status=$?", "status=130");
    let text = terminal
        .screen
        .text
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert!(!text.contains("not-1-reached"), "{text}");
}

#[test]
fn ctrl_c_at_the_prompt_drops_the_line_and_sets_the_status() {
    let mut terminal = Terminal::ready();
    terminal.send("echo never-run-$((1 + 1))");
    terminal.send(CTRL_C);
    terminal.expect(PROMPT);
    terminal.run("echo status=$?", "status=130");
    let text = terminal
        .screen
        .text
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert!(!text.contains("never-run-2"), "{text}");
}

#[test]
fn a_stopped_job_is_listed_and_comes_back_with_fg() {
    let mut terminal = Terminal::ready();
    terminal.line("sh -c 'echo child-$((1 + 1))-up; sleep 100'");
    terminal.expect("child-2-up");
    terminal.send(CTRL_Z);
    terminal.expect("Stopped");
    terminal.expect(PROMPT);
    terminal.line("jobs");
    terminal.expect("Stopped");
    terminal.expect(PROMPT);
    terminal.line("fg");
    terminal.expect("sleep 100");
    terminal.send(CTRL_C);
    terminal.expect(PROMPT);
    terminal.run("echo status=$?", "status=130");
}

#[test]
fn an_unfinished_line_continues_on_the_next() {
    let mut terminal = Terminal::ready();
    terminal.line("for word in a b; do");
    terminal.expect("\u{2026} ");
    terminal.line("echo \"item-$word\"");
    terminal.line("done");
    terminal.expect("item-a");
    terminal.expect("item-b");
    terminal.expect(PROMPT);
}

#[test]
fn tab_completes_a_file_name_and_a_command_after_a_pipe() {
    let sandbox = Sandbox::new();
    std::fs::write(sandbox.home().join("alphabet-soup.txt"), "soup-contents\n").expect("write");
    let mut terminal = Terminal::start(sandbox, &[]);
    terminal.expect(PROMPT);

    terminal.send("cat alphab");
    terminal.send(TAB);
    terminal.expect("alphabet-soup.txt");
    terminal.send(ENTER);
    terminal.expect("soup-contents");
    terminal.expect(PROMPT);

    terminal.line("unique_helper_function() { echo from-$((3 * 3))-function; }");
    terminal.expect(PROMPT);
    terminal.send("true | unique_help");
    terminal.send(TAB);
    terminal.expect("unique_helper_function");
    terminal.send(ENTER);
    terminal.expect("from-9-function");
}

#[test]
fn up_recalls_the_last_line_and_a_suggestion_is_taken_with_right() {
    let mut terminal = Terminal::ready();
    terminal.run("echo recalled-$((6 * 7))", "recalled-42");
    terminal.send(UP);
    terminal.send(ENTER);
    terminal.expect("recalled-42");
    terminal.expect(PROMPT);

    terminal.send("echo rec");
    // The rest of the remembered line is shown as a suggestion.
    terminal.expect("alled-$((6 * 7))");
    terminal.send(RIGHT);
    terminal.send(ENTER);
    terminal.expect("recalled-42");
    terminal.expect(PROMPT);

    terminal.line("history | tail -n 4");
    terminal.expect("echo recalled-$((6 * 7))");
}

#[test]
fn history_survives_the_session_in_a_private_file() {
    use std::os::unix::fs::PermissionsExt as _;

    let mut terminal = Terminal::ready();
    terminal.run("echo kept-$((1 + 1))", "kept-2");
    terminal.line("exit");
    let history = terminal.sandbox.config().join("shell/history");
    let child = terminal.child.wait().expect("wait for the shell");
    assert_eq!(child.exit_code(), 0);
    let saved = std::fs::read_to_string(&history).expect("history file");
    assert!(saved.contains("echo kept-$((1 + 1))"), "{saved}");
    let mode = std::fs::metadata(&history)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn aliases_reach_functions_substitutions_and_spare_patterns() {
    let sandbox = Sandbox::new();
    std::fs::write(
        sandbox.config().join("shell/rc"),
        "alias g='echo G-ALIAS'\ngs() { g status-$((1 + 1)); }\nalias b=nope\ncount() { echo \"args=$#.\"; }\nalias count='count extra'\n",
    )
    .expect("write");
    let mut terminal = Terminal::start(sandbox, &[]);
    terminal.expect(PROMPT);
    // A function from a startup file, a substitution, an `eval`.
    terminal.run("gs", "G-ALIAS status-2");
    terminal.run("echo \"<$(g in-$((2 + 2)))>\"", "<G-ALIAS in-4>");
    terminal.run("eval 'g evald-$((3 + 3))'", "G-ALIAS evald-6");
    // A pattern, an array element and a variable in arithmetic are not
    // commands.
    terminal.run("case b in a|b) echo hit-$((4 + 4));; esac", "hit-8");
    terminal.run("arr=(g two); echo \"first=${arr[0]}.\"", "first=g.");
    terminal.run("(( b = 5 )); echo \"b=$b.\"", "b=5.");
    // An alias that names itself is applied once, and not at all to a
    // quoted name.
    terminal.run("count one", "args=2.");
    terminal.run("\\count one", "args=1.");
    terminal.run(
        "alias count='true && count extra more'; echo redefined-$((5 + 5))",
        "redefined-10",
    );
    terminal.run("count one", "args=3.");
}

#[test]
fn quit_leaves_the_shell() {
    let mut terminal = Terminal::ready();
    terminal.run("type quit", "quit is aliased to `exit'");
    terminal.line("(exit 4)");
    terminal.expect(PROMPT);
    terminal.line("quit");
    assert_eq!(terminal.exit_code(), 4);
}

#[test]
fn a_pipeline_has_the_terminal() {
    let mut terminal = Terminal::ready();
    // Both stages are programs, and the first reads the terminal: it must
    // not find it taken back by the shell when the second starts.
    terminal.line("sh -c 'echo ready-$((1 + 1)) >&2; exec cat' | tr a-z A-Z");
    terminal.expect("ready-2");
    terminal.send("shout\r");
    terminal.send(CTRL_D);
    terminal.expect("SHOUT");
    terminal.expect(PROMPT);
    terminal.run("echo status=$?", "status=0");

    if gpterminal_exec::process::find_program("less").is_some() {
        terminal.line("printf 'paged-%s\\n' 1 2 3 | less");
        terminal.expect("paged-3");
        terminal.expect("(END)");
        terminal.send("q");
        terminal.expect(PROMPT);
        terminal.run("echo status=$?", "status=0");
    }
}

#[test]
fn ctrl_c_ends_every_stage_of_a_pipeline() {
    let mut terminal = Terminal::ready();
    terminal.line(&format!(
        "{} | {}",
        sleeper("first.pid"),
        sleeper("second.pid")
    ));
    let first = terminal.sleeping_pid_in("first.pid");
    let second = terminal.sleeping_pid_in("second.pid");
    terminal.send(CTRL_C);
    terminal.expect(PROMPT);
    terminal.run("echo status=$?", "status=130");
    assert!(ends(first) && ends(second), "a stage outlived Ctrl-C");
}

#[test]
fn the_line_after_an_interrupt_runs() {
    let mut terminal = Terminal::ready();
    terminal.run(
        "ff() { echo in-$((1 + 1))-ff; }; echo defined-$((3 + 3))",
        "defined-6",
    );
    // Ctrl-C at the empty prompt, an interrupted program, a program that
    // exits with 130: the next line starts with that status each time.
    terminal.send(CTRL_C);
    terminal.expect(PROMPT);
    terminal.run("echo piped-$((2 + 2)) | cat", "piped-4");

    terminal.line("sh -c 'echo up-$((4 + 4)); sleep 1000'");
    terminal.expect("up-8");
    terminal.send(CTRL_C);
    terminal.expect(PROMPT);
    terminal.run("ff", "in-2-ff");

    terminal.line("sh -c 'echo leaving-$((5 + 5)); exit 130'");
    terminal.expect("leaving-10");
    terminal.expect(PROMPT);
    terminal.run("printf 'x\\ny\\n' | sort | head -n 1 | tr x Z", "Z");
    terminal.run("echo status=$?", "status=0");
}

#[test]
fn ctrl_c_stops_a_line_that_waits_in_read() {
    let mut terminal = Terminal::ready();
    terminal.line("while :; do read -p \"word-$((1 + 1))> \" word; echo \"again-$word.\"; done");
    terminal.expect("word-2> ");
    terminal.send("one\r");
    terminal.expect("again-one.");
    terminal.expect("word-2> ");
    terminal.send(CTRL_C);
    terminal.expect(PROMPT);
    terminal.run("echo status=$?", "status=130");

    // The last command of a line, interrupted, still makes it status 130.
    terminal.line("read -p \"last-$((2 + 2))> \" word");
    terminal.expect("last-4> ");
    terminal.send(CTRL_C);
    terminal.expect(PROMPT);
    terminal.run("echo status=$?", "status=130");
}

#[test]
fn a_completion_function_that_hangs_leaves_the_shell_usable() {
    let mut terminal = Terminal::ready();
    terminal.run(
        &format!(
            "_slow() {{ {}; }}; complete -F _slow slowcmd; echo set-$((1 + 1))",
            sleeper("slow.pid")
        ),
        "set-2",
    );
    terminal.send("slowcmd ");
    terminal.send(TAB);
    // The wait for the function ends by itself, and what it started is
    // told to end.
    let started = terminal.pid_in("slow.pid");
    assert!(ends(started), "the completion's program was left running");
    // The terminal is still the shell's: the line can be finished and run.
    terminal.send("argument");
    terminal.send(ENTER);
    terminal.expect("command not found: slowcmd");
    terminal.expect(PROMPT);
    terminal.run("echo alive-$((1 + 1))", "alive-2");
    assert!(ends(terminal.pid_in("slow.pid")));
}

#[test]
fn stty_at_the_prompt_lasts() {
    let mut terminal = Terminal::ready();
    terminal.line("stty -ixon");
    terminal.expect(PROMPT);
    terminal.run(
        "echo \"ixon-off=$(stty -a | grep -c -- '-ixon')\"",
        "ixon-off=1",
    );
}

#[test]
fn history_is_expanded_outside_single_quotes_only() {
    let mut terminal = Terminal::ready();
    terminal.run("echo prev-$((1 + 1))", "prev-2");
    terminal.run("echo 'keep !! here'", "keep !! here");
    terminal.run("echo prev-$((1 + 1))", "prev-2");
    // The expanded line is shown for the user to run.
    terminal.line("echo again !!");
    terminal.expect("echo again echo prev-$((1 + 1))");
    terminal.send(ENTER);
    terminal.expect("again echo prev-2");
}

#[test]
fn aliases_expand_as_in_bash_and_the_own_aliases_exist() {
    let mut terminal = Terminal::ready();
    terminal
        .line("alias pl='echo piped-a | tr a b'; alias first='second 1'; alias second='echo two'");
    terminal.expect(PROMPT);
    terminal.run("pl", "piped-b");
    terminal.run("first", "two 1");
    terminal.line("alias gptchat");
    terminal.expect("alias gptchat='");
    terminal.expect(" chat'");
}

#[test]
fn the_rc_file_sets_the_prompt_and_vi_keys() {
    let sandbox = Sandbox::new();
    std::fs::write(
        sandbox.config().join("shell/rc"),
        "PS1='custom:\\W> '\nset -o vi\nfrom_rc=rc-value\n",
    )
    .expect("write");
    let mut terminal = Terminal::start(sandbox, &[]);
    terminal.expect("custom:~> ");
    terminal.line("echo $from_rc-$((1 + 1))");
    terminal.expect("rc-value-2");
    terminal.expect("custom:~> ");

    // In vi mode Escape leaves insert mode; `0` and `cw` rewrite the first
    // word.
    terminal.send("ech0 vi-$((2 + 2))-keys");
    terminal.expect("-keys");
    terminal.send("\x1b");
    // The editor repaints the line when the mode changes. Waiting for that
    // keeps Escape from being read together with the next key as Alt-0.
    terminal.expect("custom:~> ");
    terminal.send("0cwecho");
    terminal.send(ENTER);
    terminal.expect("vi-4-keys");
}

#[test]
fn a_prompt_that_cannot_be_shown_falls_back_to_the_default() {
    let mut terminal = Terminal::ready();
    terminal.line("PS1='\\! > '");
    terminal.expect("PS1 cannot be shown");
    terminal.expect(PROMPT);
    terminal.run("echo alive-$((1 + 1))", "alive-2");
}

#[test]
fn the_prompt_names_the_directory_and_the_branch() {
    let sandbox = Sandbox::new();
    let repo = sandbox.home().join("repo");
    std::fs::create_dir_all(repo.join(".git")).expect("create");
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/topic\n").expect("write");
    let mut terminal = Terminal::start(sandbox, &[]);
    terminal.expect(&format!("~ {PROMPT}"));
    terminal.line("cd repo");
    terminal.expect(&format!("~/repo topic {PROMPT}"));
}

#[test]
fn columns_and_lines_follow_the_window() {
    let mut terminal = Terminal::ready();
    terminal.run("echo size=$COLUMNS,$LINES.", "size=100,30.");
    terminal
        .master
        .resize(PtySize {
            rows: 40,
            cols: 132,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("resize");
    terminal.run("echo size=$COLUMNS,$LINES.", "size=132,40.");
}

#[test]
fn terminal_modes_are_put_back_after_a_command() {
    let mut terminal = Terminal::ready();
    terminal.line("stty raw -echo");
    terminal.expect(PROMPT);
    // A program started now must find the terminal in its normal modes.
    terminal.run(
        "echo \"raw-flags=$(stty -a | grep -c -- '-icanon')\"",
        "raw-flags=0",
    );
}

#[test]
fn ctrl_d_leaves_with_the_last_status_after_the_exit_trap() {
    let mut terminal = Terminal::ready();
    terminal.line("trap 'echo leaving-$((1 + 1))' EXIT");
    terminal.expect(PROMPT);
    terminal.line("(exit 6)");
    terminal.expect(PROMPT);
    terminal.send(CTRL_D);
    terminal.expect("leaving-2");
    assert_eq!(terminal.exit_code(), 6);
}

#[test]
fn a_hangup_ends_the_jobs_and_gives_the_terminal_back() {
    // The shell is started from another one, which gets the terminal back
    // and says what state it is in.
    let wrapper = format!(
        "{}; echo \"raw-flags=$(stty -a | grep -c -- '-icanon')\"; echo \"parent-$((1 + 1))-done\"",
        gptsh().display()
    );
    let mut terminal =
        Terminal::start_program(Sandbox::new(), Path::new("/bin/sh"), &["-c", &wrapper], &[]);
    terminal.expect(PROMPT);
    terminal.line(&format!("{} &", sleeper("background.pid")));
    terminal.expect(PROMPT);
    terminal.line(&sleeper("stopped.pid"));
    let stopped = terminal.sleeping_pid_in("stopped.pid");
    terminal.send(CTRL_Z);
    terminal.expect("Stopped");
    terminal.expect(PROMPT);
    terminal.line(&format!(
        "echo $$ > shell.pid; {}",
        sleeper("foreground.pid")
    ));
    let foreground = terminal.pid_in("foreground.pid");
    let background = terminal.pid_in("background.pid");

    kill(terminal.pid_in("shell.pid"), Signal::SIGHUP).expect("signal the shell");
    terminal.expect("raw-flags=0");
    terminal.expect("parent-2-done");
    for (job, pid) in [
        ("background", background),
        ("stopped", stopped),
        ("foreground", foreground),
    ] {
        assert!(ends(pid), "the {job} job outlived the hangup");
    }
}

#[test]
fn a_login_shell_that_cannot_start_becomes_the_shell_it_replaced() {
    use std::os::unix::fs::PermissionsExt as _;

    // The recorded shell says which process it is and what it was asked.
    let sandbox = Sandbox::new();
    let old = sandbox.home().join("oldsh");
    std::fs::write(&old, "#!/bin/sh\necho \"oldsh-$$ $*\"\nexit 7\n").expect("write the shell");
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::write(
        sandbox.config().join("shell/state.json"),
        format!(r#"{{"previous_shell": {:?}}}"#, old.to_string_lossy()),
    )
    .expect("write the state");
    // The example program panics while the shell starts when it is told to.
    let mut terminal = Terminal::start_program(
        sandbox,
        &gptsh(),
        &["-l"],
        &[("GPTSH_TEST_FAIL_START", "the engine broke")],
    );
    let started = terminal.child.process_id().expect("the shell's process id");

    terminal.expect(&format!(
        "gptsh: cannot start (the engine broke); running {} instead",
        old.display()
    ));
    // The process that was started is the other shell now, not its parent.
    terminal.expect(&format!("oldsh-{started} -l"));
    assert_eq!(terminal.exit_code(), 7);
}

#[test]
fn a_login_shell_that_cannot_start_hands_the_terminal_to_another_shell() {
    // The example program panics while the shell starts when it is told to.
    let mut terminal = Terminal::start_program(
        Sandbox::new(),
        &gptsh(),
        &["-l"],
        &[("GPTSH_TEST_FAIL_START", "the engine broke")],
    );
    terminal.expect("gptsh: cannot start (the engine broke); running /bin/sh instead");
    terminal.line("echo \"fallback-$((1 + 1)) $0\"");
    terminal.expect("fallback-2 ");
    // The other shell has the terminal: Ctrl-C reaches its foreground job
    // and not it.
    terminal.line(&sleeper("fallback.pid"));
    let job = terminal.sleeping_pid_in("fallback.pid");
    terminal.send(CTRL_C);
    assert!(ends(job));
    terminal.line("echo \"after-$?-$((2 + 2))\"");
    terminal.expect("after-130-4");
    terminal.line("exit 7");
    assert_eq!(terminal.exit_code(), 7);
}

#[test]
fn a_hangup_ends_the_shell_with_129() {
    let mut terminal = Terminal::ready();
    terminal.run("echo before-$((1 + 1))", "before-2");
    let pid = terminal.child.process_id().expect("the shell's pid");
    kill(Pid::from_raw(pid.cast_signed()), Signal::SIGHUP).expect("signal the shell");
    let history = terminal.sandbox.config().join("shell/history");
    let status = terminal.child.wait().expect("wait for the shell");
    assert_eq!(status.exit_code(), 129);
    let saved = std::fs::read_to_string(history).expect("history file");
    assert!(saved.contains("echo before-$((1 + 1))"), "{saved}");
}

#[test]
fn sigterm_does_not_end_an_interactive_shell() {
    let mut terminal = Terminal::ready();
    let pid = terminal.child.process_id().expect("the shell's pid");
    kill(Pid::from_raw(pid.cast_signed()), Signal::SIGTERM).expect("signal the shell");
    terminal.run("echo alive-$((2 + 2))", "alive-4");
}

#[test]
fn a_line_hook_may_refill_the_buffer_or_handle_the_line() {
    let mut terminal = Terminal::ready();
    // The example's hook turns `= text` into an `echo` in the edit buffer.
    terminal.line("= from-$((1000 + 234))-hook");
    terminal.expect("echo from-$((1000 + 234))-hook");
    assert!(
        !terminal.unseen().contains("from-1234-hook"),
        "the offered line must not run by itself"
    );
    terminal.send(ENTER);
    terminal.expect("from-1234-hook");
    terminal.expect(PROMPT);

    terminal.line("==");
    terminal.expect("lines so far");
    terminal.expect(PROMPT);
}

#[test]
fn a_line_the_hook_claims_need_not_be_shell_code() {
    let mut terminal = Terminal::ready();
    // An apostrophe opens no quote in a line that is the hook's: Enter
    // hands it over instead of asking for more.
    terminal.line("= what's-$((1000 + 234))");
    terminal.expect("echo what's-$((1000 + 234))");
    terminal.send(CTRL_C);
    terminal.expect(PROMPT);
    // And history is not expanded in it.
    terminal.line("= surprise!!");
    terminal.expect("echo surprise!!");
    terminal.send(CTRL_C);
    terminal.expect(PROMPT);
}

#[test]
fn a_hook_sees_what_would_run_and_may_give_the_line_a_status() {
    let mut terminal = Terminal::ready();
    // Typed so that the line itself does not say `--danger`.
    terminal.run(
        "alias wipe='echo removing-$((1 + 1)) --dan''ger'; echo set-$((3 + 3))",
        "set-6",
    );
    // The example's hook refuses a line that would run something with
    // `--danger`, which here only the alias says, and gives it status 3.
    terminal.line("wipe everything");
    terminal.expect("refused: echo removing-$((1 + 1)) --danger everything");
    terminal.expect("\u{2717} 3");
    terminal.run("echo status=$?", "status=3");
    terminal.run("recent | tail -n 2 | head -n 1", "3\twipe everything");
    assert!(
        !terminal
            .screen
            .text
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains("removing-2"),
        "a refused line must not run"
    );
}

#[test]
fn the_hook_is_not_told_of_the_line_that_ends_the_shell() {
    let mut terminal = Terminal::ready();
    // The example's hook notes `failed` after a line with a non-zero
    // status, and says so when it does.
    terminal.line("false");
    terminal.expect("noted-failure-1");
    terminal.expect(PROMPT);
    terminal.line("exit 5");
    let status = terminal.child.wait().expect("wait for the shell");
    assert_eq!(status.exit_code(), 5);
    assert!(
        !terminal.unseen().contains("noted-failure-5"),
        "{}",
        terminal.unseen()
    );
}

#[test]
fn a_host_builtin_and_a_host_key_work_at_the_prompt() {
    let mut terminal = Terminal::ready();
    terminal.run("type recent", "recent is a shell builtin");
    terminal.run("echo counted-$(recent -n)", "counted-1");
    terminal.run(
        "recent | tr a-z A-Z | tail -n 1",
        "ECHO COUNTED-$(RECENT -N)",
    );

    terminal.send("echo shout");
    terminal.send(CTRL_G);
    terminal.expect("ECHO SHOUT");
    terminal.send(CTRL_C);
    terminal.expect(PROMPT);
}

#[test]
fn a_note_from_the_hook_shows_on_the_right_until_the_next_line() {
    let mut terminal = Terminal::ready();
    terminal.line("false");
    terminal.expect("failed");
    terminal.run("echo fine-$((1 + 1))", "fine-2");
    assert!(!terminal.unseen().contains("failed"));
}

#[test]
fn escape_sequences_are_removed_from_what_the_tests_read() {
    assert_eq!(
        visible("\x1b[1;36m~\x1b[0m \x1b]0;title\x07\u{276f} ls\r\n\x1b[?2004h"),
        "~ \u{276f} ls\n"
    );
}
