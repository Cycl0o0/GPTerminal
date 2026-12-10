//! `gpterminal update`: look for a newer release and install it.
//!
//! `--check` only reports, as text or as JSON, and exits 0 whether or not
//! there is something newer, as in 3.x; a script reads `available` from
//! `--check --json`. Without `--check` the release is downloaded, verified
//! against its published SHA-256, run once, and put in the place of this
//! program, whose previous version is kept beside it as `<name>.old`. A
//! development build does not replace itself.
//!
//! Requests carry no credential. Release notes are shown as rendered
//! markdown, which also keeps what a release body may contain from reaching
//! the terminal raw.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use gpterminal_core::Failure;
use gpterminal_ui::components::{Heading, Spinner, Status};
use gpterminal_ui::markdown;
use serde::Serialize;

use crate::cli::DISPLAY_NAME;
use crate::cli::update::UpdateArgs;
use crate::context::Ctx;
use crate::json;

mod install;
mod release;
mod version;

use install::Step;
use release::{Platform, Release};
use version::Version;

pub async fn run(ctx: &Ctx, args: &UpdateArgs) -> anyhow::Result<ExitCode> {
    let updater = Updater {
        http: gpterminal_core::http::download_client()?,
        release_url: release::LATEST_RELEASE_URL.to_string(),
        current: this_version()?,
        platform: Platform::current(),
    };
    if args.check {
        return updater.check(ctx, args.json).await;
    }
    replaceable(cfg!(debug_assertions))?;
    updater.install(ctx, &installed_program()?).await
}

/// Whether this build may replace itself. One made for development sits in
/// a build directory and is somebody's work in progress: a release does not
/// land on top of it. 3.x called such a build `vdev`, compared that as
/// version 0 and installed over it.
fn replaceable(development_build: bool) -> Result<(), Failure> {
    if development_build {
        return Err(
            Failure::new("this is a development build, which `update` does not replace").with_hint(
                format!(
                    "`gpterminal update --check` reports the latest release; install one from {}",
                    release::RELEASES_PAGE
                ),
            ),
        );
    }
    Ok(())
}

/// The version of this build.
fn this_version() -> Result<Version, Failure> {
    let version = env!("CARGO_PKG_VERSION");
    Version::parse(version).ok_or_else(|| {
        Failure::new(format!(
            "this build calls itself {version}, which cannot be compared with a release"
        ))
        .with_hint(format!("install a release from {}", release::RELEASES_PAGE))
    })
}

/// The file this program runs from, links resolved: the one to replace.
fn installed_program() -> Result<PathBuf, Failure> {
    std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| {
            Failure::new("cannot tell where this program is installed")
                .with_hint(format!(
                    "install the release by hand from {}",
                    release::RELEASES_PAGE
                ))
                .with_source(error)
        })
}

struct Updater {
    http: reqwest::Client,
    release_url: String,
    current: Version,
    /// `None` on a platform no release is built for.
    platform: Option<Platform>,
}

/// `update --check --json`.
#[derive(Debug, Serialize)]
struct CheckReport<'r> {
    current: String,
    latest: String,
    /// The latest release is newer than this build.
    available: bool,
    /// The release notes, as the release has them.
    notes: &'r str,
    /// The archive for this platform; `null` when the release has none.
    download_url: Option<&'r str>,
    release_url: &'r str,
}

impl Updater {
    async fn latest(&self, ctx: &Ctx) -> Result<Release, Failure> {
        let _spinner = Spinner::start(&ctx.term, "looking for the latest release");
        release::latest(
            &self.http,
            &self.release_url,
            &ctx.clock,
            &ctx.interrupts.token(),
        )
        .await
    }

    /// What to say when there is nothing to install.
    fn nothing_newer(&self, release: &Release) -> Status {
        if release.version == self.current {
            Status::success(format!(
                "{DISPLAY_NAME} {} is the latest release",
                self.current
            ))
        } else {
            Status::success(format!(
                "{DISPLAY_NAME} {} is newer than the latest release, {}",
                self.current, release.version
            ))
        }
    }

    fn newer(&self, release: &Release) -> String {
        format!(
            "{DISPLAY_NAME} {} is available (this is {})",
            release.version, self.current
        )
    }

    async fn check(&self, ctx: &Ctx, json: bool) -> anyhow::Result<ExitCode> {
        let release = self.latest(ctx).await?;
        let available = release.version > self.current;
        let out = ctx.term.out();
        if json {
            let report = CheckReport {
                current: self.current.to_string(),
                latest: release.version.to_string(),
                available,
                notes: &release.notes,
                download_url: self
                    .platform
                    .and_then(|platform| release.asset(&platform.archive()))
                    .map(|asset| asset.url.as_str()),
                release_url: &release.page,
            };
            json::print(&out, &report)?;
        } else if available {
            out.line(self.newer(&release))?;
            if !release.notes.is_empty() {
                out.show(&Heading::new("Release notes"))?;
                out.text(markdown::render(
                    &release.notes,
                    &out.caps(),
                    ctx.term.theme_mode(),
                ))?;
            }
            ctx.term
                .err()
                .show(&Status::info("`gpterminal update` installs it"))?;
        } else {
            out.show(&self.nothing_newer(&release))?;
        }
        Ok(ExitCode::SUCCESS)
    }

    async fn install(&self, ctx: &Ctx, executable: &Path) -> anyhow::Result<ExitCode> {
        let release = self.latest(ctx).await?;
        let out = ctx.term.out();
        let err = ctx.term.err();
        if release.version <= self.current {
            out.show(&self.nothing_newer(&release))?;
            return Ok(ExitCode::SUCCESS);
        }
        let platform = self.platform.ok_or_else(|| {
            Failure::new(format!(
                "no release is built for {} on {}",
                std::env::consts::OS,
                std::env::consts::ARCH
            ))
            .with_hint(format!(
                "build {} from source: {}",
                release.version, release.page
            ))
        })?;
        err.show(&Status::info(self.newer(&release)))?;

        let version = release.version.to_string();
        let installed = {
            let spinner =
                Spinner::start(&ctx.term, format!("downloading {DISPLAY_NAME} {version}"));
            let show = |step: Step| spinner.set_label(label(step, &version));
            install::install(
                &self.http,
                &release,
                platform,
                executable,
                &show,
                &ctx.interrupts.token(),
            )
            .await?
        };
        out.show(&Status::success(format!(
            "updated {DISPLAY_NAME} {} to {version}",
            self.current
        )))?;
        err.show(&Status::info(format!(
            "the previous version is kept as {}",
            installed.previous.display()
        )))?;
        err.show(&Status::info(format!("what changed: {}", release.page)))?;
        Ok(ExitCode::SUCCESS)
    }
}

/// What the spinner says during `step`.
fn label(step: Step, version: &str) -> String {
    const MEGABYTE: f64 = 1_000_000.0;
    match step {
        Step::Downloading {
            received,
            total: Some(total),
        } => format!(
            "downloading {DISPLAY_NAME} {version}, {:.1} of {:.1} MB",
            received as f64 / MEGABYTE,
            total as f64 / MEGABYTE
        ),
        Step::Downloading {
            received,
            total: None,
        } => format!(
            "downloading {DISPLAY_NAME} {version}, {:.1} MB",
            received as f64 / MEGABYTE
        ),
        Step::Verifying => format!("verifying {DISPLAY_NAME} {version}"),
        Step::Installing => format!("installing {DISPLAY_NAME} {version}"),
    }
}

#[cfg(test)]
mod tests;
