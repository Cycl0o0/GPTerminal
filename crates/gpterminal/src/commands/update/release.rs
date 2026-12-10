//! The latest release as GitHub describes it, and the names of what a
//! release holds for one platform.
//!
//! Asset and member names are the ones every 3.x binary looks for, so they
//! use Go's words for the operating system and the processor
//! (`gpterminal-darwin-arm64.tar.gz`), not Rust's.

use gpterminal_core::system::Timestamp;
use gpterminal_core::{Clock, Failure};
use reqwest::StatusCode;
use reqwest::header::{ACCEPT, HeaderMap};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::version::Version;

/// Where the latest release is looked up.
pub(super) const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/Cycl0o0/GPTerminal/releases/latest";

/// Where a person finds the releases.
pub(super) const RELEASES_PAGE: &str = "https://github.com/Cycl0o0/GPTerminal/releases";

/// The asset a release lists the SHA-256 of its archives in, one
/// `<hex>  <name>` line each, as `sha256sum` writes them.
pub(super) const CHECKSUMS_ASSET: &str = "SHA256SUMS";

/// The most that is read of an answer of the API or of the checksum list.
const MAX_SMALL_BODY: usize = 1024 * 1024;

#[derive(Debug, Deserialize)]
struct ReleaseBody {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct Asset {
    pub name: String,
    #[serde(rename = "browser_download_url")]
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Release {
    pub version: Version,
    /// The release notes, as markdown.
    pub notes: String,
    /// The release's page, for a person.
    pub page: String,
    assets: Vec<Asset>,
}

impl Release {
    pub(super) fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|asset| asset.name == name)
    }
}

/// The platform a build runs on, in the words of the release assets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Platform {
    os: &'static str,
    arch: &'static str,
}

impl Platform {
    /// The platform of this build; `None` where no release is published.
    pub(super) fn current() -> Option<Platform> {
        Platform::of(std::env::consts::OS, std::env::consts::ARCH)
    }

    /// From Rust's names (`macos`, `aarch64`) to the assets' (`darwin`,
    /// `arm64`).
    fn of(os: &str, arch: &str) -> Option<Platform> {
        let os = match os {
            "linux" => "linux",
            "macos" => "darwin",
            "windows" => "windows",
            _ => return None,
        };
        let arch = match arch {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            _ => return None,
        };
        Some(Platform { os, arch })
    }

    /// `gpterminal-darwin-arm64.tar.gz`: a gzip-compressed tar on every
    /// platform, Windows included.
    pub(super) fn archive(self) -> String {
        format!("gpterminal-{}-{}.tar.gz", self.os, self.arch)
    }

    /// The paths the executable may have inside the archive, exactly and
    /// at its top, the one a release is built with first. 3.x installed the
    /// first member whose name merely began with `gpterminal`.
    pub(super) fn members(self) -> [String; 2] {
        let extension = if self.os == "windows" { ".exe" } else { "" };
        [
            format!("gpterminal-{}-{}{extension}", self.os, self.arch),
            format!("gpterminal{extension}"),
        ]
    }
}

/// Asks GitHub for the latest release. The request carries no credential
/// and the `User-Agent` GitHub's API insists on.
pub(super) async fn latest(
    http: &reqwest::Client,
    url: &str,
    clock: &Clock,
    cancel: &CancellationToken,
) -> Result<Release, Failure> {
    let unreachable = |error: reqwest::Error| {
        Failure::new("cannot reach GitHub to look for a release")
            .with_hint(format!(
                "check the connection; the releases are also at {RELEASES_PAGE}"
            ))
            .with_source(error.without_url())
    };
    let request = http
        .get(url)
        .header(ACCEPT, "application/vnd.github+json")
        .send();
    let response = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Failure::interrupted()),
        response = request => response.map_err(unreachable)?,
    };
    let status = response.status();
    if !status.is_success() {
        return Err(refusal(status, response.headers(), clock));
    }
    let body = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Failure::interrupted()),
        body = small_body(response) => body.map_err(unreachable)?,
    };
    read(&body)
}

/// What GitHub's answer is when it is not the release.
fn refusal(status: StatusCode, headers: &HeaderMap, clock: &Clock) -> Failure {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let out_of_requests = matches!(
        status,
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
    ) && header("x-ratelimit-remaining") == Some("0");
    if out_of_requests {
        // An address gets sixty requests an hour without a credential, and
        // a whole office may share one address.
        let until = header("x-ratelimit-reset")
            .and_then(|seconds| seconds.parse().ok())
            .and_then(Timestamp::from_unix_seconds)
            .map(|at| clock.local(at).clock());
        let hint = match until {
            Some(until) => format!("try again after {until}, or download from {RELEASES_PAGE}"),
            None => format!("try again in an hour, or download from {RELEASES_PAGE}"),
        };
        return Failure::new(
            "GitHub takes no more release lookups from this network address for now",
        )
        .with_hint(hint);
    }
    if status == StatusCode::NOT_FOUND {
        return Failure::new("no release has been published yet")
            .with_hint(format!("see {RELEASES_PAGE}"));
    }
    Failure::new(format!("GitHub answered {status} to the release lookup"))
        .with_hint(format!("try again later, or download from {RELEASES_PAGE}"))
}

fn read(body: &[u8]) -> Result<Release, Failure> {
    let release: ReleaseBody = serde_json::from_slice(body).map_err(|error| {
        Failure::new("cannot read GitHub's description of the latest release").with_source(error)
    })?;
    let version = Version::parse(&release.tag_name).ok_or_else(|| {
        Failure::new(format!(
            "the latest release is tagged {:?}, which is not a version this build can compare",
            release.tag_name
        ))
        .with_hint(format!("see {RELEASES_PAGE}"))
    })?;
    Ok(Release {
        version,
        notes: release.body.unwrap_or_default().trim().to_string(),
        page: release
            .html_url
            .unwrap_or_else(|| RELEASES_PAGE.to_string()),
        assets: release.assets,
    })
}

/// The body of a response that is known to be short, cut where it is not.
async fn small_body(mut response: reqwest::Response) -> Result<Vec<u8>, reqwest::Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let room = MAX_SMALL_BODY - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if body.len() == MAX_SMALL_BODY {
            break;
        }
    }
    Ok(body)
}

/// Downloads the release's checksum list and returns the SHA-256 it gives
/// for `archive`, in lower-case hex.
///
/// A release without the list, or a list without the archive, is a refusal:
/// this build installs nothing it cannot verify.
pub(super) async fn published_checksum(
    http: &reqwest::Client,
    release: &Release,
    archive: &str,
    cancel: &CancellationToken,
) -> Result<String, Failure> {
    let unverifiable = |what: String| {
        Failure::new(what).with_hint(format!(
            "nothing was installed; the release can be downloaded by hand from {}",
            release.page
        ))
    };
    let Some(list) = release.asset(CHECKSUMS_ASSET) else {
        return Err(unverifiable(format!(
            "release {} publishes no {CHECKSUMS_ASSET}, so its archive cannot be verified",
            release.version
        )));
    };
    let failed = |error: reqwest::Error| {
        Failure::new(format!("cannot download {CHECKSUMS_ASSET}")).with_source(error.without_url())
    };
    let fetch = async {
        let response = http.get(&list.url).send().await?.error_for_status()?;
        small_body(response).await
    };
    let body = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Failure::interrupted()),
        body = fetch => body.map_err(failed)?,
    };
    checksum_of(&String::from_utf8_lossy(&body), archive).ok_or_else(|| {
        unverifiable(format!(
            "the {CHECKSUMS_ASSET} of release {} has no entry for {archive}",
            release.version
        ))
    })
}

/// The digest `list` gives for the file `name`: a line of 64 hex digits,
/// blanks, an optional `*` (binary mode) and the name.
fn checksum_of(list: &str, name: &str) -> Option<String> {
    list.lines().find_map(|line| {
        let (digest, file) = line.trim().split_once(char::is_whitespace)?;
        let file = file.trim_start();
        let file = file.strip_prefix('*').unwrap_or(file);
        let is_digest = digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit());
        (is_digest && file == name).then(|| digest.to_ascii_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{header, header_regex, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn client() -> reqwest::Client {
        gpterminal_core::http::download_client_without_proxy().expect("client")
    }

    fn clock() -> Clock {
        Clock::fixed(Timestamp::parse("2026-12-09T08:00:00Z").expect("timestamp"))
    }

    async fn looked_up(response: ResponseTemplate) -> Result<Release, Failure> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/latest"))
            .respond_with(response)
            .mount(&server)
            .await;
        latest(
            &client(),
            &format!("{}/latest", server.uri()),
            &clock(),
            &CancellationToken::new(),
        )
        .await
    }

    #[test]
    fn assets_are_named_in_gos_words_for_every_platform_3x_published() {
        let names: Vec<String> = [
            ("linux", "x86_64"),
            ("linux", "aarch64"),
            ("macos", "x86_64"),
            ("macos", "aarch64"),
            ("windows", "x86_64"),
            ("windows", "aarch64"),
        ]
        .iter()
        .map(|(os, arch)| Platform::of(os, arch).expect("published").archive())
        .collect();
        assert_eq!(
            names,
            [
                "gpterminal-linux-amd64.tar.gz",
                "gpterminal-linux-arm64.tar.gz",
                "gpterminal-darwin-amd64.tar.gz",
                "gpterminal-darwin-arm64.tar.gz",
                "gpterminal-windows-amd64.tar.gz",
                "gpterminal-windows-arm64.tar.gz",
            ]
        );
        assert_eq!(
            Platform::of("windows", "x86_64")
                .expect("published")
                .members(),
            ["gpterminal-windows-amd64.exe", "gpterminal.exe"]
        );
        assert_eq!(
            Platform::of("macos", "aarch64")
                .expect("published")
                .members(),
            ["gpterminal-darwin-arm64", "gpterminal"]
        );
        assert_eq!(Platform::of("freebsd", "x86_64"), None);
        assert_eq!(Platform::of("linux", "riscv64"), None);
        assert!(
            Platform::current().is_some(),
            "the tests run on a release platform"
        );
    }

    #[test]
    fn a_checksum_is_found_by_the_exact_file_name() {
        let a = "A".repeat(64);
        let b = "b".repeat(64);
        let list = format!(
            "{b}  gpterminal-linux-amd64.tar.gz.sig\n{a} *gpterminal-linux-amd64.tar.gz\nnot a line\n\
             {}  gpterminal-darwin-arm64.tar.gz\r\n",
            "c".repeat(63)
        );
        assert_eq!(
            checksum_of(&list, "gpterminal-linux-amd64.tar.gz"),
            Some("a".repeat(64))
        );
        assert_eq!(
            checksum_of(&list, "gpterminal-darwin-arm64.tar.gz"),
            None,
            "a digest of the wrong length is no digest"
        );
        assert_eq!(checksum_of(&list, "gpterminal-linux"), None);
    }

    #[tokio::test]
    async fn the_lookup_names_itself_to_github_and_reads_the_release() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/latest"))
            .and(header_regex("user-agent", "^GPTerminal/"))
            .and(header("accept", "application/vnd.github+json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "tag_name": "v4.0.1",
                "body": "\n## Fixed\n- a crash\n",
                "html_url": "https://example.test/releases/v4.0.1",
                "prerelease": false,
                "assets": [
                    {"name": "SHA256SUMS", "browser_download_url": "https://example.test/sums", "size": 300},
                    {"name": "gpterminal-linux-amd64.tar.gz", "browser_download_url": "https://example.test/linux"},
                ],
            })))
            .expect(1)
            .mount(&server)
            .await;
        let release = latest(
            &client(),
            &format!("{}/latest", server.uri()),
            &clock(),
            &CancellationToken::new(),
        )
        .await
        .expect("a release");
        assert_eq!(release.version.to_string(), "4.0.1");
        assert_eq!(release.notes, "## Fixed\n- a crash");
        assert_eq!(release.page, "https://example.test/releases/v4.0.1");
        assert_eq!(
            release
                .asset("gpterminal-linux-amd64.tar.gz")
                .map(|asset| asset.url.as_str()),
            Some("https://example.test/linux")
        );
        assert_eq!(release.asset("gpterminal-linux-amd64"), None);
    }

    #[tokio::test]
    async fn a_used_up_rate_limit_says_when_to_come_back() {
        let limited = ResponseTemplate::new(403)
            .insert_header("x-ratelimit-remaining", "0")
            // 2026-12-09T08:41:00Z
            .insert_header("x-ratelimit-reset", "1796805660")
            .set_body_json(
                serde_json::json!({"message": "API rate limit exceeded for 203.0.113.7."}),
            );
        let failure = looked_up(limited).await.expect_err("refused");
        assert_eq!(
            failure.message(),
            "GitHub takes no more release lookups from this network address for now"
        );
        assert_eq!(
            failure.hint(),
            Some(
                "try again after 08:41, or download from https://github.com/Cycl0o0/GPTerminal/releases"
            )
        );

        // 3.x: `GitHub API returned status 403`, whatever the reason.
        let forbidden = looked_up(ResponseTemplate::new(403))
            .await
            .expect_err("refused");
        assert_eq!(
            forbidden.message(),
            "GitHub answered 403 Forbidden to the release lookup"
        );
        let none = looked_up(ResponseTemplate::new(404))
            .await
            .expect_err("none");
        assert_eq!(none.message(), "no release has been published yet");
    }

    #[tokio::test]
    async fn an_answer_that_is_no_release_is_an_error_and_never_version_zero() {
        let garbled = looked_up(ResponseTemplate::new(200).set_body_string("<html>"))
            .await
            .expect_err("not JSON");
        assert_eq!(
            garbled.message(),
            "cannot read GitHub's description of the latest release"
        );
        let odd_tag = looked_up(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"tag_name": "nightly"})),
        )
        .await
        .expect_err("not a version");
        assert!(
            odd_tag
                .message()
                .starts_with("the latest release is tagged \"nightly\""),
            "{}",
            odd_tag.message()
        );
    }

    #[tokio::test]
    async fn a_cancelled_lookup_ends_as_an_interruption_without_a_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let failure = latest(&client(), &server.uri(), &clock(), &cancel)
            .await
            .expect_err("no release");
        assert_eq!(failure.exit_code(), 130);
    }
}
