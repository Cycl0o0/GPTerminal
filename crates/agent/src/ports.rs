//! What the tool layer needs from the MCP client and the web module.

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// A tool an MCP server offers, under the name the model will use for it.
#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    /// Unique among built-in and MCP tools and acceptable to every provider.
    pub name: String,
    pub description: String,
    /// The tool's JSON Schema, passed through unchanged.
    pub parameters: Value,
    pub server: String,
    /// The server marked the tool as not changing anything.
    pub read_only: bool,
}

/// Why an MCP call produced no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpFailure {
    /// The tool ran and reported an error; the text is its message.
    Tool(String),
    /// The server could not be reached, even after the one allowed reconnect.
    Transport(String),
    TimedOut,
    Cancelled,
}

/// The connected MCP servers.
#[async_trait]
pub trait McpTools: Send + Sync {
    /// Every tool of every running server, in a stable order.
    fn tools(&self) -> Vec<McpTool>;

    /// Calls a tool by the name given in [`McpTool::name`] and returns its
    /// text content.
    async fn call(
        &self,
        name: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<String, McpFailure>;
}

/// The loopback, private and link-local hosts a fetch may reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivateTargets {
    /// These hosts and no others, each as [`WebFailure::PrivateTarget`]
    /// named it. With none named, the fetch stays on the public internet.
    Hosts(Vec<String>),
    /// Every host.
    Any,
}

impl PrivateTargets {
    pub fn allows(&self, host: &str) -> bool {
        match self {
            PrivateTargets::Hosts(hosts) => {
                hosts.iter().any(|named| named.eq_ignore_ascii_case(host))
            }
            PrivateTargets::Any => true,
        }
    }
}

/// Why a web request produced no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebFailure {
    /// The URL, or a redirect on the way, leads to a loopback, private or
    /// link-local host the call did not allow, or to one whose addresses
    /// could not be looked up to tell, where a proxy does the looking up.
    /// Nothing was sent to it.
    PrivateTarget {
        host: String,
    },
    /// Anything else, as a message the model can act on.
    Failed(String),
    Cancelled,
}

/// Web search and page fetching.
#[async_trait]
pub trait Web: Send + Sync {
    /// Searches the web and returns the result list as text for the model.
    async fn search(&self, query: &str, cancel: &CancellationToken) -> Result<String, WebFailure>;

    /// Fetches a page and returns its readable text for the model, starting
    /// with the final URL. Before each request, to the URL itself and to
    /// every redirect after it, the host is checked against `private`.
    async fn fetch(
        &self,
        url: &str,
        private: &PrivateTargets,
        cancel: &CancellationToken,
    ) -> Result<String, WebFailure>;
}
