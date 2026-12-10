//! The HTTP clients every request goes through, and the one place that
//! decides which TLS stack is used.
//!
//! Windows uses the platform TLS (no C toolchain is needed to build there).
//! Everywhere else it is rustls with the ring provider and the operating
//! system's certificate verifier, so corporate roots installed on the
//! machine are honoured. Proxies come from the usual environment variables
//! (`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY`).
//!
//! There are two kinds of client, told apart by what a redirect may do.
//! [`client`] is for calls that carry a credential and never follows one:
//! a redirected request is sent again whole, and only `Authorization` and
//! cookies are left out on the way to another host, so a key in `x-api-key`
//! or `x-goog-api-key` and the conversation in the body would reach whatever
//! the redirect names. [`download_client`] is for release archives and web
//! pages, which redirect as a matter of course and are asked for without a
//! credential.

use std::time::Duration;

use reqwest::redirect::Policy;

pub const USER_AGENT: &str = concat!(
    "GPTerminal/",
    env!("CARGO_PKG_VERSION"),
    " (github.com/Cycl0o0/GPTerminal)"
);

/// How long a connection attempt may take.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a response may stay silent. It bounds the gap between two events
/// of a stream, not the whole response: a long answer is not a slow one.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(180);

/// How many redirects a [`download_client`] follows before the request
/// fails. It is what 3.x followed.
pub const MAX_REDIRECTS: usize = 10;

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("cannot set up the HTTP client: {0}")]
    Client(#[source] reqwest::Error),
    #[cfg(not(windows))]
    #[error("cannot set up TLS: {0}")]
    Tls(#[source] rustls::Error),
}

impl crate::error::Explain for HttpError {}

/// The client for API calls, which carry a credential. It follows no
/// redirect: a 3xx answer comes back as the response, for the caller to
/// report as an endpoint that is not the API. Build it once and clone it:
/// clones share one connection pool.
pub fn client() -> Result<reqwest::Client, HttpError> {
    builder(IDLE_TIMEOUT, Policy::none())
        .build()
        .map_err(HttpError::Client)
}

/// The same client, except that it ignores the proxies of the environment,
/// for tests that talk to a local mock server: a request to `127.0.0.1`
/// must not be handed to whatever proxy the machine running the tests has
/// configured.
#[cfg(any(test, feature = "test-util"))]
pub fn client_without_proxy() -> Result<reqwest::Client, HttpError> {
    builder(IDLE_TIMEOUT, Policy::none())
        .no_proxy()
        .build()
        .map_err(HttpError::Client)
}

/// The client for downloads and web pages. It follows up to
/// [`MAX_REDIRECTS`] redirects, to any host, and sends the request headers
/// along with each: never give a request on it a credential. It does not
/// look at where a redirect leads; a caller that has to judge every address
/// on the way follows them itself, on [`client`].
pub fn download_client() -> Result<reqwest::Client, HttpError> {
    builder(IDLE_TIMEOUT, Policy::limited(MAX_REDIRECTS))
        .build()
        .map_err(HttpError::Client)
}

/// [`download_client`] without the proxies of the environment, for tests
/// that download from a local server.
#[cfg(any(test, feature = "test-util"))]
pub fn download_client_without_proxy() -> Result<reqwest::Client, HttpError> {
    builder(IDLE_TIMEOUT, Policy::limited(MAX_REDIRECTS))
        .no_proxy()
        .build()
        .map_err(HttpError::Client)
}

fn builder(idle: Duration, redirects: Policy) -> reqwest::ClientBuilder {
    install_crypto_provider();
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(idle)
        .redirect(redirects)
}

/// rustls needs a process-wide crypto provider before the first TLS
/// configuration is built. Installing is idempotent; a provider installed
/// earlier (by an embedding program) is left in place.
///
/// The clients of this module install it themselves. This is for a caller
/// that has to build a `reqwest` client of its own.
#[cfg(not(windows))]
#[expect(
    deprecated,
    reason = "rustls steers users to aws-lc-rs for post-quantum key exchange; \
              this project chose ring, which builds without cmake or NASM"
)]
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Windows uses the platform's TLS stack, which needs none.
#[cfg(windows)]
pub fn install_crypto_provider() {}

/// The TLS configuration for connections that do not go through reqwest
/// (WebSockets): the same provider and the same platform verifier.
#[cfg(not(windows))]
pub fn rustls_client_config() -> Result<std::sync::Arc<rustls::ClientConfig>, HttpError> {
    use rustls_platform_verifier::ConfigVerifierExt;
    install_crypto_provider();
    rustls::ClientConfig::with_platform_verifier()
        .map(std::sync::Arc::new)
        .map_err(HttpError::Tls)
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;

    use super::*;

    fn read_head(socket: &mut TcpStream) -> String {
        let mut request = Vec::new();
        let mut byte = [0u8; 1];
        while !request.ends_with(b"\r\n\r\n") {
            if socket.read(&mut byte).unwrap() == 0 {
                break;
            }
            request.push(byte[0]);
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    /// Serves one connection: reads the request head, writes `response`, then
    /// keeps the socket open until the client goes away.
    fn serve_once(response: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let request = read_head(&mut socket);
            socket.write_all(response.as_bytes()).unwrap();
            socket.flush().unwrap();
            let mut rest = Vec::new();
            let _ = socket.read_to_end(&mut rest);
            request
        });
        (url, handle)
    }

    /// Answers one connection after the other, each with the next of
    /// `responses`, and reports the head of every request it answered before
    /// it writes the answer.
    fn serve_each(responses: Vec<String>) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (heads, received) = mpsc::channel();
        std::thread::spawn(move || {
            for response in responses {
                let (mut socket, _) = listener.accept().unwrap();
                // The test may be over by now, and then nobody listens.
                let _ = heads.send(read_head(&mut socket));
                socket.write_all(response.as_bytes()).unwrap();
                // Closing a socket with unread data, such as a request body,
                // resets the connection; on Windows the reset can reach the
                // client before the answer does.
                let _ = socket.shutdown(std::net::Shutdown::Write);
                let _ = socket.read_to_end(&mut Vec::new());
            }
        });
        (url, received)
    }

    fn redirect(to: &str) -> String {
        format!(
            "HTTP/1.1 302 Found\r\nlocation: {to}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        )
    }

    /// Waits for the server thread off the runtime thread: the server ends
    /// when the client's connection closes, and closing it needs the runtime.
    async fn finish(server: std::thread::JoinHandle<String>) -> String {
        tokio::task::spawn_blocking(move || server.join().unwrap())
            .await
            .unwrap()
    }

    // The tests talk to a local socket and must not be routed through a
    // proxy configured on the machine running them.
    fn local_client(idle: Duration) -> reqwest::Client {
        builder(idle, Policy::none()).no_proxy().build().unwrap()
    }

    #[test]
    fn the_user_agent_names_the_version_and_the_project() {
        assert_eq!(
            USER_AGENT,
            "GPTerminal/4.0.0 (github.com/Cycl0o0/GPTerminal)"
        );
    }

    #[tokio::test]
    async fn both_clients_build_with_the_proxies_of_the_environment() {
        client().unwrap();
        download_client().unwrap();
    }

    #[tokio::test]
    async fn requests_carry_the_user_agent() {
        let (url, server) = serve_once("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
        let client = client_without_proxy().unwrap();
        let body = client.get(&url).send().await.unwrap().text().await.unwrap();
        assert_eq!(body, "ok");
        drop(client);
        let request = finish(server).await.to_lowercase();
        assert!(
            request.contains("user-agent: gpterminal/4.0.0 (github.com/cycl0o0/gpterminal)\r\n"),
            "{request}"
        );
    }

    #[tokio::test]
    async fn a_silent_response_times_out_instead_of_hanging() {
        // The head promises a body that never arrives.
        let (url, server) = serve_once("HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\npart");
        let client = local_client(Duration::from_millis(200));
        let response = client.get(&url).send().await.unwrap();
        let error = response.text().await.unwrap_err();
        assert!(error.is_timeout() || error.is_body(), "{error:?}");
        drop(client);
        finish(server).await;
    }

    #[tokio::test]
    async fn an_api_call_is_not_sent_on_to_where_a_redirect_points() {
        // Nobody answers there: a client that followed would wait, and one
        // that does not leaves no connection to accept.
        let elsewhere = TcpListener::bind("127.0.0.1:0").unwrap();
        elsewhere.set_nonblocking(true).unwrap();
        let target = format!("http://{}/signin", elsewhere.local_addr().unwrap());
        let (url, requests) = serve_each(vec![redirect(&target)]);

        let response = client_without_proxy()
            .unwrap()
            .post(&url)
            .header("x-api-key", "sk-test-key")
            .body("the conversation")
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), 302);
        assert_eq!(response.headers()["location"], target.as_str());
        assert_eq!(
            elsewhere.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(requests.try_iter().count(), 1);
    }

    #[tokio::test]
    async fn a_download_follows_redirects_to_the_file() {
        let (url, requests) = serve_each(vec![
            redirect("/mirror"),
            redirect("/mirror/asset"),
            "HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\nfile".to_owned(),
        ]);

        let response = download_client_without_proxy()
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap();

        assert_eq!(response.url().path(), "/mirror/asset");
        assert_eq!(response.text().await.unwrap(), "file");
        let asked: Vec<String> = requests
            .try_iter()
            .map(|head| head.lines().next().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(
            asked,
            [
                "GET / HTTP/1.1",
                "GET /mirror HTTP/1.1",
                "GET /mirror/asset HTTP/1.1"
            ]
        );
    }

    #[tokio::test]
    async fn a_download_gives_up_after_the_redirect_limit() {
        // One answer for the request and one for each redirect that may be
        // followed; a client that went further would find nobody listening.
        let (url, requests) = serve_each(vec![redirect("/again"); MAX_REDIRECTS + 1]);

        let error = download_client_without_proxy()
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap_err();

        assert!(error.is_redirect(), "{error:?}");
        assert_eq!(requests.try_iter().count(), MAX_REDIRECTS + 1);
    }

    #[cfg(not(windows))]
    #[test]
    fn the_websocket_tls_configuration_builds() {
        let config = rustls_client_config().unwrap();
        assert!(
            config.alpn_protocols.is_empty(),
            "the caller chooses its protocols"
        );
    }
}
