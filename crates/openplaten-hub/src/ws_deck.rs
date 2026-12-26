//! Phase 2A Secure `wss://` Deck Transport and unified TLS WebSocket Hub listener
//! (`docs/ARCHITECTURE.md` §4.1 & §4.3).
//!
//! - Every binary WebSocket message carries one canonical CBOR [`openplaten_protocol::Envelope`].
//! - Reuses [`crate::session::run_deck_session_transport`] verbatim so USB and Wi-Fi `wss://`
//!   share the exact same 2-round mutual transcript handshake, single-owner `Superseded`
//!   migration, credit-window flow control, monotonic `seq`, and stuck-key safety.
//! - Bounds concurrent TLS WebSocket connections (`MAX_CONCURRENT_WSS_CONNS = 64`), backs off
//!   on `accept()` errors, and peeks the HTTP request line before WebSocket upgrade so `/ws/deck`
//!   strictly receives `deck_websocket_config()` (`4096 B`) while `/ws/agent` receives
//!   `agent_websocket_config()` (`64 KiB`).

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Buf, Bytes, BytesMut};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use openplaten_protocol::{ActiveTransport, FrameError, MAX_CBOR_PAYLOAD};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;

use crate::remote_agent::{agent_websocket_config, run_remote_agent_ws_session};
use crate::session::{
    FrameReadFuture, FrameReader, FrameWriter, HubState, SessionError, SessionOutcome,
    run_deck_session_transport,
};
use crate::tls::{HubTlsIdentity, TlsError};

/// WebSocket upgrade path for Wi-Fi ESP32 decks.
pub const WSS_DECK_PATH: &str = "/ws/deck";

/// WebSocket upgrade path for outbound mutual-auth remote OS Agents.
pub const WSS_AGENT_PATH: &str = "/ws/agent";

/// Maximum concurrent active/handshaking TLS WebSocket connections per listener.
pub const MAX_CONCURRENT_WSS_CONNS: usize = 64;

/// Maximum bytes peeked from the HTTP upgrade request line to select per-route WebSocket limits.
const MAX_REQUEST_LINE_PEEK: usize = 512;

/// Backoff duration after transient `listener.accept()` errors (prevents `EMFILE` busy-spin).
const ACCEPT_ERR_BACKOFF: Duration = Duration::from_millis(50);

/// Timeout for completing TLS + WebSocket upgrade handshakes on incoming `wss://` connections.
const WSS_UPGRADE_TIMEOUT: Duration = Duration::from_secs(10);

/// Graceful drain timeout when shutting down active `wss://` tasks.
const WSS_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Strict `WebSocketConfig` for Wi-Fi deck sessions (`max_message_size = 4096`, `max_frame_size = 4096`).
#[must_use]
pub fn deck_websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_CBOR_PAYLOAD))
        .max_frame_size(Some(MAX_CBOR_PAYLOAD))
}

struct WsFrameReader<S> {
    stream: SplitStream<WebSocketStream<S>>,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> FrameReader for WsFrameReader<S> {
    fn next_frame(&mut self) -> FrameReadFuture<'_> {
        Box::pin(async move {
            loop {
                match self.stream.next().await {
                    Some(Ok(Message::Binary(payload))) => {
                        if payload.is_empty() {
                            return Some(Err(FrameError::Io(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "empty binary frame on deck WebSocket",
                            ))));
                        }
                        if payload.len() > MAX_CBOR_PAYLOAD {
                            return Some(Err(FrameError::Io(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "deck WebSocket binary payload {} exceeds max {MAX_CBOR_PAYLOAD}",
                                    payload.len()
                                ),
                            ))));
                        }
                        return Some(Ok(payload));
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                    Some(Ok(Message::Text(_))) => {
                        return Some(Err(FrameError::Io(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unexpected text frame on binary CBOR deck WebSocket",
                        ))));
                    }
                    Some(Ok(Message::Close(_))) | None => return None,
                    Some(Err(ws_err)) => {
                        return Some(Err(FrameError::Io(io::Error::other(ws_err))));
                    }
                }
            }
        })
    }
}

struct WsFrameWriter<S> {
    sink: SplitSink<WebSocketStream<S>, Message>,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> FrameWriter for WsFrameWriter<S> {
    fn send_frame(
        &mut self,
        cbor: Bytes,
    ) -> Pin<Box<dyn Future<Output = Result<(), FrameError>> + Send + '_>> {
        Box::pin(async move {
            self.sink
                .send(Message::Binary(cbor))
                .await
                .map_err(|ws_err| FrameError::Io(io::Error::other(ws_err)))
        })
    }

    fn flush_writer(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _ = self.sink.flush().await;
        })
    }
}

/// Stream wrapper that replays an already-peeked prefix before delegating reads to `inner`.
struct PrefixedStream<S> {
    prefix: BytesMut,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.prefix.is_empty() {
            let to_copy = self.prefix.len().min(buf.remaining());
            buf.put_slice(&self.prefix[..to_copy]);
            self.prefix.advance(to_copy);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Run an authenticated Wi-Fi deck session over an already-upgraded WebSocket stream,
/// reusing the exact same core session actor as USB COBS.
pub async fn run_ws_deck_session<S>(
    ws_stream: WebSocketStream<S>,
    hub_state: Arc<HubState>,
    cancel: CancellationToken,
) -> Result<SessionOutcome, SessionError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sink, stream) = ws_stream.split();
    let reader = WsFrameReader { stream };
    let writer = WsFrameWriter { sink };
    run_deck_session_transport(
        reader,
        writer,
        ActiveTransport::Wifi,
        None,
        hub_state,
        cancel,
    )
    .await
}

/// Accept a single incoming TLS WebSocket connection strictly as a Wi-Fi deck session
/// (`max_message_size = 4096`, `max_frame_size = 4096`).
pub async fn accept_wss_deck_connection(
    tcp: TcpStream,
    acceptor: TlsAcceptor,
    hub_state: Arc<HubState>,
    cancel: CancellationToken,
) -> Result<SessionOutcome, SessionError> {
    let tls_stream = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(SessionError::HandshakeFailed("cancelled during TLS handshake".to_owned()));
        }
        res = tokio::time::timeout(WSS_UPGRADE_TIMEOUT, acceptor.accept(tcp)) => {
            res.map_err(|_| SessionError::HandshakeFailed("TLS handshake timed out".to_owned()))?
                .map_err(SessionError::Io)?
        }
    };

    let ws_stream = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(SessionError::HandshakeFailed("cancelled during WS upgrade".to_owned()));
        }
        res = tokio::time::timeout(
            WSS_UPGRADE_TIMEOUT,
            tokio_tungstenite::accept_async_with_config(tls_stream, Some(deck_websocket_config())),
        ) => {
            res.map_err(|_| SessionError::HandshakeFailed("WebSocket upgrade timed out".to_owned()))?
                .map_err(|err| SessionError::HandshakeFailed(format!("WebSocket upgrade failed: {err}")))?
        }
    };

    run_ws_deck_session(ws_stream, hub_state, cancel).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WssRoute {
    Deck,
    Agent,
}

/// Serve a dedicated deck-only `wss://` listener (`max_message_size = 4096`, `max_frame_size = 4096`),
/// bounded to [`MAX_CONCURRENT_WSS_CONNS`] concurrent connections with `accept()` error backoff.
pub async fn serve_wss_deck_listener(
    listener: TcpListener,
    tls_identity: &HubTlsIdentity,
    hub_state: Arc<HubState>,
    cancel: CancellationToken,
) -> Result<(), TlsError> {
    let acceptor = TlsAcceptor::from(tls_identity.server_config()?);
    let conn_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_WSS_CONNS));
    let mut tasks: JoinSet<()> = JoinSet::new();

    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            res = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(join_err)) = res {
                    tracing::error!(error = %join_err, "wss deck task panicked");
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((tcp, peer)) => {
                        let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
                            tracing::warn!(%peer, max = MAX_CONCURRENT_WSS_CONNS, "dropping wss deck connection: concurrency cap reached");
                            drop(tcp);
                            continue;
                        };
                        let _ = tcp.set_nodelay(true);
                        let acc = acceptor.clone();
                        let state = Arc::clone(&hub_state);
                        let tok = cancel.clone();
                        tasks.spawn(async move {
                            let _permit = permit;
                            match accept_wss_deck_connection(tcp, acc, state, tok).await {
                                Ok(outcome) => tracing::info!(%peer, ?outcome, "wss deck session ended"),
                                Err(err) => tracing::debug!(%peer, error = %err, "wss deck connection failed"),
                            }
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "wss deck accept error; backing off");
                        tokio::select! {
                            () = cancel.cancelled() => break,
                            () = tokio::time::sleep(ACCEPT_ERR_BACKOFF) => {}
                        }
                    }
                }
            }
        }
    }

    drain_join_set(&mut tasks).await;
    Ok(())
}

/// Serve the unified Hub `wss://` listener bounded to [`MAX_CONCURRENT_WSS_CONNS`] concurrent
/// connections, peeking the HTTP request line before upgrade so:
/// - `/ws/deck` (or `/`) strictly uses `deck_websocket_config()` (`4096 B`)
/// - `/ws/agent` strictly uses `agent_websocket_config()` (`64 KiB`)
pub async fn serve_wss_hub_listener(
    listener: TcpListener,
    tls_identity: &HubTlsIdentity,
    hub_state: Arc<HubState>,
    cancel: CancellationToken,
) -> Result<(), TlsError> {
    let acceptor = TlsAcceptor::from(tls_identity.server_config()?);
    let conn_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_WSS_CONNS));
    let mut tasks: JoinSet<()> = JoinSet::new();

    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            res = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(join_err)) = res {
                    tracing::error!(error = %join_err, "wss hub task panicked");
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((tcp, peer)) => {
                        let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
                            tracing::warn!(%peer, max = MAX_CONCURRENT_WSS_CONNS, "dropping wss hub connection: concurrency cap reached");
                            drop(tcp);
                            continue;
                        };
                        let _ = tcp.set_nodelay(true);
                        let acc = acceptor.clone();
                        let state = Arc::clone(&hub_state);
                        let tok = cancel.clone();
                        tasks.spawn(async move {
                            let _permit = permit;
                            handle_multiplexed_wss_connection(tcp, peer, acc, state, tok).await;
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "wss hub accept error; backing off");
                        tokio::select! {
                            () = cancel.cancelled() => break,
                            () = tokio::time::sleep(ACCEPT_ERR_BACKOFF) => {}
                        }
                    }
                }
            }
        }
    }

    drain_join_set(&mut tasks).await;
    Ok(())
}

async fn peek_request_route<S: AsyncRead + Unpin>(
    stream: &mut S,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<(BytesMut, Option<WssRoute>), io::Error> {
    let mut buf = BytesMut::with_capacity(MAX_REQUEST_LINE_PEEK);
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);

    loop {
        if let Some(line_end) = buf.windows(2).position(|w| w == b"\r\n") {
            let line = std::str::from_utf8(&buf[..line_end]).unwrap_or("");
            let route = parse_route_from_request_line(line);
            return Ok((buf, route));
        }
        if buf.len() >= MAX_REQUEST_LINE_PEEK {
            return Ok((buf, None));
        }

        let mut tmp = [0u8; 128];
        let max_read = (MAX_REQUEST_LINE_PEEK - buf.len()).min(tmp.len());
        let n = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            () = &mut sleep => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "HTTP request line timeout"));
            }
            res = stream.read(&mut tmp[..max_read]) => res?,
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF before request line",
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn parse_route_from_request_line(line: &str) -> Option<WssRoute> {
    let mut parts = line.split_ascii_whitespace();
    let _method = parts.next()?;
    let target = parts.next()?;
    let path = target.split('?').next().unwrap_or(target);
    match path {
        WSS_DECK_PATH | "/" => Some(WssRoute::Deck),
        WSS_AGENT_PATH => Some(WssRoute::Agent),
        _ => None,
    }
}

async fn handle_multiplexed_wss_connection(
    tcp: TcpStream,
    peer: std::net::SocketAddr,
    acceptor: TlsAcceptor,
    hub_state: Arc<HubState>,
    cancel: CancellationToken,
) {
    let deadline = tokio::time::Instant::now() + WSS_UPGRADE_TIMEOUT;

    let mut tls_stream = tokio::select! {
        biased;
        () = cancel.cancelled() => return,
        res = tokio::time::timeout_at(deadline, acceptor.accept(tcp)) => match res {
            Ok(Ok(s)) => s,
            Ok(Err(err)) => {
                tracing::debug!(%peer, error = %err, "wss TLS handshake failed");
                return;
            }
            Err(_) => {
                tracing::debug!(%peer, "wss TLS handshake timed out");
                return;
            }
        }
    };

    let (prefix, peeked_route) = match peek_request_route(&mut tls_stream, deadline, &cancel).await
    {
        Ok(res) => res,
        Err(err) => {
            tracing::debug!(%peer, error = %err, "failed peeking wss HTTP request line");
            return;
        }
    };

    let Some(expected_route) = peeked_route else {
        // Static 404 without echoing untrusted request path; pass minimal config so tungstenite
        // writes a clean HTTP 404 upgrade error response if valid HTTP, then closes.
        let prefixed = PrefixedStream {
            prefix,
            inner: tls_stream,
        };
        let reject_cb = |_req: &Request, _resp: Response| -> Result<Response, ErrorResponse> {
            let mut err_resp = ErrorResponse::new(Some("not found".to_owned()));
            *err_resp.status_mut() = StatusCode::NOT_FOUND;
            Err(err_resp)
        };
        let _ = tokio::time::timeout_at(
            deadline,
            tokio_tungstenite::accept_hdr_async_with_config(
                prefixed,
                reject_cb,
                Some(deck_websocket_config()),
            ),
        )
        .await;
        return;
    };

    let ws_cfg = match expected_route {
        WssRoute::Deck => deck_websocket_config(),
        WssRoute::Agent => agent_websocket_config(),
    };

    let callback = |req: &Request, response: Response| -> Result<Response, ErrorResponse> {
        let actual_route = match req.uri().path() {
            WSS_DECK_PATH | "/" => Some(WssRoute::Deck),
            WSS_AGENT_PATH => Some(WssRoute::Agent),
            _ => None,
        };
        if actual_route == Some(expected_route) {
            Ok(response)
        } else {
            let mut err_resp = ErrorResponse::new(Some("not found".to_owned()));
            *err_resp.status_mut() = StatusCode::NOT_FOUND;
            Err(err_resp)
        }
    };

    let prefixed = PrefixedStream {
        prefix,
        inner: tls_stream,
    };

    let ws_stream = tokio::select! {
        biased;
        () = cancel.cancelled() => return,
        res = tokio::time::timeout_at(
            deadline,
            tokio_tungstenite::accept_hdr_async_with_config(prefixed, callback, Some(ws_cfg)),
        ) => match res {
            Ok(Ok(ws)) => ws,
            Ok(Err(err)) => {
                tracing::debug!(%peer, error = %err, "wss WebSocket upgrade failed");
                return;
            }
            Err(_) => {
                tracing::debug!(%peer, "wss WebSocket upgrade timed out");
                return;
            }
        }
    };

    match expected_route {
        WssRoute::Deck => match run_ws_deck_session(ws_stream, hub_state, cancel).await {
            Ok(outcome) => tracing::info!(%peer, ?outcome, "wss deck session ended"),
            Err(err) => tracing::debug!(%peer, error = %err, "wss deck session failed"),
        },
        WssRoute::Agent => match run_remote_agent_ws_session(ws_stream, hub_state, cancel).await {
            Ok(agent_id) => tracing::info!(%peer, %agent_id, "remote agent disconnected"),
            Err(err) => tracing::debug!(%peer, error = %err, "remote agent session failed"),
        },
    }
}

async fn drain_join_set(tasks: &mut JoinSet<()>) {
    let drain = async {
        while let Some(res) = tasks.join_next().await {
            if let Err(join_err) = res {
                tracing::error!(error = %join_err, "wss task panicked during shutdown");
            }
        }
    };
    if tokio::time::timeout(WSS_SHUTDOWN_TIMEOUT, drain)
        .await
        .is_err()
    {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
}
