//! Fetching what a URL names, for `read <url>`.
//!
//! The fetch is the agent's (`gpterminal_agent::web`): the same address
//! checks, connections pinned to the addresses that were checked, the same
//! proxy rules, and redirects followed one at a time. The user typed the
//! address, which approves its host. A redirect that leads to another host
//! on this machine or a private network (loopback, private, link-local and
//! reserved addresses) is followed only once the user approves that host,
//! and each further such host is asked about again, so a public page cannot
//! send the command into a router's admin page or a cloud's metadata
//! service and have what it finds uploaded to the provider. What comes back
//! is the body as served, read here.
//!
//! Nothing is sent with a credential. The network part of the fetch has a
//! time limit and the body a size limit; 3.x had neither and waited on a
//! silent server forever.

use std::time::Duration;

use encoding_rs::{Encoding, UTF_8, WINDOWS_1252};
use gpterminal_agent::ports::{PrivateTargets, WebFailure};
use gpterminal_agent::web::HttpWeb;
use gpterminal_core::Failure;
use reqwest::Url;
use tokio_util::sync::CancellationToken;

/// The largest body that is read, as in 3.x.
pub(super) const MAX_BODY_BYTES: usize = 25 * 1024 * 1024;

/// For the whole fetch, every redirect and the body. A question about a
/// redirect stops the clock: the fetch starts again once it is answered.
const TIMEOUT: Duration = Duration::from_secs(120);

/// How far into a document its own charset declaration is looked for. The
/// HTML standard has parsers look at the first 1024 bytes; pages put it
/// later than that.
const CHARSET_SEARCH_BYTES: usize = 4096;

#[derive(Debug)]
pub(super) struct Fetched {
    /// The media type the server named, in lower case and without its
    /// parameters; empty when it named none.
    pub media_type: String,
    /// The `charset` parameter of the content type.
    pub charset: Option<String>,
    pub body: Vec<u8>,
}

impl Fetched {
    /// Whether the body is an HTML document: by what the server says, or by
    /// how it starts when the server says nothing useful.
    pub(super) fn is_html(&self) -> bool {
        match self.media_type.as_str() {
            "text/html" | "application/xhtml+xml" => true,
            "" | "application/octet-stream" => {
                let start = &self.body[..self.body.len().min(512)];
                let start = String::from_utf8_lossy(start).to_ascii_lowercase();
                let start =
                    start.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
                start.starts_with("<!doctype html") || start.starts_with("<html")
            }
            _ => false,
        }
    }

    /// The body as text; `None` when it is binary.
    ///
    /// The encoding is the one a byte-order mark announces, else the
    /// charset of the content type, else the one an HTML document declares
    /// for itself, else UTF-8 when the body is valid UTF-8 and windows-1252
    /// when it is not, as browsers read a page that says nothing.
    pub(super) fn text(&self) -> Option<String> {
        let body = self.body.as_slice();
        let labelled = |label: &str| Encoding::for_label(label.as_bytes());
        let encoding = match Encoding::for_bom(body) {
            Some((encoding, _)) => encoding,
            None => {
                // Without a mark no text has a zero byte in any encoding a
                // page is served in.
                if body.contains(&0) {
                    return None;
                }
                self.charset
                    .as_deref()
                    .and_then(labelled)
                    .or_else(|| {
                        self.is_html()
                            .then(|| declared_charset(body).and_then(labelled))
                            .flatten()
                    })
                    .unwrap_or_else(|| {
                        if std::str::from_utf8(body).is_ok() {
                            UTF_8
                        } else {
                            WINDOWS_1252
                        }
                    })
            }
        };
        // `decode` takes the mark off and lets it overrule the encoding.
        let (text, _, _) = encoding.decode(body);
        Some(text.into_owned())
    }
}

/// The value of the first `charset=` in the start of a document, which is
/// how both forms of the `meta` element declare it.
fn declared_charset(body: &[u8]) -> Option<&str> {
    let start = &body[..body.len().min(CHARSET_SEARCH_BYTES)];
    let at = start
        .windows(b"charset".len())
        .position(|window| window.eq_ignore_ascii_case(b"charset"))?;
    let rest = start[at + b"charset".len()..].trim_ascii_start();
    let rest = rest.strip_prefix(b"=")?.trim_ascii_start();
    let rest = rest
        .strip_prefix(b"\"")
        .or(rest.strip_prefix(b"'"))
        .unwrap_or(rest);
    let end = rest
        .iter()
        .position(|byte| !(byte.is_ascii_alphanumeric() || b"-_:.".contains(byte)))
        .unwrap_or(rest.len());
    std::str::from_utf8(&rest[..end])
        .ok()
        .filter(|label| !label.is_empty())
}

/// Splits a `Content-Type` value into its media type, in lower case, and
/// its `charset` parameter.
fn content_type(value: &str) -> (String, Option<String>) {
    let mut parts = value.split(';');
    let media_type = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    let charset = parts.find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches(['"', '\'']).to_owned())
    });
    (media_type, charset)
}

/// Fetches `url` through `web`. `approve` is asked about each private
/// host a redirect leads to and the user did not type; it fails for one
/// that is not approved. The fetch then starts again from `url`, with that
/// host allowed too.
pub(super) async fn fetch(
    web: &HttpWeb,
    url: &str,
    cancel: &CancellationToken,
    mut approve: impl AsyncFnMut(&str) -> Result<(), Failure>,
) -> Result<Fetched, Failure> {
    let typed =
        Url::parse(url).map_err(|error| Failure::new(format!("{url} is not a URL: {error}")))?;
    let mut approved = vec![host_of(&typed)];
    loop {
        let allowed = PrivateTargets::Hosts(approved.clone());
        match web
            .download(url, &allowed, MAX_BODY_BYTES, TIMEOUT, cancel)
            .await
        {
            Ok(download) => {
                let (media_type, charset) = content_type(&download.content_type);
                return Ok(Fetched {
                    media_type,
                    charset,
                    body: download.body,
                });
            }
            Err(WebFailure::PrivateTarget { host }) => {
                approve(&host).await?;
                approved.push(host);
            }
            Err(WebFailure::Cancelled) => return Err(Failure::interrupted()),
            Err(WebFailure::Failed(reason)) => {
                return Err(Failure::new(format!("cannot fetch {url}: {reason}")));
            }
        }
    }
}

/// The host of `url` as the address check names it: an address without
/// brackets, a name in lower case.
fn host_of(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use gpterminal_core::MapEnv;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn served(media_type: &str, charset: Option<&str>, body: &[u8]) -> Fetched {
        Fetched {
            media_type: media_type.into(),
            charset: charset.map(str::to_owned),
            body: body.to_vec(),
        }
    }

    /// The agent's web, with no proxy whatever the environment of the test.
    fn web() -> HttpWeb {
        HttpWeb::new(&MapEnv::new()).unwrap()
    }

    async fn get(server: &MockServer, route: &str) -> Result<Fetched, Failure> {
        let url = format!("{}{route}", server.uri());
        fetch(&web(), &url, &CancellationToken::new(), refuse).await
    }

    /// An approver for a test that must not ask.
    async fn refuse(host: &str) -> Result<(), Failure> {
        panic!("{host} was asked about")
    }

    #[tokio::test]
    async fn a_page_arrives_with_its_type_and_charset_after_a_redirect() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/old"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/new"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/new"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("<p>caf\u{e9}</p>", "Text/HTML; Charset=\"utf-8\""),
            )
            .mount(&server)
            .await;

        let fetched = get(&server, "/old").await.unwrap();
        assert_eq!(fetched.media_type, "text/html");
        assert_eq!(fetched.charset.as_deref(), Some("utf-8"));
        assert!(fetched.is_html());
        assert_eq!(fetched.text().as_deref(), Some("<p>caf\u{e9}</p>"));
    }

    #[tokio::test]
    async fn an_error_status_and_an_oversized_body_are_failures() {
        let server = MockServer::start().await;
        Mock::given(path("/missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(path("/huge"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'a'; MAX_BODY_BYTES + 1]))
            .mount(&server)
            .await;
        Mock::given(path("/packed"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "br")
                    .set_body_bytes(vec![1, 2, 3]),
            )
            .mount(&server)
            .await;

        let missing = get(&server, "/missing").await.unwrap_err();
        assert!(
            missing.message().starts_with("cannot fetch ")
                && missing.message().contains("returned status 404 Not Found"),
            "{}",
            missing.message()
        );
        let huge = get(&server, "/huge").await.unwrap_err();
        assert!(
            huge.message().ends_with("/huge is larger than 25 MiB"),
            "{}",
            huge.message()
        );
        let packed = get(&server, "/packed").await.unwrap_err();
        assert!(packed.message().contains("br-compressed"));
    }

    #[tokio::test]
    async fn a_fetch_ends_when_the_command_is_interrupted_or_nothing_listens() {
        let server = MockServer::start().await;
        Mock::given(path("/slow"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(600)))
            .mount(&server)
            .await;
        let web = web();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let interrupted = fetch(&web, &format!("{}/slow", server.uri()), &cancel, refuse)
            .await
            .unwrap_err();
        assert_eq!(interrupted.exit_code(), 130);

        let refused = fetch(
            &web,
            "http://127.0.0.1:1/x",
            &CancellationToken::new(),
            refuse,
        )
        .await
        .unwrap_err();
        assert!(
            refused
                .message()
                .starts_with("cannot fetch http://127.0.0.1:1/x: fetch failed"),
            "{}",
            refused.message()
        );

        let not_a_url = fetch(&web, "http://", &CancellationToken::new(), refuse)
            .await
            .unwrap_err();
        assert!(not_a_url.message().starts_with("http:// is not a URL: "));
    }

    #[tokio::test]
    async fn a_redirect_to_another_private_host_is_followed_only_once_approved() {
        let server = MockServer::start().await;
        let port = server.address().port();
        Mock::given(path("/redirect"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("http://localhost:{port}/secret")),
            )
            .mount(&server)
            .await;
        Mock::given(path("/secret"))
            .respond_with(ResponseTemplate::new(200).set_body_string("INTERNAL"))
            .mount(&server)
            .await;
        let web = web();
        let url = format!("http://127.0.0.1:{port}/redirect");
        let mut asked = Vec::new();

        let refused = fetch(&web, &url, &CancellationToken::new(), async |host: &str| {
            asked.push(host.to_owned());
            Err(Failure::new(format!("{host} was not fetched")))
        })
        .await
        .unwrap_err();
        assert_eq!(refused.message(), "localhost was not fetched");
        assert_eq!(asked, ["localhost"]);
        let paths: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| request.url.path().to_owned())
            .collect();
        assert_eq!(
            paths,
            ["/redirect"],
            "nothing was sent to the host not approved"
        );

        let fetched = fetch(
            &web,
            &url,
            &CancellationToken::new(),
            async |_: &str| Ok(()),
        )
        .await
        .unwrap();
        assert_eq!(fetched.body, b"INTERNAL");
    }

    #[tokio::test]
    async fn redirects_end_after_the_limit() {
        let server = MockServer::start().await;
        Mock::given(path("/loop"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/loop"))
            .mount(&server)
            .await;
        let endless = get(&server, "/loop").await.unwrap_err();
        assert!(
            endless.message().contains("gave up after 10 redirects"),
            "{}",
            endless.message()
        );
    }

    #[test]
    fn a_body_is_decoded_by_what_announces_its_encoding() {
        let latin1 = b"<html><body>caf\xe9</body></html>";
        // The header's charset.
        assert_eq!(
            served("text/html", Some("ISO-8859-1"), latin1)
                .text()
                .unwrap(),
            "<html><body>caf\u{e9}</body></html>"
        );
        // The document's own declaration, in both forms.
        for declaration in [
            "<meta charset=\"windows-1251\">",
            "<meta http-equiv='Content-Type' content='text/html; charset = windows-1251'>",
        ] {
            let mut page = declaration.as_bytes().to_vec();
            page.extend_from_slice(b"\xcf\xf0\xe8\xe2\xe5\xf2");
            let text = served("text/html", None, &page).text().unwrap();
            assert!(text.ends_with("Привет"), "{text}");
        }
        // Nothing said: UTF-8 when it is, windows-1252 when it is not.
        assert_eq!(
            served("text/plain", None, "naïve".as_bytes())
                .text()
                .unwrap(),
            "naïve"
        );
        assert_eq!(
            served("text/plain", None, b"na\xefve").text().unwrap(),
            "naïve"
        );
        // A declaration in a body that is not HTML is only text.
        assert_eq!(
            served("text/plain", None, b"charset=utf-16 na\xefve")
                .text()
                .unwrap(),
            "charset=utf-16 naïve"
        );
        // A byte-order mark overrules the header.
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("hi".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(
            served("text/plain", Some("utf-8"), &utf16).text().unwrap(),
            "hi"
        );
        assert_eq!(served("", None, b"\x00\x01\x02").text(), None);
    }

    #[test]
    fn html_is_known_by_its_type_or_its_first_bytes() {
        assert!(served("application/xhtml+xml", None, b"").is_html());
        assert!(served("", None, b"\n<!DOCTYPE HTML><p>x").is_html());
        assert!(served("application/octet-stream", None, b"<html>").is_html());
        assert!(!served("text/plain", None, b"<html>").is_html());
        assert!(!served("", None, b"{\"a\":1}").is_html());
    }
}
