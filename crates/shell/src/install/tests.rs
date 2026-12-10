//! Install, uninstall and status on a machine made of stand-ins: a `chsh`
//! that writes the login shell to a file, a `sudo` that only records that it
//! was asked, a list of shells in a temporary directory, and in the place of
//! the program a script that starts the way the shell does.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use crossterm::event::{KeyCode, KeyEvent};
use gpterminal_core::{Explain, MapEnv, Paths};
use gpterminal_exec::{Program, Termination};
use gpterminal_ui::{Caps, Capture, ColorLevel};
use tempfile::TempDir;

use super::{InstallError, System, install, status, uninstall};

const SHELLS: &str = "# List of acceptable shells\n/bin/sh\n/bin/zsh\n";

const TOKEN: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyzAB";

/// Runs a command string like a shell. As a login shell on a terminal it
/// does what the line editor does when its prompt is up, asks where the
/// cursor is, and leaves once the answer and the end of input have come.
///
/// Before that it fails if it holds a terminal beyond its standard streams:
/// a login session that kept the check's own end of the terminal would
/// never hear that the install went away.
const STARTS: &str = r#"#!/bin/sh
case "$1" in
  -c) exec /bin/sh "$@" ;;
  -l) fd=3
      while [ "$fd" -lt 64 ]; do
        if [ -t "$fd" ]; then echo "holds a terminal on $fd"; exit 3; fi
        fd=$((fd + 1))
      done
      stty raw -echo; printf '\033[6n'; dd bs=1 count=7 >/dev/null 2>&1 ;;
esac
"#;

/// Fails before it has a prompt, as a shell with a broken startup would.
const DIES_AT_LOGIN: &str = r#"#!/bin/sh
case "$1" in
  -c) exec /bin/sh "$@" ;;
  -l) echo "cannot read the profile"; exit 3 ;;
esac
"#;

const RUNS_NOTHING: &str = "#!/bin/sh\necho 'not a shell'\n";

/// Held by every install. Both ends of a new pseudo-terminal can be
/// inherited until the check has replaced them, and a stand-in shell that
/// another test's check starts in that moment would hold this one's
/// terminal: the leak [`STARTS`] looks for. One install at a time is all
/// a real machine ever runs.
static ONE_INSTALL: Mutex<()> = Mutex::new(());

struct Machine {
    _dir: TempDir,
    root: PathBuf,
    system: System,
}

impl Machine {
    fn new() -> Machine {
        Machine::with_program(STARTS)
    }

    fn with_program(program: &str) -> Machine {
        let dir = tempfile::tempdir().expect("a temporary directory");
        // Without the links in its path, so that what the machine reports
        // is spelled the way the tests spell it.
        let root = std::fs::canonicalize(dir.path()).expect("the directory");
        for sub in ["bin", "etc", "old", "state"] {
            std::fs::create_dir(root.join(sub)).expect("a directory");
        }
        let script = |file: PathBuf, text: String| {
            std::fs::write(&file, text).expect("write a script");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755))
                .expect("make it executable");
            file
        };
        let at = |name: &str| root.join(name).display().to_string();

        let executable = script(root.join("bin/gpterminal"), program.to_owned());
        let chsh = script(
            root.join("old/chsh"),
            format!(
                "#!/bin/sh\necho \"chsh $*\" >> {log}\n[ \"$1\" = -s ] && printf '%s' \"$2\" > {account}\n",
                log = at("log"),
                account = at("login-shell"),
            ),
        );
        // Asked for, it gives the access the real one would: the tests
        // take it away with the permission bits.
        let sudo = script(
            root.join("old/sudo"),
            format!(
                "#!/bin/sh\necho \"sudo $*\" >> {log}\nchmod u+w {bin} {shells}\nexec \"$@\"\n",
                log = at("log"),
                bin = at("bin"),
                shells = at("etc/shells"),
            ),
        );
        // The shell the account has: asked what it exports, it answers
        // between the markers, after the noise a startup file makes.
        let zsh = script(
            root.join("old/zsh"),
            format!(
                "#!/bin/sh\necho 'last login: yesterday'\necho gptsh:environment:begins\n\
                 echo \"HOME=$HOME\"\necho 'PATH=/opt/tools/bin:/usr/bin:/bin'\necho 'EDITOR=vi'\n\
                 echo 'GITHUB_TOKEN={TOKEN}'\necho 'TERM_PROGRAM=test'\n\
                 echo gptsh:environment:ends\necho gptsh:aliases:begin\n\
                 echo \"alias ll='ls -l'\"\necho \"alias -g G='| grep'\"\n\
                 echo gptsh:aliases:end\n"
            ),
        );
        std::fs::write(root.join("etc/shells"), SHELLS).expect("the list of shells");
        std::fs::write(root.join("login-shell"), zsh.display().to_string())
            .expect("the account's shell");

        let account = root.join("login-shell");
        let env = MapEnv::new()
            .with("HOME", root.display().to_string())
            .with("TERM", "xterm");
        let system = System {
            executable,
            paths: Paths::at(root.join("state")),
            env: Arc::new(env),
            shells_file: root.join("etc/shells"),
            chsh,
            sudo,
            login_shell: Box::new(move || {
                std::fs::read_to_string(&account).ok().map(PathBuf::from)
            }),
            // Nobody presses Ctrl-C.
            stop: Box::new(|| Box::pin(std::future::pending())),
        };
        Machine {
            _dir: dir,
            root,
            system,
        }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.at(name)).unwrap_or_default()
    }

    fn login_shell(&self) -> PathBuf {
        PathBuf::from(self.read("login-shell"))
    }

    /// What the stand-ins were asked to do, one line each.
    fn log(&self) -> Vec<String> {
        self.read("log").lines().map(str::to_owned).collect()
    }

    fn link(&self) -> PathBuf {
        self.at("bin/gptsh")
    }

    /// Runs `action` at a terminal where `keys` are pressed; returns its
    /// result and what it wrote to standard error and standard output.
    fn at_a_terminal(
        &self,
        keys: &[char],
        action: impl FnOnce(&System, &gpterminal_ui::Term) -> Result<u8, InstallError>,
    ) -> (Result<u8, InstallError>, String, String) {
        let terminal = Caps::new(ColorLevel::None, true, Some(200), true);
        let pipe = Caps::new(ColorLevel::None, true, None, false);
        let capture = Capture::with_keys(
            pipe,
            terminal,
            keys.iter().map(|key| KeyEvent::from(KeyCode::Char(*key))),
        );
        let result = action(&self.system, capture.term());
        (result, plain(&capture.err()), capture.out())
    }

    fn install(&self, keys: &[char]) -> (Result<u8, InstallError>, String) {
        let _alone = ONE_INSTALL.lock().unwrap_or_else(PoisonError::into_inner);
        let (result, said, _) = self.at_a_terminal(keys, install);
        (result, said)
    }

    fn uninstall(&self, keys: &[char]) -> (Result<u8, InstallError>, String) {
        let (result, said, _) = self.at_a_terminal(keys, uninstall);
        (result, said)
    }

    /// Nothing an install changes has changed.
    fn assert_untouched(&self) {
        assert!(self.link().symlink_metadata().is_err(), "a link was made");
        assert_eq!(self.read("etc/shells"), SHELLS);
        assert_eq!(self.login_shell(), self.at("old/zsh"));
        assert_eq!(self.log(), Vec::<String>::new());
        let state: Vec<_> = std::fs::read_dir(self.at("state"))
            .expect("the state directory")
            .flatten()
            .flat_map(|entry| std::fs::read_dir(entry.path()).into_iter().flatten())
            .flatten()
            .map(|entry| entry.path())
            .collect();
        assert_eq!(state, Vec::<PathBuf>::new(), "state was written");
    }
}

/// Text without the styling a terminal gets.
fn plain(styled: &str) -> String {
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

fn mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("set the mode");
}

#[test]
fn install_links_lists_records_and_changes_the_login_shell_and_uninstall_undoes_it() {
    let machine = Machine::new();
    let link = machine.link();
    let zsh = machine.at("old/zsh");

    let (result, said) = machine.install(&['y']);
    assert_eq!(result.expect("an install"), 0, "{said}");

    // The plan was shown as the commands that then ran, before the question.
    let plan = [
        format!(
            "$ ln -sf {} {}",
            machine.at("bin/gpterminal").display(),
            link.display()
        ),
        format!(
            "$ sh -c 'echo {} >> {}'",
            link.display(),
            machine.at("etc/shells").display()
        ),
        format!(
            "$ {} -s {}",
            machine.at("old/chsh").display(),
            link.display()
        ),
    ];
    let question = said
        .find("Make gptsh your login shell?")
        .expect("the question");
    for command in &plan {
        let shown = said.find(command.as_str());
        assert!(shown.is_some_and(|at| at < question), "{command}\n{said}");
        assert_eq!(
            said.matches(command.as_str()).count(),
            2,
            "{command}\n{said}"
        );
    }

    assert_eq!(
        std::fs::read_link(&link).expect("the link"),
        machine.at("bin/gpterminal")
    );
    assert_eq!(
        machine.read("etc/shells"),
        format!("{SHELLS}{}\n", link.display())
    );
    assert_eq!(machine.login_shell(), link);
    assert_eq!(machine.log(), [format!("chsh -s {}", link.display())]);

    // The record names the shell a failed login hands over to.
    let record: serde_json::Value =
        serde_json::from_str(&machine.read("state/shell/state.json")).expect("the record");
    assert_eq!(
        record,
        serde_json::json!({
            "previous_shell": zsh.display().to_string(),
            "link": link.display().to_string(),
            "created_link": true,
            "added_to_shells": true,
        })
    );

    // The starters come from what the old shell exported and aliased.
    let profile = machine.read("state/shell/profile");
    let exports: Vec<&str> = profile
        .lines()
        .filter(|line| line.starts_with("export "))
        .collect();
    assert_eq!(
        exports,
        [
            "export PATH=/opt/tools/bin:/usr/bin:/bin",
            "export EDITOR=vi"
        ]
    );
    assert!(!profile.contains(TOKEN), "{profile}");
    assert!(profile.contains("# export GITHUB_TOKEN=\n"), "{profile}");
    let rc = machine.read("state/shell/rc");
    assert!(rc.contains("alias ll='ls -l'\n"), "{rc}");
    assert!(!rc.contains("grep"), "{rc}");
    assert!(said.contains("GITHUB_TOKEN"), "{said}");

    // How to undo it, and how to get back in from elsewhere.
    assert!(said.contains("gpterminal shell uninstall"), "{said}");
    assert!(
        said.contains(&format!("chsh -s {}", zsh.display())),
        "{said}"
    );
    // The check's own link is gone.
    let left: Vec<_> = std::fs::read_dir(machine.at("state/shell"))
        .expect("the shell's state")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("check"))
        .collect();
    assert_eq!(left, Vec::<String>::new());

    // A second install has nothing to do.
    let (again, said_again) = machine.install(&[]);
    assert_eq!(again.expect("a second install"), 0);
    assert!(
        said_again.contains("already the login shell"),
        "{said_again}"
    );
    assert_eq!(machine.log().len(), 1);

    let (result, said) = machine.uninstall(&['y']);
    assert_eq!(result.expect("an uninstall"), 0, "{said}");
    assert_eq!(machine.login_shell(), zsh);
    assert_eq!(machine.read("etc/shells"), SHELLS);
    assert!(link.symlink_metadata().is_err(), "the link is still there");
    assert!(!machine.at("state/shell/state.json").exists());
    assert_eq!(
        machine.log(),
        [
            format!("chsh -s {}", link.display()),
            format!("chsh -s {}", zsh.display())
        ]
    );
    // The user's files stay.
    assert_eq!(machine.read("state/shell/profile"), profile);
    assert_eq!(machine.read("state/shell/rc"), rc);
}

#[test]
fn declining_changes_nothing_and_runs_nothing() {
    for keys in [&['n'][..], &[], &['x']] {
        let machine = Machine::new();
        let (result, said) = machine.install(keys);
        assert_eq!(result.expect("a declined install"), 1, "{said}");
        assert!(said.contains("nothing was changed"), "{said}");
        // The check, which runs the user's startup files, comes after the
        // yes: it never set up its probe.
        assert!(said.contains("first gptsh is started once"), "{said}");
        assert!(!machine.at("state/shell").exists(), "the check ran");
        machine.assert_untouched();
    }
}

#[test]
fn a_shell_that_does_not_reach_its_prompt_is_not_installed() {
    let machine = Machine::with_program(DIES_AT_LOGIN);
    let (result, said) = machine.install(&['y']);
    let error = result.expect_err("an install that must not happen");
    assert!(
        matches!(&error, InstallError::DoesNotStart { reason }
            if reason.contains("ended with status 3 before its prompt")
                && reason.contains("cannot read the profile")),
        "{error}"
    );
    // It was checked after the yes, and before the first step.
    assert!(said.contains("Make gptsh your login shell?"), "{said}");
    assert_eq!(said.matches("$ ln").count(), 1, "a step ran: {said}");
    machine.assert_untouched();
}

#[test]
fn a_shell_that_does_not_run_a_command_is_not_installed() {
    let machine = Machine::with_program(RUNS_NOTHING);
    let (result, _) = machine.install(&['y']);
    let error = result.expect_err("an install that must not happen");
    assert!(
        matches!(&error, InstallError::DoesNotStart { reason }
            if reason.contains("`gptsh -c 'echo ok'`") && reason.contains("not a shell")),
        "{error}"
    );
    machine.assert_untouched();
}

#[test]
fn what_was_there_before_the_install_is_neither_redone_nor_undone() {
    let machine = Machine::new();
    let link = machine.link();
    std::os::unix::fs::symlink(machine.at("bin/gpterminal"), &link).expect("a link");
    let listed = format!("{SHELLS}{}\n", link.display());
    std::fs::write(machine.at("etc/shells"), &listed).expect("the list of shells");

    let (result, said) = machine.install(&['y']);
    assert_eq!(result.expect("an install"), 0, "{said}");
    assert!(!said.contains("$ ln "), "{said}");
    assert!(!said.contains(">>"), "{said}");
    assert_eq!(machine.login_shell(), link);

    let (result, said) = machine.uninstall(&['y']);
    assert_eq!(result.expect("an uninstall"), 0, "{said}");
    assert_eq!(machine.login_shell(), machine.at("old/zsh"));
    assert!(link.is_symlink(), "a link the install did not make is gone");
    assert_eq!(machine.read("etc/shells"), listed);
}

#[test]
fn sudo_is_asked_where_this_account_may_not_write() {
    let machine = Machine::new();
    mode(&machine.at("bin"), 0o555);
    mode(&machine.at("etc/shells"), 0o444);
    let (link, sudo) = (machine.link(), machine.at("old/sudo"));

    let (result, said) = machine.install(&['y']);
    assert_eq!(result.expect("an install"), 0, "{said}");
    assert!(
        said.contains(&format!("$ {} ln -sf ", sudo.display())),
        "{said}"
    );
    assert!(
        said.contains(&format!("$ {} sh -c 'echo ", sudo.display())),
        "{said}"
    );
    // The login shell is the account's own to change.
    assert!(
        said.contains(&format!("$ {} -s ", machine.at("old/chsh").display())),
        "{said}"
    );
    let log = machine.log();
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(log[0].starts_with("sudo ln -sf "), "{log:?}");
    assert!(log[1].starts_with("sudo sh -c echo "), "{log:?}");
    assert_eq!(machine.login_shell(), link);

    mode(&machine.at("bin"), 0o555);
    mode(&machine.at("etc/shells"), 0o444);
    let (result, said) = machine.uninstall(&['y']);
    assert_eq!(result.expect("an uninstall"), 0, "{said}");
    let log = machine.log();
    assert!(log[4].starts_with("sudo sh -c grep -vxF "), "{log:?}");
    assert!(log[5].starts_with("sudo rm "), "{log:?}");
    assert_eq!(machine.read("etc/shells"), SHELLS);
    assert!(link.symlink_metadata().is_err());
}

#[test]
fn a_list_that_does_not_end_its_last_line_still_gets_the_shell_on_a_line_of_its_own() {
    let machine = Machine::new();
    std::fs::write(machine.at("etc/shells"), "/bin/sh\n/bin/zsh").expect("the list of shells");
    let (result, said) = machine.install(&['y']);
    assert_eq!(result.expect("an install"), 0, "{said}");
    assert_eq!(
        machine.read("etc/shells"),
        format!("/bin/sh\n/bin/zsh\n{}\n", machine.link().display())
    );
}

#[test]
fn a_file_where_the_link_belongs_stops_the_install() {
    let machine = Machine::new();
    std::fs::write(machine.link(), "something else").expect("a file");
    let (result, said) = machine.install(&['y']);
    assert!(
        matches!(result, Err(InstallError::LinkTaken(link)) if link == machine.link()),
        "{said}"
    );
    assert_eq!(machine.read("etc/shells"), SHELLS);
    assert_eq!(machine.log(), Vec::<String>::new());
}

#[test]
fn a_failing_step_stops_the_install_and_says_how_to_go_back() {
    let machine = Machine::new();
    std::fs::write(machine.at("old/chsh"), "#!/bin/sh\nexit 1\n").expect("a chsh that refuses");

    let (result, said) = machine.install(&['y']);
    let error = result.expect_err("a failed install");
    assert!(
        matches!(&error, InstallError::StepFailed { status: 1, next, .. }
            if next.contains("gpterminal shell uninstall")),
        "{error}\n{said}"
    );
    // The login shell is unchanged, and what was done is on record for the
    // uninstall to undo.
    assert_eq!(machine.login_shell(), machine.at("old/zsh"));
    assert!(machine.at("state/shell/state.json").exists());

    let (result, said) = machine.uninstall(&['y']);
    assert_eq!(result.expect("an uninstall"), 0, "{said}");
    assert!(!said.contains("chsh"), "{said}");
    assert_eq!(machine.read("etc/shells"), SHELLS);
    assert!(machine.link().symlink_metadata().is_err());
}

#[test]
fn uninstall_needs_the_record_of_an_install() {
    let machine = Machine::new();
    let (result, _) = machine.uninstall(&['y']);
    assert!(matches!(result, Err(InstallError::NotInstalled(_))));
    machine.assert_untouched();
}

#[test]
fn uninstall_asks_first_and_declining_changes_nothing() {
    let machine = Machine::new();
    let (result, said) = machine.install(&['y']);
    assert_eq!(result.expect("an install"), 0, "{said}");

    let (result, said) = machine.uninstall(&[]);
    assert_eq!(result.expect("a declined uninstall"), 1, "{said}");
    assert!(said.contains("Undo the install of gptsh?"), "{said}");
    assert_eq!(machine.login_shell(), machine.link());
    assert!(machine.at("state/shell/state.json").exists());
}

#[test]
fn uninstall_does_not_change_to_a_shell_that_is_gone() {
    let machine = Machine::new();
    let (result, said) = machine.install(&['y']);
    assert_eq!(result.expect("an install"), 0, "{said}");
    std::fs::remove_file(machine.at("old/zsh")).expect("remove the old shell");

    let (result, _) = machine.uninstall(&['y']);
    assert!(
        matches!(result, Err(InstallError::PreviousShellGone(shell)) if shell == machine.at("old/zsh"))
    );
    assert_eq!(machine.login_shell(), machine.link());
}

#[test]
fn status_reports_the_login_shell_the_link_and_the_files() {
    let machine = Machine::new();
    let (result, _, before) = machine.at_a_terminal(&[], status);
    assert_eq!(result.expect("a status"), 0);
    assert!(
        before.contains(&format!(
            "login shell     {}\n",
            machine.at("old/zsh").display()
        )),
        "{before}"
    );
    assert!(before.contains("(not there)"), "{before}");
    assert!(
        before.contains(&format!(
            "listed          no, not in {}\n",
            machine.at("etc/shells").display()
        )),
        "{before}"
    );
    assert!(before.contains("replaced shell  none recorded"), "{before}");

    let (result, said) = machine.install(&['y']);
    assert_eq!(result.expect("an install"), 0, "{said}");
    let (result, _, after) = machine.at_a_terminal(&[], status);
    assert_eq!(result.expect("a status"), 0);
    let link = machine.link();
    for line in [
        format!("login shell     {} (gptsh)", link.display()),
        format!(
            "link            {} -> {}",
            link.display(),
            machine.at("bin/gpterminal").display()
        ),
        format!(
            "listed          yes, in {}",
            machine.at("etc/shells").display()
        ),
        format!("replaced shell  {}", machine.at("old/zsh").display()),
        format!(
            "profile         {}",
            machine.at("state/shell/profile").display()
        ),
        format!("version         gptsh {}", env!("CARGO_PKG_VERSION")),
    ] {
        assert!(after.contains(&line), "{line}\n{after}");
    }
}

#[test]
fn the_login_shell_is_the_last_field_of_the_accounts_line() {
    let accounts =
        "root:x:0:0:root:/root:/bin/bash\nsam:x:1000:1000:Sam,,,:/home/sam:/usr/bin/zsh\n";
    assert_eq!(
        super::unix::shell_in_passwd(accounts, "sam").as_deref(),
        Some("/usr/bin/zsh")
    );
    assert_eq!(super::unix::shell_in_passwd(accounts, "sa"), None);
}

#[test]
fn an_account_on_the_gptsh_of_another_install_keeps_the_shell_it_had_before() {
    let machine = Machine::new();
    let zsh = machine.at("old/zsh");
    // An earlier install from another place: its link is the login shell.
    let earlier = machine.at("old/gptsh");
    std::os::unix::fs::symlink(machine.at("bin/gpterminal"), &earlier).expect("a link");
    std::fs::write(machine.at("login-shell"), earlier.display().to_string())
        .expect("the account's shell");

    // Handing a failed login over to that gptsh could only come back here.
    let (result, said) = machine.install(&['y']);
    assert!(
        matches!(&result, Err(InstallError::NoShellToReturnTo(shell)) if *shell == earlier),
        "{said}"
    );
    assert_eq!(machine.log(), Vec::<String>::new());
    assert!(machine.link().symlink_metadata().is_err());

    // With the earlier install's record, the shell before it is kept.
    std::fs::create_dir_all(machine.at("state/shell")).expect("the shell's state");
    let earlier_record = serde_json::json!({
        "previous_shell": zsh.display().to_string(),
        "link": earlier.display().to_string(),
        "created_link": true,
        "added_to_shells": true,
    });
    std::fs::write(
        machine.at("state/shell/state.json"),
        earlier_record.to_string(),
    )
    .expect("the earlier record");
    let (result, said) = machine.install(&['y']);
    assert_eq!(result.expect("an install"), 0, "{said}");
    assert_eq!(machine.login_shell(), machine.link());
    let record: serde_json::Value =
        serde_json::from_str(&machine.read("state/shell/state.json")).expect("the record");
    assert_eq!(record["previous_shell"], zsh.display().to_string());
    assert!(
        said.contains(&format!("from another terminal: chsh -s {}", zsh.display())),
        "{said}"
    );
}

#[test]
fn the_program_is_named_where_the_search_path_finds_it() {
    let dir = tempfile::tempdir().expect("a directory");
    let root = std::fs::canonicalize(dir.path()).expect("the directory");
    // A package manager's link to a file in a directory an upgrade removes.
    let versioned = root.join("Cellar/gpterminal/4.0.0/bin");
    let bin = root.join("bin");
    let elsewhere = root.join("elsewhere");
    for made in [&versioned, &bin, &elsewhere] {
        std::fs::create_dir_all(made).expect("a directory");
    }
    let file = versioned.join("gpterminal");
    std::fs::write(&file, "the program").expect("the program");
    std::os::unix::fs::symlink(&file, bin.join("gpterminal")).expect("the link");
    std::fs::write(elsewhere.join("gpterminal"), "another program").expect("another");

    let search = format!("relative:{}:{}", elsewhere.display(), bin.display());
    let env = MapEnv::new().with("PATH", search);
    assert_eq!(super::as_found(&env, &file), bin.join("gpterminal"));
    assert_eq!(
        super::as_found(&env, &bin.join("gpterminal")),
        bin.join("gpterminal")
    );

    // Not on the search path, it is the file itself.
    let env = MapEnv::new().with("PATH", elsewhere.display().to_string());
    assert_eq!(super::as_found(&env, &bin.join("gpterminal")), file);
}

/// The record an install left, as JSON.
fn record(machine: &Machine) -> serde_json::Value {
    serde_json::from_str(&machine.read("state/shell/state.json")).expect("the record")
}

#[test]
fn a_reinstall_in_the_same_place_keeps_what_the_first_install_did_to_undo() {
    let machine = Machine::new();
    let link = machine.link();
    let (result, said) = machine.install(&['y']);
    assert_eq!(result.expect("an install"), 0, "{said}");
    // The user goes back by hand, then installs again: the link and the
    // list's line are there already, and still the first install's.
    std::fs::write(
        machine.at("login-shell"),
        machine.at("old/zsh").display().to_string(),
    )
    .expect("the account's shell");
    let (result, said) = machine.install(&['y']);
    assert_eq!(result.expect("a second install"), 0, "{said}");
    assert!(!said.contains("$ ln "), "{said}");
    assert_eq!(record(&machine)["created_link"], true);
    assert_eq!(record(&machine)["added_to_shells"], true);

    let (result, said) = machine.uninstall(&['y']);
    assert_eq!(result.expect("an uninstall"), 0, "{said}");
    assert!(link.symlink_metadata().is_err(), "the link is still there");
    assert_eq!(machine.read("etc/shells"), SHELLS);
}

#[test]
fn a_reinstall_from_another_place_takes_over_what_the_earlier_one_left() {
    let machine = Machine::new();
    let zsh = machine.at("old/zsh");
    // An earlier install from another place: its link is the login shell
    // and on the list.
    let earlier = machine.at("old/gptsh");
    std::os::unix::fs::symlink(machine.at("bin/gpterminal"), &earlier).expect("a link");
    std::fs::write(
        machine.at("etc/shells"),
        format!("{SHELLS}{}\n", earlier.display()),
    )
    .expect("the list of shells");
    std::fs::write(machine.at("login-shell"), earlier.display().to_string())
        .expect("the account's shell");
    std::fs::create_dir_all(machine.at("state/shell")).expect("the shell's state");
    let earlier_record = serde_json::json!({
        "previous_shell": zsh.display().to_string(),
        "link": earlier.display().to_string(),
        "created_link": true,
        "added_to_shells": true,
    });
    std::fs::write(
        machine.at("state/shell/state.json"),
        earlier_record.to_string(),
    )
    .expect("the earlier record");

    let (result, said) = machine.install(&['y']);
    assert_eq!(result.expect("an install"), 0, "{said}");
    assert_eq!(
        record(&machine),
        serde_json::json!({
            "previous_shell": zsh.display().to_string(),
            "link": machine.link().display().to_string(),
            "created_link": true,
            "added_to_shells": true,
            "earlier": [{
                "link": earlier.display().to_string(),
                "created_link": true,
                "added_to_shells": true,
            }],
        })
    );

    let (result, said) = machine.uninstall(&['y']);
    assert_eq!(result.expect("an uninstall"), 0, "{said}");
    assert_eq!(machine.login_shell(), zsh);
    assert_eq!(machine.read("etc/shells"), SHELLS);
    assert!(
        earlier.symlink_metadata().is_err(),
        "the earlier link stays"
    );
    assert!(machine.link().symlink_metadata().is_err());
}

#[test]
fn a_login_shell_that_is_not_there_is_not_one_to_fall_back_to() {
    let machine = Machine::new();
    let gone = machine.at("old/gone-zsh");
    std::fs::write(machine.at("login-shell"), gone.display().to_string())
        .expect("the account's shell");
    let (result, said) = machine.install(&['y']);
    assert!(
        matches!(&result, Err(InstallError::LoginShellGone(shell)) if *shell == gone),
        "{said}"
    );
    assert_eq!(machine.log(), Vec::<String>::new());
    assert!(machine.link().symlink_metadata().is_err());

    // Nor is a shell an earlier install recorded and that is gone since.
    let earlier = machine.at("old/gptsh");
    std::os::unix::fs::symlink(machine.at("bin/gpterminal"), &earlier).expect("a link");
    std::fs::write(machine.at("login-shell"), earlier.display().to_string())
        .expect("the account's shell");
    std::fs::create_dir_all(machine.at("state/shell")).expect("the shell's state");
    let earlier_record = serde_json::json!({
        "previous_shell": gone.display().to_string(),
        "link": earlier.display().to_string(),
    });
    std::fs::write(
        machine.at("state/shell/state.json"),
        earlier_record.to_string(),
    )
    .expect("the earlier record");
    let (result, said) = machine.install(&['y']);
    assert!(
        matches!(&result, Err(InstallError::PreviousShellGone(shell)) if *shell == gone),
        "{said}"
    );
    assert_eq!(machine.log(), Vec::<String>::new());
}

/// A `sudo` that refuses, as one does after three wrong passwords.
fn refusing_sudo(machine: &Machine) {
    std::fs::write(machine.at("old/sudo"), "#!/bin/sh\nexit 1\n").expect("a sudo that refuses");
}

#[test]
fn a_step_that_fails_before_anything_changed_says_so_and_not_to_uninstall() {
    // The link cannot be made.
    let machine = Machine::new();
    refusing_sudo(&machine);
    mode(&machine.at("bin"), 0o555);
    let (result, said) = machine.install(&['y']);
    let error = result.expect_err("a failed install");
    assert!(
        matches!(&error, InstallError::StepFailed { next, .. }
            if next.contains("nothing was changed") && next.contains("gpterminal shell install")),
        "{error}\n{said}"
    );
    assert!(!machine.at("state/shell/state.json").exists());
    mode(&machine.at("bin"), 0o755);

    // The link was there already and the list cannot be changed: no
    // record says so either, so `uninstall` is no way back.
    let machine = Machine::new();
    std::os::unix::fs::symlink(machine.at("bin/gpterminal"), machine.link()).expect("a link");
    refusing_sudo(&machine);
    mode(&machine.at("etc/shells"), 0o444);
    let (result, said) = machine.install(&['y']);
    let error = result.expect_err("a failed install");
    assert!(
        matches!(&error, InstallError::StepFailed { next, .. }
            if next.contains("nothing was changed") && !next.contains("uninstall")),
        "{error}\n{said}"
    );
    assert!(!machine.at("state/shell/state.json").exists());
    mode(&machine.at("etc/shells"), 0o644);
}

#[test]
fn status_shows_everything_when_the_record_cannot_be_read() {
    for (state, reason) in [
        (r#"{"link": 3}"#, "`previous_shell` is missing"),
        (
            r#"{"previous_shell": 5, "link": "/x"}"#,
            "`previous_shell` is not a path",
        ),
        (
            r#"{"previous_shell": "/bin/zsh", "link": "/x", "created_link": "yes"}"#,
            "`created_link` is not true or false",
        ),
        ("{", "EOF while parsing"),
    ] {
        let machine = Machine::new();
        std::fs::create_dir_all(machine.at("state/shell")).expect("the shell's state");
        std::fs::write(machine.at("state/shell/state.json"), state).expect("a bad record");
        let (result, said, report) = machine.at_a_terminal(&[], status);
        assert_eq!(result.expect("a status"), 1, "{said}");
        assert!(report.contains("replaced shell  not known: "), "{report}");
        assert!(report.contains(reason), "{reason}\n{report}");
        for row in [
            "login shell ",
            "link ",
            "listed ",
            "profile ",
            "rc ",
            "history ",
            "version ",
        ] {
            assert!(report.contains(row), "{row}\n{report}");
        }
    }
}

#[test]
fn a_shell_that_cannot_be_asked_gives_the_profile_nothing_of_this_session() {
    let mut machine = Machine::new();
    // A shell this install does not know how to ask, in a session with a
    // virtualenv active.
    machine.system.env = Arc::new(
        MapEnv::new()
            .with("HOME", machine.root.display().to_string())
            .with("TERM", "xterm")
            .with("VIRTUAL_ENV", "/work/.venv")
            .with("PATH", "/work/.venv/bin:/usr/bin:/bin"),
    );
    let ksh = machine.at("old/ksh");
    std::fs::copy(machine.at("old/zsh"), &ksh).expect("another shell");
    std::fs::write(machine.at("login-shell"), ksh.display().to_string())
        .expect("the account's shell");
    let (result, said) = machine.install(&['y']);
    assert_eq!(result.expect("an install"), 0, "{said}");
    let profile = machine.read("state/shell/profile");
    assert!(!profile.contains("export "), "{profile}");
    assert!(!profile.contains(".venv"), "{profile}");
    assert!(
        profile.contains(&format!("empty: {} could not be asked", ksh.display())),
        "{profile}"
    );
    assert!(said.contains("could not be asked"), "{said}");
}

#[test]
fn ctrl_c_while_the_old_shell_is_asked_stops_it_and_writes_no_starter() {
    use std::io::BufRead as _;

    let mut machine = Machine::new();
    // The old shell says it has started and then takes its time, as slow
    // startup files would. It holds the pipe it said so on open until it
    // ends.
    let fifo = machine.at("started");
    let made = Program::new("mkfifo")
        .arg(&fifo)
        .output_blocking()
        .expect("mkfifo runs");
    assert!(made.success(), "{}", made.stderr_text());
    std::fs::write(
        machine.at("old/zsh"),
        format!(
            "#!/bin/sh\nexec 3> {}\necho started >&3\nexec sleep 30\n",
            fifo.display()
        ),
    )
    .expect("the old shell");
    let (said, started) = tokio::sync::watch::channel(false);
    let (ended, pipe_closed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let read = (|| {
            let mut pipe = std::io::BufReader::new(std::fs::File::open(&fifo)?);
            pipe.read_line(&mut String::new())?;
            let _ = said.send(true);
            // The end comes once no process holds the pipe open any more.
            std::io::copy(&mut pipe, &mut std::io::sink())
        })();
        let _ = ended.send(read);
    });
    // Ctrl-C comes once the old shell has started: the start-up checks
    // before it wait for a stop too, and see none.
    machine.system.stop = Box::new(move || {
        let mut started = started.clone();
        Box::pin(async move {
            let _ = started.wait_for(|started| *started).await;
            Ok(Termination::Interrupt)
        })
    });

    let (result, said) = machine.install(&['y']);
    let error = result.expect_err("the install was stopped");
    assert!(
        matches!(
            &error,
            InstallError::StoppedImporting { termination: Termination::Interrupt, previous }
                if *previous == machine.at("old/zsh")
        ),
        "{error:?}\n{said}"
    );
    assert_eq!(error.exit_code(), 130);
    assert_eq!(
        error.hint().as_deref(),
        Some("to go back, run `gpterminal shell uninstall`; an install after it writes them")
    );
    // The login shell had been changed; the starters were not written.
    assert_eq!(machine.login_shell(), machine.link());
    assert!(!machine.at("state/shell/profile").exists());
    assert!(!machine.at("state/shell/rc").exists());
    // And the old shell was not left to run: its pipe closes long before
    // its own `sleep` would have ended.
    pipe_closed
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the old shell was stopped")
        .expect("the pipe was read to its end");
}
