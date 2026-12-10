//! WebSocket connections, for the two services this crate reaches over
//! one: OpenAI's Realtime API and the OpenClaw gateway. Opening, writing
//! and closing are here, and so is the TLS side, chosen in one place the
//! way `gpterminal-core::http` chooses it for HTTP.

use std::future::Future;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use gpterminal_core::http::HttpError;
use serde::Serialize;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::http::header::RETRY_AFTER;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message, Utf8Bytes};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{AiError, TimeoutStage, parse_retry_after};

#[cfg(test)]
pub(crate) mod testing;

pub(crate) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// How long saying goodbye may take: the last frames are written and the
/// peer's own close is awaited for this long, then the connection is dropped.
const CLOSE_GRACE: Duration = Duration::from_secs(2);

/// Why a connection could not be opened.
pub(crate) enum OpenError {
    /// The server answered the upgrade request with an ordinary HTTP
    /// response. `body` is what arrived of it together with the headers.
    Refused {
        status: u16,
        body: String,
        retry_after: Option<Duration>,
    },
    Failed(AiError),
}

/// Connects, negotiates TLS when the scheme asks for it, and upgrades.
///
/// The proxies of the environment are not used, for either service, as in
/// 3.x: the WebSocket client has no proxy support.
pub(crate) async fn open(request: Request, config: WebSocketConfig) -> Result<Socket, OpenError> {
    let connector = tls_connector().map_err(|error| OpenError::Failed(AiError::network(error)))?;
    match connect_async_tls_with_config(request, Some(config), true, connector).await {
        Ok((socket, _response)) => Ok(socket),
        Err(WsError::Http(response)) => {
            let body = response.body().as_deref().unwrap_or_default();
            let body = String::from_utf8_lossy(body).into_owned();
            let retry_after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_retry_after);
            Err(OpenError::Refused {
                status: response.status().as_u16(),
                body,
                retry_after,
            })
        }
        Err(error) => Err(OpenError::Failed(transport_error(error))),
    }
}

/// What a failure of the connection itself means to the caller.
pub(crate) fn transport_error(error: WsError) -> AiError {
    match error {
        WsError::Url(_) | WsError::HttpFormat(_) => AiError::InvalidRequest {
            message: error.to_string(),
        },
        WsError::Capacity(_) | WsError::Utf8(_) => AiError::decode("the WebSocket message", error),
        WsError::Io(source) => AiError::network(source),
        other => AiError::network(other),
    }
}

/// Runs the steps that set a session up under one deadline, and gives up at
/// once when `cancel` fires.
pub(crate) async fn establish<T>(
    deadline: Duration,
    cancel: &CancellationToken,
    steps: impl Future<Output = Result<T, AiError>>,
) -> Result<T, AiError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(AiError::Cancelled),
        outcome = tokio::time::timeout(deadline, steps) => outcome.unwrap_or(Err(AiError::Timeout {
            stage: TimeoutStage::Connect,
        })),
    }
}

/// Gives an `http` or `https` address the WebSocket scheme of the same
/// security. False when the address has neither those nor a WebSocket scheme.
pub(crate) fn use_websocket_scheme(url: &mut Url) -> bool {
    let scheme = match url.scheme() {
        "ws" | "wss" => return true,
        "http" => "ws",
        "https" => "wss",
        _ => return false,
    };
    url.set_scheme(scheme).is_ok()
}

pub(crate) fn json_frame(frame: &impl Serialize) -> Result<Message, AiError> {
    serde_json::to_string(frame)
        .map(Message::text)
        .map_err(|error| AiError::InvalidRequest {
            message: error.to_string(),
        })
}

pub(crate) async fn send_json(socket: &mut Socket, frame: &impl Serialize) -> Result<(), AiError> {
    socket
        .send(json_frame(frame)?)
        .await
        .map_err(transport_error)
}

/// Ends the connection in order: `last_words`, then a normal close, then a
/// short wait for the peer to close too.
///
/// The wait is what gets the last frames delivered. A socket dropped with
/// unread data in it is reset, and a reset can overtake what was just
/// written; the peer would then never see the frame that tells a remote
/// agent to stop.
pub(crate) async fn close(mut socket: Socket, last_words: Option<Message>) {
    let farewell = async {
        if let Some(frame) = last_words {
            socket.send(frame).await?;
        }
        let normal = CloseFrame {
            code: CloseCode::Normal,
            reason: Utf8Bytes::from_static(""),
        };
        socket.close(Some(normal)).await?;
        while let Some(Ok(message)) = socket.next().await {
            if message.is_close() {
                break;
            }
        }
        Ok::<(), WsError>(())
    };
    // Nothing is left to do about a failure here: the connection goes either way.
    let _ = tokio::time::timeout(CLOSE_GRACE, farewell).await;
}

/// The connector for `ws://` and `wss://` URLs alike.
///
/// [`open`] is the only way this crate connects, and never through
/// `connect_async`: off Windows the crate builds tokio-tungstenite without
/// a root store of its own, so its default connector trusts no certificate
/// at all and every `wss://` handshake fails. The connector returned here
/// verifies against the certificates of the operating system, like the
/// HTTP client.
///
/// `None` on Windows, where the library sets up the platform's own TLS
/// stack when it is given no connector.
#[cfg(not(windows))]
fn tls_connector() -> Result<Option<Connector>, HttpError> {
    gpterminal_core::http::rustls_client_config().map(|config| Some(Connector::Rustls(config)))
}

#[cfg(windows)]
fn tls_connector() -> Result<Option<Connector>, HttpError> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn the_connector_verifies_with_the_platform_configuration() {
        match tls_connector().unwrap() {
            Some(Connector::Rustls(config)) => assert!(config.alpn_protocols.is_empty()),
            _ => panic!("expected a rustls connector"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_platform_stack_is_left_to_the_library() {
        assert!(tls_connector().unwrap().is_none());
    }
}
