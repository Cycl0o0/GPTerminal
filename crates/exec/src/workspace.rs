//! Confinement of file access to a workspace directory, and the test for
//! paths whose content decides what gets executed.
//!
//! A path is inside the workspace when the place it leads to is: every
//! symbolic link on the way is followed, including one whose target does not
//! exist yet, and the part of the path that does not exist is taken as
//! written. The comparison is made on what the operating system calls the
//! path, so letter case and the spelling of the root follow the file system.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// As many links as Linux follows before it reports a loop.
const MAX_LINKS: usize = 40;

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("workspace root {}: {source}", dir.display())]
    Root {
        dir: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(
        "path escapes workspace boundary: {} resolves to {}, outside {}",
        target.display(),
        resolved.display(),
        root.display()
    )]
    Escape {
        target: PathBuf,
        resolved: PathBuf,
        root: PathBuf,
    },
    #[error("cannot resolve {}: {source}", path.display())]
    Unresolvable {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot resolve {}: too many levels of symbolic links", path.display())]
    LinkLoop { path: PathBuf },
}

/// A directory that tool file access must stay inside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    /// `dir` must be an existing directory. A relative `dir` is taken from
    /// the process's working directory.
    pub fn new(dir: impl AsRef<Path>) -> Result<Self, WorkspaceError> {
        let dir = dir.as_ref();
        let root_error = |source| WorkspaceError::Root {
            dir: dir.to_path_buf(),
            source,
        };
        let absolute = std::path::absolute(dir).map_err(root_error)?;
        let root = fs::canonicalize(&absolute).map_err(root_error)?;
        if !root.is_dir() {
            return Err(root_error(io::Error::new(
                io::ErrorKind::NotADirectory,
                "not a directory",
            )));
        }
        Ok(Workspace {
            root: without_verbatim_prefix(root),
        })
    }

    /// The root as the operating system spells it, with links resolved.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where `target` leads, when that is inside the workspace. A relative
    /// `target` starts at `cwd`, a relative `cwd` at the root. The target
    /// itself need not exist: whatever part of it does is resolved, links
    /// included, and the rest is appended as written.
    pub fn resolve(&self, cwd: &Path, target: impl AsRef<Path>) -> Result<PathBuf, WorkspaceError> {
        let target = target.as_ref();
        let resolved = physical(&self.root.join(cwd).join(target))?;
        if resolved.starts_with(&self.root) {
            Ok(resolved)
        } else {
            Err(WorkspaceError::Escape {
                target: target.to_path_buf(),
                resolved,
                root: self.root.clone(),
            })
        }
    }
}

enum Step {
    /// A drive or root: resolution starts over from it.
    Anchor(PathBuf),
    Parent,
    Name(OsString),
}

fn steps(path: &Path) -> Vec<Step> {
    let mut steps = Vec::new();
    let mut anchor = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => anchor.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => steps.push(Step::Parent),
            Component::Normal(name) => steps.push(Step::Name(name.to_os_string())),
        }
    }
    if !anchor.as_os_str().is_empty() {
        steps.insert(0, Step::Anchor(anchor));
    }
    steps
}

/// Follows `path` the way the kernel would when opening it, without
/// requiring that it exists.
fn physical(path: &Path) -> Result<PathBuf, WorkspaceError> {
    let unresolvable = |at: &Path, source| WorkspaceError::Unresolvable {
        path: at.to_path_buf(),
        source,
    };
    let mut pending: VecDeque<Step> = steps(path).into();
    let mut resolved = PathBuf::new();
    let mut links = 0;
    while let Some(step) = pending.pop_front() {
        match step {
            Step::Anchor(anchor) => resolved = anchor,
            // `resolved` holds no link, so its parent is the real parent.
            Step::Parent => {
                resolved.pop();
            }
            Step::Name(name) => {
                let candidate = resolved.join(&name);
                match fs::symlink_metadata(&candidate) {
                    Ok(entry) if entry.file_type().is_symlink() => {
                        links += 1;
                        if links > MAX_LINKS {
                            return Err(WorkspaceError::LinkLoop {
                                path: path.to_path_buf(),
                            });
                        }
                        // The link is followed whether or not its target
                        // exists: a write through a dangling link creates
                        // the target, wherever that is.
                        let destination =
                            fs::read_link(&candidate).map_err(|e| unresolvable(&candidate, e))?;
                        for step in steps(&destination).into_iter().rev() {
                            pending.push_front(step);
                        }
                    }
                    Ok(_) => resolved = candidate,
                    Err(missing) if missing.kind() == io::ErrorKind::NotFound => {
                        resolved = candidate;
                    }
                    // Anything else (no permission to look, a file where a
                    // directory should be) leaves the destination unknown.
                    Err(other) => return Err(unresolvable(&candidate, other)),
                }
            }
        }
    }
    spelled_by_the_system(resolved).map_err(|(at, source)| unresolvable(&at, source))
}

/// Replaces the existing part of a link-free path with the operating
/// system's spelling of it: the stored letter case on a file system that
/// ignores case, the canonical form of the root on Windows.
fn spelled_by_the_system(path: PathBuf) -> Result<PathBuf, (PathBuf, io::Error)> {
    let mut existing = path.clone();
    let mut missing: Vec<OsString> = Vec::new();
    loop {
        match fs::canonicalize(&existing) {
            Ok(canonical) => {
                let mut spelled = without_verbatim_prefix(canonical);
                spelled.extend(missing.iter().rev());
                return Ok(spelled);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match (existing.file_name(), existing.parent()) {
                    (Some(name), Some(parent)) => {
                        missing.push(name.to_os_string());
                        existing = parent.to_path_buf();
                    }
                    // Not even the root exists: nothing to respell.
                    _ => return Ok(path),
                }
            }
            Err(error) => return Err((existing, error)),
        }
    }
}

/// `canonicalize` on Windows answers `\\?\C:\dir`, which most programs and
/// every prompt show badly. A plain drive path means the same.
#[cfg(windows)]
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    use std::path::Prefix;

    let mut components = path.components();
    if let Some(Component::Prefix(prefix)) = components.next()
        && let Prefix::VerbatimDisk(drive) = prefix.kind()
    {
        let mut plain = PathBuf::from(format!("{}:", char::from(drive)));
        plain.extend(components);
        return plain;
    }
    path
}

#[cfg(not(windows))]
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

/// Why a path is one that a tool must not write without being asked, even
/// in a mode that writes files unasked: its content is, or decides, code
/// that runs later without a further prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sensitive {
    /// Inside a `.git` directory: hooks, and configuration that names
    /// programs git runs.
    GitDirectory,
    /// `.env*`: read by programs and shells as their environment.
    EnvFile,
    /// Run by a shell when it starts.
    ShellStartup,
    /// Read by a tool to decide which program to run.
    ExecutionConfig,
}

impl Sensitive {
    pub fn describe(self) -> &'static str {
        match self {
            Sensitive::GitDirectory => "inside a .git directory",
            Sensitive::EnvFile => "an environment file",
            Sensitive::ShellStartup => "a shell startup file",
            Sensitive::ExecutionConfig => "a file that configures what gets executed",
        }
    }
}

impl fmt::Display for Sensitive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.describe())
    }
}

/// Says whether writing `path` needs explicit approval. The test is on
/// names only, so it works for a path that does not exist yet.
///
/// Give it the path [`Workspace::resolve`] answered, not the one a tool was
/// handed: names are judged as they stand, and a link
/// (`docs/hooks -> ../.git/hooks`) or another spelling the file system
/// accepts (`.git.` and `GIT~1` on Windows) hides the name that the
/// resolved path shows.
pub fn sensitive_path(path: &Path) -> Option<Sensitive> {
    let names: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    sensitive_names(&names)
}

/// Files a shell runs at start-up or exit, by name.
const SHELL_STARTUP: &[&str] = &[
    ".bashrc",
    ".bash_profile",
    ".bash_login",
    ".bash_logout",
    ".bash_aliases",
    ".profile",
    ".zshrc",
    ".zshenv",
    ".zprofile",
    ".zlogin",
    ".zlogout",
    ".kshrc",
    ".mkshrc",
    ".cshrc",
    ".tcshrc",
    ".login",
    ".logout",
    ".xprofile",
    ".xinitrc",
    ".xsessionrc",
];

/// Files that name programs for a tool to run, by name.
const EXECUTION_CONFIG: &[&str] = &[
    ".gitconfig",
    ".gitmodules",
    ".npmrc",
    ".yarnrc",
    ".yarnrc.yml",
    ".pnpmfile.cjs",
    ".pre-commit-config.yaml",
];

/// Directories whose files name programs to run or decide who may log in.
const EXECUTION_CONFIG_DIRS: &[&str] = &[".ssh", ".husky", ".githooks"];

/// The same test on the names of a path's components, outermost first.
pub(crate) fn sensitive_names(names: &[&str]) -> Option<Sensitive> {
    let lower: Vec<String> = names.iter().map(|name| name.to_ascii_lowercase()).collect();
    let (last, parents) = lower.split_last()?;
    let parent = parents.last().map(String::as_str);
    let within = |dir: &str| parents.iter().any(|name| name == dir);

    if lower.iter().any(|name| name == ".git") {
        return Some(Sensitive::GitDirectory);
    }
    if last.starts_with(".env") {
        return Some(Sensitive::EnvFile);
    }
    if SHELL_STARTUP.contains(&last.as_str())
        || (last.ends_with(".fish") && within("fish"))
        || (last.ends_with(".nu") && within("nushell"))
        || last.ends_with("profile.ps1")
    {
        return Some(Sensitive::ShellStartup);
    }
    let configures_execution = EXECUTION_CONFIG.contains(&last.as_str())
        || lower
            .iter()
            .any(|name| EXECUTION_CONFIG_DIRS.contains(&name.as_str()))
        || (parent == Some(".cargo") && matches!(last.as_str(), "config.toml" | "config"))
        || (parent == Some(".vscode")
            && matches!(last.as_str(), "tasks.json" | "launch.json" | "settings.json"))
        || (parent == Some("workflows") && within(".github"))
        // This program's own configuration holds hooks and the commands
        // that start MCP servers.
        || (parent == Some("gpterminal") && matches!(last.as_str(), "config.yaml" | "config.yml"));
    configures_execution.then_some(Sensitive::ExecutionConfig)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        (dir, workspace)
    }

    #[test]
    fn a_file_inside_resolves_to_its_real_path() {
        let (_dir, ws) = workspace();
        fs::create_dir(ws.root().join("src")).unwrap();
        fs::write(ws.root().join("src/main.rs"), "fn main() {}").unwrap();

        let resolved = ws.resolve(Path::new(""), "src/main.rs").unwrap();
        assert_eq!(resolved, ws.root().join("src/main.rs"));
        assert_eq!(
            ws.resolve(Path::new("src"), "main.rs").unwrap(),
            ws.root().join("src/main.rs")
        );
        assert_eq!(
            ws.resolve(&ws.root().join("src"), "./../src/main.rs")
                .unwrap(),
            ws.root().join("src/main.rs")
        );
        assert_eq!(ws.resolve(Path::new(""), ".").unwrap(), ws.root());
    }

    #[test]
    fn a_path_that_does_not_exist_yet_is_taken_as_written() {
        let (_dir, ws) = workspace();
        assert_eq!(
            ws.resolve(Path::new(""), "new/dir/file.txt").unwrap(),
            ws.root().join("new/dir/file.txt")
        );
        assert_eq!(
            ws.resolve(Path::new(""), "new/../other.txt").unwrap(),
            ws.root().join("other.txt")
        );
    }

    #[test]
    fn leaving_through_parent_directories_is_an_escape() {
        let (_dir, ws) = workspace();
        for target in ["..", "../outside.txt", "../../etc/shadow", "a/../../b"] {
            let err = ws.resolve(Path::new(""), target).unwrap_err();
            assert!(
                matches!(err, WorkspaceError::Escape { .. }),
                "{target}: {err}"
            );
            assert!(
                err.to_string()
                    .starts_with("path escapes workspace boundary: "),
                "{err}"
            );
        }
    }

    #[test]
    fn an_absolute_path_outside_is_an_escape() {
        let (_dir, ws) = workspace();
        let outside = tempfile::tempdir().unwrap();
        let err = ws
            .resolve(Path::new(""), outside.path().join("x"))
            .unwrap_err();
        assert!(matches!(err, WorkspaceError::Escape { .. }), "{err}");

        let inside = ws.root().join("kept.txt");
        assert_eq!(ws.resolve(Path::new(""), &inside).unwrap(), inside);
    }

    #[test]
    fn the_root_must_be_an_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let missing = Workspace::new(dir.path().join("absent")).unwrap_err();
        assert!(matches!(missing, WorkspaceError::Root { .. }), "{missing}");

        fs::write(dir.path().join("file"), "x").unwrap();
        let file = Workspace::new(dir.path().join("file")).unwrap_err();
        assert!(matches!(file, WorkspaceError::Root { .. }), "{file}");
    }

    #[test]
    fn a_sibling_whose_name_starts_with_the_root_name_is_outside() {
        let parent = tempfile::tempdir().unwrap();
        fs::create_dir(parent.path().join("app")).unwrap();
        fs::create_dir(parent.path().join("app-secrets")).unwrap();
        let ws = Workspace::new(parent.path().join("app")).unwrap();
        let err = ws.resolve(Path::new(""), "../app-secrets/key").unwrap_err();
        assert!(matches!(err, WorkspaceError::Escape { .. }), "{err}");
    }

    #[cfg(unix)]
    mod links {
        use std::os::unix::fs::symlink;

        use super::*;

        #[test]
        fn a_link_to_a_file_outside_is_an_escape() {
            let (_dir, ws) = workspace();
            let outside = tempfile::tempdir().unwrap();
            fs::write(outside.path().join("secret"), "s").unwrap();
            symlink(outside.path().join("secret"), ws.root().join("local")).unwrap();

            let err = ws.resolve(Path::new(""), "local").unwrap_err();
            assert!(matches!(err, WorkspaceError::Escape { .. }), "{err}");
        }

        #[test]
        fn a_sensitive_name_behind_a_link_shows_in_the_resolved_path() {
            let (_dir, ws) = workspace();
            fs::create_dir_all(ws.root().join(".git/hooks")).unwrap();
            fs::create_dir(ws.root().join("docs")).unwrap();
            symlink("../.git/hooks", ws.root().join("docs/hooks")).unwrap();

            let written = Path::new("docs/hooks/pre-commit");
            assert_eq!(sensitive_path(written), None);
            let resolved = ws.resolve(Path::new(""), written).unwrap();
            assert_eq!(sensitive_path(&resolved), Some(Sensitive::GitDirectory));
        }

        #[test]
        fn a_new_file_under_a_linked_directory_is_an_escape() {
            let (_dir, ws) = workspace();
            let outside = tempfile::tempdir().unwrap();
            symlink(outside.path(), ws.root().join("link")).unwrap();

            for target in ["link/new.txt", "link/deep/er/new.txt", "link/.."] {
                let err = ws.resolve(Path::new(""), target).unwrap_err();
                assert!(
                    matches!(err, WorkspaceError::Escape { .. }),
                    "{target}: {err}"
                );
            }
        }

        #[test]
        fn a_dangling_link_is_followed_to_where_it_would_create_the_file() {
            let (_dir, ws) = workspace();
            let outside = tempfile::tempdir().unwrap();
            symlink(outside.path().join("not-yet"), ws.root().join("dangling")).unwrap();

            let err = ws.resolve(Path::new(""), "dangling").unwrap_err();
            match err {
                WorkspaceError::Escape { resolved, .. } => {
                    assert!(resolved.ends_with("not-yet"), "{}", resolved.display());
                }
                other => panic!("expected an escape, got {other}"),
            }

            symlink("still-missing.txt", ws.root().join("inner")).unwrap();
            assert_eq!(
                ws.resolve(Path::new(""), "inner").unwrap(),
                ws.root().join("still-missing.txt")
            );
        }

        #[test]
        fn a_link_that_stays_inside_resolves_to_its_target() {
            let (_dir, ws) = workspace();
            fs::create_dir(ws.root().join("real")).unwrap();
            fs::write(ws.root().join("real/file"), "x").unwrap();
            symlink("real", ws.root().join("alias")).unwrap();
            symlink(ws.root().join("real/file"), ws.root().join("absolute")).unwrap();

            assert_eq!(
                ws.resolve(Path::new(""), "alias/file").unwrap(),
                ws.root().join("real/file")
            );
            assert_eq!(
                ws.resolve(Path::new(""), "absolute").unwrap(),
                ws.root().join("real/file")
            );
            assert_eq!(
                ws.resolve(Path::new(""), "alias/../real/new").unwrap(),
                ws.root().join("real/new")
            );
        }

        #[test]
        fn parent_of_a_link_is_the_parent_of_its_target() {
            let (_dir, ws) = workspace();
            let outside = tempfile::tempdir().unwrap();
            fs::create_dir(outside.path().join("sub")).unwrap();
            symlink(outside.path().join("sub"), ws.root().join("out")).unwrap();
            fs::write(ws.root().join("kept"), "x").unwrap();

            // Read as text, `out/../kept` is `kept`. The kernel goes to the
            // parent of the link's target instead, which is outside.
            let err = ws.resolve(Path::new(""), "out/../kept").unwrap_err();
            assert!(matches!(err, WorkspaceError::Escape { .. }), "{err}");
        }

        #[test]
        fn a_link_loop_is_refused() {
            let (_dir, ws) = workspace();
            symlink("b", ws.root().join("a")).unwrap();
            symlink("a", ws.root().join("b")).unwrap();
            let err = ws.resolve(Path::new(""), "a/file").unwrap_err();
            assert!(matches!(err, WorkspaceError::LinkLoop { .. }), "{err}");
        }

        #[test]
        fn a_path_through_a_file_is_refused() {
            let (_dir, ws) = workspace();
            fs::write(ws.root().join("file"), "x").unwrap();
            let err = ws.resolve(Path::new(""), "file/below").unwrap_err();
            assert!(matches!(err, WorkspaceError::Unresolvable { .. }), "{err}");
        }

        #[test]
        fn the_file_system_root_contains_every_path() {
            let ws = Workspace::new("/").unwrap();
            let dir = tempfile::tempdir().unwrap();
            let resolved = ws.resolve(Path::new("/"), dir.path().join("x")).unwrap();
            assert!(resolved.ends_with("x"));
            assert!(resolved.is_absolute());
        }

        #[test]
        fn the_root_is_stored_with_its_links_resolved() {
            let real = tempfile::tempdir().unwrap();
            let holder = tempfile::tempdir().unwrap();
            symlink(real.path(), holder.path().join("ws")).unwrap();
            let ws = Workspace::new(holder.path().join("ws")).unwrap();
            assert_eq!(ws.root(), fs::canonicalize(real.path()).unwrap());
            assert_eq!(
                ws.resolve(&holder.path().join("ws"), "file").unwrap(),
                ws.root().join("file")
            );
        }
    }

    /// macOS and Windows volumes ignore letter case by default; the test
    /// asks the file system before relying on it.
    #[test]
    fn letter_case_follows_the_file_system() {
        let (_dir, ws) = workspace();
        fs::create_dir(ws.root().join("MixedCase")).unwrap();
        if !ws.root().join("mixedcase").exists() {
            return;
        }
        assert_eq!(
            ws.resolve(Path::new(""), "mixedcase/new.txt").unwrap(),
            ws.root().join("MixedCase/new.txt")
        );
        let shouted = PathBuf::from(ws.root().to_string_lossy().to_uppercase());
        if shouted.exists() {
            assert_eq!(
                ws.resolve(Path::new(""), shouted.join("x")).unwrap(),
                ws.root().join("x")
            );
        }
    }

    #[test]
    fn sensitive_paths_are_recognised_by_name() {
        for (path, expected) in [
            (".git/config", Sensitive::GitDirectory),
            (".git/hooks/pre-commit", Sensitive::GitDirectory),
            ("vendor/lib/.git/HEAD", Sensitive::GitDirectory),
            (".git", Sensitive::GitDirectory),
            (".env", Sensitive::EnvFile),
            (".env.local", Sensitive::EnvFile),
            ("config/.env.production", Sensitive::EnvFile),
            (".envrc", Sensitive::EnvFile),
            (".ENV", Sensitive::EnvFile),
            (".bashrc", Sensitive::ShellStartup),
            ("/home/me/.zshrc", Sensitive::ShellStartup),
            (".profile", Sensitive::ShellStartup),
            (".config/fish/config.fish", Sensitive::ShellStartup),
            (".config/fish/conf.d/path.fish", Sensitive::ShellStartup),
            (".config/nushell/env.nu", Sensitive::ShellStartup),
            (
                "Documents/PowerShell/Microsoft.PowerShell_profile.ps1",
                Sensitive::ShellStartup,
            ),
            (".gitconfig", Sensitive::ExecutionConfig),
            (".gitmodules", Sensitive::ExecutionConfig),
            (".ssh/config", Sensitive::ExecutionConfig),
            (".ssh/authorized_keys", Sensitive::ExecutionConfig),
            (".husky/pre-commit", Sensitive::ExecutionConfig),
            (".npmrc", Sensitive::ExecutionConfig),
            (".cargo/config.toml", Sensitive::ExecutionConfig),
            (".vscode/tasks.json", Sensitive::ExecutionConfig),
            (".github/workflows/ci.yml", Sensitive::ExecutionConfig),
            (".config/gpterminal/config.yaml", Sensitive::ExecutionConfig),
            (".pre-commit-config.yaml", Sensitive::ExecutionConfig),
        ] {
            assert_eq!(sensitive_path(Path::new(path)), Some(expected), "{path}");
        }
    }

    #[test]
    fn ordinary_project_files_are_not_sensitive() {
        for path in [
            "src/main.rs",
            "README.md",
            "Makefile",
            "package.json",
            ".gitignore",
            ".gitattributes",
            ".github/ISSUE_TEMPLATE.md",
            "git/config",
            "env",
            "docs/environment.md",
            "profile",
            "bashrc",
            "fish/notes.txt",
            ".cargo/registry/index",
            ".vscode/extensions.json",
            "gpterminal/config.yaml.md",
            "config.yaml",
            "",
        ] {
            assert_eq!(sensitive_path(Path::new(path)), None, "{path}");
        }
    }

    #[test]
    fn the_reason_reads_as_part_of_a_sentence() {
        assert_eq!(
            Sensitive::GitDirectory.to_string(),
            "inside a .git directory"
        );
        assert_eq!(Sensitive::ShellStartup.describe(), "a shell startup file");
    }
}
