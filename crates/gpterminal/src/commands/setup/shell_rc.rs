//! Where a shell loads the integration from: the line that does it, the
//! startup file the line belongs in, and whether a file already has it.
//!
//! `setup` offers to add the line and `doctor` reports whether it is there.
//! 3.x got four things wrong here: it took a commented-out line for an
//! installed one, looked only at `~/.zshrc` and `~/.bashrc` whatever
//! `ZDOTDIR` and `XDG_CONFIG_HOME` said, wrote bash's line where macOS
//! login shells never read it, and offered `eval "$(gpterminal init sh)"`
//! for shells `init` has no script for. A line it wrote to `~/.bashrc` on
//! macOS counts here only when bash is led to that file.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use gpterminal_core::fsutil::{self, Access};
use gpterminal_core::{Env, Paths};

use crate::cli::init::ShellKind;

/// What `init` prints; an active line of a startup file names it.
const INIT_COMMAND: &str = "gpterminal init";

/// The comment written above the line, so that it can be recognised later.
const MARKER: &str = "# GPTerminal shell integration";

/// What a bash login shell reads, in its order: the first that exists.
const BASH_LOGIN_FILES: [&str; 3] = [".bash_profile", ".bash_login", ".profile"];
const BASHRC: &str = ".bashrc";

/// How things stand between a shell and the integration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::commands) enum Integration {
    /// `gptsh` defines the aliases itself in every interactive session.
    BuiltIn,
    /// A shell `init` has no script for, or one that could not be named.
    Unsupported,
    Loadable(Startup),
}

/// A shell `init` supports and its startup files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::commands) struct Startup {
    pub shell: ShellKind,
    /// The startup file that already has an active line.
    pub loaded_by: Option<PathBuf>,
    /// The file the line belongs in. `None` where only the shell knows:
    /// PowerShell on Windows keeps its profile under the Documents folder,
    /// which can be anywhere.
    pub file: Option<PathBuf>,
}

/// The shell `init` knows `name` as. `name` is what
/// `gpterminal_core::system::user_shell` reports.
fn kind_of(name: &str) -> Option<ShellKind> {
    match name {
        "bash" => Some(ShellKind::Bash),
        "zsh" => Some(ShellKind::Zsh),
        "fish" => Some(ShellKind::Fish),
        "pwsh" | "powershell" => Some(ShellKind::PowerShell),
        _ => None,
    }
}

/// The name `init` takes for `shell`.
pub(in crate::commands) fn name_of(shell: ShellKind) -> &'static str {
    match shell {
        ShellKind::Bash => "bash",
        ShellKind::Zsh => "zsh",
        ShellKind::Fish => "fish",
        ShellKind::PowerShell => "powershell",
    }
}

/// The line that loads the integration when the shell starts.
pub(in crate::commands) fn line(shell: ShellKind) -> &'static str {
    match shell {
        ShellKind::Bash => r#"eval "$(gpterminal init bash)""#,
        ShellKind::Zsh => r#"eval "$(gpterminal init zsh)""#,
        ShellKind::Fish => "gpterminal init fish | source",
        ShellKind::PowerShell => "gpterminal init powershell | Out-String | Invoke-Expression",
    }
}

/// A startup file as a person writes it: `~/.zshrc` when it is under the
/// home directory, which keeps a question that names it on one line.
pub(in crate::commands) fn shown(file: &Path, paths: &Paths) -> String {
    match paths
        .home_dir()
        .and_then(|home| file.strip_prefix(home).ok())
    {
        Some(below_home) => Path::new("~").join(below_home).display().to_string(),
        None => file.display().to_string(),
    }
}

pub(in crate::commands) fn inspect(shell: &str, paths: &Paths, env: &dyn Env) -> Integration {
    if shell == "gptsh" {
        return Integration::BuiltIn;
    }
    let Some(kind) = kind_of(shell) else {
        return Integration::Unsupported;
    };
    let macos = cfg!(target_os = "macos");
    let files = match paths.home_dir() {
        Some(home) => startup_files(kind, home, env, macos, cfg!(windows)),
        None => Vec::new(),
    };
    Integration::Loadable(Startup {
        shell: kind,
        loaded_by: loaded_by(kind, &files, macos),
        file: file_for_the_line(kind, &files, macos),
    })
}

/// The startup file with an active line that the shell reads when it
/// starts.
fn loaded_by(shell: ShellKind, files: &[PathBuf], macos: bool) -> Option<PathBuf> {
    let read = match shell {
        ShellKind::Bash => read_by_bash(files, macos),
        _ => files.iter().collect(),
    };
    files
        .iter()
        .find(|file| read.contains(file) && loads_integration(file))
        .cloned()
}

/// Which of its startup files bash gets to. It reads one login file, the
/// first of three that exists, and whatever a file it reads names in turn:
/// `. ~/.bashrc` in a `~/.profile` is how a login shell comes to read
/// `~/.bashrc`. On macOS a terminal window starts a login shell and that is
/// all there is. Elsewhere it starts a shell that reads `~/.bashrc` itself.
fn read_by_bash(files: &[PathBuf], macos: bool) -> Vec<&PathBuf> {
    let named = |file: &PathBuf, name: &str| file.file_name() == Some(OsStr::new(name));
    let login_file_in_use = BASH_LOGIN_FILES.iter().find_map(|name| {
        files
            .iter()
            .find(|file| named(file, name) && file.is_file())
    });
    let mut read: Vec<&PathBuf> = login_file_in_use.into_iter().collect();
    if !macos {
        read.extend(files.iter().filter(|file| named(file, BASHRC)));
    }
    while let Some(led_to) = files
        .iter()
        .find(|file| !read.contains(file) && read.iter().any(|reader| names(reader, file)))
    {
        read.push(led_to);
    }
    read
}

/// Whether an active line of `reader` names `file`, as `. ~/.bashrc` and
/// `[ -r "$HOME/.bashrc" ] && source "$HOME/.bashrc"` do. A longer name
/// that contains it, `~/.bashrc.local`, is another file.
fn names(reader: &Path, file: &Path) -> bool {
    let Some(name) = file.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    let in_a_name = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '-');
    active_lines(reader).iter().any(|line| {
        line.match_indices(name).any(|(at, _)| {
            !line[..at].ends_with(in_a_name) && !line[at + name.len()..].starts_with(in_a_name)
        })
    })
}

/// Which of the startup files a new line goes into: the first, except for
/// bash on macOS. There bash reads the first of its login files that exists
/// and no other, so a new `~/.bash_profile` must not be put in front of a
/// `~/.profile` in use; and `~/.bashrc` is no choice, since nothing reads it
/// unless a login file says so.
fn file_for_the_line(shell: ShellKind, files: &[PathBuf], macos: bool) -> Option<PathBuf> {
    if shell == ShellKind::Bash && macos {
        let login = &files[..files.len().min(BASH_LOGIN_FILES.len())];
        return login
            .iter()
            .find(|file| file.is_file())
            .or(login.first())
            .cloned();
    }
    files.first().cloned()
}

/// The files `shell` reads at startup that may hold the line, the one to
/// write to first. For bash on macOS the order is bash's own for a login
/// shell, which is what a terminal window starts there; `~/.bashrc` is
/// looked at last because such a shell reads it only when one of the others
/// sources it.
fn startup_files(
    shell: ShellKind,
    home: &Path,
    env: &dyn Env,
    macos: bool,
    windows: bool,
) -> Vec<PathBuf> {
    let config_home = || {
        env.get("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| home.join(".config"))
    };
    let login_files = || BASH_LOGIN_FILES.iter().map(|name| home.join(name));
    match shell {
        ShellKind::Zsh => {
            let dir = env
                .get("ZDOTDIR")
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute())
                .unwrap_or_else(|| home.to_path_buf());
            vec![dir.join(".zshrc")]
        }
        ShellKind::Bash if macos => login_files().chain([home.join(BASHRC)]).collect(),
        ShellKind::Bash => [home.join(BASHRC)]
            .into_iter()
            .chain(login_files())
            .collect(),
        ShellKind::Fish => vec![config_home().join("fish").join("config.fish")],
        ShellKind::PowerShell if windows => Vec::new(),
        ShellKind::PowerShell => vec![
            config_home()
                .join("powershell")
                .join("Microsoft.PowerShell_profile.ps1"),
        ],
    }
}

/// The lines of `file` that are not comments. A file that cannot be read
/// has none.
fn active_lines(file: &Path) -> Vec<String> {
    let Ok(bytes) = std::fs::read(file) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::trim_start)
        .filter(|line| !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

/// Whether `file` has an active line that runs `gpterminal init`.
fn loads_integration(file: &Path) -> bool {
    active_lines(file)
        .iter()
        .any(|line| line.contains(INIT_COMMAND))
}

/// Adds the line for `shell` to the end of `file`, creating the file and
/// its directory when missing. What the file holds is kept byte for byte,
/// and a file reached through a symbolic link stays linked.
pub(in crate::commands) fn append(file: &Path, shell: ShellKind) -> io::Result<()> {
    let mut contents = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    if !contents.is_empty() {
        if !contents.ends_with(b"\n") {
            contents.push(b'\n');
        }
        contents.push(b'\n');
    }
    contents.extend_from_slice(format!("{MARKER}\n{}\n", line(shell)).as_bytes());
    fsutil::write_atomic(file, &contents, Access::Keep)
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;
    use gpterminal_core::MapEnv;

    use super::*;
    use crate::cli::Cli;

    const ALL: [ShellKind; 4] = [
        ShellKind::Bash,
        ShellKind::Zsh,
        ShellKind::Fish,
        ShellKind::PowerShell,
    ];

    /// A directory that is absolute on every platform, under which the
    /// tests place a home directory without creating anything.
    fn root() -> PathBuf {
        std::env::temp_dir().join("startup-files")
    }

    /// The startup files with `env`, as paths below [`root`].
    fn files(shell: ShellKind, env: &MapEnv, macos: bool, windows: bool) -> Vec<String> {
        startup_files(shell, &root().join("home"), env, macos, windows)
            .iter()
            .map(|file| {
                let below = file.strip_prefix(root()).expect("below the root");
                below.to_string_lossy().replace('\\', "/")
            })
            .collect()
    }

    #[test]
    fn the_lines_are_the_ones_init_documents_and_name_a_shell_it_takes() {
        let help = Cli::command()
            .find_subcommand("init")
            .expect("init")
            .get_after_help()
            .expect("examples")
            .to_string();
        for shell in ALL {
            assert!(help.contains(line(shell)), "{shell:?}: {help}");
            assert!(
                line(shell).contains(&format!("{INIT_COMMAND} {}", name_of(shell))),
                "{shell:?}"
            );
            assert_eq!(kind_of(name_of(shell)), Some(shell));
        }
        assert_eq!(kind_of("pwsh"), Some(ShellKind::PowerShell));
        for other in ["sh", "tcsh", "nu", "unknown", ""] {
            assert_eq!(kind_of(other), None, "{other}");
        }
    }

    #[test]
    fn startup_files_follow_the_shells_own_rules() {
        let plain = MapEnv::new();
        assert_eq!(files(ShellKind::Zsh, &plain, false, false), ["home/.zshrc"]);
        let zdotdir = MapEnv::new().with("ZDOTDIR", root().join("zsh").to_string_lossy());
        assert_eq!(
            files(ShellKind::Zsh, &zdotdir, false, false),
            ["zsh/.zshrc"]
        );
        assert_eq!(
            files(ShellKind::Bash, &plain, false, false)[0],
            "home/.bashrc"
        );
        assert_eq!(
            files(ShellKind::Bash, &plain, true, false),
            [
                "home/.bash_profile",
                "home/.bash_login",
                "home/.profile",
                "home/.bashrc"
            ]
        );
        assert_eq!(
            files(ShellKind::Fish, &plain, false, false),
            ["home/.config/fish/config.fish"]
        );
        let xdg = MapEnv::new().with("XDG_CONFIG_HOME", root().join("config").to_string_lossy());
        assert_eq!(
            files(ShellKind::Fish, &xdg, false, false),
            ["config/fish/config.fish"]
        );
        assert_eq!(
            files(ShellKind::PowerShell, &xdg, false, false),
            ["config/powershell/Microsoft.PowerShell_profile.ps1"]
        );
        assert!(files(ShellKind::PowerShell, &plain, false, true).is_empty());

        // A relative directory in either variable names no place: the
        // shell's default stands.
        let relative = MapEnv::new()
            .with("ZDOTDIR", "zsh")
            .with("XDG_CONFIG_HOME", "config");
        assert_eq!(
            files(ShellKind::Zsh, &relative, false, false),
            ["home/.zshrc"]
        );
        assert_eq!(
            files(ShellKind::Fish, &relative, false, false),
            ["home/.config/fish/config.fish"]
        );
    }

    #[test]
    fn on_macos_the_bash_line_goes_into_the_login_file_in_use() {
        let home = tempfile::tempdir().expect("tempdir");
        let files = startup_files(ShellKind::Bash, home.path(), &MapEnv::new(), true, false);
        let target = || file_for_the_line(ShellKind::Bash, &files, true).expect("a file");

        std::fs::write(home.path().join(".bashrc"), "").expect("write");
        assert_eq!(target(), home.path().join(".bash_profile"));
        // A new `.bash_profile` would stop bash from reading this one.
        std::fs::write(home.path().join(".profile"), "").expect("write");
        assert_eq!(target(), home.path().join(".profile"));
        std::fs::write(home.path().join(".bash_profile"), "").expect("write");
        assert_eq!(target(), home.path().join(".bash_profile"));

        let elsewhere = startup_files(ShellKind::Bash, home.path(), &MapEnv::new(), false, false);
        assert_eq!(
            file_for_the_line(ShellKind::Bash, &elsewhere, false),
            Some(home.path().join(".bashrc"))
        );
    }

    #[test]
    fn bash_counts_a_file_only_when_it_is_led_to_it() {
        const LINE: &str = "eval \"$(gpterminal init bash)\"\n";
        let home = tempfile::tempdir().expect("tempdir");
        let write = |name: &str, text: &str| {
            std::fs::write(home.path().join(name), text).expect("write");
        };
        let loaded = |macos: bool| {
            let files = startup_files(ShellKind::Bash, home.path(), &MapEnv::new(), macos, false);
            loaded_by(ShellKind::Bash, &files, macos)
                .map(|file| file.strip_prefix(home.path()).expect("in home").to_owned())
        };
        let bashrc = Some(PathBuf::from(".bashrc"));

        // Where the 3.x wizard wrote it. A terminal window on macOS starts
        // a login shell, which reads `~/.profile` and nothing else.
        write(".bashrc", LINE);
        write(".profile", "export EDITOR=vi\n");
        assert_eq!(loaded(true), None);
        assert_eq!(loaded(false), bashrc);

        // Not led there by a comment, nor by the name of another file.
        write(
            ".profile",
            "# . ~/.bashrc\n. ~/.bashrc.local\n. ~/my.bashrc\n",
        );
        assert_eq!(loaded(true), None);
        write(".profile", "[ -r ~/.bashrc ] && . ~/.bashrc\n");
        assert_eq!(loaded(true), bashrc);

        // A `~/.bash_profile` stops bash from reading `~/.profile`, unless
        // it names that file itself.
        write(".bash_profile", "export PATH=\"$HOME/bin:$PATH\"\n");
        assert_eq!(loaded(true), None);
        write(".bash_profile", "source \"$HOME/.profile\"\n");
        assert_eq!(loaded(true), bashrc);

        // The same holds for a line in a login file that is not in use.
        write(".bashrc", "");
        write(".profile", LINE);
        write(".bash_profile", "export EDITOR=vi\n");
        assert_eq!(loaded(true), None);
        assert_eq!(loaded(false), None);
        std::fs::remove_file(home.path().join(".bash_profile")).expect("remove");
        let profile = Some(PathBuf::from(".profile"));
        assert_eq!(loaded(true), profile);
        assert_eq!(loaded(false), profile);
    }

    #[test]
    fn only_an_active_line_counts_as_loaded() {
        let home = tempfile::tempdir().expect("tempdir");
        let paths = Paths::at(home.path().join("state")).with_home(home.path());
        let env = MapEnv::new();
        let rc = home.path().join(".zshrc");
        let loadable = |paths: &Paths| match inspect("zsh", paths, &env) {
            Integration::Loadable(startup) => startup,
            other => panic!("{other:?}"),
        };

        assert_eq!(
            loadable(&paths),
            Startup {
                shell: ShellKind::Zsh,
                loaded_by: None,
                file: Some(rc.clone()),
            }
        );
        std::fs::write(
            &rc,
            "export EDITOR=vi\n  # eval \"$(gpterminal init zsh)\"\n",
        )
        .expect("write");
        assert_eq!(
            loadable(&paths).loaded_by,
            None,
            "3.x took the comment for the line"
        );
        std::fs::write(&rc, "export EDITOR=vi\n  eval \"$(gpterminal init zsh)\"\n")
            .expect("write");
        assert_eq!(loadable(&paths).loaded_by, Some(rc));

        let rc = home.path().join(".zshrc");
        assert_eq!(shown(&rc, &paths).replace('\\', "/"), "~/.zshrc");
        let elsewhere = Path::new("/etc/zsh/zshrc");
        assert_eq!(shown(elsewhere, &paths), elsewhere.display().to_string());

        assert_eq!(inspect("gptsh", &paths, &env), Integration::BuiltIn);
        assert_eq!(inspect("tcsh", &paths, &env), Integration::Unsupported);
        assert_eq!(inspect("unknown", &paths, &env), Integration::Unsupported);
    }

    #[test]
    fn appending_keeps_the_file_and_what_it_adds_is_found_again() {
        let home = tempfile::tempdir().expect("tempdir");
        let rc = home.path().join("nested").join("config.fish");
        append(&rc, ShellKind::Fish).expect("a new file in a new directory");
        assert_eq!(
            std::fs::read_to_string(&rc).expect("read"),
            "# GPTerminal shell integration\ngpterminal init fish | source\n"
        );
        assert!(loads_integration(&rc));

        // No line break at the end, and bytes that are not UTF-8.
        let rc = home.path().join(".bashrc");
        std::fs::write(&rc, b"alias caf\xe9='echo'").expect("write");
        append(&rc, ShellKind::Bash).expect("append");
        let written = std::fs::read(&rc).expect("read");
        assert_eq!(
            written,
            b"alias caf\xe9='echo'\n\n# GPTerminal shell integration\neval \"$(gpterminal init bash)\"\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_startup_file_stays_linked_and_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().expect("tempdir");
        let dotfiles = home.path().join("dotfiles");
        std::fs::create_dir(&dotfiles).expect("mkdir");
        let real = dotfiles.join("zshrc");
        std::fs::write(&real, "export EDITOR=vi\n").expect("write");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let rc = home.path().join(".zshrc");
        std::os::unix::fs::symlink(&real, &rc).expect("link");

        append(&rc, ShellKind::Zsh).expect("append");
        assert!(std::fs::symlink_metadata(&rc).expect("stat").is_symlink());
        let written = std::fs::read_to_string(&real).expect("read");
        assert!(
            written.starts_with("export EDITOR=vi\n\n# GPTerminal"),
            "{written}"
        );
        let mode = std::fs::metadata(&real).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
