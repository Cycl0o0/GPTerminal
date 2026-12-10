//! Replacing the installed program with a release.
//!
//! The order is what makes it safe: the install directory is tried before
//! anything is downloaded, the archive is checked against the checksum the
//! release publishes before anything is unpacked, the unpacked program is
//! run once before it replaces anything, and the program it replaces is
//! kept beside it. 3.x renamed whatever the download returned over the
//! working binary.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use flate2::read::GzDecoder;
use gpterminal_core::Failure;
use gpterminal_exec::{ProcessError, Program, Stdin};
use sha2::{Digest, Sha256};
use tempfile::TempPath;
use tokio_util::sync::CancellationToken;

use super::release::{Platform, Release, published_checksum};
use super::version::Version;
use crate::commands::doctor::shell_word;

/// The most an archive may weigh. Releases are a few dozen megabytes.
const MAX_ARCHIVE_BYTES: usize = 512 * 1024 * 1024;

/// The most the program inside may unpack to.
const MAX_PROGRAM_BYTES: u64 = 1024 * 1024 * 1024;

/// How long the unpacked program gets to print its version.
const TRIAL_TIMEOUT: Duration = Duration::from_secs(20);

/// How the name of the new program starts until it is in place, and the
/// name of the file that tries the install directory.
const STAGING_PREFIX: &str = ".gpterminal-update-";

/// What the installation is doing, for whoever shows progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Downloading { received: u64, total: Option<u64> },
    Verifying,
    Installing,
}

#[derive(Debug)]
pub(super) struct Installed {
    /// The program that was replaced, kept so the update can be undone.
    pub previous: PathBuf,
}

/// Downloads `release` for `platform` and puts it in the place of
/// `executable`. On any failure `executable` is what it was.
pub(super) async fn install(
    http: &reqwest::Client,
    release: &Release,
    platform: Platform,
    executable: &Path,
    progress: &dyn Fn(Step),
    cancel: &CancellationToken,
) -> Result<Installed, Failure> {
    let archive_name = platform.archive();
    let asset = release.asset(&archive_name).ok_or_else(|| {
        Failure::new(format!("release {} has no {archive_name}", release.version))
            .with_hint(format!("see {} for what it offers", release.page))
    })?;
    let directory = executable
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            Failure::new(format!(
                "cannot tell which directory {} is in",
                executable.display()
            ))
        })?;
    writable(directory, executable, release)?;

    let expected = published_checksum(http, release, &archive_name, cancel).await?;
    let archive = download(http, &asset.url, progress, cancel).await?;
    progress(Step::Verifying);
    let actual = hex(Sha256::digest(&archive).as_slice());
    if actual != expected {
        return Err(Failure::new(format!(
            "{archive_name} is not the file release {} published: its SHA-256 is {actual}, the release lists {expected}",
            release.version
        ))
        .with_hint("nothing was installed; try again, and report it if the two still differ"));
    }

    let members = platform.members();
    let into = directory.to_path_buf();
    let model = executable.to_path_buf();
    let staged = tokio::task::spawn_blocking(move || unpack(&archive, &members, &into, &model))
        .await
        .map_err(|error| Failure::new("unpacking the archive failed").with_source(error))??;
    trial(&staged, &release.version, cancel).await?;
    progress(Step::Installing);
    let previous = swap_in(staged, executable)?;
    Ok(Installed { previous })
}

/// Fails when the install directory cannot be written to, before a byte is
/// downloaded. 3.x found out after the download, with
/// `create temp file: permission denied`.
fn writable(directory: &Path, executable: &Path, release: &Release) -> Result<(), Failure> {
    let Err(error) = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempfile_in(directory)
    else {
        return Ok(());
    };
    let elevated = if cfg!(windows) {
        "run `gpterminal update` in a terminal opened as administrator".to_string()
    } else {
        // The path is pasted into a shell, where a space would split it.
        format!(
            "run `sudo {} update`",
            shell_word(&executable.to_string_lossy())
        )
    };
    Err(Failure::new(format!(
        "cannot write to {}, where this program is installed",
        directory.display()
    ))
    .with_hint(format!(
        "{elevated}, or replace the program by hand with the one from {}",
        release.page
    ))
    .with_source(error))
}

async fn download(
    http: &reqwest::Client,
    url: &str,
    progress: &dyn Fn(Step),
    cancel: &CancellationToken,
) -> Result<Vec<u8>, Failure> {
    let fetch = async {
        let mut response = http.get(url).send().await?.error_for_status()?;
        let total = response.content_length();
        let mut archive = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if archive.len() + chunk.len() > MAX_ARCHIVE_BYTES {
                return Ok(None);
            }
            archive.extend_from_slice(&chunk);
            progress(Step::Downloading {
                received: archive.len() as u64,
                total,
            });
        }
        Ok(Some(archive))
    };
    let fetched: Result<Option<Vec<u8>>, reqwest::Error> = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Failure::interrupted()),
        fetched = fetch => fetched,
    };
    match fetched {
        Ok(Some(archive)) => Ok(archive),
        Ok(None) => Err(Failure::new(format!(
            "the archive is larger than {} MiB, which no release is",
            MAX_ARCHIVE_BYTES / (1024 * 1024)
        ))
        .with_hint("nothing was installed")),
        // The address a download was redirected to carries a signature
        // that is nobody else's business; the cause says the rest.
        Err(error) => Err(Failure::new("the download failed")
            .with_hint("nothing was installed; run `gpterminal update` again")
            .with_source(error.without_url())),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Writes the program found in `archive` to a staging file in `directory`,
/// with the permissions of `model`.
///
/// The program is the member whose whole path is one of `members`, at the
/// top of the archive, and the earlier of `members` wins wherever each
/// stands. A file of that name further down is something else: a
/// completion script is installed as `.../completions/gpterminal`.
pub(super) fn unpack(
    archive: &[u8],
    members: &[String],
    directory: &Path,
    model: &Path,
) -> Result<TempPath, Failure> {
    let unreadable =
        |error: io::Error| Failure::new("the archive cannot be unpacked").with_source(error);
    for member in members {
        let mut entries = tar::Archive::new(GzDecoder::new(archive));
        for entry in entries.entries().map_err(unreadable)? {
            let mut entry = entry.map_err(unreadable)?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let path = entry.path().map_err(unreadable)?;
            // `tar -C dist ./gpterminal-linux-amd64` writes the `./`.
            if path.strip_prefix(".").unwrap_or(&path) != Path::new(member) {
                continue;
            }
            return stage(&mut entry, directory, model);
        }
    }
    Err(Failure::new(format!(
        "the archive holds no program named {}",
        members.join(" or ")
    ))
    .with_hint("nothing was installed"))
}

/// Copies one member of the archive to a staging file in `directory`.
fn stage(
    program: &mut tar::Entry<'_, impl Read>,
    directory: &Path,
    model: &Path,
) -> Result<TempPath, Failure> {
    if program.size() > MAX_PROGRAM_BYTES {
        return Err(Failure::new(
            "the program in the archive is larger than any release",
        ));
    }
    let staging_failed = |error: io::Error| {
        Failure::new(format!(
            "cannot write the new program to {}",
            directory.display()
        ))
        .with_source(error)
    };
    // Windows runs the file for the trial only under a program's name.
    let mut staged = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .suffix(std::env::consts::EXE_SUFFIX)
        .tempfile_in(directory)
        .map_err(staging_failed)?;
    io::copy(&mut program.by_ref().take(MAX_PROGRAM_BYTES), &mut staged)
        .map_err(|error| Failure::new("the archive cannot be unpacked").with_source(error))?;
    staged.flush().map_err(staging_failed)?;
    staged.as_file().sync_all().map_err(staging_failed)?;
    // Closed before it is run: a file open for writing cannot be executed.
    let staged = staged.into_temp_path();
    // The mode the installed program has, where 3.x forced 0755.
    let permissions = std::fs::metadata(model)
        .map_err(staging_failed)?
        .permissions();
    std::fs::set_permissions(&staged, permissions).map_err(staging_failed)?;
    Ok(staged)
}

/// Runs the new program once. An archive can pass its checksum and still
/// hold a program that does not start here, built for another libc, say;
/// that is found out now, not at the user's next command.
async fn trial(
    program: &Path,
    expected: &Version,
    cancel: &CancellationToken,
) -> Result<(), Failure> {
    let unusable = |what: String| Failure::new(what).with_hint("nothing was installed");
    let output = Program::new(program)
        .arg("version")
        .stdin(Stdin::Null)
        .timeout(TRIAL_TIMEOUT)
        .cancel(cancel.clone())
        .output()
        .await
        .map_err(|error| match error {
            ProcessError::Cancelled { .. } => Failure::interrupted(),
            error => {
                unusable("the downloaded program does not start".to_string()).with_source(error)
            }
        })?;
    // `GPTerminal v4.0.1`
    let reported = output
        .stdout_text()
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().last().and_then(Version::parse));
    match reported {
        Some(reported) if output.success() && reported == *expected => Ok(()),
        Some(reported) if output.success() => Err(unusable(format!(
            "the downloaded program says it is version {reported}, not {expected}"
        ))),
        _ => Err(unusable(
            "the downloaded program does not report its version".to_string(),
        )),
    }
}

/// `<program>.old`, beside the program.
fn previous_path(executable: &Path) -> PathBuf {
    let mut name = executable.file_name().unwrap_or_default().to_os_string();
    name.push(".old");
    executable.with_file_name(name)
}

/// Puts the staged program where `executable` is and keeps the old one
/// beside it, replacing the one kept by the update before. Returns where
/// the old program is.
fn swap_in(staged: TempPath, executable: &Path) -> Result<PathBuf, Failure> {
    let failed = |error: io::Error| {
        Failure::new(format!("cannot replace {}", executable.display()))
            .with_hint("the installed program was left as it was")
            .with_source(error)
    };
    let previous = previous_path(executable);
    match std::fs::remove_file(&previous) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    set_aside(executable, &previous).map_err(failed)?;
    if let Err(error) = staged.persist(executable) {
        put_back(executable, &previous);
        return Err(failed(error.error));
    }
    Ok(previous)
}

/// A second name for the running program, so that it stays in place until
/// the new one is renamed over it; a copy where the file system has no
/// links.
#[cfg(unix)]
fn set_aside(executable: &Path, previous: &Path) -> io::Result<()> {
    std::fs::hard_link(executable, previous)
        .or_else(|_| std::fs::copy(executable, previous).map(drop))
}

/// Windows lets a running program be renamed but not replaced.
#[cfg(not(unix))]
fn set_aside(executable: &Path, previous: &Path) -> io::Result<()> {
    std::fs::rename(executable, previous)
}

/// Undoes [`set_aside`] after the new program could not be put in place.
#[cfg(unix)]
fn put_back(_executable: &Path, previous: &Path) {
    let _ = std::fs::remove_file(previous);
}

#[cfg(not(unix))]
fn put_back(executable: &Path, previous: &Path) {
    let _ = std::fs::rename(previous, executable);
}
