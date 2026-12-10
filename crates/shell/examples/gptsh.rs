//! The shell as a program of its own, with one of each extension an
//! interactive session takes: a hook on typed lines, a builtin and a key
//! binding. The crate's terminal tests drive this program under a pty.
//!
//! - A line starting with `=` is not run: what follows is put in the edit
//!   buffer as an `echo` command, to run with Enter or drop with Ctrl-C.
//!   Such a line is the hook's own: it need not be shell code.
//! - `==` alone is answered by the hook itself.
//! - A line that would run something with `--danger` in it, once its
//!   aliases are written out, is refused: it counts as a command that ended
//!   with status 3.
//! - After a failed line the hook says `noted-failure-<status>` and the right
//!   prompt says `failed`.
//! - `recent` lists the lines that ran with their exit statuses.
//! - Ctrl-G upper-cases the text being edited.
//! - With `GPTSH_TEST_FAIL_START` set, building the extensions panics with
//!   its value: a start-up that fails, for the test of what a login shell
//!   does then.

use std::io::Write as _;
use std::process::ExitCode;

use gpterminal_shell::{
    BuiltinCall, Extensions, HostBuiltin, LineAction, LineHook, Ran, Session, Typed, run_as_gptsh,
};
use reedline::{KeyCode, KeyModifiers};

struct Shortcuts;

impl LineHook for Shortcuts {
    fn claims(&self, line: &str) -> bool {
        line.starts_with('=')
    }

    fn before_line(&mut self, typed: Typed<'_>, session: &Session) -> LineAction {
        let line = typed.text.trim();
        if line == "==" {
            eprintln!("{} lines so far", session.recent().len());
            return LineAction::Handled(None);
        }
        if typed.expanded.contains("--danger") {
            eprintln!("refused: {}", typed.expanded.trim());
            return LineAction::Handled(Some(3));
        }
        match line.strip_prefix('=') {
            Some(text) => LineAction::Edit(format!("echo {}", text.trim())),
            None => LineAction::Run,
        }
    }

    fn after_line(&mut self, ran: &Ran, session: &Session) {
        if ran.status != 0 {
            eprintln!("noted-failure-{}", ran.status);
            session.set_note("failed");
        }
    }
}

struct Recent;

impl HostBuiltin for Recent {
    const NAME: &'static str = "recent";
    const SYNOPSIS: &'static str = "[-n]";
    const SUMMARY: &'static str =
        "List the lines that ran in this session with their exit statuses.";
    type State = Session;

    async fn run(session: Session, call: BuiltinCall<'_>) -> u8 {
        let mut out = call.stdout();
        match call.args() {
            [] => {
                for ran in session.recent() {
                    let _ = writeln!(out, "{}\t{}", ran.status, ran.line);
                }
                0
            }
            [flag] if flag == "-n" => {
                let _ = writeln!(out, "{}", session.recent().len());
                0
            }
            _ => {
                let _ = writeln!(call.stderr(), "recent: usage: recent [-n]");
                2
            }
        }
    }
}

fn main() -> ExitCode {
    let status = run_as_gptsh(std::env::args_os(), |session| {
        if let Ok(reason) = std::env::var("GPTSH_TEST_FAIL_START") {
            panic!("{reason}");
        }
        Extensions::default()
            .line_hook(Shortcuts)
            .builtin::<Recent>(session.clone())
            .key(KeyModifiers::CONTROL, KeyCode::Char('g'), |buffer, _| {
                Some(buffer.to_uppercase())
            })
    });
    ExitCode::from(status)
}
