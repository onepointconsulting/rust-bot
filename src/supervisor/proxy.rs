//! Forwarding a client's traffic to a Bot's gateway.
//!
//! The supervisor strips `/bots/<name>` and forwards the rest unchanged,
//! headers and query string (`?token=`) included, to the Bot's loopback port.
//! It does not look at tokens: the Bot's gateway authorizes the request.

use axum::body::Body;
use axum::extract::ws::{
    CloseFrame as ClientCloseFrame, Message as ClientMessage, WebSocket, WebSocketUpgrade,
};
use axum::http::{HeaderValue, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tokio_tungstenite::tungstenite::Message as UpstreamMessage;
use tokio_tungstenite::tungstenite::protocol::CloseFrame as UpstreamCloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

/// HTTP client used to reach the Bots' gateways.
pub type HttpClient = Client<HttpConnector, Body>;

/// Headers that describe one connection and must not be forwarded.
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// A client for forwarding plain HTTP to the gateways.
pub fn new_http_client() -> HttpClient {
    Client::builder(TokioExecutor::new()).build_http()
}

/// The upstream URL for `path` (what follows `/bots/<name>`, starting with
/// `/`) on a Bot's port, with the original query string.
pub fn upstream_url(scheme: &str, port: u16, path: &str, query: Option<&str>) -> String {
    match query.filter(|query| !query.is_empty()) {
        Some(query) => format!("{scheme}://127.0.0.1:{port}{path}?{query}"),
        None => format!("{scheme}://127.0.0.1:{port}{path}"),
    }
}

/// Forward an HTTP request to `path` on the Bot's gateway and stream the answer back.
pub async fn forward_http(
    client: &HttpClient,
    port: u16,
    path: &str,
    request: Request<Body>,
) -> Response {
    let (mut parts, body) = request.into_parts();
    let url = upstream_url("http", port, path, parts.uri.query());
    parts.uri = match url.parse() {
        Ok(uri) => uri,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    for name in HOP_BY_HOP {
        parts.headers.remove(name);
    }
    if let Ok(host) = HeaderValue::from_str(&format!("127.0.0.1:{port}")) {
        parts.headers.insert(header::HOST, host);
    }
    match client.request(Request::from_parts(parts, body)).await {
        Ok(response) => response.map(Body::new),
        Err(error) => {
            log::warn!("proxy: Bot gateway on port {port} did not answer: {error}");
            (StatusCode::BAD_GATEWAY, "the Bot's gateway did not answer").into_response()
        }
    }
}

/// Open the Bot's WebSocket first, then accept the client's upgrade and pump
/// frames both ways. A refused upstream handshake (for example 401 for a bad
/// token) is returned to the client as that HTTP status, so the web UI reacts
/// exactly as it does when talking to a gateway directly.
pub async fn proxy_websocket(
    upgrade: WebSocketUpgrade,
    port: u16,
    query: Option<&str>,
) -> Response {
    let url = upstream_url("ws", port, "/ws", query);
    match tokio_tungstenite::connect_async(url).await {
        Ok((upstream, _)) => upgrade.on_upgrade(move |client| pump(client, upstream)),
        Err(tokio_tungstenite::tungstenite::Error::Http(refusal)) => {
            let status = refusal.status();
            let body = refusal.into_body().unwrap_or_default();
            (status, body).into_response()
        }
        Err(error) => {
            log::warn!("proxy: cannot open the WebSocket of the Bot on port {port}: {error}");
            (StatusCode::BAD_GATEWAY, "the Bot's gateway did not answer").into_response()
        }
    }
}

/// Copy frames between the client and the Bot until either side closes.
async fn pump<S>(client: WebSocket, upstream: tokio_tungstenite::WebSocketStream<S>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut client_tx, mut client_rx) = client.split();
    let (mut upstream_tx, mut upstream_rx) = upstream.split();
    let to_upstream = async {
        while let Some(Ok(message)) = client_rx.next().await {
            if upstream_tx
                .send(to_upstream_message(message))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = upstream_tx.close().await;
    };
    let to_client = async {
        while let Some(Ok(message)) = upstream_rx.next().await {
            let Some(message) = to_client_message(message) else {
                continue;
            };
            if client_tx.send(message).await.is_err() {
                break;
            }
        }
        let _ = client_tx.close().await;
    };
    // When one direction ends, the other is dropped, which closes its socket.
    tokio::select! {
        _ = to_upstream => {}
        _ = to_client => {}
    }
}

/// A frame from the client, as the Bot's gateway receives it.
pub fn to_upstream_message(message: ClientMessage) -> UpstreamMessage {
    match message {
        ClientMessage::Text(text) => UpstreamMessage::Text(text.as_str().into()),
        ClientMessage::Binary(bytes) => UpstreamMessage::Binary(bytes),
        ClientMessage::Ping(bytes) => UpstreamMessage::Ping(bytes),
        ClientMessage::Pong(bytes) => UpstreamMessage::Pong(bytes),
        ClientMessage::Close(frame) => {
            UpstreamMessage::Close(frame.map(|frame| UpstreamCloseFrame {
                code: CloseCode::from(frame.code),
                reason: frame.reason.as_str().into(),
            }))
        }
    }
}

/// A frame from the Bot's gateway, as the client receives it. Raw frames
/// (only produced when writing, never when reading) have no equivalent.
pub fn to_client_message(message: UpstreamMessage) -> Option<ClientMessage> {
    Some(match message {
        UpstreamMessage::Text(text) => ClientMessage::Text(text.as_str().into()),
        UpstreamMessage::Binary(bytes) => ClientMessage::Binary(bytes),
        UpstreamMessage::Ping(bytes) => ClientMessage::Ping(bytes),
        UpstreamMessage::Pong(bytes) => ClientMessage::Pong(bytes),
        UpstreamMessage::Close(frame) => {
            ClientMessage::Close(frame.map(|frame| ClientCloseFrame {
                code: frame.code.into(),
                reason: frame.reason.as_str().into(),
            }))
        }
        UpstreamMessage::Frame(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;

    #[test]
    fn upstream_urls_keep_the_path_and_query() {
        assert_eq!(
            upstream_url("ws", 18811, "/ws", Some("client_id=c&token=t")),
            "ws://127.0.0.1:18811/ws?client_id=c&token=t"
        );
        assert_eq!(
            upstream_url("http", 18811, "/v1/auth/config", None),
            "http://127.0.0.1:18811/v1/auth/config"
        );
        assert_eq!(
            upstream_url("http", 18811, "/v1/login", Some("")),
            "http://127.0.0.1:18811/v1/login"
        );
    }

    #[test]
    fn frames_survive_the_round_trip() {
        let frames = [
            ClientMessage::Text("{\"type\":\"message\"}".into()),
            ClientMessage::Binary(Bytes::from_static(b"\x00\x01")),
            ClientMessage::Ping(Bytes::from_static(b"p")),
            ClientMessage::Pong(Bytes::from_static(b"q")),
            ClientMessage::Close(Some(ClientCloseFrame {
                code: 1000,
                reason: "bye".into(),
            })),
            ClientMessage::Close(None),
        ];
        for frame in frames {
            let back = to_client_message(to_upstream_message(frame.clone())).unwrap();
            assert_eq!(back, frame);
        }
    }
}
