//! Which shell the user is sitting in. One routine, [`user_shell`], serves
//! the system context and the history lookup of `fix`: the prompt must not
//! describe one shell while `fix` reads the history of another.
//!
//! 3.x looked at `ZSH_VERSION` and friends, which shells do not export, and
//! therefore always fell back to `$SHELL`: the login shell, not the running
//! one. The order here is the process that started us when it is a shell,
//! then what the `gpterminal init` snippet said, then `$SHELL`.

use std::path::Path;
use std::time::Duration;

use gpterminal_exec::{Program, find_program};

use crate::env::Env;

/// Set by the snippets `gpterminal init` prints to the name of the shell
/// that sourced them, for the cases where the parent process cannot be read.
pub const SHELL_VAR: &str = "GPTERMINAL_SHELL";

/// What a shell that cannot be identified is called.
pub const UNKNOWN_SHELL: &str = "unknown";

const SHELLS: &[&str] = &[
    "bash",
    "zsh",
    "fish",
    "pwsh",
    "powershell",
    "cmd",
    "sh",
    "dash",
    "ksh",
    "tcsh",
    "csh",
    "nu",
    "elvish",
    "xonsh",
    "gptsh",
];

/// Shells that answer `--version` and exit. The others either do not know
/// the flag or start a session.
const VERSIONED: &[&str] = &["bash", "zsh", "fish", "pwsh", "nu"];

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// The shell the user is sitting in, by name (`zsh`, `pwsh`), or
/// [`UNKNOWN_SHELL`]. The system context names it and `fix` reads its
/// history, so a wrong answer means repairing a command the user never
/// typed.
///
/// The parent process is read from `/proc` on Linux and asked of `ps` on
/// other Unix systems, which costs one short-lived process per call.
/// Windows offers the parent only through Win32 calls this crate does not
/// make: there the answer rests on the snippet's hint, on `$SHELL` (Git
/// Bash sets it) and on what PowerShell leaves in the environment, and a
/// shell started from inside another one is reported as the outer one
/// unless the snippet runs in it.
pub fn user_shell(env: &dyn Env) -> String {
    choose(parent_process(), env, cfg!(windows))
}

fn choose(parent: Option<String>, env: &dyn Env, windows: bool) -> String {
    parent
        .filter(|name| SHELLS.contains(&name.as_str()))
        .or_else(|| env.get(SHELL_VAR).map(|value| shell_name(&value)))
        .or_else(|| env.get("SHELL").map(|value| shell_name(&value)))
        .or_else(|| windows.then(|| windows_shell(env)).flatten())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| UNKNOWN_SHELL.to_string())
}

/// `zsh` from `/bin/zsh`, `-zsh` (a login shell's own name for itself) or
/// `C:\Program Files\PowerShell\7\pwsh.exe`.
pub(crate) fn shell_name(path: &str) -> String {
    let name = path.trim().rsplit(['/', '\\']).next().unwrap_or_default();
    let name = name.trim_start_matches('-').to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_string()
}

/// Windows has no `$SHELL`. A running PowerShell puts the user's own module
/// directory in front of `PSModulePath`; in `cmd` the variable holds only the
/// machine-wide entries, which is why its mere presence (3.x's test) says
/// nothing.
fn windows_shell(env: &dyn Env) -> Option<String> {
    let profile = env.get("USERPROFILE").map(|p| p.to_ascii_lowercase());
    let modules = env.get("PSModulePath").unwrap_or_default();
    let own_entry = profile.and_then(|profile| {
        modules
            .split(';')
            .map(str::to_ascii_lowercase)
            .find(|entry| entry.starts_with(&profile))
    });
    match own_entry {
        Some(entry) if entry.contains("\\powershell\\") => Some("pwsh".to_string()),
        Some(_) => Some("powershell".to_string()),
        None => env.get("COMSPEC").map(|_| "cmd".to_string()),
    }
}

/// The name of the program that started this process.
#[cfg(target_os = "linux")]
fn parent_process() -> Option<String> {
    let link = format!("/proc/{}/exe", std::os::unix::process::parent_id());
    let exe = std::fs::read_link(link).ok()?;
    let exe = exe.to_string_lossy();
    // The kernel marks a replaced binary this way after an upgrade.
    Some(shell_name(exe.strip_suffix(" (deleted)").unwrap_or(&exe)))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn parent_process() -> Option<String> {
    let parent = std::os::unix::process::parent_id().to_string();
    let output = Program::new("ps")
        .args(["-o", "comm=", "-p", &parent])
        .timeout(PROBE_TIMEOUT)
        .output_blocking()
        .ok()?;
    output.success().then(|| shell_name(&output.stdout_text()))
}

#[cfg(not(unix))]
fn parent_process() -> Option<String> {
    None
}

/// Whether `shell` answers `--version` and exits.
pub(super) fn reports_version(shell: &str) -> bool {
    VERSIONED.contains(&shell)
}

/// The version `shell --version` reports, for the shells that have such a
/// flag. `$SHELL` is asked first when it names that shell: it is the binary
/// the user runs, where `PATH` may hold another build. It can also be a
/// path this process cannot start (Git Bash hands `/usr/bin/bash` to
/// Windows programs), so `PATH` is tried whenever `$SHELL` gave no answer,
/// not only when the variable is missing.
pub(super) fn shell_version(shell: &str, env: &dyn Env) -> Option<String> {
    if !reports_version(shell) {
        return None;
    }
    env.get("SHELL")
        .filter(|path| shell_name(path) == shell)
        .and_then(|path| version_of(Path::new(&path)))
        .or_else(|| find_program(shell).and_then(|path| version_of(&path)))
}

fn version_of(executable: &Path) -> Option<String> {
    let output = Program::new(executable)
        .arg("--version")
        .timeout(PROBE_TIMEOUT)
        .max_output(4096)
        .output_blocking()
        .ok()?;
    output
        .success()
        .then(|| version_number(&output.stdout_text()))
        .flatten()
}

/// `5.2.37` out of `GNU bash, version 5.2.37(1)-release (aarch64-apple-…)`.
/// 3.x printed the whole line after the shell's name: `zsh zsh 5.9 (…)`.
fn version_number(banner: &str) -> Option<String> {
    let line = banner.lines().next()?;
    line.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map(|word| word.trim_matches('.'))
        .find(|word| word.contains('.') && word.starts_with(|c: char| c.is_ascii_digit()))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MapEnv;

    #[test]
    fn names_come_out_of_paths_login_names_and_windows_executables() {
        assert_eq!(shell_name("/bin/zsh"), "zsh");
        assert_eq!(shell_name("-zsh\n"), "zsh");
        assert_eq!(shell_name("/opt/homebrew/bin/fish"), "fish");
        assert_eq!(
            shell_name(r"C:\Program Files\PowerShell\7\pwsh.exe"),
            "pwsh"
        );
        assert_eq!(shell_name("BASH.EXE"), "bash");
        assert_eq!(shell_name(""), "");
    }

    #[test]
    fn the_parent_process_outranks_the_login_shell() {
        // bash started inside a zsh login terminal: 3.x read zsh's history.
        let env = MapEnv::new().with("SHELL", "/bin/zsh");
        assert_eq!(choose(Some("bash".into()), &env, false), "bash");
        assert_eq!(choose(None, &env, false), "zsh");
    }

    #[test]
    fn a_parent_that_is_not_a_shell_is_ignored() {
        let env = MapEnv::new()
            .with("SHELL", "/bin/zsh")
            .with(SHELL_VAR, "fish");
        assert_eq!(choose(Some("make".into()), &env, false), "fish");
        assert_eq!(
            choose(Some("cargo".into()), &MapEnv::new(), false),
            "unknown"
        );
    }

    #[test]
    fn the_snippet_hint_outranks_the_login_shell() {
        let env = MapEnv::new()
            .with("SHELL", "/bin/zsh")
            .with(SHELL_VAR, "/usr/bin/fish");
        assert_eq!(choose(None, &env, false), "fish");
    }

    #[test]
    fn windows_tells_powershell_from_cmd_by_the_users_module_path() {
        let machine = r"C:\Program Files\WindowsPowerShell\Modules;C:\WINDOWS\system32\WindowsPowerShell\v1.0\Modules";
        let cmd = MapEnv::new()
            .with("USERPROFILE", r"C:\Users\Ada")
            .with("COMSPEC", r"C:\WINDOWS\system32\cmd.exe")
            .with("PSModulePath", machine);
        assert_eq!(choose(None, &cmd, true), "cmd");

        let windows_powershell = MapEnv::new()
            .with("USERPROFILE", r"C:\Users\Ada")
            .with("COMSPEC", r"C:\WINDOWS\system32\cmd.exe")
            .with(
                "PSModulePath",
                format!(r"C:\Users\ada\Documents\WindowsPowerShell\Modules;{machine}"),
            );
        assert_eq!(choose(None, &windows_powershell, true), "powershell");

        let core = MapEnv::new().with("USERPROFILE", r"C:\Users\Ada").with(
            "PSModulePath",
            format!(r"C:\Users\Ada\OneDrive\Documents\PowerShell\Modules;{machine}"),
        );
        assert_eq!(choose(None, &core, true), "pwsh");

        // Git Bash sets SHELL, and that wins.
        let git_bash = MapEnv::new()
            .with("SHELL", "/usr/bin/bash")
            .with("COMSPEC", r"C:\WINDOWS\system32\cmd.exe");
        assert_eq!(choose(None, &git_bash, true), "bash");

        // The same variables on Unix mean nothing.
        assert_eq!(choose(None, &cmd, false), "unknown");
    }

    #[test]
    fn version_banners_yield_the_number_alone() {
        assert_eq!(
            version_number("zsh 5.9 (arm64-apple-darwin25.0)").as_deref(),
            Some("5.9")
        );
        assert_eq!(
            version_number(
                "GNU bash, version 5.2.37(1)-release (aarch64-apple-darwin24.0.0)\nCopyright"
            )
            .as_deref(),
            Some("5.2.37")
        );
        assert_eq!(
            version_number("fish, version 3.7.1").as_deref(),
            Some("3.7.1")
        );
        assert_eq!(version_number("PowerShell 7.4.6").as_deref(), Some("7.4.6"));
        assert_eq!(version_number("no digits here"), None);
        assert_eq!(version_number(""), None);
    }

    #[test]
    fn shells_without_a_version_flag_are_never_started() {
        let env = MapEnv::new().with("SHELL", "/bin/sh");
        assert_eq!(shell_version("sh", &env), None);
        assert_eq!(shell_version("cmd", &env), None);
        assert_eq!(shell_version("powershell", &env), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_real_shell_reports_a_version() {
        let Some(bash) = find_program("bash") else {
            return;
        };
        let env = MapEnv::new().with("SHELL", bash.to_string_lossy());
        let version = shell_version("bash", &env).expect("bash --version prints a version");
        assert!(version.starts_with(|c: char| c.is_ascii_digit()));
        assert!(version.contains('.'));

        // Git Bash on Windows: `$SHELL` names the shell by a path that
        // cannot be started from here. 3.x reported no version at all.
        let unreachable = MapEnv::new().with("SHELL", "/no/such/root/usr/bin/bash");
        assert!(shell_version("bash", &unreachable).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn the_parent_of_this_process_can_be_named() {
        // Whatever runs the tests (cargo, a shell, an IDE) has a name; the
        // lookup itself must work on every Unix, not only where `/proc` is.
        let parent = parent_process().expect("the parent process has a name");
        assert!(!parent.is_empty());
        assert!(!parent.contains(['/', '\n']));
    }
}
