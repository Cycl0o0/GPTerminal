//! What the code assistant is told about the project it works in: where the
//! repository is and what state it is in, what the directory holds, the
//! build manifest, and the instructions the project keeps for assistants.
//!
//! Everything here comes from the file system and from git, so it is data:
//! names are flattened to one line before they enter a prompt, and file
//! contents are bounded. It is also read before the user has approved
//! anything, so it stays inside the project: a manifest or an instruction
//! file that is a link to somewhere else is not read, and git is not
//! allowed to start the file system monitor the repository's own
//! configuration names.

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpterminal_core::fsutil;
use gpterminal_core::system::one_line;
use gpterminal_exec::LookingGit;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

/// The first of these found is the project's manifest.
pub const MANIFESTS: [&str; 8] = [
    "go.mod",
    "package.json",
    "Cargo.toml",
    "pyproject.toml",
    "requirements.txt",
    "pom.xml",
    "Makefile",
    "CMakeLists.txt",
];

/// The first of these found with any content holds the project's
/// instructions.
pub const INSTRUCTION_FILES: [&str; 5] = [
    "AGENTS.md",
    "CLAUDE.md",
    "GPTERMINAL.md",
    ".cursorrules",
    ".windsurfrules",
];

const MAX_ENTRIES: usize = 30;
const MAX_STATUS_LINES: usize = 20;
const MAX_MANIFEST_CHARS: usize = 8_000;
const MAX_INSTRUCTION_CHARS: usize = 16_000;

/// A slow answer is left out: the prompt is built before the first turn,
/// and `git status` in a very large repository can take longer than a user
/// should wait for a start.
const GIT_TIMEOUT: Duration = Duration::from_secs(5);

/// The project around a working directory, as found when the conversation
/// started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectContext {
    pub work_dir: PathBuf,
    /// `None` outside a git work tree, or without git.
    pub git: Option<GitState>,
    /// The first entries of the working directory, by name. Hidden entries
    /// are left out, `.gitignore` excepted.
    pub entries: Vec<DirEntry>,
    /// How many further entries there are beyond the listed ones.
    pub more_entries: usize,
    pub manifest: Option<ProjectFile>,
    pub instructions: Option<ProjectFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitState {
    pub root: PathBuf,
    /// The branch name, or `HEAD` when none is checked out.
    pub branch: Option<String>,
    /// The first lines of git's short status, with paths relative to the
    /// working directory; empty when the tree is clean. `None` when git
    /// gave no answer in time.
    pub status: Option<Vec<String>>,
    /// How many further status lines there are.
    pub more_changes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectFile {
    pub path: PathBuf,
    /// The beginning of the file, as far as it is shown.
    pub text: String,
    pub truncated: bool,
}

impl ProjectContext {
    /// Looks at `work_dir`. Nothing here fails: what cannot be found out is
    /// left out.
    pub async fn gather(work_dir: &Path, cancel: &CancellationToken) -> ProjectContext {
        let git = git_state(work_dir, cancel).await;
        let root = git.as_ref().map(|git| git.root.clone());
        let dir = work_dir.to_path_buf();
        // The file system is read on a blocking thread; a task that cannot
        // be joined was cancelled with the runtime, and there is no one
        // left to tell.
        let files = tokio::task::spawn_blocking(move || {
            let (entries, more_entries) = list(&dir);
            let search = Search::from(&dir, root.as_deref());
            let manifest = search.find(&MANIFESTS, MAX_MANIFEST_CHARS, false);
            let instructions = search.find(&INSTRUCTION_FILES, MAX_INSTRUCTION_CHARS, true);
            (entries, more_entries, manifest, instructions)
        })
        .await
        .unwrap_or_default();
        let (entries, more_entries, manifest, instructions) = files;
        ProjectContext {
            work_dir: work_dir.to_path_buf(),
            git,
            entries,
            more_entries,
            manifest,
            instructions,
        }
    }

    /// What to call the project: the name of the repository's directory,
    /// or of the working directory outside one.
    pub fn name(&self) -> String {
        let root = self.git.as_ref().map_or(&self.work_dir, |git| &git.root);
        root.file_name()
            .map(|name| one_line(&name.to_string_lossy()))
            .unwrap_or_default()
    }

    /// The block for the system prompt, in the layout 3.x used.
    pub fn to_prompt(&self) -> String {
        let mut out = String::from("Project context:\n");
        let _ = writeln!(out, "Working directory: {}", shown(&self.work_dir));
        if let Some(git) = &self.git {
            let _ = writeln!(out, "Git root: {}", shown(&git.root));
            if let Some(branch) = &git.branch {
                let _ = writeln!(out, "Branch: {}", one_line(branch));
            }
            match git.status.as_deref() {
                Some([]) => out.push_str("Git status: clean\n"),
                Some(lines) => {
                    out.push_str("Git status:\n");
                    for line in lines {
                        let _ = writeln!(out, "{line}");
                    }
                    if git.more_changes > 0 {
                        let _ = writeln!(out, "... and {} more files", git.more_changes);
                    }
                }
                None => {}
            }
        }
        if !self.entries.is_empty() {
            out.push_str("\nTop-level files:\n");
            for entry in &self.entries {
                let kind = if entry.is_dir { "dir" } else { "file" };
                let _ = writeln!(out, "  [{kind}] {}", one_line(&entry.name));
            }
            if self.more_entries > 0 {
                let _ = writeln!(out, "  ... and {} more", self.more_entries);
            }
        }
        if let Some(manifest) = &self.manifest {
            let _ = write!(out, "\n{}:\n", self.label(manifest));
            push_file(&mut out, manifest);
        }
        if let Some(instructions) = &self.instructions {
            let _ = write!(
                out,
                "\nProject instructions ({}):\n",
                self.label(instructions)
            );
            push_file(&mut out, instructions);
        }
        out
    }

    /// A file of the working directory by its name, one found further up
    /// by its whole path.
    fn label(&self, file: &ProjectFile) -> String {
        match file.path.strip_prefix(&self.work_dir) {
            Ok(relative) => shown(relative),
            Err(_) => shown(&file.path),
        }
    }
}

fn push_file(out: &mut String, file: &ProjectFile) {
    out.push_str(file.text.trim_end());
    out.push('\n');
    if file.truncated {
        out.push_str("...[truncated]\n");
    }
}

fn shown(path: &Path) -> String {
    one_line(&path.display().to_string())
}

async fn git_state(work_dir: &Path, cancel: &CancellationToken) -> Option<GitState> {
    let git = LookingGit::open(work_dir, GIT_TIMEOUT, cancel.clone())
        .await
        .ok()?;
    let root = answer(&git, &["rev-parse", "--show-toplevel"]).await?;
    let root = PathBuf::from(root.trim());
    if root.as_os_str().is_empty() {
        return None;
    }
    let (branch, status) = tokio::join!(
        answer(&git, &["rev-parse", "--abbrev-ref", "HEAD"]),
        answer(&git, &STATUS),
    );
    let branch = branch
        .map(|branch| branch.trim().to_owned())
        .filter(|branch| !branch.is_empty());
    // Only the end of a line is trimmed: the first of the two status
    // columns is a space for a change that is not staged.
    let lines = status.map(|status| {
        status
            .lines()
            .map(one_line_keeping_indent)
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>()
    });
    let more_changes = lines
        .as_ref()
        .map_or(0, |lines| lines.len().saturating_sub(MAX_STATUS_LINES));
    let status = lines.map(|mut lines| {
        lines.truncate(MAX_STATUS_LINES);
        lines
    });
    Some(GitState {
        root,
        branch,
        status,
        more_changes,
    })
}

fn one_line_keeping_indent(line: &str) -> String {
    line.trim_end()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// git's short status with the layout pinned: the three settings of the
/// user's configuration that change it are overridden. Paths are relative
/// to the working directory, which is what the tools resolve a path
/// against; the format for scripts (`--porcelain`) only has paths relative
/// to the root of the repository. A submodule's work tree is not looked
/// into: that would be a second git, under the submodule's configuration.
const STATUS: [&str; 9] = [
    "-c",
    "status.relativePaths=true",
    "-c",
    "status.branch=false",
    "-c",
    "color.status=false",
    "status",
    "--short",
    "--ignore-submodules=dirty",
];

/// The output of a git command that succeeded.
async fn answer(git: &LookingGit, args: &[&str]) -> Option<String> {
    let output = git.command().args(args).output().await.ok()?;
    output.success().then(|| output.stdout_text())
}

/// The visible entries of `dir` by name: the first [`MAX_ENTRIES`], and how
/// many more there are.
fn list(dir: &Path) -> (Vec<DirEntry>, usize) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return (Vec::new(), 0);
    };
    let mut entries: Vec<DirEntry> = read
        .filter_map(Result::ok)
        .map(|entry| DirEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir: entry.file_type().is_ok_and(|kind| kind.is_dir()),
        })
        .filter(|entry| !entry.name.starts_with('.') || entry.name == ".gitignore")
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let more = entries.len().saturating_sub(MAX_ENTRIES);
    entries.truncate(MAX_ENTRIES);
    (entries, more)
}

/// Where project files are looked for, and the directory none of them may
/// lead out of.
struct Search {
    /// The working directory first, then each directory above it up to the
    /// root of the repository. Outside a repository only the working
    /// directory.
    places: Vec<PathBuf>,
    /// The outermost of `places` with links resolved, or `None` when it
    /// cannot be resolved, in which case nothing is read.
    boundary: Option<PathBuf>,
}

impl Search {
    fn from(work_dir: &Path, root: Option<&Path>) -> Search {
        let places = search_path(work_dir, root);
        let boundary = places
            .last()
            .and_then(|outermost| outermost.canonicalize().ok());
        Search { places, boundary }
    }

    /// The first of `names` that is a regular file in the nearest of the
    /// places, read up to `max_chars`.
    ///
    /// A name can be a link, and a repository can carry one that points
    /// anywhere (`Makefile -> ~/.aws/credentials`). What is read here goes
    /// to the provider with the first request, before any approval, so a
    /// file is only read when the place it really is lies inside the
    /// project, the rule the file tools follow. A link that stays inside
    /// (`CLAUDE.md -> AGENTS.md`) is read as the file it names.
    fn find(&self, names: &[&str], max_chars: usize, skip_blank: bool) -> Option<ProjectFile> {
        let boundary = self.boundary.as_deref()?;
        self.places.iter().find_map(|place| {
            names.iter().find_map(|name| {
                let path = place.join(name);
                let real = path.canonicalize().ok()?;
                if !real.starts_with(boundary) || !real.is_file() {
                    return None;
                }
                let (text, truncated) = read_head(&real, max_chars)?;
                if skip_blank && text.trim().is_empty() {
                    return None;
                }
                Some(ProjectFile {
                    path,
                    text,
                    truncated,
                })
            })
        })
    }
}

/// The working directory first, then each directory above it up to the
/// root of the repository. Outside a repository only the working directory
/// counts.
fn search_path(work_dir: &Path, root: Option<&Path>) -> Vec<PathBuf> {
    let Some(root) = root else {
        return vec![work_dir.to_path_buf()];
    };
    // git reports the root with links resolved; the working directory is
    // compared the same way, and when it does not lie under the root after
    // all, nothing above it is searched.
    let resolved = work_dir.canonicalize();
    let start = resolved.as_deref().unwrap_or(work_dir);
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if !start.starts_with(&root) {
        return vec![work_dir.to_path_buf()];
    }
    let mut places = vec![work_dir.to_path_buf()];
    let mut above = start.parent();
    while let Some(dir) = above {
        if !dir.starts_with(&root) {
            break;
        }
        places.push(dir.to_path_buf());
        above = dir.parent();
    }
    places
}

/// The first `max_chars` characters of a file, and whether there are more.
/// No more of the file is read than that can take.
fn read_head(path: &Path, max_chars: usize) -> Option<(String, bool)> {
    // A character is at most four bytes, and one more byte tells whether
    // the file goes on.
    let limit = max_chars.saturating_mul(4).saturating_add(1);
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(u64::try_from(limit).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)
        .ok()?;
    let text = match fsutil::decode_text(&bytes) {
        Some(text) => text,
        // Cut inside a character, or not UTF-8 throughout: keep what reads.
        None => String::from_utf8_lossy(&bytes).into_owned(),
    };
    let head = fsutil::head(&text, max_chars);
    let truncated = head.len() < text.len();
    Some((head.to_owned(), truncated))
}
