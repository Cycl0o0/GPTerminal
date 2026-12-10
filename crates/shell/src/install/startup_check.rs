//! The two checks an install makes before it changes anything: the shell,
//! started under its future name, runs a command, and it starts as a login
//! shell on a terminal with the user's own startup files and leaves again.
//!
//! The name matters because it is what makes the program a shell, so the
//! checks run through a link of their own in the state directory, removed
//! afterwards.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpterminal_core::fsutil;
use gpterminal_exec::Program;
use nix::pty::{Winsize, openpty};

use super::{InstallError, System};
use crate::engine::NAME;

/// How long `gptsh -c 'echo ok'` may take.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the login session may take to reach its prompt and leave. The
/// user's startup files run in it, and they can be slow.
const SESSION_TIMEOUT: Duration = Duration::from_secs(45);

/// What the line editor asks the terminal before it draws a prompt: where
/// the cursor is. Seeing it means the startup files are through and the
/// shell is reading a line.
const WHERE_IS_THE_CURSOR: &[u8] = b"\x1b[6n";
const CURSOR_AT_THE_TOP: &[u8] = b"\x1b[1;1R";
/// Ctrl-D on an empty line: leave.
const END_OF_INPUT: &[u8] = b"\x04";

/// Makes the shell its own session's terminal and becomes it. A process
/// started through `gpterminal-exec` with captured output leads a session
/// without a terminal, and the first terminal such a process opens becomes
/// its controlling one.
const ON_ITS_OWN_TERMINAL: &str = r#"exec "$1" -l <"$2" >"$2" 2>&1"#;

/// How much of what the session printed an error quotes.
const SHOWN_CHARS: usize = 300;

/// Runs both checks. The error says which failed and how.
///
/// The user's startup files run in the second, and may take long enough
/// for the user to give up: Ctrl-C, or the terminal closing, stops what the
/// checks started before the probe is removed.
pub(super) fn run(system: &System) -> Result<(), InstallError> {
    let does_not_start = |reason| InstallError::DoesNotStart { reason };
    let probe = Probe::make(system).map_err(does_not_start)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| does_not_start(format!("the check could not be set up: {error}")))?;
    let checks = {
        let (shell, term) = (probe.shell.clone(), system.env.get("TERM"));
        move || {
            runs_a_command(&shell)?;
            starts_on_a_terminal(&shell, term)
        }
    };
    runtime.block_on(async {
        let checking = tokio::task::spawn_blocking(checks);
        tokio::pin!(checking);
        let stopped = tokio::select! {
            checked = &mut checking => return finished(checked).map_err(does_not_start),
            stopped = (system.stop)() => stopped,
        };
        // The checks end once what they started is gone.
        let checked = checking.await;
        match stopped {
            Ok(termination) => Err(InstallError::Stopped(termination)),
            // The signals could not be watched: the checks ran on alone.
            Err(_) => finished(checked).map_err(does_not_start),
        }
    })
}

fn finished(checked: Result<Result<(), String>, tokio::task::JoinError>) -> Result<(), String> {
    match checked {
        Ok(checked) => checked,
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(error) => Err(error.to_string()),
        },
    }
}

/// A link named `gptsh` to the program, in a directory of its own.
struct Probe {
    dir: PathBuf,
    shell: PathBuf,
}

impl Probe {
    fn make(system: &System) -> Result<Probe, String> {
        let dir = system
            .paths
            .shell_dir()
            .join(format!("check-{}", std::process::id()));
        let shell = dir.join(NAME);
        let made = fsutil::create_private_dir(&dir)
            .and_then(|()| std::os::unix::fs::symlink(&system.executable, &shell));
        // Made or not, whatever is there goes when the probe does.
        let probe = Probe { dir, shell };
        made.map(|()| probe)
            .map_err(|error| format!("the check could not be set up: {error}"))
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn runs_a_command(shell: &Path) -> Result<(), String> {
    let output = Program::new(shell)
        .args(["-c", "echo ok"])
        .timeout(COMMAND_TIMEOUT)
        .output_blocking()
        .map_err(|error| error.to_string())?;
    if output.success() && output.stdout_text().trim() == "ok" {
        return Ok(());
    }
    Err(format!(
        "`{NAME} -c 'echo ok'` ended with status {} and printed {:?}",
        output.exit().shell_code(),
        excerpt(&format!("{}{}", output.stdout_text(), output.stderr_text()))
    ))
}

fn starts_on_a_terminal(shell: &Path, term: Option<String>) -> Result<(), String> {
    let no_terminal = |error: nix::Error| format!("no pseudo-terminal for the check: {error}");
    let size = Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = openpty(Some(&size), None).map_err(no_terminal)?;
    let name = nix::unistd::ttyname(&pty.slave).map_err(no_terminal)?;
    // `openpty` leaves both ends open across `exec`. The session would hold
    // its own terminal's master and never hear that this side went away, so
    // it would outlive an install that was stopped. The standard library's
    // duplicates are closed on `exec`; the originals go at once.
    let no_copy = |error: std::io::Error| format!("no pseudo-terminal for the check: {error}");
    let mut terminal = std::fs::File::from(pty.master.try_clone().map_err(no_copy)?);
    let slave = pty.slave.try_clone().map_err(no_copy)?;
    drop(pty);

    let mut session = Program::new("/bin/sh")
        .args(["-c", ON_ITS_OWN_TERMINAL, "sh"])
        .arg(shell)
        .arg(&name)
        .timeout(SESSION_TIMEOUT);
    // The line editor asks nothing of a terminal it takes for a dumb one.
    if term.is_none_or(|term| term.is_empty() || term == "dumb") {
        session = session.env("TERM", "xterm");
    }

    let (conversation, ended) = std::thread::scope(|scope| {
        let ending = scope.spawn(move || {
            let ended = session.output_blocking();
            // This side's hold on the terminal goes last: only then does
            // the conversation below read its end. Let go earlier, the
            // terminal would look closed before the shell had opened it.
            drop(slave);
            ended
        });
        let conversation = converse(&mut terminal);
        (conversation, ending.join())
    });
    let ended = match ended {
        Ok(ended) => ended.map_err(|error| error.to_string())?,
        Err(panic) => std::panic::resume_unwind(panic),
    };

    let said = excerpt(&String::from_utf8_lossy(&conversation.heard));
    if ended.timed_out {
        return Err(if conversation.reached_the_prompt {
            format!("a login session did not leave at the end of its input; it printed {said:?}")
        } else {
            format!(
                "a login session showed no prompt within {} seconds (a startup file may be waiting for input); it printed {said:?}",
                SESSION_TIMEOUT.as_secs()
            )
        });
    }
    if !conversation.reached_the_prompt {
        return Err(format!(
            "a login session ended with status {} before its prompt; it printed {said:?}",
            ended.exit().shell_code()
        ));
    }
    match ended.signal {
        Some(signal) => Err(format!(
            "a login session was ended by signal {signal}; it printed {said:?}"
        )),
        // The status is that of the last command of the startup files,
        // which says nothing about the shell.
        None => Ok(()),
    }
}

struct Conversation {
    reached_the_prompt: bool,
    heard: Vec<u8>,
}

/// Plays the terminal until the session closes it: answers the line editor
/// and, once the prompt is up, ends the input.
fn converse(terminal: &mut std::fs::File) -> Conversation {
    let mut conversation = Conversation {
        reached_the_prompt: false,
        heard: Vec::new(),
    };
    let mut answered = 0;
    let mut chunk = [0u8; 4096];
    loop {
        let read = match terminal.read(&mut chunk) {
            // Linux reports a terminal nobody holds any more as an error,
            // macOS as the end.
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        conversation.heard.extend_from_slice(&chunk[..read]);
        while let Some(at) = find(&conversation.heard[answered..], WHERE_IS_THE_CURSOR) {
            answered += at + WHERE_IS_THE_CURSOR.len();
            let _ = terminal.write_all(CURSOR_AT_THE_TOP);
            if !conversation.reached_the_prompt {
                conversation.reached_the_prompt = true;
                let _ = terminal.write_all(END_OF_INPUT);
            }
            let _ = terminal.flush();
        }
    }
    conversation
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The end of what was printed, on one line, without the escape sequences
/// a terminal session is full of.
fn excerpt(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            plain.push(c);
            continue;
        }
        // A control sequence runs to its final byte; any other escape is
        // two characters long.
        if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    let line = gpterminal_core::system::one_line(&plain);
    fsutil::tail(&line, SHOWN_CHARS).to_owned()
}
