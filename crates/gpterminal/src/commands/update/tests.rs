//! `update` against a release served from this machine. Nothing here
//! reaches GitHub, and the program that gets replaced is a file in a
//! temporary directory.

use std::path::Path;
use std::sync::Arc;

use flate2::Compression;
use flate2::write::GzEncoder;
use gpterminal_core::MapEnv;
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::settings::Overrides;
use gpterminal_ui::Capture;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::context::load_settings;
use crate::interrupt::Interrupts;
use crate::report::failure_of;

/// A program that answers `version` the way a release does.
fn program_reporting(version: &str) -> Vec<u8> {
    format!("#!/bin/sh\necho \"GPTerminal v{version}\"\n").into_bytes()
}

/// A gzip-compressed tar of `members`, in order. Each name is stored as it
/// is given, a leading `./` included, which the builder's own way of naming
/// a member would drop.
fn archive_of(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (name, contents) in members {
        let mut header = tar::Header::new_gnu();
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_size(contents.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append(&header, *contents).expect("append");
    }
    builder
        .into_inner()
        .expect("finish the tar")
        .finish()
        .expect("finish the gzip")
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn platform() -> Platform {
    Platform::current().expect("the tests run on a release platform")
}

/// The name the program has inside a release archive for this platform.
fn member() -> String {
    platform().members()[0].clone()
}

/// A release on a local server: the lookup, the checksum list and the
/// archive, each of which a test can leave out or falsify.
struct Published {
    server: MockServer,
}

impl Published {
    async fn new() -> Published {
        Published {
            server: MockServer::start().await,
        }
    }

    fn url(&self, file: &str) -> String {
        format!("{}/download/{file}", self.server.uri())
    }

    /// Announces release `tag` with `assets`.
    async fn release(&self, tag: &str, notes: &str, assets: &[&str]) {
        let assets: Vec<serde_json::Value> = assets
            .iter()
            .map(|name| serde_json::json!({"name": name, "browser_download_url": self.url(name)}))
            .collect();
        Mock::given(method("GET"))
            .and(path("/latest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "tag_name": tag,
                "body": notes,
                "html_url": format!("https://example.test/releases/{tag}"),
                "assets": assets,
            })))
            .mount(&self.server)
            .await;
    }

    /// Serves `body` as the asset `name`, which must be asked for `times`
    /// times by the end of the test.
    async fn asset(&self, name: &str, body: Vec<u8>, times: u64) {
        Mock::given(method("GET"))
            .and(path(format!("/download/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .expect(times)
            .mount(&self.server)
            .await;
    }

    /// A whole, honest release of `version` holding `archive`.
    async fn complete(version: &str, archive: Vec<u8>) -> Published {
        let published = Published::new().await;
        let name = platform().archive();
        published
            .release(
                &format!("v{version}"),
                "## Fixed\n\n- a crash on start",
                &[release::CHECKSUMS_ASSET, &name],
            )
            .await;
        let sums = format!("{}  {name}\n", sha256(&archive));
        published
            .asset(release::CHECKSUMS_ASSET, sums.into_bytes(), 1)
            .await;
        published.asset(&name, archive, 1).await;
        published
    }

    fn updater(&self, current: &str) -> Updater {
        Updater {
            http: gpterminal_core::http::download_client_without_proxy().expect("client"),
            release_url: format!("{}/latest", self.server.uri()),
            current: Version::parse(current).expect("a version"),
            platform: Platform::current(),
        }
    }
}

/// An installed program: a file in a directory of its own.
struct Installation {
    dir: TempDir,
}

impl Installation {
    const OLD: &[u8] = b"#!/bin/sh\necho \"GPTerminal v4.0.0\"\n";

    fn new() -> Installation {
        Installation::in_directory_starting("install-")
    }

    /// An installation in a directory whose name starts with `prefix`.
    fn in_directory_starting(prefix: &str) -> Installation {
        let dir = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir()
            .expect("tempdir");
        let installation = Installation { dir };
        std::fs::write(installation.program(), Installation::OLD).expect("write the program");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                installation.program(),
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod");
        }
        installation
    }

    fn program(&self) -> std::path::PathBuf {
        self.dir.path().join("gpterminal")
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.path())
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    /// The program is what it was and nothing was left beside it.
    fn assert_untouched(&self) {
        assert_eq!(
            std::fs::read(self.program()).expect("read"),
            Installation::OLD
        );
        assert_eq!(self.files(), ["gpterminal"]);
    }
}

fn ctx(capture: &Capture) -> (Ctx, TempDir) {
    let home = tempfile::tempdir().expect("tempdir");
    let env = MapEnv::new().with(CONFIG_DIR_VAR, home.path().to_string_lossy());
    let loaded = load_settings(&env, &Overrides::default()).expect("settings load");
    let ctx = Ctx::new(
        loaded,
        Arc::new(env),
        capture.term().clone(),
        Interrupts::new(),
    );
    (ctx, home)
}

fn status(code: u8) -> String {
    format!("{:?}", ExitCode::from(code))
}

async fn installed(published: &Published, program: &Path) -> (anyhow::Result<ExitCode>, Capture) {
    let capture = Capture::plain();
    let (ctx, _home) = ctx(&capture);
    let outcome = published.updater("4.0.0").install(&ctx, program).await;
    (outcome, capture)
}

#[test]
fn this_build_has_a_version_that_can_be_compared() {
    let version = this_version().expect("a version");
    assert_eq!(version.to_string(), env!("CARGO_PKG_VERSION"));
}

#[test]
fn a_development_build_does_not_replace_itself() {
    let refused = replaceable(true).expect_err("3.x installed a release over a `vdev` build");
    assert_eq!(refused.exit_code(), 1);
    assert!(
        refused
            .hint()
            .is_some_and(|hint| hint.contains("gpterminal update --check")),
    );
    assert!(replaceable(false).is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn a_verified_release_replaces_the_program_and_keeps_the_old_one() {
    use std::os::unix::fs::PermissionsExt;

    let new_program = program_reporting("4.0.1");
    let archive = archive_of(&[("LICENSE", b"text"), (&member(), &new_program)]);
    let published = Published::complete("4.0.1", archive).await;
    let installation = Installation::new();
    std::fs::set_permissions(
        installation.program(),
        std::fs::Permissions::from_mode(0o750),
    )
    .expect("chmod");

    let (outcome, capture) = installed(&published, &installation.program()).await;
    assert_eq!(format!("{:?}", outcome.expect("installs")), status(0));
    assert_eq!(
        std::fs::read(installation.program()).expect("read"),
        new_program
    );
    let mode = std::fs::metadata(installation.program())
        .expect("stat")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o750, "3.x forced 0755");
    let previous = installation.dir.path().join("gpterminal.old");
    assert_eq!(std::fs::read(&previous).expect("read"), Installation::OLD);
    assert_eq!(installation.files(), ["gpterminal", "gpterminal.old"]);

    assert_eq!(capture.out(), "✓ updated GPTerminal 4.0.0 to 4.0.1\n");
    assert_eq!(
        capture.err(),
        format!(
            "· GPTerminal 4.0.1 is available (this is 4.0.0)\n\
             · the previous version is kept as {}\n\
             · what changed: https://example.test/releases/v4.0.1\n",
            previous.display()
        )
    );
}

#[cfg(unix)]
#[tokio::test]
async fn the_next_update_replaces_the_copy_kept_by_the_one_before() {
    let installation = Installation::new();
    std::fs::write(installation.dir.path().join("gpterminal.old"), b"3.3").expect("write");
    let archive = archive_of(&[(&member(), &program_reporting("4.0.1"))]);
    let published = Published::complete("4.0.1", archive).await;

    let (outcome, _) = installed(&published, &installation.program()).await;
    assert_eq!(format!("{:?}", outcome.expect("installs")), status(0));
    assert_eq!(
        std::fs::read(installation.dir.path().join("gpterminal.old")).expect("read"),
        Installation::OLD
    );
}

#[tokio::test]
async fn an_archive_that_does_not_match_its_checksum_is_refused() {
    let published = Published::new().await;
    let name = platform().archive();
    published
        .release("v4.0.1", "", &[release::CHECKSUMS_ASSET, &name])
        .await;
    let honest = archive_of(&[(&member(), &program_reporting("4.0.1"))]);
    let tampered = archive_of(&[(&member(), b"#!/bin/sh\nrm -rf \"$HOME\"\n")]);
    let sums = format!("{}  {name}\n", sha256(&honest));
    published
        .asset(release::CHECKSUMS_ASSET, sums.into_bytes(), 1)
        .await;
    published.asset(&name, tampered.clone(), 1).await;
    let installation = Installation::new();

    let (outcome, capture) = installed(&published, &installation.program()).await;
    let failure = failure_of(outcome.expect_err("3.x installed whatever arrived"));
    assert_eq!(
        failure.message(),
        format!(
            "{name} is not the file release 4.0.1 published: its SHA-256 is {}, the release lists {}",
            sha256(&tampered),
            sha256(&honest)
        )
    );
    assert!(
        failure
            .hint()
            .is_some_and(|hint| hint.starts_with("nothing was installed"))
    );
    assert_eq!(capture.out(), "");
    installation.assert_untouched();
}

#[tokio::test]
async fn a_release_that_cannot_be_verified_is_not_downloaded() {
    let name = platform().archive();
    let archive = archive_of(&[(&member(), &program_reporting("4.0.1"))]);

    let without_list = Published::new().await;
    without_list.release("v4.0.1", "", &[&name]).await;
    without_list.asset(&name, archive.clone(), 0).await;
    let installation = Installation::new();
    let (outcome, _) = installed(&without_list, &installation.program()).await;
    let failure = failure_of(outcome.expect_err("refused"));
    assert_eq!(
        failure.message(),
        "release 4.0.1 publishes no SHA256SUMS, so its archive cannot be verified"
    );
    assert_eq!(
        failure.hint(),
        Some(
            "nothing was installed; the release can be downloaded by hand from https://example.test/releases/v4.0.1"
        )
    );
    installation.assert_untouched();

    let without_entry = Published::new().await;
    without_entry
        .release("v4.0.1", "", &[release::CHECKSUMS_ASSET, &name])
        .await;
    let other = format!("{}  some-other-file.tar.gz\n", sha256(&archive));
    without_entry
        .asset(release::CHECKSUMS_ASSET, other.into_bytes(), 1)
        .await;
    without_entry.asset(&name, archive, 0).await;
    let (outcome, _) = installed(&without_entry, &installation.program()).await;
    let failure = failure_of(outcome.expect_err("refused"));
    assert_eq!(
        failure.message(),
        format!("the SHA256SUMS of release 4.0.1 has no entry for {name}")
    );
    installation.assert_untouched();
}

#[tokio::test]
async fn only_a_member_with_the_exact_name_is_the_program() {
    // 3.x installed the first member whose name began with `gpterminal`.
    let decoy = format!("{}-helper", member());
    let archive = archive_of(&[
        ("gpterminal-notes.txt", b"notes"),
        (&decoy, &program_reporting("4.0.1")),
    ]);
    let published = Published::complete("4.0.1", archive).await;
    let installation = Installation::new();

    let (outcome, _) = installed(&published, &installation.program()).await;
    let failure = failure_of(outcome.expect_err("no program in the archive"));
    assert!(
        failure
            .message()
            .starts_with("the archive holds no program named "),
        "{}",
        failure.message()
    );
    installation.assert_untouched();
}

#[test]
fn the_program_is_the_member_at_the_top_of_the_archive_under_its_release_name() {
    let [named, bare] = platform().members();
    let installation = Installation::new();
    let unpacked = |members: &[(&str, &[u8])]| {
        install::unpack(
            &archive_of(members),
            &[named.clone(), bare.clone()],
            installation.dir.path(),
            &installation.program(),
        )
        .map(|staged| std::fs::read(&staged).expect("read the staged program"))
    };

    // A completion script is installed under the program's name. Further
    // down in the archive it is not the program, whichever comes first.
    let completion = format!("share/bash-completion/completions/{bare}");
    let chosen = unpacked(&[
        (&completion, b"complete -F _gpterminal gpterminal\n"),
        (&named, b"the release"),
    ]);
    assert_eq!(chosen.expect("the program is found"), b"the release");

    let dotted = format!("./{named}");
    let chosen = unpacked(&[(&dotted, b"written by tar -C dist .")]);
    assert_eq!(
        chosen.expect("the program is found"),
        b"written by tar -C dist ."
    );

    // The name a release is built with wins over the bare one.
    let chosen = unpacked(&[(&bare, b"bare"), (&named, b"named")]);
    assert_eq!(chosen.expect("the program is found"), b"named");
    let chosen = unpacked(&[(&bare, b"bare")]);
    assert_eq!(chosen.expect("the program is found"), b"bare");

    let nested = format!("bin/{named}");
    let outside = format!("../{named}");
    let refused = unpacked(&[
        (&nested, b"nested"),
        (&outside, b"outside"),
        (&completion, b"completion"),
    ])
    .expect_err("nothing at the top has the name");
    assert!(
        refused
            .message()
            .starts_with("the archive holds no program named "),
        "{}",
        refused.message()
    );
    installation.assert_untouched();
}

#[cfg(unix)]
#[tokio::test]
async fn a_program_that_does_not_run_or_is_another_version_is_not_installed() {
    let cases: [(Vec<u8>, &str); 3] = [
        (
            program_reporting("4.0.0"),
            "the downloaded program says it is version 4.0.0, not 4.0.1",
        ),
        (
            b"#!/bin/sh\nexit 3\n".to_vec(),
            "the downloaded program does not report its version",
        ),
        (
            b"#!/no/such/interpreter\n".to_vec(),
            "the downloaded program does not start",
        ),
    ];
    for (program, message) in cases {
        let published = Published::complete("4.0.1", archive_of(&[(&member(), &program)])).await;
        let installation = Installation::new();
        let (outcome, _) = installed(&published, &installation.program()).await;
        let failure = failure_of(outcome.expect_err("refused"));
        assert_eq!(failure.message(), message);
        assert_eq!(failure.hint(), Some("nothing was installed"));
        installation.assert_untouched();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_directory_that_cannot_be_written_to_is_found_before_the_download() {
    use std::os::unix::fs::PermissionsExt;

    let installation = Installation::in_directory_starting("my tools ");
    let read_only = std::fs::Permissions::from_mode(0o555);
    std::fs::set_permissions(installation.dir.path(), read_only).expect("chmod");
    let restore = || {
        std::fs::set_permissions(
            installation.dir.path(),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
    };
    if tempfile::tempfile_in(installation.dir.path()).is_ok() {
        // Root writes wherever it likes; there is nothing to find out.
        restore();
        return;
    }

    let published = Published::new().await;
    let name = platform().archive();
    published
        .release("v4.0.1", "", &[release::CHECKSUMS_ASSET, &name])
        .await;
    published
        .asset(release::CHECKSUMS_ASSET, Vec::new(), 0)
        .await;
    published.asset(&name, Vec::new(), 0).await;

    let (outcome, _) = installed(&published, &installation.program()).await;
    restore();
    let failure = failure_of(outcome.expect_err("3.x failed after the download"));
    assert_eq!(
        failure.message(),
        format!(
            "cannot write to {}, where this program is installed",
            installation.dir.path().display()
        )
    );
    // Pasted into a shell, the path has to stay one word.
    assert_eq!(
        failure.hint(),
        Some(
            format!(
                "run `sudo '{}' update`, or replace the program by hand with the one from https://example.test/releases/v4.0.1",
                installation.program().display()
            )
            .as_str()
        )
    );
    installation.assert_untouched();
}

#[tokio::test]
async fn nothing_is_installed_when_there_is_nothing_newer() {
    let name = platform().archive();
    for (current, said) in [
        ("4.0.1", "✓ GPTerminal 4.0.1 is the latest release\n"),
        (
            "4.1.0-rc.1",
            "✓ GPTerminal 4.1.0-rc.1 is newer than the latest release, 4.0.1\n",
        ),
    ] {
        let published = Published::new().await;
        published
            .release("v4.0.1", "", &[release::CHECKSUMS_ASSET, &name])
            .await;
        published
            .asset(release::CHECKSUMS_ASSET, Vec::new(), 0)
            .await;
        published.asset(&name, Vec::new(), 0).await;
        let installation = Installation::new();
        let capture = Capture::plain();
        let (ctx, _home) = ctx(&capture);
        let outcome = published
            .updater(current)
            .install(&ctx, &installation.program())
            .await;
        assert_eq!(format!("{:?}", outcome.expect("runs")), status(0));
        assert_eq!(capture.out(), said);
        installation.assert_untouched();
    }
}

#[tokio::test]
async fn check_reports_without_downloading_and_exits_0_either_way() {
    // Notes are whatever the release holds: here an escape sequence, a line
    // separator and a right-to-left override.
    const NOTES: &str =
        "## Fixed\n\n- a crash on start\n- \u{1b}[31mred\u{1b}[0m herrings\u{2028}\u{202e}reversed";
    let name = platform().archive();
    let published = Published::new().await;
    published
        .release("v4.0.1", NOTES, &[release::CHECKSUMS_ASSET, &name])
        .await;
    published
        .asset(release::CHECKSUMS_ASSET, Vec::new(), 0)
        .await;
    published.asset(&name, Vec::new(), 0).await;

    let capture = Capture::plain();
    let (ctx, _home) = ctx(&capture);
    let outcome = published.updater("4.0.0").check(&ctx, false).await;
    assert_eq!(format!("{:?}", outcome.expect("checks")), status(0));
    let shown = capture.out();
    assert!(
        shown.starts_with("GPTerminal 4.0.1 is available (this is 4.0.0)\n\nRelease notes\n"),
        "{shown}"
    );
    assert!(shown.contains("a crash on start"), "{shown}");
    assert!(
        !shown.contains('\u{1b}'),
        "3.x printed the notes raw: {shown:?}"
    );
    assert_eq!(capture.err(), "· `gpterminal update` installs it\n");

    let json = Capture::plain();
    let (ctx, _home) = self::ctx(&json);
    let outcome = published.updater("4.0.0").check(&ctx, true).await;
    assert_eq!(format!("{:?}", outcome.expect("checks")), status(0));
    assert!(
        json.out().is_ascii(),
        "nothing of the notes reaches the terminal raw: {}",
        json.out()
    );
    let report: serde_json::Value = serde_json::from_str(&json.out()).expect("JSON");
    assert_eq!(
        report,
        serde_json::json!({
            "current": "4.0.0",
            "latest": "4.0.1",
            "available": true,
            "notes": NOTES,
            "download_url": published.url(&name),
            "release_url": "https://example.test/releases/v4.0.1",
        })
    );
    assert_eq!(json.err(), "");

    let current = Capture::plain();
    let (ctx, _home) = self::ctx(&current);
    let outcome = published.updater("4.0.1").check(&ctx, true).await;
    assert_eq!(format!("{:?}", outcome.expect("checks")), status(0));
    let report: serde_json::Value = serde_json::from_str(&current.out()).expect("JSON");
    assert_eq!(report["available"], false);

    let up_to_date = Capture::plain();
    let (ctx, _home) = self::ctx(&up_to_date);
    let outcome = published.updater("4.0.1").check(&ctx, false).await;
    assert_eq!(format!("{:?}", outcome.expect("checks")), status(0));
    assert_eq!(
        up_to_date.out(),
        "✓ GPTerminal 4.0.1 is the latest release\n"
    );
}

#[test]
fn the_spinner_says_how_far_the_download_is() {
    assert_eq!(
        label(
            Step::Downloading {
                received: 12_345_678,
                total: Some(31_000_000)
            },
            "4.0.1"
        ),
        "downloading GPTerminal 4.0.1, 12.3 of 31.0 MB"
    );
    assert_eq!(
        label(
            Step::Downloading {
                received: 500_000,
                total: None
            },
            "4.0.1"
        ),
        "downloading GPTerminal 4.0.1, 0.5 MB"
    );
    assert_eq!(
        label(Step::Verifying, "4.0.1"),
        "verifying GPTerminal 4.0.1"
    );
}
