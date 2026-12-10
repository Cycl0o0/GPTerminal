//! Web search and page fetching for the model.
//!
//! A fetch is told which loopback, private and link-local hosts it may
//! reach, and names the first other one it would have to ask: nothing is
//! sent to a host that was not allowed. What a host is, is decided on
//! addresses, not on names: a host name is looked up here, every address it
//! has is checked, and the request then goes out on a client that connects
//! to those addresses and to no others, so a name that resolves differently
//! a moment later cannot lead anywhere unchecked. Redirects are followed one
//! at a time, each target checked the same way.
//!
//! The one request that is not connected from here is the one the
//! environment hands to a proxy, which connects for it. Whether a request is
//! such a one is decided for each request, by the table of the environment's
//! proxies (`Proxies`), and the client that goes through proxies is built on
//! that same table: what the table sends direct cannot travel unpinned.
//!
//! Everything fetched is untrusted text for the model to read. Nothing in a
//! page or a search result is acted on here.

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};
use gpterminal_core::Env;
use gpterminal_core::fsutil::head;
use gpterminal_core::http::{self, HttpError, MAX_REDIRECTS};
use gpterminal_exec::MAX_OUTPUT_CHARS;
use html5ever::tendril::TendrilSink;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{
    ACCEPT, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, LOCATION, USER_AGENT,
};
use reqwest::{Client, ClientBuilder, Proxy, Response, StatusCode};
use scraper::node::Element;
use scraper::{ElementRef, Html, HtmlTreeSink, Node};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use crate::ports::{PrivateTargets, Web, WebFailure};

const SEARCH_ENDPOINT: &str = "https://html.duckduckgo.com/html/";

/// The whole search, from the request to the parsed page. As in 3.x.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(15);

/// The whole fetch: every redirect, the body and the extraction.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// How much of a body is read. A result holds 60,000 characters, which a
/// page reaches long before this.
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

const MAX_SEARCH_RESULTS: usize = 10;

/// How much of a document the HTML parser is given between two looks at
/// whether anyone still waits for it.
const PARSE_PIECE_BYTES: usize = 8 * 1024;

/// Kept free in a result for the note that says what was cut.
const NOTE_ROOM: usize = 160;

/// How much of an address and of a title a result shows. Both are written
/// by whoever serves the page, and neither may crowd out the text.
const MAX_SHOWN_URL_CHARS: usize = 2000;
const MAX_TITLE_CHARS: usize = 300;

/// How long the message of a failure may be. It is built around an address,
/// a host name or a server's own words, each as long as its sender likes.
const MAX_FAILURE_CHARS: usize = 1000;

/// The longest host name the domain name system has.
const MAX_HOST_CHARS: usize = 253;

/// Ends a line of a result or a message that was cut short.
const CUT: &str = "...[truncated]";

const ACCEPTED: &str = "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.8";

/// How web requests name their sender. It is what 3.x sent, kept so that a
/// site that came to know the program by it still does.
const WEB_AGENT: &str = "GPTerminal (github.com/cycl0o0/GPTerminal)";

/// The [`Web`] port over HTTP: DuckDuckGo's HTML search and plain fetches.
pub struct HttpWeb {
    /// Carries every request of a fetch that no proxy takes.
    direct: Pinned,
    /// Present when the environment names a proxy.
    proxied: Option<Proxied>,
    /// For the search, which goes to one fixed host: follows redirects.
    search: Client,
    search_endpoint: Url,
    #[cfg(test)]
    stand_ins: tests::StandIns,
}

impl HttpWeb {
    /// `env` is where the proxy configuration is read from. Give it the
    /// environment of the process: the search client reads that one itself.
    pub fn new(env: &dyn Env) -> Result<HttpWeb, HttpError> {
        Ok(HttpWeb {
            direct: Pinned::new()?,
            proxied: Proxied::new(Proxies::from_env(env))?,
            search: http::download_client()?,
            search_endpoint: Url::parse(SEARCH_ENDPOINT).expect("the endpoint is a URL"),
            #[cfg(test)]
            stand_ins: tests::StandIns::default(),
        })
    }

    async fn search_now(
        &self,
        query: &str,
        abandoned: CancellationToken,
    ) -> Result<String, WebFailure> {
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("q", query)
            .finish();
        let response = self
            .search
            .post(self.search_endpoint.clone())
            .header(USER_AGENT, WEB_AGENT)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form)
            .send()
            .await
            .map_err(|error| failed("search request failed", &error))?;
        let status = response.status();
        if !status.is_success() {
            return Err(WebFailure::Failed(format!(
                "search returned status {status}"
            )));
        }
        let (body, _) = read_body(response, "read search results").await?;
        let base = self.search_endpoint.clone();
        let listing = off_thread(move || {
            let page = String::from_utf8_lossy(&body);
            search_results(&page, &base, &|| abandoned.is_cancelled())
        })
        .await;
        let Listing {
            results,
            challenged,
        } = listing.ok_or(WebFailure::Cancelled)?;
        if results.is_empty() {
            // DuckDuckGo answers a client it takes for a bot with 202 and a
            // page that asks for a puzzle to be solved.
            if status == StatusCode::ACCEPTED || challenged {
                return Err(WebFailure::Failed(
                    "DuckDuckGo answered with a bot check instead of results. Search again \
                     later, or fetch a page you know the address of."
                        .to_owned(),
                ));
            }
            return Ok("No results found.".to_owned());
        }
        let mut text = format!("Web search results for: {query}\n");
        for (position, result) in results.iter().enumerate() {
            text.push_str(&format!(
                "\n{}. {}\n   {}\n",
                position + 1,
                result.title,
                result.url
            ));
            if !result.snippet.is_empty() {
                text.push_str(&format!("   {}\n", result.snippet));
            }
        }
        Ok(head(text.trim_end(), MAX_OUTPUT_CHARS).to_owned())
    }

    /// Fetches `url` as [`Web::fetch`] does, through the same address
    /// checks, pinned connections and redirects, and returns the body as it
    /// was served, for a caller that reads it itself (`read <url>`). A body
    /// of more than `max_bytes` is a failure, and so is one that takes
    /// longer than `limit` with every redirect.
    pub async fn download(
        &self,
        url: &str,
        private: &PrivateTargets,
        max_bytes: usize,
        limit: Duration,
        cancel: &CancellationToken,
    ) -> Result<Download, WebFailure> {
        let url = parse_target(url).map_err(brief)?;
        let work = self.download_now(url, private, max_bytes);
        bounded("fetch", limit, cancel, work).await.map_err(brief)
    }

    async fn download_now(
        &self,
        url: Url,
        private: &PrivateTargets,
        max_bytes: usize,
    ) -> Result<Download, WebFailure> {
        let (url, mut response) = self.follow(url, private).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(WebFailure::Failed(format!(
                "fetch returned status {status} for {url}"
            )));
        }
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        // No encoding is asked for, so this is a server that compresses anyway.
        if let Some(encoding) = header(CONTENT_ENCODING)
            && !encoding.trim().eq_ignore_ascii_case("identity")
        {
            return Err(WebFailure::Failed(format!(
                "{url} is sent {encoding}-compressed although that was not asked for, and cannot \
                 be read"
            )));
        }
        let content_type = header(CONTENT_TYPE).unwrap_or_default();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| failed("read response", &error))?
        {
            if body.len() + chunk.len() > max_bytes {
                return Err(WebFailure::Failed(format!(
                    "{url} is larger than {} MiB",
                    max_bytes / (1024 * 1024)
                )));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Download { content_type, body })
    }

    async fn fetch_now(
        &self,
        url: Url,
        private: &PrivateTargets,
        abandoned: CancellationToken,
    ) -> Result<String, WebFailure> {
        let (url, response) = self.follow(url, private).await?;
        read_page(url, response, abandoned).await
    }

    /// Requests `url` and the redirects it leads to, one at a time, and
    /// returns the last address with its response.
    async fn follow(
        &self,
        mut url: Url,
        private: &PrivateTargets,
    ) -> Result<(Url, Response), WebFailure> {
        for _ in 0..=MAX_REDIRECTS {
            let response = self.get(&url, private).await?;
            match redirect_target(&url, &response)? {
                Some(next) => url = next,
                None => return Ok((url, response)),
            }
        }
        Err(WebFailure::Failed(format!(
            "fetch gave up after {MAX_REDIRECTS} redirects, the last one to {url}"
        )))
    }

    /// One request of a fetch, to a target that passed the address check.
    async fn get(&self, url: &Url, private: &PrivateTargets) -> Result<Response, WebFailure> {
        let (client, _pin) = self.route(url, private).await?;
        client
            .get(url.clone())
            .header(USER_AGENT, WEB_AGENT)
            .header(ACCEPT, ACCEPTED)
            .send()
            .await
            .map_err(|error| failed("fetch failed", &error))
    }

    /// Checks the target of a request and chooses the client that carries
    /// it. The returned pin must live until the response has arrived.
    ///
    /// A target that is not public is reached only when `private` allows
    /// its host. Whoever allowed a host was asked about that one, and a
    /// redirect must not turn it into another.
    async fn route(
        &self,
        url: &Url,
        private: &PrivateTargets,
    ) -> Result<(&Client, Option<PinnedHost>), WebFailure> {
        let proxied = self
            .proxied
            .as_ref()
            .filter(|proxied| proxied.proxies.carrying(url).is_some());
        let port = url.port_or_known_default().unwrap_or(0);
        let (host, checked) = match url.host() {
            Some(Host::Ipv4(ip)) => (ip.to_string(), self.literal(IpAddr::V4(ip), port)),
            Some(Host::Ipv6(ip)) => (ip.to_string(), self.literal(IpAddr::V6(ip), port)),
            Some(Host::Domain(name)) => {
                let checked = self.named(name, port, proxied.is_some()).await?;
                (name.to_owned(), checked)
            }
            None => return Err(WebFailure::Failed(format!("{url} names no host"))),
        };
        if !checked.public && !private.allows(&host) {
            return Err(WebFailure::PrivateTarget { host });
        }
        Ok(match (proxied, checked.addrs) {
            (Some(proxied), _) => (&proxied.client, None),
            (None, Some(addrs)) => (
                &self.direct.client,
                Some(self.direct.vetted.pin(&host, addrs)),
            ),
            (None, None) => (&self.direct.client, None),
        })
    }

    fn literal(&self, ip: IpAddr, port: u16) -> Standing {
        Standing {
            public: self.is_public(SocketAddr::new(ip, port)),
            addrs: None,
        }
    }

    /// Looks a name up and checks every address it has. With `proxied`, the
    /// request will be connected by a proxy, not from here.
    async fn named(&self, name: &str, port: u16, proxied: bool) -> Result<Standing, WebFailure> {
        match self.lookup(name, port).await {
            // A name with one private address among public ones is private
            // whole: which of them a connection would take is not ours to
            // say.
            Ok(addrs) if !addrs.is_empty() => Ok(Standing {
                public: addrs.iter().all(|addr| self.is_public(*addr)),
                addrs: Some(addrs),
            }),
            // The proxy may know a name this machine does not. What cannot
            // be looked up cannot be checked, and what cannot be checked is
            // not let through unasked.
            _ if proxied => Ok(Standing {
                public: false,
                addrs: None,
            }),
            Ok(_) => Err(WebFailure::Failed(format!(
                "fetch failed: {name} has no address"
            ))),
            Err(error) => Err(WebFailure::Failed(format!(
                "fetch failed: cannot look up {name}: {error}"
            ))),
        }
    }

    async fn lookup(&self, name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        #[cfg(test)]
        if let Some(known) = self.stand_ins.lookup(name, port) {
            return known;
        }
        Ok(tokio::net::lookup_host((name, port)).await?.collect())
    }

    fn is_public(&self, addr: SocketAddr) -> bool {
        #[cfg(test)]
        if self.stand_ins.public.contains(&addr) {
            return true;
        }
        is_public(addr.ip())
    }
}

/// A body as it was served, from [`HttpWeb::download`].
#[derive(Debug)]
pub struct Download {
    /// The `Content-Type` the server named, as it named it; empty when it
    /// named none.
    pub content_type: String,
    pub body: Vec<u8>,
}

/// What the address check found for the host of a request.
struct Standing {
    /// Every address of the host is one of the public internet.
    public: bool,
    /// What a name resolved to, for the connection to be pinned to. `None`
    /// for an address written in the URL, and for a name only a proxy knows.
    addrs: Option<Vec<SocketAddr>>,
}

#[async_trait]
impl Web for HttpWeb {
    async fn search(&self, query: &str, cancel: &CancellationToken) -> Result<String, WebFailure> {
        let query = query.trim();
        if query.is_empty() {
            return Err(WebFailure::Failed(
                "search query cannot be empty".to_owned(),
            ));
        }
        let abandoned = CancellationToken::new();
        let _when_done = abandoned.clone().drop_guard();
        let work = self.search_now(query, abandoned);
        bounded("search", SEARCH_TIMEOUT, cancel, work)
            .await
            .map_err(brief)
    }

    async fn fetch(
        &self,
        url: &str,
        private: &PrivateTargets,
        cancel: &CancellationToken,
    ) -> Result<String, WebFailure> {
        let url = parse_target(url).map_err(brief)?;
        let abandoned = CancellationToken::new();
        let _when_done = abandoned.clone().drop_guard();
        let work = self.fetch_now(url, private, abandoned);
        bounded("fetch", FETCH_TIMEOUT, cancel, work)
            .await
            .map_err(brief)
    }
}

/// `text`, or its first `limit` characters and a mark that it goes on.
fn shortened(text: &str, limit: usize) -> Cow<'_, str> {
    let kept = head(text, limit);
    if kept.len() == text.len() {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(format!("{kept}{CUT}"))
    }
}

/// Keeps the message of a failure to a length worth reading.
fn brief(failure: WebFailure) -> WebFailure {
    match failure {
        WebFailure::Failed(message) => {
            WebFailure::Failed(shortened(&message, MAX_FAILURE_CHARS).into_owned())
        }
        other => other,
    }
}

/// Runs `work` until it ends, `limit` passes or `cancel` fires.
async fn bounded<T>(
    what: &str,
    limit: Duration,
    cancel: &CancellationToken,
    work: impl Future<Output = Result<T, WebFailure>>,
) -> Result<T, WebFailure> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(WebFailure::Cancelled),
        outcome = tokio::time::timeout(limit, work) => outcome.unwrap_or_else(|_| {
            Err(WebFailure::Failed(format!(
                "{what} timed out after {} s",
                limit.as_secs_f32()
            )))
        }),
    }
}

/// Runs parsing off the async threads: a large page takes a while, and the
/// interface shares those threads. A thread cannot be interrupted, so what
/// runs here watches a token of its own for the caller giving up.
async fn off_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(work).await {
        Ok(value) => value,
        Err(failure) => std::panic::resume_unwind(failure.into_panic()),
    }
}

/// A request error as one line: what reqwest says and what caused it.
fn failed(what: &str, error: &reqwest::Error) -> WebFailure {
    let mut text = format!("{what}: {error}");
    let mut cause = std::error::Error::source(error);
    while let Some(inner) = cause {
        let inner_text = inner.to_string();
        if !text.contains(&inner_text) {
            text.push_str(": ");
            text.push_str(&inner_text);
        }
        cause = inner.source();
    }
    WebFailure::Failed(text)
}

/// What every client of a fetch has in common. None of them follows a
/// redirect, because each hop is checked first, and none keeps a connection
/// for a later request: a request travels on a connection made for it, to
/// the addresses that were checked for it.
fn fetch_client() -> ClientBuilder {
    http::install_crypto_provider();
    Client::builder()
        .connect_timeout(http::CONNECT_TIMEOUT)
        .read_timeout(http::IDLE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(0)
}

/// The client that connects only to addresses that were checked.
struct Pinned {
    client: Client,
    vetted: Arc<Vetted>,
}

impl Pinned {
    fn new() -> Result<Pinned, HttpError> {
        let vetted = Arc::new(Vetted::default());
        let client = fetch_client()
            .no_proxy()
            .dns_resolver(vetted.clone())
            .build()
            .map_err(HttpError::Client)?;
        Ok(Pinned { client, vetted })
    }
}

/// The client for the requests a proxy carries.
struct Proxied {
    proxies: Arc<Proxies>,
    client: Client,
}

impl Proxied {
    /// `None` when `proxies` names no proxy.
    fn new(proxies: Proxies) -> Result<Option<Proxied>, HttpError> {
        if proxies.http.is_none() && proxies.https.is_none() {
            return Ok(None);
        }
        let proxies = Arc::new(proxies);
        let table = proxies.clone();
        let client = fetch_client()
            // The table that routes a request is the one that proxies it:
            // the two cannot disagree about a request.
            .proxy(Proxy::custom(move |url| table.carrying(url).cloned()))
            .dns_resolver(Arc::new(ProxyNames(proxies.hosts())))
            .build()
            .map_err(HttpError::Client)?;
        Ok(Some(Proxied { proxies, client }))
    }
}

/// The proxies the environment names, read the way curl reads them and the
/// program's other HTTP clients do: a proxy for each scheme, `ALL_PROXY`
/// for a scheme without one, and `NO_PROXY` for the hosts no proxy gets.
#[derive(Debug, Default, PartialEq, Eq)]
struct Proxies {
    http: Option<Url>,
    https: Option<Url>,
    direct: Vec<Bypass>,
}

/// One entry of `NO_PROXY`.
#[derive(Debug, PartialEq, Eq)]
enum Bypass {
    /// `*`: no host is proxied.
    Every,
    /// An address, or a network as `address/bits`.
    Network { address: IpAddr, bits: u32 },
    /// A domain and everything under it, without its leading dot.
    Domain(String),
}

impl Proxies {
    fn from_env(env: &dyn Env) -> Proxies {
        // A CGI server puts a request's `Proxy` header into `HTTP_PROXY`,
        // so under one none of these variables can be believed.
        if env.var("REQUEST_METHOD").is_some() {
            return Proxies::default();
        }
        // The first that is set counts, even when it is set to nothing.
        let first = |names: [&str; 2]| {
            let value = names.iter().find_map(|name| env.var(name));
            value.unwrap_or_default()
        };
        let all = proxy_url(&first(["ALL_PROXY", "all_proxy"]));
        Proxies {
            http: proxy_url(&first(["HTTP_PROXY", "http_proxy"])).or_else(|| all.clone()),
            https: proxy_url(&first(["HTTPS_PROXY", "https_proxy"])).or(all),
            direct: first(["NO_PROXY", "no_proxy"])
                .split(',')
                .filter_map(Bypass::parse)
                .collect(),
        }
    }

    /// The proxy a request for `url` is handed to, if it is handed to one.
    fn carrying(&self, url: &Url) -> Option<&Url> {
        let proxy = match url.scheme() {
            "http" => self.http.as_ref(),
            "https" => self.https.as_ref(),
            _ => None,
        }?;
        let host = url.host()?;
        let bypassed = self.direct.iter().any(|entry| entry.covers(&host));
        (!bypassed).then_some(proxy)
    }

    /// The proxies' own host names: what the proxying client looks up.
    fn hosts(&self) -> Vec<String> {
        [&self.http, &self.https]
            .into_iter()
            .flatten()
            .filter_map(|proxy| proxy.host_str().map(str::to_owned))
            .collect()
    }
}

/// Reads the value of a proxy variable. `None` for a value no request can
/// be sent through, which leaves its scheme to `ALL_PROXY` or unproxied.
fn proxy_url(value: &str) -> Option<Url> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    // `proxy.corp:3128` is a host and a port, where a URL parser alone
    // would read a scheme.
    let url = if value.contains("://") {
        Url::parse(value)
    } else {
        Url::parse(&format!("http://{value}"))
    };
    url.ok().filter(|url| {
        let usable = matches!(
            url.scheme(),
            "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
        );
        usable && url.has_host()
    })
}

impl Bypass {
    fn parse(entry: &str) -> Option<Bypass> {
        let entry = entry.trim();
        if entry.is_empty() {
            return None;
        }
        if entry == "*" {
            return Some(Bypass::Every);
        }
        let network = match entry.split_once('/') {
            Some((address, bits)) => address.parse::<IpAddr>().ok().zip(bits.parse::<u32>().ok()),
            None => entry.parse().ok().map(|address| (address, u32::MAX)),
        };
        Some(match network {
            Some((address, bits)) => Bypass::Network {
                address,
                bits: bits.min(if address.is_ipv4() { 32 } else { 128 }),
            },
            None => Bypass::Domain(entry.trim_start_matches('.').to_ascii_lowercase()),
        })
    }

    fn covers(&self, host: &Host<&str>) -> bool {
        let bits_of = |ip: &IpAddr| match ip {
            IpAddr::V4(ip) => u128::from(ip.to_bits()) << 96,
            IpAddr::V6(ip) => ip.to_bits(),
        };
        let within = |ip: IpAddr| match self {
            Bypass::Network { address, bits } if address.is_ipv4() == ip.is_ipv4() => {
                let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
                bits_of(address) & mask == bits_of(&ip) & mask
            }
            _ => false,
        };
        match (self, host) {
            (Bypass::Every, _) => true,
            (_, Host::Ipv4(ip)) => within(IpAddr::V4(*ip)),
            (_, Host::Ipv6(ip)) => within(IpAddr::V6(*ip)),
            (Bypass::Domain(domain), Host::Domain(name)) => {
                let name = name.to_ascii_lowercase();
                name == *domain
                    || name
                        .strip_suffix(domain.as_str())
                        .is_some_and(|rest| rest.ends_with('.'))
            }
            (Bypass::Network { .. }, Host::Domain(_)) => false,
        }
    }
}

/// The resolver of the client that goes through proxies. A proxy does the
/// looking up for what it carries, so the only names that client has any
/// business with are the proxies' own. A request for another name would be
/// one about to leave unchecked, and it fails here instead.
struct ProxyNames(Vec<String>);

impl Resolve for ProxyNames {
    fn resolve(&self, name: Name) -> Resolving {
        let is_proxy = self
            .0
            .iter()
            .any(|host| host.eq_ignore_ascii_case(name.as_str()));
        Box::pin(async move {
            if !is_proxy {
                return Err(format!("{} is not a proxy of this environment", name.as_str()).into());
            }
            // Port 0: the connector fills in the proxy's own.
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// The resolver of the pinned client. It never looks anything up: it hands
/// out the addresses a fetch found and checked for the host it is about to
/// ask, and fails for every other name.
#[derive(Default)]
struct Vetted {
    hosts: Mutex<HashMap<String, Checked>>,
}

struct Checked {
    addrs: Vec<SocketAddr>,
    /// The requests in flight that rely on the entry.
    holders: usize,
}

impl Vetted {
    fn hosts(&self) -> MutexGuard<'_, HashMap<String, Checked>> {
        self.hosts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes `addrs` what `host` resolves to for as long as the pin lives.
    fn pin(self: &Arc<Self>, host: &str, addrs: Vec<SocketAddr>) -> PinnedHost {
        let mut hosts = self.hosts();
        let holders = hosts.get(host).map_or(0, |checked| checked.holders);
        hosts.insert(
            host.to_owned(),
            Checked {
                addrs,
                holders: holders + 1,
            },
        );
        PinnedHost {
            vetted: self.clone(),
            host: host.to_owned(),
        }
    }
}

impl Resolve for Vetted {
    fn resolve(&self, name: Name) -> Resolving {
        let checked = self
            .hosts()
            .get(name.as_str())
            .map(|checked| checked.addrs.clone());
        Box::pin(async move {
            match checked {
                Some(addrs) => Ok(Box::new(addrs.into_iter()) as Addrs),
                None => Err(format!("{} was not checked before connecting", name.as_str()).into()),
            }
        })
    }
}

/// Keeps a host's checked addresses available to the pinned client.
struct PinnedHost {
    vetted: Arc<Vetted>,
    host: String,
}

impl Drop for PinnedHost {
    fn drop(&mut self) {
        let mut hosts = self.vetted.hosts();
        if let Some(checked) = hosts.get_mut(&self.host) {
            checked.holders -= 1;
            if checked.holders == 0 {
                hosts.remove(&self.host);
            }
        }
    }
}

/// Whether `ip` is an address of the public internet. Everything else is
/// refused when private targets are: loopback, private and link-local
/// ranges, and the reserved ones nothing public lives in.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let reserved = match a {
        // "This network" (0.0.0.0 reaches the local host), private, loopback.
        0 | 10 | 127 => true,
        // Shared address space: carrier NAT, overlay networks, the metadata
        // service of some clouds.
        100 => (64..128).contains(&b),
        // Link-local, where most clouds keep their metadata service.
        169 => b == 254,
        172 => (16..32).contains(&b),
        // Protocol assignments, documentation, private.
        192 => (b == 0 && (c == 0 || c == 2)) || b == 168,
        // Benchmarking, documentation.
        198 => (18..20).contains(&b) || (b == 51 && c == 100),
        203 => b == 0 && c == 113,
        // Multicast, reserved, broadcast.
        224.. => true,
        _ => false,
    };
    !reserved
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(embedded) = embedded_v4(ip) {
        return is_public_v4(embedded);
    }
    let [first, second, third, fourth, ..] = ip.segments();
    let reserved = first & 0xfe00 == 0xfc00 // unique local
        || first & 0xffc0 == 0xfe80 // link-local
        || first & 0xffc0 == 0xfec0 // site-local, deprecated but routed inside sites
        || first & 0xff00 == 0xff00 // multicast
        || (first == 0x2001 && second == 0) // Teredo
        || (first == 0x2001 && second == 0x0db8) // documentation
        || (first == 0x0064 && second == 0xff9b && third == 1) // local-use NAT64
        || (first == 0x0100 && second == 0 && third == 0 && fourth == 0); // discard
    !reserved
}

/// The IPv4 address an IPv6 address is another spelling of: IPv4-mapped and
/// IPv4-compatible addresses (which include `::` and `::1`), NAT64 and 6to4.
/// A translator or a dual-stack host delivers these to the IPv4 address.
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = ip.segments();
    let from = |high: u16, low: u16| {
        let [a, b] = high.to_be_bytes();
        let [c, d] = low.to_be_bytes();
        Ipv4Addr::new(a, b, c, d)
    };
    match segments {
        [0, 0, 0, 0, 0, 0 | 0xffff, high, low] | [0x0064, 0xff9b, 0, 0, 0, 0, high, low] => {
            Some(from(high, low))
        }
        [0x2002, high, low, ..] => Some(from(high, low)),
        _ => None,
    }
}

/// Reads the address the model gave. A scheme may be left out: `https` then,
/// or `http` for a host on this machine or network, where a development
/// server rarely speaks TLS.
fn parse_target(raw: &str) -> Result<Url, WebFailure> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(WebFailure::Failed("URL cannot be empty".to_owned()));
    }
    let invalid = |error: url::ParseError| WebFailure::Failed(format!("invalid URL: {error}"));
    let unsupported = || WebFailure::Failed("only http and https URLs are supported".to_owned());

    let scheme = raw.split_once(':').map_or("", |(scheme, _)| scheme);
    let web_scheme = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    let url = match raw.split_once("://") {
        Some((scheme, _)) if is_scheme(scheme) => Url::parse(raw).map_err(invalid)?,
        // `http:/host/x` and `http:host/x` are web addresses short of a
        // slash or two, which the parser reads as browsers do.
        _ if web_scheme => Url::parse(raw).map_err(invalid)?,
        // `localhost:3000` and `host:8080/x` are a host and a port, where
        // `mailto:someone` and `file:/etc/passwd` are other schemes.
        _ if names_another_scheme(raw) => return Err(unsupported()),
        _ => {
            let plain = Url::parse(&format!("http://{raw}")).map_err(invalid)?;
            let local = match plain.host() {
                Some(Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
                Some(Host::Ipv4(ip)) => !is_public_v4(ip),
                Some(Host::Ipv6(ip)) => !is_public_v6(ip),
                None => false,
            };
            if local {
                plain
            } else {
                Url::parse(&format!("https://{raw}")).map_err(invalid)?
            }
        }
    };
    if !matches!(url.scheme(), "http" | "https") {
        return Err(unsupported());
    }
    if url.host().is_none() {
        return Err(WebFailure::Failed("invalid URL: no host".to_owned()));
    }
    if host_too_long(&url) {
        return Err(WebFailure::Failed(format!(
            "invalid URL: the host name is longer than {MAX_HOST_CHARS} characters"
        )));
    }
    Ok(url)
}

/// No such host exists, and the name would be shown in a prompt whole.
fn host_too_long(url: &Url) -> bool {
    url.host_str()
        .is_some_and(|host| host.len() > MAX_HOST_CHARS)
}

fn is_scheme(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Whether text without `://` starts with a scheme, not with a host and port.
fn names_another_scheme(raw: &str) -> bool {
    let Some((before, after)) = raw.split_once(':') else {
        return false;
    };
    let port = after.split(['/', '?', '#']).next().unwrap_or_default();
    let is_port = !port.is_empty() && port.chars().all(|c| c.is_ascii_digit());
    is_scheme(before) && !is_port
}

/// Where a response sends the fetch next, if it is a redirect with a target.
fn redirect_target(from: &Url, response: &Response) -> Result<Option<Url>, WebFailure> {
    let redirects = matches!(
        response.status(),
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    );
    let location = response
        .headers()
        .get(LOCATION)
        .and_then(|value| value.to_str().ok());
    let (true, Some(location)) = (redirects, location) else {
        return Ok(None);
    };
    let target = from.join(location).map_err(|error| {
        WebFailure::Failed(format!(
            "fetch failed: {from} redirects to an invalid URL: {error}"
        ))
    })?;
    if !matches!(target.scheme(), "http" | "https") || target.host().is_none() {
        return Err(WebFailure::Failed(format!(
            "fetch failed: {from} redirects to {target}, which is not an http or https URL"
        )));
    }
    if host_too_long(&target) {
        return Err(WebFailure::Failed(format!(
            "fetch failed: {from} redirects to a host name longer than {MAX_HOST_CHARS} characters"
        )));
    }
    Ok(Some(target))
}

/// How a body is turned into text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Html,
    Text,
    /// No usable content type: decided by looking at the body.
    Unknown,
    Binary,
}

fn kind_of(essence: &str) -> Kind {
    match essence {
        ""
        | "application/octet-stream"
        | "binary/octet-stream"
        | "application/unknown"
        | "unknown/unknown" => Kind::Unknown,
        "text/html" | "application/xhtml+xml" => Kind::Html,
        "application/json"
        | "application/xml"
        | "application/javascript"
        | "application/x-javascript"
        | "application/ecmascript"
        | "application/x-ndjson"
        | "application/yaml"
        | "application/x-yaml"
        | "application/toml"
        | "application/x-sh"
        | "application/sql"
        | "application/graphql" => Kind::Text,
        other if other.starts_with("text/") => Kind::Text,
        other
            if ["+json", "+xml", "+yaml"]
                .iter()
                .any(|s| other.ends_with(s)) =>
        {
            Kind::Text
        }
        _ => Kind::Binary,
    }
}

/// Splits a `Content-Type` value into its media type, in lower case, and
/// its `charset` parameter.
fn content_type(value: &str) -> (String, Option<String>) {
    let mut parts = value.split(';');
    let essence = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    let charset = parts.find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches(['"', '\'']).to_owned())
    });
    (essence, charset)
}

/// Turns the final response of a fetch into the text the model reads.
async fn read_page(
    url: Url,
    response: Response,
    abandoned: CancellationToken,
) -> Result<String, WebFailure> {
    let status = response.status();
    if !status.is_success() {
        return Err(WebFailure::Failed(format!(
            "fetch returned status {status} for {url}"
        )));
    }
    let header = |name| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let (essence, charset) = content_type(&header(CONTENT_TYPE).unwrap_or_default());
    let kind = kind_of(&essence);
    if kind == Kind::Binary {
        let size = header(CONTENT_LENGTH).map_or(String::new(), |bytes| format!(", {bytes} bytes"));
        return Err(WebFailure::Failed(format!(
            "{url} is not text ({essence}{size}); only text and HTML can be fetched"
        )));
    }
    // No encoding is asked for, so this is a server that compresses anyway.
    if let Some(encoding) = header(CONTENT_ENCODING)
        && !encoding.trim().eq_ignore_ascii_case("identity")
    {
        return Err(WebFailure::Failed(format!(
            "{url} is sent {encoding}-compressed although that was not asked for, and cannot be read"
        )));
    }
    let (body, cut) = read_body(response, "read response").await?;
    off_thread(move || {
        let kind = match kind {
            Kind::Unknown => sniff(&body),
            known => known,
        };
        match kind {
            Kind::Binary => Err(WebFailure::Failed(format!(
                "{url} is not text; only text and HTML can be fetched"
            ))),
            Kind::Html => {
                let document = decode(&body, charset.as_deref(), true, cut);
                let page = readable(&document, &url, &|| abandoned.is_cancelled())
                    .ok_or(WebFailure::Cancelled)?;
                Ok(compose(&url, page.title.as_deref(), &page.text, cut))
            }
            Kind::Text | Kind::Unknown => {
                let text = decode(&body, charset.as_deref(), false, cut);
                Ok(compose(&url, None, &text, cut))
            }
        }
    })
    .await
}

/// Reads a body up to [`MAX_BODY_BYTES`] and says whether there was more.
async fn read_body(mut response: Response, what: &str) -> Result<(Vec<u8>, bool), WebFailure> {
    let mut body = Vec::new();
    loop {
        let chunk = response
            .chunk()
            .await
            .map_err(|error| failed(what, &error))?;
        let Some(chunk) = chunk else {
            return Ok((body, false));
        };
        let room = MAX_BODY_BYTES - body.len();
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            return Ok((body, true));
        }
        body.extend_from_slice(&chunk);
    }
}

/// Decides what a body without a content type is.
fn sniff(body: &[u8]) -> Kind {
    let start = &body[..body.len().min(1024)];
    if Encoding::for_bom(start).is_none() && start.contains(&0) {
        return Kind::Binary;
    }
    let start = String::from_utf8_lossy(start).to_ascii_lowercase();
    let start = start.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if start.starts_with("<!doctype html") || start.starts_with("<html") {
        Kind::Html
    } else {
        Kind::Text
    }
}

/// The charset a document declares for itself, in either form of the
/// `meta` element.
static META_CHARSET: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r#"(?i)<meta[^>]+charset\s*=\s*["']?\s*([a-z0-9_:.-]+)"#)
        .expect("the pattern is valid")
});

/// Decodes a body: by its byte-order mark, else by the charset of the
/// `Content-Type`, else (HTML) by the charset the document declares, else as
/// UTF-8 when it is valid UTF-8 and as windows-1252 when it is not.
fn decode(body: &[u8], declared: Option<&str>, html: bool, cut: bool) -> String {
    let labelled = |label: &[u8]| Encoding::for_label(label);
    let from_meta = || {
        let start = &body[..body.len().min(4096)];
        let label = META_CHARSET.captures(start)?.get(1)?;
        // A document that could be read far enough to find the declaration
        // is not UTF-16, whatever it claims.
        labelled(label.as_bytes()).map(|encoding| {
            if encoding == UTF_16LE || encoding == UTF_16BE {
                UTF_8
            } else {
                encoding
            }
        })
    };
    let valid_utf8 = || match std::str::from_utf8(body) {
        Ok(_) => true,
        // A character cut in half at the end of a body that was cut.
        Err(error) => cut && error.error_len().is_none(),
    };
    let encoding = declared
        .and_then(|label| labelled(label.as_bytes()))
        .or_else(|| html.then(from_meta).flatten())
        .unwrap_or_else(|| if valid_utf8() { UTF_8 } else { WINDOWS_1252 });
    // `decode` lets a byte-order mark overrule the encoding it is given.
    let (text, _, _) = encoding.decode(body);
    let text = text.into_owned();
    if cut {
        text.trim_end_matches('\u{fffd}').to_owned()
    } else {
        text
    }
}

/// Puts a result together: the final URL, the title, the text, and a note
/// for whatever was cut. The whole stays within what a tool result holds.
fn compose(url: &Url, title: Option<&str>, text: &str, body_cut: bool) -> String {
    let mut out = format!("URL: {}\n", shortened(url.as_str(), MAX_SHOWN_URL_CHARS));
    if let Some(title) = title {
        out.push_str(&format!("Title: {}\n", shortened(title, MAX_TITLE_CHARS)));
    }
    out.push('\n');
    let text = text.trim_matches(['\n', '\r']);
    if text.trim().is_empty() {
        out.push_str("(no readable text content)");
        return out;
    }
    let mut notes = Vec::new();
    if body_cut {
        notes.push(format!(
            "the page is larger than {} MiB and only that much of it was read",
            MAX_BODY_BYTES / (1024 * 1024)
        ));
    }
    let room = MAX_OUTPUT_CHARS.saturating_sub(out.chars().count() + NOTE_ROOM);
    let total = text.chars().count();
    if total > room {
        notes.push(format!("showing the first {room} of {total} characters"));
    }
    out.push_str(head(text, room));
    if !notes.is_empty() {
        out.push_str(&format!("\n\n...[truncated: {}]", notes.join("; ")));
    }
    out
}

struct SearchResult {
    title: String,
    url: String,
    snippet: String,
}

/// What a page of DuckDuckGo's HTML search holds.
struct Listing {
    results: Vec<SearchResult>,
    /// The page asks for a puzzle to be solved before it shows anything.
    challenged: bool,
}

/// Reads the results out of DuckDuckGo's HTML page: a link of class
/// `result__a` starts a result, an element of class `result__snippet` is the
/// snippet of the result before it. Sponsored results are left out.
///
/// The bot check is known by its markup, a form sent to `anomaly.js` inside
/// elements of the `anomaly-modal` classes. The word alone says nothing: a
/// results page shows the query, and anyone may search for anomalies.
fn search_results(page: &str, base: &Url, given_up: &dyn Fn() -> bool) -> Option<Listing> {
    let html = parse(page, given_up)?;
    let mut results: Vec<SearchResult> = Vec::new();
    let mut challenged = false;
    // Whether the latest link became a result, so that the snippet of one
    // that did not is not given to the result before it.
    let mut open = false;
    for element in html.tree.root().descendants().filter_map(ElementRef::wrap) {
        let has_class = |class: &str| element.value().classes().any(|c| c == class);
        challenged |= element
            .value()
            .classes()
            .any(|class| class.starts_with("anomaly-modal"))
            || (element.value().name() == "form"
                && element
                    .value()
                    .attr("action")
                    .is_some_and(|action| action.contains("anomaly.js")));
        if element.value().name() == "a" && has_class("result__a") {
            let title = squeeze(&element.text().collect::<String>());
            let url = result_url(element.value().attr("href").unwrap_or_default(), base);
            open = false;
            if let Some(url) = url
                && !title.is_empty()
            {
                if results.len() == MAX_SEARCH_RESULTS {
                    break;
                }
                results.push(SearchResult {
                    title,
                    url,
                    snippet: String::new(),
                });
                open = true;
            }
        } else if open
            && has_class("result__snippet")
            && let Some(result) = results.last_mut()
        {
            result.snippet = squeeze(&element.text().collect::<String>());
        }
    }
    Some(Listing {
        results,
        challenged,
    })
}

/// The address a result link leads to. DuckDuckGo links through its own
/// redirector, with the target in the `uddg` parameter. `None` for an
/// advertisement, whose target is DuckDuckGo's ad click counter.
fn result_url(href: &str, base: &Url) -> Option<String> {
    let Ok(link) = base.join(href.trim()) else {
        return Some(href.trim().to_owned()).filter(|href| !href.is_empty());
    };
    let target = link
        .query_pairs()
        .find(|(name, _)| name == "uddg")
        .map(|(_, target)| target.into_owned());
    let shown = target.unwrap_or_else(|| link.to_string());
    let Ok(parsed) = Url::parse(&shown) else {
        return Some(shown);
    };
    let is_ad = parsed.path() == "/y.js"
        && parsed
            .host_str()
            .is_some_and(|host| host.ends_with("duckduckgo.com"));
    (matches!(parsed.scheme(), "http" | "https") && !is_ad).then_some(shown)
}

/// Text with every run of whitespace turned into one space.
fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The readable part of an HTML document.
struct Page {
    title: Option<String>,
    text: String,
}

/// Parses a document, for as long as `given_up` says nobody has.
///
/// The parser looks through its open elements for every block it meets, so
/// a page that nests a hundred thousand of them keeps it busy for minutes.
/// Nobody waits that long: the document is handed over in pieces, and the
/// work stops between two of them once the fetch it belongs to has ended.
fn parse(document: &str, given_up: &dyn Fn() -> bool) -> Option<Html> {
    let sink = HtmlTreeSink::new(Html::new_document());
    let mut parser = html5ever::parse_document(sink, html5ever::ParseOpts::default());
    let mut rest = document;
    while !rest.is_empty() {
        if given_up() {
            return None;
        }
        let mut end = rest.len().min(PARSE_PIECE_BYTES);
        while !rest.is_char_boundary(end) {
            end += 1;
        }
        let (piece, after) = rest.split_at(end);
        parser.process(piece.into());
        rest = after;
    }
    Some(parser.finish())
}

/// Extracts the text of a document for reading: headings, paragraphs, lists
/// and tables as lines of text, links with their targets, and none of the
/// scripts, styles and navigation around them. `None` when the caller gave
/// up before the document was parsed.
fn readable(document: &str, url: &Url, given_up: &dyn Fn() -> bool) -> Option<Page> {
    let html = parse(document, given_up)?;
    let mut rendering = Rendering::new(url);
    let root = html.tree.root();
    let mut node = root;
    // The tree is walked with a cursor, not by recursion: how deep a page
    // nests its elements is up to whoever wrote it.
    'walk: loop {
        let entered = match node.value() {
            Node::Text(text) => {
                rendering.text(text);
                false
            }
            Node::Element(element) => rendering.open(element),
            Node::Document | Node::Fragment => true,
            _ => false,
        };
        if entered {
            if let Some(child) = node.first_child() {
                node = child;
                continue;
            }
            if let Node::Element(element) = node.value() {
                rendering.close(element);
            }
        }
        loop {
            if node == root {
                break 'walk;
            }
            if let Some(sibling) = node.next_sibling() {
                node = sibling;
                break;
            }
            let Some(parent) = node.parent() else {
                break 'walk;
            };
            node = parent;
            if let Node::Element(element) = node.value() {
                rendering.close(element);
            }
        }
    }
    Some(rendering.finish())
}

/// A link that is open while its content is written.
struct Link {
    target: Option<Url>,
    /// Where its text starts in the output, once it has any.
    start: Option<usize>,
}

struct Rendering {
    /// The document's own address, without a fragment.
    document: Url,
    /// What relative links are resolved against.
    base: Url,
    out: String,
    title: Option<String>,
    in_title: bool,
    /// Whitespace was seen since the last character written.
    space: bool,
    /// Written in front of the next content: a heading's or an item's mark.
    marker: Option<String>,
    /// Open `pre` elements; inside them whitespace is kept.
    preformatted: usize,
    /// Open `article` and `main` elements.
    content: usize,
    /// Open lists; an ordered one holds the number of its next item.
    lists: Vec<Option<usize>>,
    /// Cells written in the open table row.
    cells: Vec<usize>,
    links: Vec<Link>,
}

impl Rendering {
    fn new(url: &Url) -> Rendering {
        let mut document = url.clone();
        document.set_fragment(None);
        Rendering {
            base: document.clone(),
            document,
            out: String::new(),
            title: None,
            in_title: false,
            space: false,
            marker: None,
            preformatted: 0,
            content: 0,
            lists: Vec::new(),
            cells: Vec::new(),
            links: Vec::new(),
        }
    }

    fn finish(mut self) -> Page {
        self.end_line();
        Page {
            title: self
                .title
                .map(|title| squeeze(&title))
                .filter(|t| !t.is_empty()),
            text: self.out.trim().to_owned(),
        }
    }

    /// Enters an element. Returns false when its content is not read.
    fn open(&mut self, element: &Element) -> bool {
        let name = element.name();
        if element.attr("hidden").is_some() || element.attr("aria-hidden") == Some("true") {
            return false;
        }
        match name {
            "script" | "style" | "noscript" | "template" | "svg" | "iframe" | "canvas"
            | "object" | "embed" | "nav" => return false,
            // The banner and the footer of a site are not what a page is
            // read for; the header of an article holds its title.
            "header" | "footer" if self.content == 0 => return false,
            "title" => {
                self.in_title = self.title.is_none();
                if self.in_title {
                    self.title = Some(String::new());
                }
                return self.in_title;
            }
            "base" => {
                if let Some(base) = element.attr("href").and_then(|href| self.link_target(href)) {
                    self.base = base;
                }
                return false;
            }
            "br" => {
                self.line_break();
                return false;
            }
            "hr" => {
                self.paragraph();
                self.write("---");
                self.paragraph();
                return false;
            }
            "img" => {
                let alt = squeeze(element.attr("alt").unwrap_or_default());
                if !alt.is_empty() {
                    self.write(&format!("[image: {alt}]"));
                }
                return false;
            }
            _ => {}
        }
        match name {
            "article" | "main" => self.content += 1,
            "ul" | "ol" => {
                self.around_list();
                self.lists.push((name == "ol").then_some(1));
            }
            _ => {}
        }
        // A block that opens an item belongs on the item's line.
        if is_paragraph(name) && self.marker.is_none() {
            self.paragraph();
        } else if is_paragraph(name) || is_line(name) {
            self.end_line();
        }
        match name {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = usize::from(name.as_bytes()[1] - b'0');
                self.marker = Some(format!("{} ", "#".repeat(level)));
            }
            "li" => {
                let indent = "  ".repeat(self.lists.len().saturating_sub(1));
                let mark = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        *number += 1;
                        format!("{}. ", *number - 1)
                    }
                    _ => "- ".to_owned(),
                };
                self.marker = Some(format!("{indent}{mark}"));
            }
            "tr" => self.cells.push(0),
            "td" | "th" => {
                if let Some(cells) = self.cells.last_mut() {
                    if *cells > 0 {
                        self.space = false;
                        self.out.push_str(" | ");
                    }
                    *cells += 1;
                }
            }
            "pre" => {
                self.write("```\n");
                self.preformatted += 1;
            }
            "a" => self.links.push(Link {
                target: element.attr("href").and_then(|href| self.link_target(href)),
                start: None,
            }),
            _ => {}
        }
        true
    }

    fn close(&mut self, element: &Element) {
        let name = element.name();
        match name {
            "title" => self.in_title = false,
            "article" | "main" => self.content = self.content.saturating_sub(1),
            "ul" | "ol" => {
                self.lists.pop();
                self.marker = None;
                self.around_list();
            }
            "tr" => {
                self.cells.pop();
            }
            "pre" => {
                self.preformatted = self.preformatted.saturating_sub(1);
                if !self.out.ends_with('\n') {
                    self.out.push('\n');
                }
                self.out.push_str("```");
            }
            "a" => self.close_link(),
            _ => {}
        }
        if is_paragraph(name) {
            self.marker = None;
            self.paragraph();
        } else if is_line(name) {
            self.marker = None;
            self.end_line();
        }
    }

    fn text(&mut self, text: &str) {
        if self.in_title {
            if let Some(title) = &mut self.title {
                title.push_str(text);
            }
            return;
        }
        if self.preformatted > 0 {
            if !text.is_empty() {
                self.start_content();
                self.out.push_str(text);
            }
            return;
        }
        for c in text.chars() {
            if c.is_whitespace() {
                self.space = true;
            } else {
                self.start_content();
                self.out.push(c);
            }
        }
    }

    /// Writes text that is content of its own, such as an image's label.
    fn write(&mut self, text: &str) {
        self.start_content();
        self.out.push_str(text);
    }

    /// What has to be in the output before a piece of content: the pending
    /// space, the pending marker, and the start of every link around it.
    fn start_content(&mut self) {
        let starts_line = self.out.is_empty() || self.out.ends_with('\n');
        if let Some(marker) = self.marker.take() {
            if !starts_line {
                self.out.push('\n');
            }
            self.out.push_str(&marker);
        } else if self.space && !starts_line && !self.out.ends_with(' ') {
            self.out.push(' ');
        }
        self.space = false;
        let at = self.out.len();
        for link in &mut self.links {
            link.start.get_or_insert(at);
        }
    }

    /// Ends the current line, if there is one.
    fn end_line(&mut self) {
        self.space = false;
        if self.preformatted > 0 {
            return;
        }
        self.out.truncate(self.out.trim_end_matches(' ').len());
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
    }

    /// A list is set apart like a paragraph, except inside an item of
    /// another list, where it follows the item's own line.
    fn around_list(&mut self) {
        if self.lists.is_empty() {
            self.paragraph();
        } else {
            self.end_line();
        }
    }

    /// A `br`: ends the line, and after a line that is already ended leaves
    /// an empty one.
    fn line_break(&mut self) {
        if self.preformatted > 0 {
            self.out.push('\n');
        } else if self.out.ends_with('\n') {
            if !self.out.ends_with("\n\n") {
                self.out.push('\n');
            }
        } else {
            self.end_line();
        }
    }

    /// Ends the current line and leaves one empty line after it.
    fn paragraph(&mut self) {
        self.end_line();
        if self.preformatted == 0 && !self.out.is_empty() && !self.out.ends_with("\n\n") {
            self.out.push('\n');
        }
    }

    /// The address a link leads to, when it leads to another page.
    fn link_target(&self, href: &str) -> Option<Url> {
        let target = self.base.join(href.trim()).ok()?;
        let mut page = target.clone();
        page.set_fragment(None);
        (matches!(target.scheme(), "http" | "https") && page != self.document).then_some(target)
    }

    /// Rewrites the text of the link that just ended as `[text](target)`.
    fn close_link(&mut self) {
        let Some(Link {
            target: Some(target),
            start: Some(start),
        }) = self.links.pop()
        else {
            return;
        };
        let label = self.out.split_off(start.min(self.out.len()));
        let text = label.trim();
        if text.is_empty() || text == target.as_str() {
            self.out.push_str(&label);
        } else if label.contains('\n') {
            // A link around whole blocks: the target goes after them.
            let end = label.trim_end().len();
            self.out.push_str(&label[..end]);
            self.out.push_str(&format!(" ({target})"));
            self.out.push_str(&label[end..]);
        } else {
            self.out.push_str(&format!("[{text}]({target})"));
        }
    }
}

/// Elements set apart from what surrounds them by an empty line.
fn is_paragraph(name: &str) -> bool {
    matches!(
        name,
        "p" | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "dl"
            | "pre"
            | "blockquote"
            | "table"
            | "figure"
            | "section"
            | "article"
            | "main"
            | "header"
            | "footer"
            | "aside"
            | "form"
            | "fieldset"
            | "details"
            | "address"
    )
}

/// Elements that start on a line of their own.
fn is_line(name: &str) -> bool {
    matches!(
        name,
        "div" | "li" | "tr" | "dt" | "dd" | "figcaption" | "summary" | "caption" | "option"
    )
}

#[cfg(test)]
mod tests;
