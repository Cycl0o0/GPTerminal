//! `gptsh` as the login shell: `shell install`, `shell uninstall` and
//! `shell status`.
//!
//! Installing changes three things outside the state directory: a `gptsh`
//! link beside the program, a line in the system's list of shells, and the
//! account's login shell. Each is one command, shown before anything
//! happens, run only after the user said yes, and run through
//! `gpterminal-exec` with the terminal attached, so `sudo` and `chsh` can
//! ask for a password. What was done is recorded in `shell/state.json`;
//! uninstalling undoes exactly that and leaves the user's files alone.
//!
//! A login shell that cannot start locks its user out, so before anything
//! is changed the shell is started twice under its future name: once with a
//! command, once as a login shell on a pseudo-terminal with the user's own
//! startup files. If either fails, nothing is changed. The login shell that
//! is replaced is recorded before `chsh` runs, because that record is what
//! a login shell that cannot start hands over to.
//!
//! [`System`] names what of the machine all of this touches; the tests put
//! stand-ins there.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpterminal_core::{Env, Explain, Paths};
use gpterminal_ui::Term;
use gpterminal_ui::components::KeyValues;

use crate::engine::NAME;

#[cfg(unix)]
mod import;
#[cfg(unix)]
mod startup_check;
#[cfg(all(test, unix))]
mod tests;
#[cfg(unix)]
mod unix;

#[cfg(unix)]
pub use unix::{install, uninstall};

/// The login shell of the account, as the system has it.
#[cfg(unix)]
pub type LoginShell = Box<dyn Fn() -> Option<PathBuf> + Send + Sync>;

/// Waits until the install is asked to end (Ctrl-C, SIGTERM, a closed
/// terminal), kills what it started and says what asked; an error when
/// that cannot be listened for.
#[cfg(unix)]
pub type Stop = Box<
    dyn Fn() -> std::pin::Pin<
            Box<dyn Future<Output = std::io::Result<gpterminal_exec::Termination>> + Send>,
        > + Send
        + Sync,
>;

/// What of the machine an install touches.
pub struct System {
    /// The program the `gptsh` link leads to. The link is made beside it.
    pub executable: PathBuf,
    pub paths: Paths,
    pub env: Arc<dyn Env>,
    /// The list of shells an account may log in with: `/etc/shells`.
    #[cfg(unix)]
    pub shells_file: PathBuf,
    #[cfg(unix)]
    pub chsh: PathBuf,
    #[cfg(unix)]
    pub sudo: PathBuf,
    #[cfg(unix)]
    pub login_shell: LoginShell,
    /// Ends a wait on what the install started: the start-up checks and
    /// the question to the old shell, which can each take a while.
    #[cfg(unix)]
    pub stop: Stop,
}

impl System {
    /// This machine and this account.
    pub fn of_this_machine(env: Arc<dyn Env>) -> Result<System, InstallError> {
        let running = std::env::current_exe().map_err(InstallError::Executable)?;
        let executable = as_found(env.as_ref(), &running);
        let paths = Paths::resolve(env.as_ref()).map_err(|error| InstallError::State {
            reason: error.to_string(),
            hint: error.hint(),
        })?;
        Ok(System {
            executable,
            paths,
            #[cfg(unix)]
            shells_file: PathBuf::from("/etc/shells"),
            #[cfg(unix)]
            chsh: PathBuf::from("chsh"),
            #[cfg(unix)]
            sudo: PathBuf::from("sudo"),
            #[cfg(unix)]
            login_shell: {
                let env = Arc::clone(&env);
                Box::new(move || unix::login_shell_of_this_account(env.as_ref()))
            },
            #[cfg(unix)]
            stop: Box::new(|| Box::pin(gpterminal_exec::kill_all_on_termination())),
            env,
        })
    }

    /// Where the `gptsh` link is, or would be: beside the program.
    pub fn link(&self) -> PathBuf {
        let name = format!("{NAME}{}", std::env::consts::EXE_SUFFIX);
        match self.executable.parent() {
            Some(dir) => dir.join(name),
            None => PathBuf::from(name),
        }
    }
}

/// The program `running` is, as the account's `PATH` finds it. A package
/// manager puts a link in its directory of programs to a file in a
/// versioned directory, which an upgrade removes; a login shell has to be
/// named by the link, which the upgrade keeps. Not found on `PATH`, it is
/// the file itself.
fn as_found(env: &dyn Env, running: &Path) -> PathBuf {
    let file = std::fs::canonicalize(running).unwrap_or_else(|_| running.to_owned());
    let name = format!(
        "{}{}",
        gpterminal_core::integration::BINARY,
        std::env::consts::EXE_SUFFIX
    );
    let search = env.get("PATH").unwrap_or_default();
    std::env::split_paths(&search)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&name))
        .find(|found| std::fs::canonicalize(found).is_ok_and(|found| found == file))
        .unwrap_or(file)
}

/// Why an install, an uninstall or a status report stopped.
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("cannot tell where this program is: {0}")]
    Executable(#[source] std::io::Error),

    #[error("{reason}")]
    State {
        reason: String,
        hint: Option<String>,
    },

    #[error("the login shell of this account cannot be told")]
    UnknownLoginShell,

    /// The account logs in with a `gptsh` of another install, and no shell
    /// from before it is on record to hand over to.
    #[error(
        "the login shell of this account is {NAME} already ({}), and no shell to return to is recorded",
        .0.display()
    )]
    NoShellToReturnTo(PathBuf),

    #[error("{} is in the way: it is not a link to this program", .0.display())]
    LinkTaken(PathBuf),

    /// One of the two start-up checks failed. Nothing was changed.
    #[error("{NAME} does not start here ({reason}); nothing was changed")]
    DoesNotStart { reason: String },

    /// Ctrl-C, SIGTERM or a closed terminal during the start-up checks.
    #[cfg(unix)]
    #[error("stopped while checking that {NAME} starts; nothing was changed")]
    Stopped(gpterminal_exec::Termination),

    /// Ctrl-C, SIGTERM or a closed terminal while the shell the account had
    /// was asked what it exports, after the login shell was changed.
    #[cfg(unix)]
    #[error(
        "stopped while asking {} what it exports; {NAME} is the login shell, and its starter files were not written",
        .previous.display()
    )]
    StoppedImporting {
        termination: gpterminal_exec::Termination,
        previous: PathBuf,
    },

    /// The account's login shell is a file that is not there: no login
    /// could fall back to it.
    #[error("the login shell of this account, {}, is not there", .0.display())]
    LoginShellGone(PathBuf),

    #[error("`{command}` could not be run: {reason}")]
    NotRun { command: String, reason: String },

    /// A command of the plan failed; the ones before it had run.
    #[error("`{command}` ended with status {status}")]
    StepFailed {
        command: String,
        status: i32,
        /// What to run to finish or to go back, said to the user as the
        /// hint.
        next: String,
    },

    #[error("cannot write {}: {source}", .path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{} records no install", .0.display())]
    NotInstalled(PathBuf),

    #[error("{} cannot be used: {reason}", .path.display())]
    BadRecord { path: PathBuf, reason: String },

    #[error("the shell this account had before, {}, is no longer there", .0.display())]
    PreviousShellGone(PathBuf),
}

impl Explain for InstallError {
    fn hint(&self) -> Option<String> {
        match self {
            InstallError::State { hint, .. } => hint.clone(),
            InstallError::UnknownLoginShell => Some(String::from(
                "set SHELL to the shell you log in with and run the command again",
            )),
            InstallError::NoShellToReturnTo(_) => Some(String::from(
                "make another shell the login shell first with `chsh -s <shell>`, then run the command again",
            )),
            InstallError::LinkTaken(link) => Some(format!(
                "move {} away, or make the link yourself",
                link.display()
            )),
            InstallError::DoesNotStart { .. } => Some(format!(
                "run `{} shell --login` to see what goes wrong",
                gpterminal_core::integration::BINARY
            )),
            InstallError::StepFailed { next, .. } => Some(next.clone()),
            InstallError::NotInstalled(_) => Some(String::from(
                "`shell install` was not run for this account; to change the login shell yourself, use `chsh -s <shell>`",
            )),
            InstallError::BadRecord { .. } => Some(String::from(
                "to restore a login shell yourself, use `chsh -s <shell>`",
            )),
            InstallError::PreviousShellGone(_) => Some(String::from(
                "choose another with `chsh -s <shell>`; `cat /etc/shells` lists them",
            )),
            InstallError::LoginShellGone(_) => Some(format!(
                "make a shell that is there the login shell with `chsh -s <shell>` (`cat /etc/shells` lists them), then run `{} shell install` again",
                gpterminal_core::integration::BINARY
            )),
            #[cfg(unix)]
            InstallError::Stopped(_) => None,
            #[cfg(unix)]
            InstallError::StoppedImporting { .. } => Some(format!(
                "to go back, run `{binary} shell uninstall`; an install after it writes them",
                binary = gpterminal_core::integration::BINARY
            )),
            InstallError::Executable(_)
            | InstallError::NotRun { .. }
            | InstallError::Write { .. } => None,
        }
    }

    fn exit_code(&self) -> u8 {
        match self {
            #[cfg(unix)]
            InstallError::Stopped(termination)
            | InstallError::StoppedImporting { termination, .. } => {
                u8::try_from(termination.shell_code()).unwrap_or(1)
            }
            _ => 1,
        }
    }
}

/// `shell install` where there are no login shells: says how to get a
/// terminal profile that starts the shell, and changes nothing.
#[cfg(not(unix))]
pub fn install(system: &System, term: &Term) -> Result<u8, InstallError> {
    let out = term.out();
    let _ = out.line("Windows has no login shell to replace, so nothing was changed.");
    let _ = out.line(format!(
        "To open {NAME} in Windows Terminal: Settings, Add a new profile, and as its command line \"{}\" shell",
        system.executable.display()
    ));
    Ok(0)
}

#[cfg(not(unix))]
pub fn uninstall(_system: &System, term: &Term) -> Result<u8, InstallError> {
    let _ = term
        .out()
        .line("Nothing to undo: `shell install` changes nothing on Windows.");
    Ok(0)
}

/// `shell status`: the login shell as the system has it, the link, the
/// files the shell reads and writes, and the version. The whole report is
/// shown even when the install's record cannot be read, which is when the
/// rest of it matters most; the status is 1 then.
pub fn status(system: &System, term: &Term) -> Result<u8, InstallError> {
    let mut report = KeyValues::new();
    #[cfg(unix)]
    let readable = unix::describe(system, &mut report);
    #[cfg(not(unix))]
    let readable = true;
    let paths = &system.paths;
    for (name, file) in [
        ("profile", paths.shell_profile_file()),
        ("rc", paths.shell_rc_file()),
        ("history", paths.shell_history_file()),
    ] {
        report.entry(name, with_presence(&file));
    }
    report.entry("version", format!("{NAME} {}", env!("CARGO_PKG_VERSION")));
    let _ = term.out().show(&report);
    Ok(if readable { 0 } else { 1 })
}

fn with_presence(file: &Path) -> String {
    if file.exists() {
        file.display().to_string()
    } else {
        format!("{} (not there)", file.display())
    }
}
