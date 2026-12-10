//! The OpenClaw gateway as a provider.
//!
//! Behind a gateway runs an agent that keeps the conversation, chooses the
//! model and executes its own tools. A request is therefore one message
//! sent over a WebSocket, answered by the agent's text and tool activity as
//! they happen. The model, the sampling settings, the tool list and the
//! history of the request are not sent, and no approval mode of this program
//! constrains what the remote agent does.
//!
//! Every turn has a connection of its own: connect, authenticate with the
//! shared secret, `chat.send`, read until the gateway says the turn is
//! over, close. Two turns on one provider therefore never disturb each
//! other.
//!
//! What is sent is what the Go client of 3.x sent, down to the identity it
//! announced: that exchange is the only one known to work with the gateways
//! in use. The one change is that the secret goes into the field meant for
//! its kind. What comes back is read with as few assumptions as the protocol
//! allows.

mod handshake;
mod message;
mod protocol;
mod run;

#[cfg(test)]
mod tests;

pub use message::TEXT_ONLY;

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use gpterminal_core::settings::{ProviderKind, Secret, Settings};
use tokio_util::sync::CancellationToken;
use url::Url;

use self::protocol::{ChatSend, ErrorPayload, Request};
use self::run::Run;
use crate::error::{AiError, ApiError};
use crate::provider::{EventStream, Provider};
use crate::types::ChatRequest;
use crate::websocket;

/// One limit for everything up to the gateway's hello, however the time is
/// spread over connecting, TLS, the upgrade and the two handshake frames.
const CONNECT_DEADLINE: Duration = Duration::from_secs(15);

/// Marks a gateway session as one of this program's.
const SESSION_MARKER: &str = "gpterminal-";

/// How much a gateway may send before it has answered `chat.send`: one
/// payload of the 25 MiB it announces as its largest, and some more.
const HELD_LIMIT: usize = 32 << 20;

/// The status that stands for "not now, try again". An error of the gateway
/// is retried by its status and by nothing else.
const UNAVAILABLE: u16 = 503;

/// One gateway and the agent on it. Nothing is connected until a request
/// is made.
///
/// [`ChatRequest::session`] decides what a request is. With a session it is
/// a turn of that conversation: its newest user message goes to the gateway
/// session named after it, where the agent has the rest. The name must
/// belong to one conversation only, because everything sent under it lands
/// in the same place. Without a session the request stands alone: all of it
/// is sent, marked as a question to answer in text, to a session made up
/// for it.
///
/// The first event of every response is a
/// [`StreamEvent::ProviderState`](crate::StreamEvent::ProviderState) with
/// the key of the gateway session, as `{"session_key": "..."}`, so that the
/// key is stored with the turn. It comes with the first piece of the
/// agent's reply, not before. Sent back as the `session` of a later
/// request, that key names the same gateway session again.
pub struct OpenClaw {
    endpoint: Url,
    credential: Credential,
    agent: Option<String>,
    connect_deadline: Duration,
    held_limit: usize,
    /// In milliseconds, for the names of the sessions made up here.
    session_stamps: Stamps,
    /// In nanoseconds, for the idempotency keys.
    message_stamps: Stamps,
}

enum Credential {
    Token(Secret),
    Password(Secret),
}

impl OpenClaw {
    /// Fails when the gateway address or both credentials are missing. The
    /// token is used when a token and a password are both configured.
    pub fn from_settings(settings: &Settings) -> Result<OpenClaw, AiError> {
        let address = settings.openclaw_url().ok_or_else(|| AiError::Config {
            provider: ProviderKind::OpenClaw,
            message: "no gateway URL configured for openclaw".to_owned(),
            hint: Some(
                "set it with `gpterminal config set openclaw_url <url>` or the OPENCLAW_URL variable"
                    .to_owned(),
            ),
        })?;
        let credential = match (settings.openclaw_token(), settings.openclaw_password()) {
            (Some(token), _) => Credential::Token(token.clone()),
            (None, Some(password)) => Credential::Password(password.clone()),
            (None, None) => return Err(AiError::missing_credential(ProviderKind::OpenClaw)),
        };
        Ok(OpenClaw {
            endpoint: endpoint(address)?,
            credential,
            agent: settings.openclaw_agent().map(str::to_owned),
            connect_deadline: CONNECT_DEADLINE,
            held_limit: HELD_LIMIT,
            session_stamps: Stamps::default(),
            message_stamps: Stamps::default(),
        })
    }

    /// The key the gateway knows a session by: the agent it is routed to,
    /// when one is configured, and a name that carries this program's
    /// marker. A request outside any conversation gets a session nobody
    /// will come back to.
    ///
    /// A key made here comes back unchanged when it is given as the
    /// conversation: a caller that stored what a response reported, and not
    /// the name it had chosen, still reaches the same session.
    fn session_key(&self, conversation: Option<&str>) -> String {
        let route = self.agent.as_ref().map(|agent| format!("agent:{agent}:"));
        let name = match conversation {
            Some(given) => {
                let name = route
                    .as_deref()
                    .and_then(|route| given.strip_prefix(route))
                    .unwrap_or(given);
                if name.starts_with(SESSION_MARKER) {
                    name.to_owned()
                } else {
                    format!("{SESSION_MARKER}{name}")
                }
            }
            None => {
                let millis = self.session_stamps.next(since_epoch().as_millis());
                format!("{SESSION_MARKER}{millis}")
            }
        };
        match route {
            Some(route) => format!("{route}{name}"),
            None => name,
        }
    }

    /// `gpt-<nanoseconds since the epoch>`, as 3.x made it. A gateway takes
    /// a second message with the key of an earlier one for a repeat of it,
    /// and clocks that tick in microseconds give two requests started
    /// together the same reading.
    fn idempotency_key(&self) -> String {
        format!("gpt-{}", self.message_stamps.next(since_epoch().as_nanos()))
    }
}

/// Clock readings of which none is handed out twice: one that would repeat
/// or go back is moved on past the newest.
#[derive(Default)]
struct Stamps {
    newest: Mutex<u128>,
}

impl Stamps {
    fn next(&self, now: u128) -> u128 {
        let mut newest = self.newest.lock().unwrap_or_else(PoisonError::into_inner);
        *newest = now.max(newest.saturating_add(1));
        *newest
    }
}

#[async_trait]
impl Provider for OpenClaw {
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenClaw
    }

    async fn stream(
        &self,
        request: &ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, AiError> {
        let conversation = request
            .session
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let message = match conversation {
            Some(_) => message::turn(request)?,
            None => message::standalone(request)?,
        };
        let session_key = self.session_key(conversation);
        let idempotency_key = self.idempotency_key();
        let send = Request::chat_send(ChatSend {
            session_key: &session_key,
            message: &message,
            idempotency_key: &idempotency_key,
        });

        let (socket, tick) = websocket::establish(self.connect_deadline, &cancel, async {
            let (mut socket, tick) = handshake::connect(&self.endpoint, &self.credential).await?;
            websocket::send_json(&mut socket, &send).await?;
            Ok((socket, tick))
        })
        .await?;
        Ok(Run::new(socket, tick, session_key, self.held_limit, cancel).into_stream())
    }

    /// The gateway chooses the model. What can be chosen here is the agent,
    /// and this is its name.
    async fn list_models(&self) -> Result<Vec<String>, AiError> {
        Ok(vec![
            self.agent.clone().unwrap_or_else(|| "default".to_owned()),
        ])
    }

    fn runs_own_tools(&self) -> bool {
        true
    }
}

/// What a request the gateway answered with `ok: false` is to the caller.
///
/// The gateway took nothing of a request it refused, so one it marks as
/// worth repeating can be sent again without anything running twice. Such a
/// refusal gets the status the client retries on, and the wait the gateway
/// asks for.
fn refusal(error: Option<&ErrorPayload>, unexplained: &str) -> ApiError {
    let message = match error.map(|error| (error.message(), error.code())) {
        Some((Some(message), _)) => message,
        // The code alone is shown, in the error type's own way.
        Some((None, Some(_))) => "",
        _ => unexplained,
    };
    let mut refusal = ApiError::in_stream(ProviderKind::OpenClaw, message);
    let Some(error) = error else {
        return refusal;
    };
    if let Some(code) = error.code() {
        refusal = refusal.with_code(code);
    }
    if error.is_retryable() {
        refusal = refusal
            .with_status(UNAVAILABLE)
            .with_retry_after(error.retry_after());
    }
    refusal
}

/// The WebSocket address of the gateway: the configured address with a
/// WebSocket scheme and a path that ends in `/ws`.
fn endpoint(address: &str) -> Result<Url, AiError> {
    let invalid = || AiError::Config {
        provider: ProviderKind::OpenClaw,
        message: "openclaw_url is not an http, https, ws or wss address".to_owned(),
        hint: Some("set it with `gpterminal config set openclaw_url <url>`".to_owned()),
    };
    let mut url = Url::parse(address.trim()).map_err(|_| invalid())?;
    if !websocket::use_websocket_scheme(&mut url) || url.host_str().is_none() {
        return Err(invalid());
    }
    let mut path = url.path().trim_end_matches('/').to_owned();
    if !path.ends_with("/ws") {
        path.push_str("/ws");
    }
    url.set_path(&path);
    Ok(url)
}

fn since_epoch() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}
