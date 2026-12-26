//! Phase 2B Outbound Mutual-Auth Remote Agent Server & Client over pinned `wss://`
//! (`docs/ARCHITECTURE.md` §2 & §7.2).
//!
//! Security & Reliability Invariants:
//! - Controlled target computers NEVER open a listening input-injection port; remote Agents dial
//!   OUT to the Hub over certificate-pinned `wss://` (`build_pinned_client_config`).
//! - 2-round mutual HMAC-SHA256 authentication binds `agent_nonce`, `hub_nonce`, `hub_id`, and
//!   `agent_id` using distinct domain separators (`openplaten-v1-agent-hub` vs
//!   `openplaten-v1-agent-client`).
//! - Target registration is wrapped in an RAII [`RegisteredAgentGuard`] so `AuthResult` write
//!   failures, cancellations, or panics can NEVER leak a zombie `RemoteAgentTarget`.
//! - Reconnecting with the same `agent_id` atomically allocates the next `target_session`
//!   generation and immediately cancels the displaced old session task.
//! - `online`, `pending` RPCs, and [`MAX_INFLIGHT_RPCS`] share one mutex with an RAII
//!   [`PendingRpcGuard`] preventing map leaks on early drop/cancellation.
//! - Action deadlines are serialized as relative `remaining_budget_ms` to avoid cross-host
//!   clock-skew failures.
//! - Periodic keepalive `Ping` (10s) and dead-peer read timeout (30s) detect silent NAT/Wi-Fi
//!   drops; client command execution runs in a bounded `JoinSet` so urgent `ReleaseAll` /
//!   `KeyRelease` / `cancel` are never blocked behind slow commands.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use openplaten_agent::{
    ActionContext, AgentCommand, AgentError, AgentExecutor, AgentResponse, CapabilityMap, OsBackend,
};
use openplaten_protocol::{MAX_DEVICE_ID_LEN, Psk, compute_auth_mac, verify_auth_mac};
use rand::RngCore;
use rand::rngs::OsRng;
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::router::{BoxFuture, TargetAgent};
use crate::session::HubState;
use crate::tls::{TlsError, build_pinned_client_config};
use crate::ws_deck::WSS_AGENT_PATH;

/// Domain separator for Hub -> Agent mutual authentication proof.
pub const DOMAIN_AGENT_HUB_AUTH: &[u8] = b"openplaten-v1-agent-hub";

/// Domain separator for Agent -> Hub mutual authentication proof.
pub const DOMAIN_AGENT_CLIENT_AUTH: &[u8] = b"openplaten-v1-agent-client";

/// Maximum JSON WebSocket message size for remote agent sessions (768 KiB: accommodates
/// base64-encoded `NowPlayingInfo` album art thumbnails up to 512 KiB cleanly).
pub const MAX_AGENT_WS_MESSAGE: usize = 768 * 1024;

/// Maximum concurrent in-flight RPCs per remote agent connection.
pub const MAX_INFLIGHT_RPCS: usize = 32;

/// Dedicated cap on concurrent per-lease/per-session release tasks on the outbound client side,
/// matching Hub's `RELEASE_RPC_HEADROOM = 64`. Emergency `ReleaseAll` is never rejected.
const MAX_INFLIGHT_RELEASE_RPCS: usize = 64;

/// Maximum wire action deadline budget accepted from the Hub (1 hour; prevents `SystemTime` overflow).
const MAX_WIRE_ACTION_BUDGET_MS: u64 = 3_600_000;

/// Handshake timeout for remote agent connections (covers connect, TLS, WS upgrade, and auth).
pub const REMOTE_AGENT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Default timeout for a single Hub -> Remote Agent RPC call.
pub const DEFAULT_REMOTE_AGENT_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Periodic keepalive ping interval on active remote agent tunnels.
pub const REMOTE_AGENT_PING_INTERVAL: Duration = Duration::from_secs(10);

/// Dead-peer read timeout on active remote agent tunnels (3x ping interval).
pub const REMOTE_AGENT_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Dedicated headroom reserved for emergency `KeyRelease` / `ReleaseAll` / `ReleaseSession`
/// RPCs so 32 normal in-flight commands can NEVER reject a key release.
const RELEASE_RPC_HEADROOM: usize = 64;

/// Bounded send timeout for release RPCs and client RPC replies.
const REMOTE_SEND_TIMEOUT: Duration = Duration::from_secs(2);

const AGENT_OUTBOUND_QUEUE_CAP: usize = 64;
const UNIFORM_AGENT_AUTH_ERROR: &str = "authentication failed";

/// `WebSocketConfig` enforcing a 64 KiB message/frame cap for remote agent sessions.
#[must_use]
pub fn agent_websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_AGENT_WS_MESSAGE))
        .max_frame_size(Some(MAX_AGENT_WS_MESSAGE))
}

/// Errors produced by remote agent server sessions or outbound client connections.
#[derive(Debug, Error)]
pub enum RemoteAgentError {
    /// TLS configuration or handshake error (including pinned cert mismatch).
    #[error("TLS error: {0}")]
    Tls(#[from] TlsError),

    /// Underlying TCP or TLS I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// WebSocket upgrade or transport failure.
    #[error("WebSocket error: {0}")]
    WebSocket(String),

    /// Mutual HMAC-SHA256 handshake failed or was rejected.
    #[error("remote agent authentication failed: {0}")]
    AuthFailed(String),

    /// Malformed or unexpected protocol message.
    #[error("remote agent protocol error: {0}")]
    Protocol(String),
}

/// Wire representation of [`ActionContext`] carrying a relative `remaining_budget_ms`
/// instead of an absolute `SystemTime` so cross-host clock skew cannot fail valid RPCs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireActionContext {
    pub deck_id: String,
    pub interaction_id: Uuid,
    pub scene_revision: u64,
    pub target_id: String,
    pub target_session: u64,
    pub remaining_budget_ms: Option<u64>,
}

impl WireActionContext {
    /// Convert an [`ActionContext`] to wire form, returning `Err(AgentError::Timeout)` if the
    /// deadline has already elapsed before transmission.
    pub fn from_action_context(ctx: &ActionContext) -> Result<Self, AgentError> {
        let remaining_budget_ms = match ctx.deadline {
            None => None,
            Some(deadline) => {
                let Ok(remaining) = deadline.duration_since(SystemTime::now()) else {
                    return Err(AgentError::Timeout {
                        operation: "action_deadline".to_owned(),
                    });
                };
                if remaining.is_zero() {
                    return Err(AgentError::Timeout {
                        operation: "action_deadline".to_owned(),
                    });
                }
                Some(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX))
            }
        };
        Ok(Self {
            deck_id: ctx.deck_id.clone(),
            interaction_id: ctx.interaction_id,
            scene_revision: ctx.scene_revision,
            target_id: ctx.target_id.clone(),
            target_session: ctx.target_session,
            remaining_budget_ms,
        })
    }

    /// Reconstruct a local [`ActionContext`] relative to the receiving host's current clock,
    /// clamping extreme wire budgets to prevent `SystemTime` overflow panics.
    #[must_use]
    pub fn into_action_context(self) -> ActionContext {
        ActionContext {
            deck_id: self.deck_id,
            interaction_id: self.interaction_id,
            scene_revision: self.scene_revision,
            target_id: self.target_id,
            target_session: self.target_session,
            deadline: self.remaining_budget_ms.and_then(|ms| {
                SystemTime::now()
                    .checked_add(Duration::from_millis(ms.min(MAX_WIRE_ACTION_BUDGET_MS)))
            }),
        }
    }
}

/// JSON-over-WSS remote agent protocol envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentWireMsg {
    /// Round 1 (Agent -> Hub): agent identity, fresh 32B nonce, and initial capabilities.
    Hello {
        agent_id: String,
        agent_nonce_hex: String,
        capabilities: CapabilityMap,
    },
    /// Round 2 (Hub -> Agent): hub identity, fresh 32B nonce, and Hub HMAC proof.
    Challenge {
        hub_id: String,
        hub_nonce_hex: String,
        hub_mac_hex: String,
    },
    /// Round 3 (Agent -> Hub): Agent HMAC proof after verifying `Challenge`.
    AuthResponse {
        agent_mac_hex: String,
    },
    /// Round 4 (Hub -> Agent): final authentication outcome and assigned `target_session`.
    AuthResult {
        authenticated: bool,
        target_session: u64,
        error: Option<String>,
    },
    /// Hub -> Agent: execute a command under its immutable [`WireActionContext`].
    Execute {
        req_id: Uuid,
        ctx: WireActionContext,
        cmd: AgentCommand,
    },
    /// Agent -> Hub: result of [`Self::Execute`].
    ExecuteResult {
        req_id: Uuid,
        result: Result<AgentResponse, AgentError>,
    },
    /// Hub -> Agent: release all key leases owned by `session_id`.
    ReleaseSession {
        req_id: Uuid,
        session_id: u64,
    },
    /// Hub -> Agent: emergency release of all held keys.
    ReleaseAll {
        req_id: Uuid,
    },
    /// Agent -> Hub: result of [`Self::ReleaseSession`] or [`Self::ReleaseAll`].
    ReleaseResult {
        req_id: Uuid,
        result: Result<usize, AgentError>,
    },
    /// Agent -> Hub: updated live capability map.
    CapabilitiesUpdate {
        capabilities: CapabilityMap,
    },
    /// Keepalive ping/pong.
    Ping {
        ts_ms: u64,
    },
    Pong {
        ts_ms: u64,
    },
}

enum PendingReply {
    Execute(oneshot::Sender<Result<AgentResponse, AgentError>>),
    Release(oneshot::Sender<Result<usize, AgentError>>),
}

struct RpcPendingState {
    online: bool,
    pending: HashMap<Uuid, PendingReply>,
}

/// RAII guard that removes `req_id` from `RpcPendingState::pending` if an RPC future is
/// dropped/cancelled early before completion.
struct PendingRpcGuard {
    state: Arc<Mutex<RpcPendingState>>,
    req_id: Uuid,
}

impl Drop for PendingRpcGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.pending.remove(&self.req_id);
        }
    }
}

/// Hub-side [`TargetAgent`] proxy forwarding [`AgentCommand`]s over an authenticated `wss://`
/// tunnel to a remote computer running `openplaten-agent`.
pub struct RemoteAgentTarget {
    agent_id: String,
    target_session: AtomicU64,
    capabilities: RwLock<CapabilityMap>,
    outbound_tx: mpsc::Sender<AgentWireMsg>,
    rpc_state: Arc<Mutex<RpcPendingState>>,
}

impl std::fmt::Debug for RemoteAgentTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteAgentTarget")
            .field("agent_id", &self.agent_id)
            .field("online", &self.is_online())
            .field(
                "target_session",
                &self.target_session.load(Ordering::Acquire),
            )
            .finish_non_exhaustive()
    }
}

impl RemoteAgentTarget {
    fn new(
        agent_id: String,
        capabilities: CapabilityMap,
        outbound_tx: mpsc::Sender<AgentWireMsg>,
    ) -> Self {
        Self {
            agent_id,
            target_session: AtomicU64::new(0),
            capabilities: RwLock::new(capabilities),
            outbound_tx,
            rpc_state: Arc::new(Mutex::new(RpcPendingState {
                online: true,
                pending: HashMap::new(),
            })),
        }
    }

    fn set_target_session(&self, generation: u64) {
        self.target_session.store(generation, Ordering::Release);
    }

    fn update_capabilities(&self, caps: CapabilityMap) {
        if let Ok(mut guard) = self.capabilities.write() {
            *guard = caps;
        }
    }

    fn register_pending(
        &self,
        req_id: Uuid,
        reply: PendingReply,
        exempt_from_limit: bool,
    ) -> Result<PendingRpcGuard, AgentError> {
        let mut guard = self
            .rpc_state
            .lock()
            .map_err(|_| AgentError::Platform("pending RPC lock poisoned".to_owned()))?;
        if !guard.online {
            return Err(AgentError::HostOffline);
        }
        let cap = if exempt_from_limit {
            MAX_INFLIGHT_RPCS + RELEASE_RPC_HEADROOM
        } else {
            MAX_INFLIGHT_RPCS
        };
        if guard.pending.len() >= cap {
            return Err(AgentError::Platform(format!(
                "remote agent `{}` exceeded max in-flight RPCs ({cap})",
                self.agent_id
            )));
        }
        guard.pending.insert(req_id, reply);
        drop(guard);
        Ok(PendingRpcGuard {
            state: Arc::clone(&self.rpc_state),
            req_id,
        })
    }

    fn mark_offline_and_fail_pending(&self) {
        let drained: Vec<PendingReply> = if let Ok(mut guard) = self.rpc_state.lock() {
            guard.online = false;
            guard.pending.drain().map(|(_, v)| v).collect()
        } else {
            Vec::new()
        };
        for waiter in drained {
            match waiter {
                PendingReply::Execute(tx) => {
                    let _ = tx.send(Err(AgentError::HostOffline));
                }
                PendingReply::Release(tx) => {
                    let _ = tx.send(Err(AgentError::HostOffline));
                }
            }
        }
    }

    fn complete_execute(&self, req_id: Uuid, result: Result<AgentResponse, AgentError>) {
        let waiter = self
            .rpc_state
            .lock()
            .ok()
            .and_then(|mut g| g.pending.remove(&req_id));
        if let Some(PendingReply::Execute(tx)) = waiter {
            let _ = tx.send(result);
        }
    }

    fn complete_release(&self, req_id: Uuid, result: Result<usize, AgentError>) {
        let waiter = self
            .rpc_state
            .lock()
            .ok()
            .and_then(|mut g| g.pending.remove(&req_id));
        if let Some(PendingReply::Release(tx)) = waiter {
            let _ = tx.send(result);
        }
    }
}

impl TargetAgent for RemoteAgentTarget {
    fn target_id(&self) -> &str {
        &self.agent_id
    }

    fn is_online(&self) -> bool {
        self.rpc_state.lock().is_ok_and(|g| g.online)
    }

    fn target_session(&self) -> u64 {
        self.target_session.load(Ordering::Acquire)
    }

    fn capabilities(&self) -> BoxFuture<'_, CapabilityMap> {
        let caps = self
            .capabilities
            .read()
            .map_or_else(|_| CapabilityMap::new(), |g| g.clone());
        Box::pin(async move { caps })
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ActionContext,
        cmd: AgentCommand,
    ) -> BoxFuture<'a, Result<AgentResponse, AgentError>> {
        Box::pin(async move {
            let is_release = matches!(
                cmd,
                AgentCommand::KeyRelease { .. } | AgentCommand::ReleaseAll
            );
            let wire_ctx = if is_release {
                WireActionContext {
                    deck_id: ctx.deck_id.clone(),
                    interaction_id: ctx.interaction_id,
                    scene_revision: ctx.scene_revision,
                    target_id: ctx.target_id.clone(),
                    target_session: ctx.target_session,
                    remaining_budget_ms: None,
                }
            } else {
                WireActionContext::from_action_context(ctx)?
            };

            let req_id = Uuid::new_v4();
            let (tx, rx) = oneshot::channel();
            let _pending_guard =
                self.register_pending(req_id, PendingReply::Execute(tx), is_release)?;

            let msg = AgentWireMsg::Execute {
                req_id,
                ctx: wire_ctx,
                cmd,
            };
            if is_release {
                match tokio::time::timeout(REMOTE_SEND_TIMEOUT, self.outbound_tx.send(msg)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return Err(AgentError::HostOffline),
                    Err(_) => {
                        return Err(AgentError::Timeout {
                            operation: format!("remote_release_enqueue({})", self.agent_id),
                        });
                    }
                }
            } else if self.outbound_tx.try_send(msg).is_err() {
                return Err(AgentError::HostOffline);
            }

            let timeout_dur = ctx
                .remaining_budget()
                .map_or(DEFAULT_REMOTE_AGENT_RPC_TIMEOUT, |d| {
                    d.min(DEFAULT_REMOTE_AGENT_RPC_TIMEOUT)
                });

            match tokio::time::timeout(timeout_dur, rx).await {
                Ok(Ok(res)) => res,
                Ok(Err(_)) => Err(AgentError::HostOffline),
                Err(_) => Err(AgentError::Timeout {
                    operation: format!("remote_agent({})", self.agent_id),
                }),
            }
        })
    }

    fn release_session(&self, session_id: u64) -> BoxFuture<'_, Result<usize, AgentError>> {
        Box::pin(async move {
            let req_id = Uuid::new_v4();
            let (tx, rx) = oneshot::channel();
            let _pending_guard = self.register_pending(req_id, PendingReply::Release(tx), true)?;

            match tokio::time::timeout(
                REMOTE_SEND_TIMEOUT,
                self.outbound_tx
                    .send(AgentWireMsg::ReleaseSession { req_id, session_id }),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return Err(AgentError::HostOffline),
                Err(_) => {
                    return Err(AgentError::Timeout {
                        operation: "remote_release_session_enqueue".to_owned(),
                    });
                }
            }
            match tokio::time::timeout(REMOTE_SEND_TIMEOUT, rx).await {
                Ok(Ok(res)) => res,
                Ok(Err(_)) => Err(AgentError::HostOffline),
                Err(_) => Err(AgentError::Timeout {
                    operation: "remote_release_session".to_owned(),
                }),
            }
        })
    }

    fn release_all(&self) -> BoxFuture<'_, Result<usize, AgentError>> {
        Box::pin(async move {
            let req_id = Uuid::new_v4();
            let (tx, rx) = oneshot::channel();
            let _pending_guard = self.register_pending(req_id, PendingReply::Release(tx), true)?;

            match tokio::time::timeout(
                REMOTE_SEND_TIMEOUT,
                self.outbound_tx.send(AgentWireMsg::ReleaseAll { req_id }),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return Err(AgentError::HostOffline),
                Err(_) => {
                    return Err(AgentError::Timeout {
                        operation: "remote_release_all_enqueue".to_owned(),
                    });
                }
            }
            match tokio::time::timeout(REMOTE_SEND_TIMEOUT, rx).await {
                Ok(Ok(res)) => res,
                Ok(Err(_)) => Err(AgentError::HostOffline),
                Err(_) => Err(AgentError::Timeout {
                    operation: "remote_release_all".to_owned(),
                }),
            }
        })
    }
}

/// Aborts a spawned Tokio task automatically on drop.
struct AbortOnDropHandle(JoinHandle<()>);

impl Drop for AbortOnDropHandle {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// RAII cleanup guard for a registered [`RemoteAgentTarget`].
///
/// Guarantees that on ANY error path (including `AuthResult` write failure), task drop, or
/// panic: the writer task is aborted, the target is marked offline and all pending RPCs fail
/// immediately with [`AgentError::HostOffline`], and `unregister_if_generation` removes this
/// exact generation from [`crate::TargetRegistry`].
struct RegisteredAgentGuard {
    hub_state: Arc<HubState>,
    agent_id: String,
    generation: u64,
    target: Arc<RemoteAgentTarget>,
    writer_task: Option<AbortOnDropHandle>,
}

impl Drop for RegisteredAgentGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.writer_task.take() {
            drop(handle);
        }
        self.target.mark_offline_and_fail_pending();
        self.hub_state
            .targets()
            .unregister_if_generation(&self.agent_id, self.generation);
    }
}

/// Hub-side handler for an incoming remote agent WebSocket session over `wss://`.
#[allow(clippy::too_many_lines)]
pub async fn run_remote_agent_ws_session<S>(
    ws_stream: WebSocketStream<S>,
    hub_state: Arc<HubState>,
    cancel: CancellationToken,
) -> Result<String, RemoteAgentError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let session_cancel = cancel.child_token();
    let (mut sink, mut stream) = ws_stream.split();
    let deadline = tokio::time::Instant::now() + REMOTE_AGENT_HANDSHAKE_TIMEOUT;

    // Round 1: Receive Agent Hello and validate `agent_id` BEFORE logging.
    let (agent_id, agent_nonce, initial_caps) =
        match recv_json_with_deadline(&mut stream, deadline, &session_cancel).await? {
            AgentWireMsg::Hello {
                agent_id,
                agent_nonce_hex,
                capabilities,
            } => {
                if agent_id.is_empty() || agent_id.len() > MAX_DEVICE_ID_LEN {
                    let _ = send_auth_reject_timed(&mut sink, deadline, &session_cancel).await;
                    return Err(RemoteAgentError::AuthFailed(
                        UNIFORM_AGENT_AUTH_ERROR.to_owned(),
                    ));
                }
                let Ok(nonce) = decode_nonzero_32(&agent_nonce_hex) else {
                    let _ = send_auth_reject_timed(&mut sink, deadline, &session_cancel).await;
                    return Err(RemoteAgentError::AuthFailed(
                        "invalid or zero agent nonce".to_owned(),
                    ));
                };
                (agent_id, nonce, capabilities)
            }
            other => {
                return Err(RemoteAgentError::Protocol(format!(
                    "expected Hello, got {other:?}"
                )));
            }
        };

    let Some(paired) = hub_state.config().find_agent(&agent_id) else {
        tracing::warn!(%agent_id, "rejecting unknown remote agent");
        let _ = send_auth_reject_timed(&mut sink, deadline, &session_cancel).await;
        return Err(RemoteAgentError::AuthFailed(
            UNIFORM_AGENT_AUTH_ERROR.to_owned(),
        ));
    };

    // Round 2: Generate Hub nonce, bind `hub_id` + both nonces + `agent_id`, send Challenge.
    let hub_id = &hub_state.config().hub_id;
    let hub_nonce = generate_nonzero_nonce();
    let combined = combine_agent_nonces_and_hub(&agent_nonce, &hub_nonce, hub_id);
    let hub_mac = compute_auth_mac(
        &paired.psk,
        DOMAIN_AGENT_HUB_AUTH,
        &combined,
        agent_id.as_bytes(),
    )
    .map_err(|err| RemoteAgentError::AuthFailed(err.to_string()))?;

    send_json_with_deadline(
        &mut sink,
        &AgentWireMsg::Challenge {
            hub_id: hub_id.clone(),
            hub_nonce_hex: hex::encode(hub_nonce),
            hub_mac_hex: hex::encode(hub_mac),
        },
        deadline,
        &session_cancel,
    )
    .await?;

    // Round 3: Receive and verify Agent AuthResponse MAC.
    let agent_mac = match recv_json_with_deadline(&mut stream, deadline, &session_cancel).await? {
        AgentWireMsg::AuthResponse { agent_mac_hex } => {
            let Ok(mac) = decode_exact_32(&agent_mac_hex) else {
                let _ = send_auth_reject_timed(&mut sink, deadline, &session_cancel).await;
                return Err(RemoteAgentError::AuthFailed(
                    "invalid agent MAC hex".to_owned(),
                ));
            };
            mac
        }
        other => {
            return Err(RemoteAgentError::Protocol(format!(
                "expected AuthResponse, got {other:?}"
            )));
        }
    };

    if verify_auth_mac(
        &paired.psk,
        DOMAIN_AGENT_CLIENT_AUTH,
        &combined,
        agent_id.as_bytes(),
        &agent_mac,
    )
    .is_err()
    {
        tracing::warn!(%agent_id, "remote agent HMAC verification failed");
        let _ = send_auth_reject_timed(&mut sink, deadline, &session_cancel).await;
        return Err(RemoteAgentError::AuthFailed(
            UNIFORM_AGENT_AUTH_ERROR.to_owned(),
        ));
    }

    // Round 4: Atomically register RemoteAgentTarget (setting generation before visibility and
    // cancelling any displaced older connection for `agent_id`), protected by RAII guard!
    let (out_tx, mut out_rx) = mpsc::channel::<AgentWireMsg>(AGENT_OUTBOUND_QUEUE_CAP);
    let target = Arc::new(RemoteAgentTarget::new(
        agent_id.clone(),
        initial_caps,
        out_tx.clone(),
    ));
    let target_for_hook = Arc::clone(&target);
    let generation = hub_state.targets().register_with_hooks(
        Arc::clone(&target) as Arc<dyn TargetAgent>,
        Some(session_cancel.clone()),
        move |gen_id| target_for_hook.set_target_session(gen_id),
    );

    let mut reg_guard = RegisteredAgentGuard {
        hub_state: Arc::clone(&hub_state),
        agent_id: agent_id.clone(),
        generation,
        target: Arc::clone(&target),
        writer_task: None,
    };

    // If writing AuthResult fails or times out, `reg_guard` Drop cleans up immediately!
    send_json_with_deadline(
        &mut sink,
        &AgentWireMsg::AuthResult {
            authenticated: true,
            target_session: generation,
            error: None,
        },
        deadline,
        &session_cancel,
    )
    .await?;

    tracing::info!(
        %agent_id,
        target_session = generation,
        "remote agent authenticated and registered"
    );

    let writer_handle = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if send_json_msg(&mut sink, &msg).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    reg_guard.writer_task = Some(AbortOnDropHandle(writer_handle));

    let mut ping_interval = tokio::time::interval(REMOTE_AGENT_PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_interval.tick().await; // consume immediate initial tick

    let read_timeout = tokio::time::sleep(REMOTE_AGENT_READ_TIMEOUT);
    tokio::pin!(read_timeout);

    loop {
        let writer_fut = async {
            if let Some(ref mut guard_handle) = reg_guard.writer_task {
                let _ = (&mut guard_handle.0).await;
            }
        };

        tokio::select! {
            biased;
            () = session_cancel.cancelled() => break,
            () = writer_fut => break,
            () = &mut read_timeout => {
                tracing::warn!(%agent_id, "remote agent read timeout; closing dead connection");
                break;
            }
            _ = ping_interval.tick() => {
                match out_tx.try_send(AgentWireMsg::Ping { ts_ms: unix_now_ms() }) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
            inbound = recv_json_msg(&mut stream) => {
                read_timeout
                    .as_mut()
                    .reset(tokio::time::Instant::now() + REMOTE_AGENT_READ_TIMEOUT);
                match inbound {
                    Ok(Some(AgentWireMsg::ExecuteResult { req_id, result })) => {
                        target.complete_execute(req_id, result);
                    }
                    Ok(Some(AgentWireMsg::ReleaseResult { req_id, result })) => {
                        target.complete_release(req_id, result);
                    }
                    Ok(Some(AgentWireMsg::CapabilitiesUpdate { capabilities })) => {
                        target.update_capabilities(capabilities);
                    }
                    Ok(Some(AgentWireMsg::Ping { ts_ms })) => {
                        let _ = out_tx.try_send(AgentWireMsg::Pong { ts_ms });
                    }
                    Ok(Some(AgentWireMsg::Pong { .. })) => {}
                    Ok(Some(other)) => {
                        tracing::debug!(%agent_id, ?other, "ignoring unexpected message from remote agent");
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }

    drop(out_tx);
    drop(reg_guard);
    Ok(agent_id)
}

/// Outbound remote OS Agent client that dials `hub_addr` over certificate-pinned `wss://`,
/// completes 2-round mutual HMAC-SHA256 authentication (binding `hub_id`, `agent_id`, and both
/// nonces), and executes Hub commands concurrently in a bounded `JoinSet`.
///
/// Always aborts in-flight tasks and calls `executor.release_all()` on disconnect/cancel.
#[allow(clippy::too_many_lines)]
pub async fn connect_remote_agent<B: OsBackend>(
    hub_addr: SocketAddr,
    expected_cert_sha256: [u8; 32],
    agent_id: String,
    psk: Psk,
    executor: AgentExecutor<B>,
    cancel: CancellationToken,
) -> Result<(), RemoteAgentError> {
    let client_cfg = build_pinned_client_config(expected_cert_sha256)?;
    let connector = TlsConnector::from(client_cfg);
    let deadline = tokio::time::Instant::now() + REMOTE_AGENT_HANDSHAKE_TIMEOUT;

    let tcp = run_with_deadline(deadline, &cancel, TcpStream::connect(hub_addr))
        .await?
        .map_err(RemoteAgentError::Io)?;
    let _ = tcp.set_nodelay(true);

    let server_name = ServerName::try_from("localhost")
        .map_err(|err| RemoteAgentError::Tls(TlsError::Rustls(err.to_string())))?;
    let tls_stream = run_with_deadline(deadline, &cancel, connector.connect(server_name, tcp))
        .await?
        .map_err(|err| RemoteAgentError::Tls(TlsError::Rustls(err.to_string())))?;

    let url = format!("wss://{hub_addr}{WSS_AGENT_PATH}");
    let (ws_stream, _resp) = run_with_deadline(
        deadline,
        &cancel,
        tokio_tungstenite::client_async_with_config(
            url,
            tls_stream,
            Some(agent_websocket_config()),
        ),
    )
    .await?
    .map_err(|err| RemoteAgentError::WebSocket(err.to_string()))?;

    let (mut sink, mut stream) = ws_stream.split();

    // Round 1: Send Hello with fresh 32B nonce and current capabilities.
    let agent_nonce = generate_nonzero_nonce();
    let caps = executor.capabilities().await;
    send_json_with_deadline(
        &mut sink,
        &AgentWireMsg::Hello {
            agent_id: agent_id.clone(),
            agent_nonce_hex: hex::encode(agent_nonce),
            capabilities: caps,
        },
        deadline,
        &cancel,
    )
    .await?;

    // Round 2: Receive Hub Challenge and verify Hub HMAC proof (binding `hub_id`) BEFORE responding!
    let (hub_id, hub_nonce, hub_mac) =
        match recv_json_with_deadline(&mut stream, deadline, &cancel).await? {
            AgentWireMsg::Challenge {
                hub_id,
                hub_nonce_hex,
                hub_mac_hex,
            } => {
                if hub_id.is_empty() || hub_id.len() > MAX_DEVICE_ID_LEN {
                    return Err(RemoteAgentError::AuthFailed(
                        "invalid hub_id in Challenge".to_owned(),
                    ));
                }
                let nonce = decode_nonzero_32(&hub_nonce_hex)
                    .map_err(|e| RemoteAgentError::AuthFailed(e.to_owned()))?;
                let mac = decode_exact_32(&hub_mac_hex)
                    .map_err(|e| RemoteAgentError::AuthFailed(e.to_owned()))?;
                (hub_id, nonce, mac)
            }
            AgentWireMsg::AuthResult { error, .. } => {
                return Err(RemoteAgentError::AuthFailed(
                    error.unwrap_or_else(|| UNIFORM_AGENT_AUTH_ERROR.to_owned()),
                ));
            }
            other => {
                return Err(RemoteAgentError::Protocol(format!(
                    "expected Challenge, got {other:?}"
                )));
            }
        };

    let combined = combine_agent_nonces_and_hub(&agent_nonce, &hub_nonce, &hub_id);
    verify_auth_mac(
        &psk,
        DOMAIN_AGENT_HUB_AUTH,
        &combined,
        agent_id.as_bytes(),
        &hub_mac,
    )
    .map_err(|_| RemoteAgentError::AuthFailed("hub challenge MAC mismatch".to_owned()))?;

    // Round 3: Send Agent AuthResponse proof.
    let agent_mac = compute_auth_mac(
        &psk,
        DOMAIN_AGENT_CLIENT_AUTH,
        &combined,
        agent_id.as_bytes(),
    )
    .map_err(|err| RemoteAgentError::AuthFailed(err.to_string()))?;
    send_json_with_deadline(
        &mut sink,
        &AgentWireMsg::AuthResponse {
            agent_mac_hex: hex::encode(agent_mac),
        },
        deadline,
        &cancel,
    )
    .await?;

    // Round 4: Verify AuthResult.
    match recv_json_with_deadline(&mut stream, deadline, &cancel).await? {
        AgentWireMsg::AuthResult {
            authenticated: true,
            ..
        } => {}
        AgentWireMsg::AuthResult { error, .. } => {
            return Err(RemoteAgentError::AuthFailed(
                error.unwrap_or_else(|| UNIFORM_AGENT_AUTH_ERROR.to_owned()),
            ));
        }
        other => {
            return Err(RemoteAgentError::Protocol(format!(
                "expected AuthResult, got {other:?}"
            )));
        }
    }

    // Dedicated outbound writer task + bounded JoinSet for non-blocking command execution.
    let (out_tx, mut out_rx) = mpsc::channel::<AgentWireMsg>(AGENT_OUTBOUND_QUEUE_CAP);
    let mut writer_task = AbortOnDropHandle(tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if send_json_msg(&mut sink, &msg).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    }));

    let mut in_flight: JoinSet<()> = JoinSet::new();
    let mut in_flight_releases: JoinSet<()> = JoinSet::new();
    let mut ping_interval = tokio::time::interval(REMOTE_AGENT_PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_interval.tick().await;

    let read_timeout = tokio::time::sleep(REMOTE_AGENT_READ_TIMEOUT);
    tokio::pin!(read_timeout);

    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            _ = &mut writer_task.0 => break,
            () = &mut read_timeout => {
                tracing::warn!(%agent_id, "hub connection read timeout; releasing keys");
                break;
            }
            res = in_flight_releases.join_next(), if !in_flight_releases.is_empty() => {
                if let Some(Err(join_err)) = res {
                    tracing::error!(error = %join_err, "remote agent release task panicked");
                }
            }
            res = in_flight.join_next(), if !in_flight.is_empty() => {
                if let Some(Err(join_err)) = res {
                    tracing::error!(error = %join_err, "remote agent execution task panicked");
                }
            }
            _ = ping_interval.tick() => {
                match out_tx.try_send(AgentWireMsg::Ping { ts_ms: unix_now_ms() }) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
            inbound = recv_json_msg(&mut stream) => {
                read_timeout
                    .as_mut()
                    .reset(tokio::time::Instant::now() + REMOTE_AGENT_READ_TIMEOUT);
                match inbound {
                    Ok(Some(AgentWireMsg::Execute { req_id, ctx, cmd })) => {
                        let local_ctx = ctx.into_action_context();
                        let is_release_all = matches!(cmd, AgentCommand::ReleaseAll);
                        let is_key_release = matches!(cmd, AgentCommand::KeyRelease { .. });
                        if is_release_all || is_key_release {
                            if !is_release_all
                                && in_flight_releases.len() >= MAX_INFLIGHT_RELEASE_RPCS
                            {
                                let _ = out_tx.try_send(AgentWireMsg::ExecuteResult {
                                    req_id,
                                    result: Err(AgentError::Platform(
                                        "agent in-flight release limit reached".to_owned(),
                                    )),
                                });
                                continue;
                            }
                            let exec = executor.clone();
                            let tx = out_tx.clone();
                            in_flight_releases.spawn(async move {
                                let result = exec.execute(&local_ctx, cmd).await;
                                let _ = tokio::time::timeout(
                                    REMOTE_SEND_TIMEOUT,
                                    tx.send(AgentWireMsg::ExecuteResult { req_id, result }),
                                )
                                .await;
                            });
                            continue;
                        }
                        if in_flight.len() >= MAX_INFLIGHT_RPCS {
                            let _ = out_tx.try_send(AgentWireMsg::ExecuteResult {
                                req_id,
                                result: Err(AgentError::Platform(
                                    "agent in-flight execution limit reached".to_owned(),
                                )),
                            });
                            continue;
                        }
                        let exec = executor.clone();
                        let tx = out_tx.clone();
                        in_flight.spawn(async move {
                            let result = exec.execute(&local_ctx, cmd).await;
                            let wire_msg = guard_execute_result_wire_size(req_id, result);
                            let _ = tokio::time::timeout(REMOTE_SEND_TIMEOUT, tx.send(wire_msg))
                                .await;
                        });
                    }
                    Ok(Some(AgentWireMsg::ReleaseSession { req_id, session_id })) => {
                        if in_flight_releases.len() >= MAX_INFLIGHT_RELEASE_RPCS {
                            let _ = out_tx.try_send(AgentWireMsg::ReleaseResult {
                                req_id,
                                result: Err(AgentError::Platform(
                                    "agent in-flight release limit reached".to_owned(),
                                )),
                            });
                            continue;
                        }
                        let exec = executor.clone();
                        let tx = out_tx.clone();
                        in_flight_releases.spawn(async move {
                            let result = exec.release_session(session_id).await;
                            let _ = tokio::time::timeout(
                                REMOTE_SEND_TIMEOUT,
                                tx.send(AgentWireMsg::ReleaseResult { req_id, result }),
                            )
                            .await;
                        });
                    }
                    Ok(Some(AgentWireMsg::ReleaseAll { req_id })) => {
                        // Emergency ReleaseAll is NEVER rejected even when per-session releases hit cap.
                        let exec = executor.clone();
                        let tx = out_tx.clone();
                        in_flight_releases.spawn(async move {
                            let result = exec.release_all().await;
                            let _ = tokio::time::timeout(
                                REMOTE_SEND_TIMEOUT,
                                tx.send(AgentWireMsg::ReleaseResult { req_id, result }),
                            )
                            .await;
                        });
                    }
                    Ok(Some(AgentWireMsg::Ping { ts_ms })) => {
                        let _ = out_tx.try_send(AgentWireMsg::Pong { ts_ms });
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }

    // Abort in-flight executions and unconditionally release all held keys on disconnect!
    in_flight.abort_all();
    in_flight_releases.abort_all();
    while in_flight.join_next().await.is_some() {}
    while in_flight_releases.join_next().await.is_some() {}
    let _ = executor.release_all().await;
    drop(out_tx);
    drop(writer_task);
    Ok(())
}

/// Ensure an outgoing `ExecuteResult` never exceeds [`MAX_AGENT_WS_MESSAGE`]:
/// if a `NowPlaying` thumbnail pushes the serialized JSON over the wire limit, strip
/// `thumbnail_bytes` cleanly so track metadata still delivers without breaking the tunnel.
fn guard_execute_result_wire_size(
    req_id: Uuid,
    result: Result<AgentResponse, AgentError>,
) -> AgentWireMsg {
    let msg = AgentWireMsg::ExecuteResult { req_id, result };
    if serde_json::to_vec(&msg).is_ok_and(|raw| raw.len() <= MAX_AGENT_WS_MESSAGE) {
        return msg;
    }
    if let AgentWireMsg::ExecuteResult {
        req_id,
        result: Ok(AgentResponse::NowPlaying(Some(mut np))),
    } = msg
    {
        tracing::warn!(
            %req_id,
            "NowPlaying ExecuteResult exceeded MAX_AGENT_WS_MESSAGE; omitting thumbnail_bytes"
        );
        np.thumbnail_bytes = None;
        let stripped = AgentWireMsg::ExecuteResult {
            req_id,
            result: Ok(AgentResponse::NowPlaying(Some(np))),
        };
        if serde_json::to_vec(&stripped).is_ok_and(|raw| raw.len() <= MAX_AGENT_WS_MESSAGE) {
            return stripped;
        }
    }
    AgentWireMsg::ExecuteResult {
        req_id,
        result: Err(AgentError::Platform(
            "agent response exceeded MAX_AGENT_WS_MESSAGE".to_owned(),
        )),
    }
}

fn combine_agent_nonces_and_hub(
    agent_nonce: &[u8; 32],
    hub_nonce: &[u8; 32],
    hub_id: &str,
) -> [u8; 32] {
    let hub_bytes = hub_id.as_bytes();
    let hub_len = u32::try_from(hub_bytes.len()).unwrap_or(u32::MAX);
    let mut hasher = Sha256::new();
    hasher.update(agent_nonce);
    hasher.update(hub_nonce);
    hasher.update(hub_len.to_le_bytes());
    hasher.update(hub_bytes);
    hasher.finalize().into()
}

fn generate_nonzero_nonce() -> [u8; 32] {
    let mut nonce = [0u8; 32];
    loop {
        OsRng.fill_bytes(&mut nonce);
        if nonce != [0u8; 32] {
            return nonce;
        }
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn decode_exact_32(hex_str: &str) -> Result<[u8; 32], &'static str> {
    let bytes = hex::decode(hex_str.trim()).map_err(|_| "invalid hex")?;
    bytes.try_into().map_err(|_| "expected 32 bytes")
}

fn decode_nonzero_32(hex_str: &str) -> Result<[u8; 32], &'static str> {
    let arr = decode_exact_32(hex_str)?;
    if arr == [0u8; 32] {
        return Err("nonce cannot be all-zero");
    }
    Ok(arr)
}

async fn run_with_deadline<F, T>(
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    fut: F,
) -> Result<T, RemoteAgentError>
where
    F: Future<Output = T>,
{
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(RemoteAgentError::Protocol("cancelled during handshake".to_owned())),
        () = &mut sleep => Err(RemoteAgentError::Protocol("timed out during handshake".to_owned())),
        res = fut => Ok(res),
    }
}

async fn send_auth_reject_timed<S>(
    sink: &mut futures_util::stream::SplitSink<WebSocketStream<S>, Message>,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<(), RemoteAgentError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send_json_with_deadline(
        sink,
        &AgentWireMsg::AuthResult {
            authenticated: false,
            target_session: 0,
            error: Some(UNIFORM_AGENT_AUTH_ERROR.to_owned()),
        },
        deadline,
        cancel,
    )
    .await
}

async fn send_json_with_deadline<S>(
    sink: &mut futures_util::stream::SplitSink<WebSocketStream<S>, Message>,
    msg: &AgentWireMsg,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<(), RemoteAgentError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    run_with_deadline(deadline, cancel, send_json_msg(sink, msg)).await?
}

async fn send_json_msg<S>(
    sink: &mut futures_util::stream::SplitSink<WebSocketStream<S>, Message>,
    msg: &AgentWireMsg,
) -> Result<(), RemoteAgentError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let text = serde_json::to_string(msg)
        .map_err(|err| RemoteAgentError::Protocol(format!("JSON encode failed: {err}")))?;
    sink.send(Message::Text(text.into()))
        .await
        .map_err(|err| RemoteAgentError::WebSocket(err.to_string()))
}

async fn recv_json_msg<S>(
    stream: &mut futures_util::stream::SplitStream<WebSocketStream<S>>,
) -> Result<Option<AgentWireMsg>, RemoteAgentError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        match stream.next().await {
            Some(Ok(Message::Text(text))) => {
                let parsed: AgentWireMsg = serde_json::from_str(&text).map_err(|err| {
                    RemoteAgentError::Protocol(format!("JSON decode failed: {err}"))
                })?;
                return Ok(Some(parsed));
            }
            Some(Ok(Message::Binary(bytes))) => {
                let parsed: AgentWireMsg = serde_json::from_slice(&bytes).map_err(|err| {
                    RemoteAgentError::Protocol(format!("JSON decode failed: {err}"))
                })?;
                return Ok(Some(parsed));
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
            Some(Ok(Message::Close(_))) | None => return Ok(None),
            Some(Err(err)) => return Err(RemoteAgentError::WebSocket(err.to_string())),
        }
    }
}

async fn recv_json_with_deadline<S>(
    stream: &mut futures_util::stream::SplitStream<WebSocketStream<S>>,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<AgentWireMsg, RemoteAgentError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    run_with_deadline(deadline, cancel, recv_json_msg(stream))
        .await??
        .ok_or_else(|| RemoteAgentError::Protocol("EOF during handshake".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_action_context_uses_relative_budget_and_rejects_expired() {
        let valid = ActionContext {
            deck_id: "deck-1".to_owned(),
            interaction_id: Uuid::new_v4(),
            scene_revision: 3,
            target_id: "macbook".to_owned(),
            target_session: 7,
            deadline: Some(SystemTime::now() + Duration::from_secs(4)),
        };
        let wire = WireActionContext::from_action_context(&valid).expect("valid budget");
        let ms = wire.remaining_budget_ms.expect("some ms");
        assert!(ms > 2_000 && ms <= 4_000);
        let reconstructed = wire.into_action_context();
        assert_eq!(reconstructed.target_id, "macbook");
        assert_eq!(reconstructed.target_session, 7);
        assert!(!reconstructed.is_expired());

        let expired = ActionContext {
            deadline: Some(SystemTime::now() - Duration::from_secs(1)),
            ..valid
        };
        assert!(matches!(
            WireActionContext::from_action_context(&expired),
            Err(AgentError::Timeout { .. })
        ));

        // u64::MAX remaining_budget_ms must clamp cleanly without panicking!
        let max_budget = WireActionContext {
            deck_id: "deck-1".to_owned(),
            interaction_id: Uuid::new_v4(),
            scene_revision: 1,
            target_id: "macbook".to_owned(),
            target_session: 7,
            remaining_budget_ms: Some(u64::MAX),
        };
        let clamped_ctx = max_budget.into_action_context();
        assert!(
            clamped_ctx.remaining_budget().expect("clamped")
                <= Duration::from_millis(MAX_WIRE_ACTION_BUDGET_MS)
        );
    }

    #[test]
    fn hub_id_is_cryptographically_bound_into_agent_nonce_digest() {
        let a = [0x11u8; 32];
        let b = [0x22u8; 32];
        assert_ne!(
            combine_agent_nonces_and_hub(&a, &b, "hub-alpha"),
            combine_agent_nonces_and_hub(&a, &b, "hub-beta")
        );
    }
}
