//! The service's end of the socket, for tests: a listener on a local port
//! whose connections the test plays frame by frame.

use std::future::Future;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::HeaderMap;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{CloseCode, Data, OpCode};
use tokio_tungstenite::{WebSocketStream, accept_hdr_async};

/// Fails a test that waits for something that never comes, instead of
/// letting it hang the run.
pub(crate) async fn within<T>(waiting: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), waiting)
        .await
        .expect("the exchange did not finish in time")
}

pub(crate) struct Listener {
    listener: TcpListener,
    port: u16,
}

impl Listener {
    pub(crate) async fn bind() -> Listener {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        Listener { listener, port }
    }

    /// The address of the listener under `scheme`, without a path.
    pub(crate) fn url(&self, scheme: &str) -> String {
        format!("{scheme}://127.0.0.1:{}", self.port)
    }

    /// Takes the next connection and upgrades it.
    pub(crate) async fn accept(&self) -> Peer {
        let (stream, _) = within(self.listener.accept()).await.unwrap();
        let mut upgrade = None;
        let socket = accept_hdr_async(stream, |request: &Request, response: Response| {
            upgrade = Some((request.uri().to_string(), request.headers().clone()));
            Ok(response)
        })
        .await
        .unwrap();
        let (target, headers) = upgrade.unwrap();
        Peer {
            socket,
            target,
            headers,
        }
    }

    /// Takes the next connection and answers its upgrade request with
    /// `response`, a complete HTTP response, instead of upgrading.
    pub(crate) async fn refuse(&self, response: &str) {
        let (mut stream, _) = within(self.listener.accept()).await.unwrap();
        let mut request = Vec::new();
        let mut byte = [0u8; 1];
        while !request.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).await.unwrap() == 0 {
                break;
            }
            request.push(byte[0]);
        }
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    }
}

/// One upgraded connection, seen from the service.
pub(crate) struct Peer {
    socket: WebSocketStream<TcpStream>,
    /// The request target of the upgrade: path and query.
    pub(crate) target: String,
    pub(crate) headers: HeaderMap,
}

impl Peer {
    pub(crate) async fn send(&mut self, frame: Value) {
        self.send_text(&frame.to_string()).await;
    }

    pub(crate) async fn send_text(&mut self, text: &str) {
        self.socket.send(Message::text(text)).await.unwrap();
    }

    /// Sends a text frame whose payload is `bytes`, valid text or not.
    pub(crate) async fn send_malformed_text(&mut self, bytes: &'static [u8]) {
        let frame = Frame::message(bytes, OpCode::Data(Data::Text), true);
        self.socket.send(Message::Frame(frame)).await.unwrap();
    }

    /// The next text frame of the client, as sent. Control frames are
    /// skipped. Panics when the client closes or disappears first.
    pub(crate) async fn receive_text(&mut self) -> String {
        loop {
            match within(self.socket.next()).await {
                Some(Ok(Message::Text(text))) => return text.to_string(),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => panic!("expected a text frame, got {other:?}"),
            }
        }
    }

    pub(crate) async fn receive(&mut self) -> Value {
        serde_json::from_str(&self.receive_text().await).unwrap()
    }

    /// Waits for a ping of the client, skipping everything else.
    pub(crate) async fn receive_ping(&mut self) -> Vec<u8> {
        loop {
            match within(self.socket.next()).await {
                Some(Ok(Message::Ping(payload))) => return payload.to_vec(),
                Some(Ok(_)) => {}
                other => panic!("expected a ping, got {other:?}"),
            }
        }
    }

    /// Reads until the client closes the connection, and returns the frames
    /// it sent before that together with its close frame, if it sent one.
    pub(crate) async fn receive_until_close(&mut self) -> (Vec<Value>, Option<CloseFrame>) {
        let mut frames = Vec::new();
        loop {
            match within(self.socket.next()).await {
                Some(Ok(Message::Text(text))) => frames.push(serde_json::from_str(&text).unwrap()),
                Some(Ok(Message::Close(frame))) => return (frames, frame),
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return (frames, None),
            }
        }
    }

    /// Closes the connection the orderly way, from the service's side.
    pub(crate) async fn close(mut self, reason: &str) {
        let frame = CloseFrame {
            code: CloseCode::Normal,
            reason: reason.into(),
        };
        let _ = self.socket.close(Some(frame)).await;
        while let Some(Ok(_)) = within(self.socket.next()).await {}
    }
}
