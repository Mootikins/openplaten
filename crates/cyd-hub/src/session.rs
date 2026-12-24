//! Per-deck authenticated session actor, 2-round mutual transcript handshake,
//! dedicated outbound writer with transmit-time monotonic `seq`, coalesced scene resync,
//! deduplication, immutable [`ActionContext`] tracking, stuck-key safety, and latency telemetry.
//!
//! Matches `protocol/schema.cddl` and `docs/ARCHITECTURE.md` §2.4, §4.2, §4.3, §4.4, §8.2.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::{Bytes, BytesMut};
use cyd_agent::{ActionContext, AgentCommand, AgentError, HotkeyMode, MAX_VOLUME_LEVEL};
use cyd_protocol::{
    ActiveTransport, AuthChallenge, AuthResponse, CreditGrant, CreditWindow,
    DOMAIN_DEVICE_TRANSCRIPT, DOMAIN_HUB_TRANSCRIPT, Envelope, FlowConfig, FrameError,
    HandshakeTranscript, Hello, HelloAck, InputEvent, InputKind, Lane, MAX_PATCHES_PER_FRAME,
    MAX_WIRE_USB_FRAME, PROTOCOL_VERSION, Payload, PingPong, PriorityScheduler, ProtoError,
    ProtoErrorCode, ProtocolError, ReleaseReason, Superseded, Telemetry, Toast, UsbCobsCodec,
    WidgetDelta, WidgetPatch, compute_transcript_mac, decode_envelope, encode_envelope,
    verify_transcript_mac,
};
use futures_util::SinkExt;
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::sync::mpsc;
use tokio_util::codec::{Decoder, FramedWrite};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::{ConfigError, HubConfig};
use crate::router::TargetRegistry;
use crate::scene::{ButtonAction, SceneDocument, SceneError, build_scene_transfer};
use crate::serial::{SerialError, SerialLeaseManager, SerialReleaseOutcome, UsbSessionGuard};

/// Bitmask of protocol v1 capabilities supported by this Hub.
pub const HUB_SUPPORTED_CAPS: u64 = 0x0000_FFFF;

/// Uniform wire `HelloAck.reject_reason` returned on any authentication failure
/// (detailed causes remain in server-side logs only).
pub const UNIFORM_AUTH_REJECT_REASON: &str = "authentication failed";

/// Default timeout waiting for the 2-round handshake (`Hello` + `AuthResponse`) to complete.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Default per-command action execution deadline.
pub const DEFAULT_ACTION_DEADLINE: Duration = Duration::from_secs(5);

/// Idle timeout after which an open slider drag interaction context expires.
pub const SLIDER_IDLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum number of recent `(event_id, kind)` entries retained per session for deduplication.
const DEDUP_RING_CAPACITY: usize = 1024;

/// Maximum number of touch->Agent latency samples retained per device for percentile calculation.
const LATENCY_WINDOW_CAPACITY: usize = 256;

/// Bounded outbound writer channel capacity.
const WRITER_CHANNEL_CAPACITY: usize = 128;

/// Bounded session control channel capacity.
const SESSION_CTRL_CHANNEL_CAPACITY: usize = 32;

/// Graceful drain timeout for the outbound writer task on normal shutdown/supersede.
const WRITER_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Bounded brief flush cap when terminating an authenticated session on `release-serial` / cancel
/// so firmware receives `Superseded` before the OS COM handle drops.
const CANCEL_WRITER_DRAIN_TIMEOUT: Duration = Duration::from_millis(150);

/// Errors returned by [`run_deck_session`].
#[derive(Debug, Error)]
pub enum SessionError {
    /// Transport closed or timed out before authentication completed.
    #[error("handshake failed: {0}")]
    HandshakeFailed(String),

    /// Device failed protocol version or 2-round HMAC-SHA256 transcript authentication.
    #[error("authentication rejected: {0}")]
    AuthRejected(String),

    /// Underlying I/O error on the stream.
    #[error("transport I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Protocol encode/decode failure.
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),

    /// Scene encoding error.
    #[error("scene error: {0}")]
    Scene(#[from] SceneError),
}

/// Errors returned by Hub-to-session control commands (such as API-triggered scene resync).
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SessionControlError {
    /// Device does not have an active authenticated session.
    #[error("device `{0}` is not connected")]
    DeviceOffline(String),

    /// Session control channel is full or closed.
    #[error("session control channel unavailable for `{0}`")]
    ChannelUnavailable(String),
}

/// Terminal reason reported when [`run_deck_session`] finishes cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOutcome {
    /// Peer closed stream / USB cable disconnected (EOF or I/O error).
    TransportClosed {
        device_id: String,
        session_id: u64,
        released_keys: usize,
    },
    /// Session was superseded by a newer authenticated session for the same `device_id`.
    Superseded {
        device_id: String,
        session_id: u64,
        new_session_id: u64,
        released_keys: usize,
    },
    /// Session was cancelled externally (e.g. `release-serial` or Hub shutdown).
    Cancelled {
        device_id: String,
        session_id: u64,
        released_keys: usize,
    },
}

/// Rolling percentile statistics for touch->Agent execution latency (in microseconds).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencyStats {
    /// Number of samples currently in the rolling window.
    pub sample_count: usize,
    /// Median (50th percentile) latency in microseconds.
    pub p50_us: u64,
    /// 95th percentile latency in microseconds.
    pub p95_us: u64,
    /// 99th percentile latency in microseconds.
    pub p99_us: u64,
    /// Maximum latency observed in the rolling window in microseconds.
    pub max_us: u64,
}

#[derive(Debug)]
struct LatencyTracker {
    samples: VecDeque<u64>,
    capacity: usize,
}

impl LatencyTracker {
    fn new(capacity: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(capacity),
            capacity: capacity.max(1),
        }
    }

    fn record_us(&mut self, micros: u64) {
        if self.samples.len() >= self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(micros);
    }

    fn snapshot(&self) -> LatencyStats {
        if self.samples.is_empty() {
            return LatencyStats::default();
        }
        let mut sorted: Vec<u64> = self.samples.iter().copied().collect();
        sorted.sort_unstable();
        let len = sorted.len();
        LatencyStats {
            sample_count: len,
            p50_us: percentile_nearest_rank(&sorted, 50),
            p95_us: percentile_nearest_rank(&sorted, 95),
            p99_us: percentile_nearest_rank(&sorted, 99),
            max_us: sorted[len - 1],
        }
    }
}

fn percentile_nearest_rank(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (sorted.len().saturating_mul(pct).div_ceil(100)).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}

#[derive(Debug)]
struct DeviceRuntimeState {
    latest_telemetry: Option<Telemetry>,
    applied_scene_rev: Option<u64>,
    latency: LatencyTracker,
    framing_errors: u64,
    protocol_errors: u64,
    events_processed: u64,
    events_deduplicated: u64,
}

impl Default for DeviceRuntimeState {
    fn default() -> Self {
        Self {
            latest_telemetry: None,
            applied_scene_rev: None,
            latency: LatencyTracker::new(LATENCY_WINDOW_CAPACITY),
            framing_errors: 0,
            protocol_errors: 0,
            events_processed: 0,
            events_deduplicated: 0,
        }
    }
}

/// Bounded deduplication ring for `(event_id, kind)` within a single session.
#[derive(Debug)]
struct EventDeduplicator {
    order: VecDeque<(u64, InputKind)>,
    seen: HashSet<(u64, InputKind)>,
    capacity: usize,
}

impl EventDeduplicator {
    fn new(capacity: usize) -> Self {
        Self {
            order: VecDeque::with_capacity(capacity),
            seen: HashSet::with_capacity(capacity),
            capacity: capacity.max(1),
        }
    }

    /// Returns `true` if this event is a duplicate and must NOT be re-executed.
    fn is_duplicate_or_record(&mut self, event_id: u64, kind: InputKind) -> bool {
        if kind == InputKind::SliderMove {
            return false;
        }
        let key = (event_id, kind);
        if self.seen.contains(&key) {
            return true;
        }
        if self.order.len() >= self.capacity
            && let Some(evicted) = self.order.pop_front()
        {
            self.seen.remove(&evicted);
        }
        self.order.push_back(key);
        self.seen.insert(key);
        false
    }
}

#[derive(Debug)]
enum SessionControl {
    Supersede {
        new_session_id: u64,
        reason: Option<String>,
    },
    ResyncScene,
    SendWidgetPatch(WidgetPatch),
    SendToast(Toast),
}

#[derive(Debug, Clone)]
struct ActiveSessionHandle {
    session_id: u64,
    transport: ActiveTransport,
    port_name: Option<String>,
    fw_version: String,
    screen_w: u16,
    screen_h: u16,
    ctrl_tx: mpsc::Sender<SessionControl>,
    cancel: CancellationToken,
}

#[derive(Default)]
struct SessionTable {
    active: HashMap<String, ActiveSessionHandle>,
    highest_session_id: HashMap<String, u64>,
}

enum RegisterSessionResult {
    Registered {
        displaced: Option<ActiveSessionHandle>,
    },
    AlreadySuperseded {
        authoritative_session_id: u64,
    },
}

/// Serializable device status view exposed by `GET /api/v1/devices`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSnapshot {
    /// Persistent device identifier.
    pub device_id: String,
    /// Human-readable device name.
    pub name: String,
    /// Whether an authenticated session is currently active.
    pub connected: bool,
    /// Active monotonic session ID, if connected.
    pub session_id: Option<u64>,
    /// Active transport (`Usb` or `Wifi`), if connected.
    pub transport: Option<ActiveTransport>,
    /// OS serial port path, if connected over USB.
    pub port_name: Option<String>,
    /// Firmware version reported in `Hello`, if connected.
    pub fw_version: Option<String>,
    /// Display width in pixels reported in `Hello`.
    pub screen_w: Option<u16>,
    /// Display height in pixels reported in `Hello`.
    pub screen_h: Option<u16>,
    /// Latest committed scene revision acknowledged by the device.
    pub applied_scene_rev: Option<u64>,
    /// Whether serial port ownership is currently released for flashing.
    pub serial_released: bool,
    /// Latest device health and power telemetry, if received.
    pub latest_telemetry: Option<Telemetry>,
    /// Rolling touch->Agent execution latency statistics in microseconds.
    pub latency: LatencyStats,
    /// Count of COBS/CRC framing errors recovered on this device.
    pub framing_errors: u64,
    /// Count of CBOR/protocol errors observed on this device.
    pub protocol_errors: u64,
    /// Count of unique input events processed for this device.
    pub events_processed: u64,
    /// Count of duplicate input events suppressed for this device.
    pub events_deduplicated: u64,
}

/// Central shared Hub state owned across session actors, the USB scanner, and the Control API.
///
/// All internal locks are synchronous `std::sync::{Mutex, RwLock}` and are **never** held across
/// `.await` points.
pub struct HubState {
    config: HubConfig,
    targets: Arc<TargetRegistry>,
    serial_leases: Arc<SerialLeaseManager>,
    scene: RwLock<Arc<SceneDocument>>,
    next_session_id: AtomicU64,
    next_patch_seq: AtomicU64,
    sessions: Mutex<SessionTable>,
    device_status: Mutex<HashMap<String, DeviceRuntimeState>>,
}

impl std::fmt::Debug for HubState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubState")
            .field("hub_id", &self.config.hub_id)
            .field("active_devices", &self.active_device_count())
            .field("targets", &self.targets)
            .finish_non_exhaustive()
    }
}

impl HubState {
    /// Construct and validate shared [`HubState`].
    pub fn new(
        config: HubConfig,
        targets: Arc<TargetRegistry>,
        scene: SceneDocument,
    ) -> Result<Self, ConfigError> {
        config.validate()?;
        Ok(Self {
            config,
            targets,
            serial_leases: Arc::new(SerialLeaseManager::new()),
            scene: RwLock::new(Arc::new(scene)),
            next_session_id: AtomicU64::new(1),
            next_patch_seq: AtomicU64::new(1),
            sessions: Mutex::new(SessionTable::default()),
            device_status: Mutex::new(HashMap::new()),
        })
    }

    /// Borrow immutable [`HubConfig`].
    #[must_use]
    pub fn config(&self) -> &HubConfig {
        &self.config
    }

    /// Borrow the multi-target [`TargetRegistry`].
    #[must_use]
    pub fn targets(&self) -> &Arc<TargetRegistry> {
        &self.targets
    }

    /// Borrow the USB [`SerialLeaseManager`].
    #[must_use]
    pub fn serial_leases(&self) -> &Arc<SerialLeaseManager> {
        &self.serial_leases
    }

    /// Return a cheap `Arc` reference to the current authoritative [`SceneDocument`].
    #[must_use]
    pub fn scene_snapshot(&self) -> Arc<SceneDocument> {
        self.scene.read().map_or_else(
            |_| Arc::new(crate::scene::default_phase1b_scene()),
            |g| Arc::clone(&g),
        )
    }

    /// Replace the authoritative [`SceneDocument`] after validating it.
    pub fn set_scene(&self, scene: SceneDocument) -> Result<(), SceneError> {
        scene.validate()?;
        if let Ok(mut guard) = self.scene.write() {
            *guard = Arc::new(scene);
        }
        Ok(())
    }

    /// Allocate the next monotonic Hub session identifier (`>= 1`).
    fn allocate_session_id(&self) -> u64 {
        self.next_session_id.fetch_add(1, Ordering::AcqRel)
    }

    /// Register a newly authenticated session as the single authoritative owner for `device_id`,
    /// enforcing strict per-device monotonicity so slower older handshakes can never regress
    /// a newer authoritative session.
    fn register_active_session(
        &self,
        device_id: &str,
        handle: ActiveSessionHandle,
    ) -> RegisterSessionResult {
        if let Ok(mut guard) = self.sessions.lock() {
            if let Some(&highest) = guard.highest_session_id.get(device_id)
                && handle.session_id <= highest
            {
                return RegisterSessionResult::AlreadySuperseded {
                    authoritative_session_id: highest,
                };
            }
            guard
                .highest_session_id
                .insert(device_id.to_owned(), handle.session_id);
            let displaced = guard.active.insert(device_id.to_owned(), handle);
            RegisterSessionResult::Registered { displaced }
        } else {
            RegisterSessionResult::Registered { displaced: None }
        }
    }

    /// Unregister a session ONLY if it is still the active session for `device_id`.
    fn unregister_active_session(&self, device_id: &str, session_id: u64) {
        if let Ok(mut guard) = self.sessions.lock()
            && guard
                .active
                .get(device_id)
                .is_some_and(|h| h.session_id == session_id)
        {
            guard.active.remove(device_id);
        }
    }

    /// Return `true` if `session_id` is still the authoritative active session for `device_id`.
    ///
    /// Used as an ownership fence right before dispatching new holds/actions so a displaced
    /// session can never inject actions after a replacement session has been registered.
    #[must_use]
    pub fn is_session_current(&self, device_id: &str, session_id: u64) -> bool {
        self.sessions.lock().is_ok_and(|g| {
            g.active
                .get(device_id)
                .is_some_and(|h| h.session_id == session_id)
        })
    }

    /// Return the count of currently connected authenticated devices.
    #[must_use]
    pub fn active_device_count(&self) -> usize {
        self.sessions.lock().map_or(0, |g| g.active.len())
    }

    /// Broadcast a coalesced [`WidgetPatch`] (split into chunks of at most
    /// [`MAX_PATCHES_PER_FRAME`]) tagged with the Hub's current `scene_revision` to every
    /// connected authenticated deck session. Returns the count of deck sessions queued.
    pub fn broadcast_widget_patch(&self, deltas: &[WidgetDelta]) -> usize {
        if deltas.is_empty() {
            return 0;
        }
        let base_rev = self.scene_snapshot().revision;
        let senders: Vec<mpsc::Sender<SessionControl>> = self
            .sessions
            .lock()
            .map_or_default(|g| g.active.values().map(|h| h.ctrl_tx.clone()).collect());
        if senders.is_empty() {
            return 0;
        }

        let mut delivered_sessions = 0usize;
        for chunk in deltas.chunks(MAX_PATCHES_PER_FRAME) {
            let patch_seq = self.next_patch_seq.fetch_add(1, Ordering::AcqRel);
            let patch = WidgetPatch {
                base_rev,
                patch_seq,
                deltas: chunk.to_vec(),
            };
            let mut chunk_sent = 0usize;
            for tx in &senders {
                if tx
                    .try_send(SessionControl::SendWidgetPatch(patch.clone()))
                    .is_ok()
                {
                    chunk_sent += 1;
                }
            }
            delivered_sessions = delivered_sessions.max(chunk_sent);
        }
        delivered_sessions
    }

    /// Broadcast a transient [`Toast`] notification to every connected authenticated deck session.
    /// Truncates `message` safely at a UTF-8 char boundary to `MAX_MESSAGE_LEN`.
    pub fn broadcast_toast(&self, message: impl Into<String>, duration_ms: u32) -> usize {
        let msg = truncate_utf8(message.into(), cyd_protocol::MAX_MESSAGE_LEN);
        if msg.is_empty() {
            return 0;
        }
        let toast = Toast {
            message: msg,
            duration_ms: duration_ms.max(250),
        };
        let senders: Vec<mpsc::Sender<SessionControl>> = self
            .sessions
            .lock()
            .map_or_default(|g| g.active.values().map(|h| h.ctrl_tx.clone()).collect());
        let mut count = 0usize;
        for tx in &senders {
            if tx
                .try_send(SessionControl::SendToast(toast.clone()))
                .is_ok()
            {
                count += 1;
            }
        }
        count
    }

    /// Trigger a full transactional `SceneBegin/Chunk/Commit` resync for a connected device.
    pub fn trigger_scene_resync(&self, device_id: &str) -> Result<u64, SessionControlError> {
        let ctrl_tx = self
            .sessions
            .lock()
            .ok()
            .and_then(|g| g.active.get(device_id).map(|h| h.ctrl_tx.clone()))
            .ok_or_else(|| SessionControlError::DeviceOffline(device_id.to_owned()))?;

        ctrl_tx
            .try_send(SessionControl::ResyncScene)
            .map_err(|_| SessionControlError::ChannelUnavailable(device_id.to_owned()))?;

        Ok(self.scene_snapshot().revision)
    }

    /// Release USB serial ownership for flashing, cancelling matching active USB sessions
    /// and awaiting OS handle close completion (bounded 2s timeout).
    pub async fn release_serial_and_wait(
        &self,
        device_id_or_all: &str,
        ttl: Duration,
    ) -> Result<SerialReleaseOutcome, SerialError> {
        self.serial_leases
            .release_serial_and_wait(device_id_or_all, ttl)
            .await
    }

    /// Synchronous serial release helper (does not await handle close).
    pub fn release_serial(
        &self,
        device_id_or_all: &str,
        ttl: Duration,
    ) -> Result<SerialReleaseOutcome, SerialError> {
        self.serial_leases.release_serial(device_id_or_all, ttl)
    }

    /// Reclaim USB serial ownership early.
    #[must_use]
    pub fn reclaim_serial(&self, device_id_or_all: &str) -> bool {
        self.serial_leases.reclaim_serial(device_id_or_all)
    }

    /// Snapshot all paired devices along with live session, telemetry, and latency stats.
    #[must_use]
    pub fn device_snapshots(&self) -> Vec<DeviceSnapshot> {
        let active_map: HashMap<String, ActiveSessionHandle> =
            self.sessions.lock().map_or_default(|g| g.active.clone());

        let mut snapshots = Vec::with_capacity(self.config.paired_devices.len());
        for paired in &self.config.paired_devices {
            let active = active_map.get(&paired.device_id);
            let (
                latest_telemetry,
                applied_scene_rev,
                latency,
                framing_errors,
                protocol_errors,
                events_processed,
                events_deduplicated,
            ) = self
                .device_status
                .lock()
                .ok()
                .and_then(|g| {
                    g.get(&paired.device_id).map(|st| {
                        (
                            st.latest_telemetry.clone(),
                            st.applied_scene_rev,
                            st.latency.snapshot(),
                            st.framing_errors,
                            st.protocol_errors,
                            st.events_processed,
                            st.events_deduplicated,
                        )
                    })
                })
                .unwrap_or_default();

            let port_name = active
                .and_then(|a| a.port_name.clone())
                .or_else(|| self.serial_leases.last_known_port(&paired.device_id));
            let serial_released = self
                .serial_leases
                .is_released(Some(&paired.device_id), port_name.as_deref());

            snapshots.push(DeviceSnapshot {
                device_id: paired.device_id.clone(),
                name: paired.name.clone(),
                connected: active.is_some(),
                session_id: active.map(|a| a.session_id),
                transport: active.map(|a| a.transport),
                port_name,
                fw_version: active.map(|a| a.fw_version.clone()),
                screen_w: active.map(|a| a.screen_w),
                screen_h: active.map(|a| a.screen_h),
                applied_scene_rev,
                serial_released,
                latest_telemetry,
                latency,
                framing_errors,
                protocol_errors,
                events_processed,
                events_deduplicated,
            });
        }
        snapshots
    }

    fn update_device_status<F>(&self, device_id: &str, f: F)
    where
        F: FnOnce(&mut DeviceRuntimeState),
    {
        if let Ok(mut guard) = self.device_status.lock() {
            let entry = guard.entry(device_id.to_owned()).or_default();
            f(entry);
        }
    }
}

#[derive(Debug)]
enum WriterCommand {
    Enqueue(Payload),
    QueueScene(Vec<Payload>),
    PeerCreditGrant(CreditGrant),
    SendImmediateAndClose(Payload),
    Shutdown,
}

#[derive(Debug, Clone)]
struct ActiveInteraction {
    ctx: ActionContext,
    lease_id: Option<Uuid>,
    last_activity: Instant,
}

/// Boxed future type returned by [`FrameReader::next_frame`].
pub(crate) type FrameReadFuture<'a> =
    Pin<Box<dyn Future<Output = Option<Result<Bytes, FrameError>>> + Send + 'a>>;

/// Transport-agnostic inbound CBOR frame reader implemented by USB COBS and Wi-Fi WebSocket.
pub(crate) trait FrameReader: Send + 'static {
    fn next_frame(&mut self) -> FrameReadFuture<'_>;
}

/// Transport-agnostic outbound CBOR frame writer implemented by USB COBS and Wi-Fi WebSocket.
pub(crate) trait FrameWriter: Send + 'static {
    fn send_frame(
        &mut self,
        cbor: Bytes,
    ) -> Pin<Box<dyn Future<Output = Result<(), FrameError>> + Send + '_>>;

    fn flush_writer(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// Run a complete per-deck COBS+CBOR session over any `AsyncRead + AsyncWrite` stream
/// (real `tokio_serial::SerialStream` or in-memory `tokio::io::duplex` for tests).
pub async fn run_deck_session<S>(
    stream: S,
    transport_kind: ActiveTransport,
    hub_state: Arc<HubState>,
    cancel: CancellationToken,
) -> Result<SessionOutcome, SessionError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    run_deck_session_with_port(stream, transport_kind, None, hub_state, cancel).await
}

/// Same as [`run_deck_session`], additionally binding an OS serial port path so
/// `release-serial` can match by either `device_id` or `port_name` and await handle close.
pub async fn run_deck_session_with_port<S>(
    stream: S,
    transport_kind: ActiveTransport,
    port_name: Option<String>,
    hub_state: Arc<HubState>,
    cancel: CancellationToken,
) -> Result<SessionOutcome, SessionError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read_half, write_half) = tokio::io::split(stream);
    let framed_read = CobsFrameReader::new(read_half);
    let framed_write = CobsFrameWriter(FramedWrite::new(write_half, UsbCobsCodec::new()));
    run_deck_session_transport(
        framed_read,
        framed_write,
        transport_kind,
        port_name,
        hub_state,
        cancel,
    )
    .await
}

/// Transport-agnostic per-deck session runner shared verbatim between USB COBS and Wi-Fi `wss://`.
#[allow(clippy::too_many_lines)]
pub(crate) async fn run_deck_session_transport<R, W>(
    mut framed_read: R,
    framed_write: W,
    transport_kind: ActiveTransport,
    port_name: Option<String>,
    hub_state: Arc<HubState>,
    cancel: CancellationToken,
) -> Result<SessionOutcome, SessionError>
where
    R: FrameReader,
    W: FrameWriter,
{
    let session_id = hub_state.allocate_session_id();
    let session_cancel = cancel.child_token();
    let writer_cancel = CancellationToken::new();

    // Keep `_usb_guard` alive until AFTER both `ReadHalf` and `WriteHalf` are dropped so
    // `release_serial_and_wait` observes close completion only once the OS handle is closed.
    let usb_guard: Option<UsbSessionGuard> = if transport_kind == ActiveTransport::Usb {
        Some(hub_state.serial_leases.register_usb_session(
            session_id,
            None,
            port_name.as_deref(),
            &session_cancel,
        ))
    } else {
        None
    };

    let flow_config = FlowConfig::default();
    let last_rx_seq = Arc::new(AtomicU64::new(0));
    let (writer_tx, writer_rx) = mpsc::channel::<WriterCommand>(WRITER_CHANNEL_CAPACITY);

    // Single dedicated outbound writer task: `send_frame` is NEVER cancelled mid-frame
    // during normal operation, and wire `seq` is assigned at actual transmit time.
    let mut writer_handle = tokio::spawn(run_writer_loop(
        framed_write,
        writer_rx,
        flow_config,
        Arc::clone(&last_rx_seq),
        writer_cancel.clone(),
    ));

    // Phase 1: 2-round mutual HMAC-SHA256 transcript handshake (Hello -> AuthChallenge -> AuthResponse).
    let authenticated = match perform_two_round_handshake(
        &hub_state,
        session_id,
        &mut framed_read,
        &writer_tx,
        &writer_cancel,
        &session_cancel,
        &last_rx_seq,
    )
    .await
    {
        Ok(auth) => auth,
        Err(err) => {
            drop(framed_read);
            drop(writer_tx);
            await_writer_drain(writer_handle, &writer_cancel).await;
            drop(usb_guard);
            return Err(err);
        }
    };

    let device_id = authenticated.hello.device_id.clone();

    // Attach verified device_id to USB lease manager; abort immediately if currently released.
    if transport_kind == ActiveTransport::Usb
        && hub_state
            .serial_leases
            .attach_device_id(session_id, &device_id)
    {
        signal_writer_nonblocking(&writer_tx, &writer_cancel, WriterCommand::Shutdown);
        drop(framed_read);
        drop(writer_tx);
        await_writer_drain(writer_handle, &writer_cancel).await;
        drop(usb_guard);
        return Ok(SessionOutcome::Cancelled {
            device_id,
            session_id,
            released_keys: 0,
        });
    }

    // Phase 2: Authoritative monotonic single-owner session registration.
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<SessionControl>(SESSION_CTRL_CHANNEL_CAPACITY);
    let handle = ActiveSessionHandle {
        session_id,
        transport: transport_kind,
        port_name: port_name.clone(),
        fw_version: authenticated.hello.fw_version.clone(),
        screen_w: authenticated.hello.screen_w,
        screen_h: authenticated.hello.screen_h,
        ctrl_tx,
        cancel: session_cancel.clone(),
    };

    match hub_state.register_active_session(&device_id, handle) {
        RegisterSessionResult::Registered { displaced } => {
            if let Some(previous) = displaced {
                tracing::info!(
                    device_id = %device_id,
                    old_session_id = previous.session_id,
                    new_session_id = session_id,
                    "superseding previous authenticated deck session"
                );
                if previous
                    .ctrl_tx
                    .try_send(SessionControl::Supersede {
                        new_session_id: session_id,
                        reason: Some("superseded by new authenticated session".to_owned()),
                    })
                    .is_err()
                {
                    previous.cancel.cancel();
                }
            }
        }
        RegisterSessionResult::AlreadySuperseded {
            authoritative_session_id,
        } => {
            tracing::info!(
                device_id = %device_id,
                session_id,
                authoritative_session_id,
                "aborting slower handshake superseded by newer session"
            );
            signal_writer_nonblocking(
                &writer_tx,
                &writer_cancel,
                WriterCommand::SendImmediateAndClose(Payload::Superseded(Superseded {
                    new_session_id: authoritative_session_id,
                    reason: Some("superseded during handshake".to_owned()),
                })),
            );
            drop(framed_read);
            drop(writer_tx);
            await_writer_drain(writer_handle, &writer_cancel).await;
            drop(usb_guard);
            return Ok(SessionOutcome::Superseded {
                device_id,
                session_id,
                new_session_id: authoritative_session_id,
                released_keys: 0,
            });
        }
    }

    // Send authenticated HelloAck (hub proof was already verified in AuthChallenge).
    let hello_ack = Payload::HelloAck(HelloAck {
        protocol_version: PROTOCOL_VERSION,
        session_id,
        negotiated_caps: authenticated.negotiated_caps,
        authenticated: true,
        initial_control_credits: flow_config.initial_control_credits,
        initial_bulk_credits: flow_config.initial_bulk_credits,
        utc_epoch_secs: utc_now_secs(),
        posix_tz: hub_state.config.posix_tz.clone(),
        auth_mac: None,
        reject_reason: None,
    });
    let _ = writer_tx.try_send(WriterCommand::Enqueue(hello_ack));

    // Push initial transactional scene if device revision/hash differs from Hub's authoritative scene.
    let scene_doc = hub_state.scene_snapshot();
    let mut active_scene_rev = scene_doc.revision;
    match build_scene_transfer(&scene_doc) {
        Ok((sha256, payloads)) => {
            if authenticated.hello.scene_revision != scene_doc.revision
                || authenticated.hello.scene_hash != Some(sha256)
            {
                let _ = writer_tx.try_send(WriterCommand::QueueScene(payloads));
            }
        }
        Err(err) => {
            tracing::error!(device_id = %device_id, error = %err, "failed to encode initial scene");
        }
    }

    // Phase 3: Authenticated session event loop with periodic keepalive Ping and idle read deadline.
    let mut inbound_credits = CreditWindow::new(flow_config)
        .unwrap_or_else(|_| unreachable!("default FlowConfig is valid"));
    let mut dedup = EventDeduplicator::new(DEDUP_RING_CAPACITY);
    let mut active_interactions: HashMap<String, ActiveInteraction> = HashMap::new();
    let mut writer_already_exited = false;

    let ping_dur = hub_state
        .config
        .deck_ping_interval
        .max(Duration::from_millis(20));
    let idle_dur = hub_state
        .config
        .deck_idle_read_timeout
        .max(Duration::from_millis(50));
    let mut ping_interval = tokio::time::interval(ping_dur);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_interval.tick().await; // consume immediate tick

    let idle_read_deadline = tokio::time::sleep(idle_dur);
    tokio::pin!(idle_read_deadline);

    let termination = loop {
        tokio::select! {
            biased;

            // Prioritize Hub-to-session control commands (Supersede / Scene Resync).
            ctrl = ctrl_rx.recv() => {
                match ctrl {
                    Some(SessionControl::Supersede { new_session_id, reason }) => {
                        let msg = Payload::Superseded(Superseded {
                            new_session_id,
                            reason,
                        });
                        signal_writer_nonblocking(
                            &writer_tx,
                            &writer_cancel,
                            WriterCommand::SendImmediateAndClose(msg),
                        );
                        break SessionTermination::Superseded(new_session_id);
                    }
                    Some(SessionControl::ResyncScene) => {
                        let doc = hub_state.scene_snapshot();
                        match build_scene_transfer(&doc) {
                            Ok((_hash, payloads)) => {
                                active_scene_rev = doc.revision;
                                let _ = writer_tx.try_send(WriterCommand::QueueScene(payloads));
                            }
                            Err(err) => {
                                tracing::error!(device_id = %device_id, error = %err, "scene resync encode failed");
                            }
                        }
                    }
                    Some(SessionControl::SendWidgetPatch(patch)) => {
                        if patch.base_rev == active_scene_rev {
                            let _ = writer_tx
                                .try_send(WriterCommand::Enqueue(Payload::WidgetPatch(patch)));
                        }
                    }
                    Some(SessionControl::SendToast(toast)) => {
                        let _ = writer_tx.try_send(WriterCommand::Enqueue(Payload::Toast(toast)));
                    }
                    None => {
                        signal_writer_nonblocking(&writer_tx, &writer_cancel, WriterCommand::Shutdown);
                        break SessionTermination::Cancelled;
                    }
                }
            }

            // Explicitly terminate authenticated session on `release-serial` / cancel so firmware
            // leaves Connected mode immediately before the OS COM handle drops!
            () = session_cancel.cancelled() => {
                let reason = if transport_kind == ActiveTransport::Usb {
                    "serial_released"
                } else {
                    "session_cancelled"
                };
                signal_writer_nonblocking(
                    &writer_tx,
                    &writer_cancel,
                    WriterCommand::SendImmediateAndClose(Payload::Superseded(Superseded {
                        new_session_id: 0,
                        reason: Some(reason.to_owned()),
                    })),
                );
                break SessionTermination::Cancelled;
            }

            // Detect wedged/closed outbound writer immediately so held keys never stick.
            _ = &mut writer_handle => {
                writer_already_exited = true;
                tracing::info!(
                    device_id = %device_id,
                    session_id,
                    "outbound writer task exited; closing deck session"
                );
                break SessionTermination::TransportClosed;
            }

            // Tear down silent/zombie Wi-Fi or hung USB sessions promptly and release held keys.
            () = &mut idle_read_deadline => {
                tracing::warn!(
                    device_id = %device_id,
                    session_id,
                    ?transport_kind,
                    "deck session idle read deadline expired; closing zombie session"
                );
                signal_writer_nonblocking(&writer_tx, &writer_cancel, WriterCommand::Shutdown);
                break SessionTermination::TransportClosed;
            }

            _ = ping_interval.tick() => {
                match writer_tx.try_send(WriterCommand::Enqueue(Payload::Ping(PingPong {
                    ts_ms: utc_now_ms(),
                }))) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        break SessionTermination::TransportClosed;
                    }
                }
            }

            frame = framed_read.next_frame() => {
                match frame {
                    Some(Ok(cbor_bytes)) => {
                        idle_read_deadline
                            .as_mut()
                            .reset(tokio::time::Instant::now() + idle_dur);
                        match decode_envelope(&cbor_bytes) {
                            Ok(env) => {
                                last_rx_seq.store(env.seq, Ordering::Release);
                                if let Some(grant) = inbound_credits.on_inbound_msg(env.msg_type()) {
                                    let _ = writer_tx.try_send(WriterCommand::Enqueue(Payload::CreditGrant(grant)));
                                }
                                handle_inbound_envelope(
                                    &hub_state,
                                    &device_id,
                                    session_id,
                                    env,
                                    &writer_tx,
                                    &mut dedup,
                                    &mut active_interactions,
                                ).await;
                            }
                            Err(err) => {
                                hub_state.update_device_status(&device_id, |st| {
                                    st.protocol_errors = st.protocol_errors.saturating_add(1);
                                });
                                tracing::warn!(
                                    device_id = %device_id,
                                    session_id,
                                    error = %err,
                                    "malformed CBOR envelope dropped"
                                );
                                let proto_err = Payload::Error(ProtoError {
                                    code: ProtoErrorCode::BadFrame,
                                    ref_seq: None,
                                    message: Some("invalid CBOR envelope".to_owned()),
                                });
                                let _ = writer_tx.try_send(WriterCommand::Enqueue(proto_err));
                            }
                        }
                    }
                    Some(Err(FrameError::Io(io_err))) => {
                        tracing::info!(
                            device_id = %device_id,
                            session_id,
                            error = %io_err,
                            "deck transport I/O closed"
                        );
                        signal_writer_nonblocking(&writer_tx, &writer_cancel, WriterCommand::Shutdown);
                        break SessionTermination::TransportClosed;
                    }
                    Some(Err(frame_err)) => {
                        hub_state.update_device_status(&device_id, |st| {
                            st.framing_errors = st.framing_errors.saturating_add(1);
                        });
                        tracing::warn!(
                            device_id = %device_id,
                            session_id,
                            error = %frame_err,
                            "USB COBS/CRC framing error; resyncing"
                        );
                    }
                    None => {
                        tracing::info!(
                            device_id = %device_id,
                            session_id,
                            "deck transport EOF (cable disconnected)"
                        );
                        signal_writer_nonblocking(&writer_tx, &writer_cancel, WriterCommand::Shutdown);
                        break SessionTermination::TransportClosed;
                    }
                }
            }
        }
    };

    // Phase 4: Unconditional stuck-key release BEFORE waiting for writer drain!
    let held_leases: Vec<(ActionContext, Uuid)> = active_interactions
        .drain()
        .filter_map(|(_, interaction)| interaction.lease_id.map(|id| (interaction.ctx, id)))
        .collect();
    let released_keys = hub_state
        .targets
        .release_leases_concurrently(held_leases)
        .await;

    hub_state.unregister_active_session(&device_id, session_id);

    // Drop ReadHalf and channel sender, drain/abort writer so WriteHalf drops, THEN drop usb_guard.
    drop(framed_read);
    drop(writer_tx);
    if !writer_already_exited {
        let drain_timeout = match termination {
            SessionTermination::Cancelled => CANCEL_WRITER_DRAIN_TIMEOUT,
            _ => WRITER_DRAIN_TIMEOUT,
        };
        await_writer_drain_timeout(writer_handle, &writer_cancel, drain_timeout).await;
    }
    drop(usb_guard);

    Ok(match termination {
        SessionTermination::TransportClosed => SessionOutcome::TransportClosed {
            device_id,
            session_id,
            released_keys,
        },
        SessionTermination::Superseded(new_session_id) => SessionOutcome::Superseded {
            device_id,
            session_id,
            new_session_id,
            released_keys,
        },
        SessionTermination::Cancelled => SessionOutcome::Cancelled {
            device_id,
            session_id,
            released_keys,
        },
    })
}

enum SessionTermination {
    TransportClosed,
    Superseded(u64),
    Cancelled,
}

struct AuthenticatedHandshake {
    hello: Hello,
    negotiated_caps: u64,
}

/// Perform the replay-resistant 2-round mutual HMAC-SHA256 transcript handshake:
/// `Hello -> AuthChallenge -> AuthResponse`.
#[allow(clippy::too_many_lines)]
async fn perform_two_round_handshake<R>(
    hub_state: &HubState,
    session_id: u64,
    framed_read: &mut R,
    writer_tx: &mpsc::Sender<WriterCommand>,
    writer_cancel: &CancellationToken,
    cancel: &CancellationToken,
    last_rx_seq: &AtomicU64,
) -> Result<AuthenticatedHandshake, SessionError>
where
    R: FrameReader,
{
    let deadline = tokio::time::Instant::now() + DEFAULT_HANDSHAKE_TIMEOUT;

    // Round 1: Read `Hello`.
    let hello = match read_handshake_envelope(framed_read, deadline, cancel, last_rx_seq).await? {
        Payload::Hello(h) => h,
        other => {
            return Err(SessionError::HandshakeFailed(format!(
                "expected Hello as first frame, got {:?}",
                other.msg_type()
            )));
        }
    };

    if hello.protocol_version != PROTOCOL_VERSION {
        tracing::warn!(
            device_id = %hello.device_id,
            version = hello.protocol_version,
            "rejecting Hello: unsupported protocol version"
        );
        send_uniform_auth_reject(hub_state, writer_tx, writer_cancel);
        return Err(SessionError::AuthRejected(
            UNIFORM_AUTH_REJECT_REASON.to_owned(),
        ));
    }

    let Some(device_nonce) = hello.auth_nonce.filter(|n| *n != [0u8; 32]) else {
        tracing::warn!(
            device_id = %hello.device_id,
            "rejecting Hello: missing or all-zero device auth_nonce"
        );
        send_uniform_auth_reject(hub_state, writer_tx, writer_cancel);
        return Err(SessionError::AuthRejected(
            UNIFORM_AUTH_REJECT_REASON.to_owned(),
        ));
    };

    let Some(paired) = hub_state.config.find_device(&hello.device_id) else {
        tracing::warn!(
            device_id = %hello.device_id,
            "rejecting Hello: unknown or unpaired device"
        );
        send_uniform_auth_reject(hub_state, writer_tx, writer_cancel);
        return Err(SessionError::AuthRejected(
            UNIFORM_AUTH_REJECT_REASON.to_owned(),
        ));
    };

    // Round 2: Send Hub `AuthChallenge` with fresh OsRng `hub_nonce` and transcript MAC.
    let hub_nonce = generate_nonzero_nonce();
    let negotiated_caps = hello.capabilities & HUB_SUPPORTED_CAPS;
    let transcript = HandshakeTranscript {
        protocol_version: PROTOCOL_VERSION,
        device_id: &hello.device_id,
        hub_id: &hub_state.config.hub_id,
        boot_id: hello.boot_id,
        session_id,
        device_caps: hello.capabilities as u32,
        negotiated_caps: negotiated_caps as u32,
        device_nonce: &device_nonce,
        hub_nonce: &hub_nonce,
    };

    let Ok(hub_mac) = compute_transcript_mac(&paired.psk, DOMAIN_HUB_TRANSCRIPT, &transcript)
    else {
        tracing::error!(device_id = %hello.device_id, "failed to compute hub transcript MAC");
        send_uniform_auth_reject(hub_state, writer_tx, writer_cancel);
        return Err(SessionError::AuthRejected(
            UNIFORM_AUTH_REJECT_REASON.to_owned(),
        ));
    };

    let challenge = Payload::AuthChallenge(AuthChallenge {
        protocol_version: PROTOCOL_VERSION,
        hub_id: hub_state.config.hub_id.clone(),
        session_id,
        negotiated_caps,
        hub_nonce,
        hub_mac,
    });
    if writer_tx
        .try_send(WriterCommand::Enqueue(challenge))
        .is_err()
    {
        return Err(SessionError::HandshakeFailed(
            "outbound writer closed during AuthChallenge".to_owned(),
        ));
    }

    // Round 3: Wait for `AuthResponse` and verify `session_id` + device transcript MAC.
    let response = match read_handshake_envelope(framed_read, deadline, cancel, last_rx_seq).await?
    {
        Payload::AuthResponse(resp) => resp,
        other => {
            tracing::warn!(
                device_id = %hello.device_id,
                got = ?other.msg_type(),
                "rejecting handshake: expected AuthResponse"
            );
            send_uniform_auth_reject(hub_state, writer_tx, writer_cancel);
            return Err(SessionError::AuthRejected(
                UNIFORM_AUTH_REJECT_REASON.to_owned(),
            ));
        }
    };

    if let Err(reason) = verify_auth_response(&paired.psk, session_id, &transcript, &response) {
        tracing::warn!(
            device_id = %hello.device_id,
            session_id,
            reason,
            "rejecting AuthResponse"
        );
        send_uniform_auth_reject(hub_state, writer_tx, writer_cancel);
        return Err(SessionError::AuthRejected(
            UNIFORM_AUTH_REJECT_REASON.to_owned(),
        ));
    }

    Ok(AuthenticatedHandshake {
        hello,
        negotiated_caps,
    })
}

fn verify_auth_response(
    psk: &cyd_protocol::Psk,
    expected_session_id: u64,
    transcript: &HandshakeTranscript<'_>,
    response: &AuthResponse,
) -> Result<(), &'static str> {
    if response.session_id != expected_session_id {
        return Err("AuthResponse session_id mismatch");
    }
    verify_transcript_mac(
        psk,
        DOMAIN_DEVICE_TRANSCRIPT,
        transcript,
        &response.device_mac,
    )
    .map_err(|_| "AuthResponse transcript MAC mismatch")
}

fn send_uniform_auth_reject(
    hub_state: &HubState,
    writer_tx: &mpsc::Sender<WriterCommand>,
    writer_cancel: &CancellationToken,
) {
    let reject_ack = Payload::HelloAck(HelloAck {
        protocol_version: PROTOCOL_VERSION,
        session_id: 0,
        negotiated_caps: 0,
        authenticated: false,
        initial_control_credits: 0,
        initial_bulk_credits: 0,
        utc_epoch_secs: utc_now_secs(),
        posix_tz: hub_state.config.posix_tz.clone(),
        auth_mac: None,
        reject_reason: Some(UNIFORM_AUTH_REJECT_REASON.to_owned()),
    });
    signal_writer_nonblocking(
        writer_tx,
        writer_cancel,
        WriterCommand::SendImmediateAndClose(reject_ack),
    );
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

/// Recoverable COBS+CRC16 stream reader wrapping [`UsbCobsCodec`].
///
/// Unlike `tokio_util::codec::FramedRead`, which permanently fuses to `None` after the first
/// `Decoder::decode` error, [`CobsFrameReader`] returns framing/CRC errors to the caller and
/// continues decoding subsequent valid frames after the `0x00` delimiter (essential for
/// tolerating ESP32 ROM boot text and transient serial noise).
struct CobsFrameReader<R> {
    reader: R,
    buf: BytesMut,
    codec: UsbCobsCodec,
    eof: bool,
}

impl<R: AsyncRead + Unpin> CobsFrameReader<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            buf: BytesMut::with_capacity(MAX_WIRE_USB_FRAME),
            codec: UsbCobsCodec::new(),
            eof: false,
        }
    }

    async fn next_frame(&mut self) -> Option<Result<Bytes, FrameError>> {
        loop {
            if self.eof {
                return None;
            }

            match self.codec.decode(&mut self.buf) {
                Ok(Some(frame)) => return Some(Ok(frame)),
                Ok(None) => {}
                Err(err) => return Some(Err(err)),
            }

            match self.reader.read_buf(&mut self.buf).await {
                Ok(0) => {
                    self.eof = true;
                    match self.codec.decode_eof(&mut self.buf) {
                        Ok(Some(frame)) => return Some(Ok(frame)),
                        Ok(None) => return None,
                        Err(err) => return Some(Err(err)),
                    }
                }
                Ok(_) => {}
                Err(io_err) => {
                    self.eof = true;
                    return Some(Err(FrameError::Io(io_err)));
                }
            }
        }
    }
}

impl<R: AsyncRead + Unpin + Send + 'static> FrameReader for CobsFrameReader<R> {
    fn next_frame(&mut self) -> FrameReadFuture<'_> {
        Box::pin(Self::next_frame(self))
    }
}

struct CobsFrameWriter<W>(FramedWrite<W, UsbCobsCodec>);

impl<W: AsyncWrite + Unpin + Send + 'static> FrameWriter for CobsFrameWriter<W> {
    fn send_frame(
        &mut self,
        cbor: Bytes,
    ) -> Pin<Box<dyn Future<Output = Result<(), FrameError>> + Send + '_>> {
        Box::pin(async move { self.0.send(cbor).await })
    }

    fn flush_writer(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _ = <FramedWrite<W, UsbCobsCodec> as SinkExt<Bytes>>::flush(&mut self.0).await;
        })
    }
}

async fn read_handshake_envelope<R>(
    framed_read: &mut R,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    last_rx_seq: &AtomicU64,
) -> Result<Payload, SessionError>
where
    R: FrameReader,
{
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);

    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(SessionError::HandshakeFailed("session cancelled during handshake".to_owned()));
            }
            () = &mut sleep => {
                return Err(SessionError::HandshakeFailed("timed out during handshake".to_owned()));
            }
            frame = framed_read.next_frame() => {
                match frame {
                    Some(Ok(bytes)) => {
                        match decode_envelope(&bytes) {
                            Ok(env) => {
                                last_rx_seq.store(env.seq, Ordering::Release);
                                return Ok(env.payload);
                            }
                            Err(err) => {
                                tracing::debug!(error = %err, "ignoring malformed CBOR during handshake");
                            }
                        }
                    }
                    Some(Err(FrameError::Io(io_err))) => {
                        return Err(SessionError::Io(io_err));
                    }
                    Some(Err(frame_err)) => {
                        tracing::debug!(error = %frame_err, "ignoring handshake framing noise");
                    }
                    None => {
                        return Err(SessionError::HandshakeFailed("EOF during handshake".to_owned()));
                    }
                }
            }
        }
    }
}

async fn handle_inbound_envelope(
    hub_state: &HubState,
    device_id: &str,
    session_id: u64,
    env: Envelope,
    writer_tx: &mpsc::Sender<WriterCommand>,
    dedup: &mut EventDeduplicator,
    active_interactions: &mut HashMap<String, ActiveInteraction>,
) {
    let env_seq = env.seq;
    match env.payload {
        Payload::Ping(ping) => {
            let _ = writer_tx.try_send(WriterCommand::Enqueue(Payload::Pong(ping)));
        }
        Payload::Pong(_) => {}
        Payload::CreditGrant(grant) => {
            let _ = writer_tx.try_send(WriterCommand::PeerCreditGrant(grant));
        }
        Payload::Telemetry(telemetry) => {
            hub_state.update_device_status(device_id, |st| {
                st.latest_telemetry = Some(telemetry);
            });
        }
        Payload::SceneApplied(applied) => {
            if applied.ok {
                hub_state.update_device_status(device_id, |st| {
                    st.applied_scene_rev = Some(applied.rev);
                });
                tracing::info!(
                    device_id,
                    session_id,
                    rev = applied.rev,
                    "device applied scene"
                );
            } else {
                tracing::warn!(
                    device_id,
                    session_id,
                    rev = applied.rev,
                    err = ?applied.err,
                    "device rejected scene commit"
                );
            }
        }
        Payload::ResyncRequired(req) => {
            tracing::info!(
                device_id,
                session_id,
                device_rev = req.cur_rev,
                "device requested scene resync"
            );
            let doc = hub_state.scene_snapshot();
            if let Ok((_hash, payloads)) = build_scene_transfer(&doc) {
                let _ = writer_tx.try_send(WriterCommand::QueueScene(payloads));
            }
        }
        Payload::ReleaseAll(rel) => {
            let held: Vec<(ActionContext, Uuid)> = active_interactions
                .drain()
                .filter_map(|(_, interaction)| interaction.lease_id.map(|id| (interaction.ctx, id)))
                .collect();
            let count = if held.is_empty() && rel.reason == ReleaseReason::User {
                hub_state.targets.release_all_targets().await
            } else {
                hub_state.targets.release_leases_concurrently(held).await
            };
            tracing::info!(
                device_id,
                session_id,
                reason = ?rel.reason,
                released_keys = count,
                "processed ReleaseAll"
            );
        }
        Payload::InputEvent(event) => {
            handle_input_event(
                hub_state,
                device_id,
                session_id,
                env_seq,
                event,
                writer_tx,
                dedup,
                active_interactions,
            )
            .await;
        }
        Payload::Error(proto_err) => {
            tracing::warn!(
                device_id,
                session_id,
                code = ?proto_err.code,
                msg = ?proto_err.message,
                "device reported protocol error"
            );
        }
        other => {
            tracing::debug!(
                device_id,
                session_id,
                msg_type = ?other.msg_type(),
                "ignoring unsupported inbound message type in Phase 1B"
            );
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn handle_input_event(
    hub_state: &HubState,
    device_id: &str,
    session_id: u64,
    env_seq: u64,
    event: InputEvent,
    writer_tx: &mpsc::Sender<WriterCommand>,
    dedup: &mut EventDeduplicator,
    active_interactions: &mut HashMap<String, ActiveInteraction>,
) {
    if dedup.is_duplicate_or_record(event.event_id, event.kind) {
        hub_state.update_device_status(device_id, |st| {
            st.events_deduplicated = st.events_deduplicated.saturating_add(1);
        });
        tracing::debug!(
            device_id,
            session_id,
            event_id = event.event_id,
            kind = ?event.kind,
            "deduplicated repeated input event"
        );
        return;
    }

    // Ownership fence: a displaced session MUST NEVER dispatch new holds or actions after
    // a newer authoritative session has registered (keep `Release` exempt for stuck-key safety).
    if event.kind != InputKind::Release && !hub_state.is_session_current(device_id, session_id) {
        tracing::debug!(
            device_id,
            session_id,
            widget_id = %event.widget_id,
            "dropping input event from displaced deck session"
        );
        return;
    }

    // Cheap Arc clone (zero allocation).
    let scene = hub_state.scene_snapshot();

    // Validate scene_revision for new interactions; keep `Release` exempt so active holds
    // always release cleanly across a scene swap!
    if matches!(
        event.kind,
        InputKind::Press | InputKind::SliderMove | InputKind::SliderEnd | InputKind::TargetSelect
    ) && event.scene_revision != scene.revision
    {
        tracing::warn!(
            device_id,
            session_id,
            event_rev = event.scene_revision,
            expected_rev = scene.revision,
            widget_id = %event.widget_id,
            "rejecting input event with stale scene_revision"
        );
        let msg = truncate_utf8(
            format!(
                "stale scene revision {} (expected {})",
                event.scene_revision, scene.revision
            ),
            cyd_protocol::MAX_MESSAGE_LEN,
        );
        let _ = writer_tx.try_send(WriterCommand::Enqueue(Payload::Error(ProtoError {
            code: ProtoErrorCode::StaleRev,
            ref_seq: Some(env_seq),
            message: Some(msg),
        })));
        return;
    }

    hub_state.update_device_status(device_id, |st| {
        st.events_processed = st.events_processed.saturating_add(1);
    });

    let started = Instant::now();
    let action = scene.action_for(&event.widget_id);

    match event.kind {
        InputKind::Press => {
            let Some(action) = action else {
                tracing::debug!(widget_id = %event.widget_id, "no action bound for widget");
                return;
            };
            handle_press_action(
                hub_state,
                device_id,
                env_seq,
                &event,
                action,
                writer_tx,
                active_interactions,
                started,
            )
            .await;
        }
        InputKind::Release => {
            if let Some(interaction) = active_interactions.remove(&event.widget_id)
                && let Some(lease_id) = interaction.lease_id
            {
                let cmd = AgentCommand::KeyRelease { lease_id };
                match hub_state.targets.dispatch(&interaction.ctx, cmd).await {
                    Ok(_) => record_latency(hub_state, device_id, started),
                    Err(err) => report_agent_error(writer_tx, env_seq, &event, &err),
                }
            }
        }
        InputKind::SliderMove | InputKind::SliderEnd => {
            let Some(ButtonAction::VolumeSlider { target }) = action else {
                return;
            };
            handle_slider_action(
                hub_state,
                device_id,
                env_seq,
                &event,
                target,
                writer_tx,
                active_interactions,
                started,
            )
            .await;
        }
        InputKind::TargetSelect => match action {
            Some(ButtonAction::SwitchTarget { target_id }) => {
                let _ = hub_state.targets.set_active_target(target_id);
            }
            Some(ButtonAction::CycleTarget) => {
                let _ = hub_state.targets.cycle_active_target();
            }
            _ => {}
        },
        InputKind::LongPress | InputKind::Swipe | InputKind::TabSelect => {
            tracing::debug!(
                device_id,
                session_id,
                widget_id = %event.widget_id,
                kind = ?event.kind,
                "received auxiliary input event"
            );
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn handle_press_action(
    hub_state: &HubState,
    device_id: &str,
    env_seq: u64,
    event: &InputEvent,
    action: &ButtonAction,
    writer_tx: &mpsc::Sender<WriterCommand>,
    active_interactions: &mut HashMap<String, ActiveInteraction>,
    started: Instant,
) {
    match action {
        ButtonAction::HoldKey { keys, mods, ttl_ms } => {
            let deadline = SystemTime::now() + DEFAULT_ACTION_DEADLINE;
            let ctx = match hub_state.targets.resolve_action_context(
                device_id,
                event.scene_revision,
                None,
                Some(deadline),
            ) {
                Ok(c) => c,
                Err(err) => {
                    report_agent_error(writer_tx, env_seq, event, &err);
                    return;
                }
            };
            let lease_id = Uuid::new_v4();
            if let Some(old) = active_interactions.insert(
                event.widget_id.clone(),
                ActiveInteraction {
                    ctx: ctx.clone(),
                    lease_id: Some(lease_id),
                    last_activity: Instant::now(),
                },
            ) && let Some(old_lease_id) = old.lease_id
            {
                let _ = hub_state
                    .targets
                    .dispatch(
                        &old.ctx,
                        AgentCommand::KeyRelease {
                            lease_id: old_lease_id,
                        },
                    )
                    .await;
            }
            let cmd = AgentCommand::KeyHold {
                lease_id,
                keys: keys.clone(),
                mods: mods.clone(),
                ttl_ms: *ttl_ms,
            };
            match hub_state.targets.dispatch(&ctx, cmd).await {
                Ok(_) => record_latency(hub_state, device_id, started),
                Err(err) => {
                    active_interactions.remove(&event.widget_id);
                    report_agent_error(writer_tx, env_seq, event, &err);
                }
            }
        }
        ButtonAction::Agent(cmd) => {
            let deadline = SystemTime::now() + DEFAULT_ACTION_DEADLINE;
            let ctx = match hub_state.targets.resolve_action_context(
                device_id,
                event.scene_revision,
                None,
                Some(deadline),
            ) {
                Ok(c) => c,
                Err(err) => {
                    report_agent_error(writer_tx, env_seq, event, &err);
                    return;
                }
            };
            let (prepared_cmd, lease_id) = attach_fresh_lease_if_hold(cmd.clone());
            if lease_id.is_some()
                && let Some(old) = active_interactions.insert(
                    event.widget_id.clone(),
                    ActiveInteraction {
                        ctx: ctx.clone(),
                        lease_id,
                        last_activity: Instant::now(),
                    },
                )
                && let Some(old_lease_id) = old.lease_id
            {
                let _ = hub_state
                    .targets
                    .dispatch(
                        &old.ctx,
                        AgentCommand::KeyRelease {
                            lease_id: old_lease_id,
                        },
                    )
                    .await;
            }
            match hub_state.targets.dispatch(&ctx, prepared_cmd).await {
                Ok(_) => record_latency(hub_state, device_id, started),
                Err(err) => {
                    if lease_id.is_some() {
                        active_interactions.remove(&event.widget_id);
                    }
                    report_agent_error(writer_tx, env_seq, event, &err);
                }
            }
        }
        ButtonAction::SwitchTarget { target_id } => {
            if let Err(err) = hub_state.targets.set_active_target(target_id) {
                tracing::warn!(target_id, error = %err, "switch target failed");
            }
        }
        ButtonAction::CycleTarget => {
            let _ = hub_state.targets.cycle_active_target();
        }
        ButtonAction::SwitchTab { tab_id } => {
            tracing::debug!(device_id, tab_id, "switch tab requested");
        }
        ButtonAction::VolumeSlider { .. } => {}
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_slider_action(
    hub_state: &HubState,
    device_id: &str,
    env_seq: u64,
    event: &InputEvent,
    target: &cyd_agent::VolumeTarget,
    writer_tx: &mpsc::Sender<WriterCommand>,
    active_interactions: &mut HashMap<String, ActiveInteraction>,
    started: Instant,
) {
    let now = Instant::now();
    let fresh_deadline = Some(SystemTime::now() + DEFAULT_ACTION_DEADLINE);

    let ctx = if event.kind == InputKind::SliderEnd {
        if let Some(existing) = active_interactions.remove(&event.widget_id) {
            if existing.last_activity.elapsed() <= SLIDER_IDLE_TIMEOUT {
                refresh_ctx_deadline(&existing.ctx, fresh_deadline)
            } else {
                match hub_state.targets.resolve_action_context(
                    device_id,
                    event.scene_revision,
                    None,
                    fresh_deadline,
                ) {
                    Ok(c) => c,
                    Err(err) => {
                        report_agent_error(writer_tx, env_seq, event, &err);
                        return;
                    }
                }
            }
        } else {
            match hub_state.targets.resolve_action_context(
                device_id,
                event.scene_revision,
                None,
                fresh_deadline,
            ) {
                Ok(c) => c,
                Err(err) => {
                    report_agent_error(writer_tx, env_seq, event, &err);
                    return;
                }
            }
        }
    } else if let Some(existing) = active_interactions.get_mut(&event.widget_id)
        && existing.last_activity.elapsed() <= SLIDER_IDLE_TIMEOUT
    {
        existing.last_activity = now;
        refresh_ctx_deadline(&existing.ctx, fresh_deadline)
    } else {
        match hub_state.targets.resolve_action_context(
            device_id,
            event.scene_revision,
            None,
            fresh_deadline,
        ) {
            Ok(c) => {
                active_interactions.insert(
                    event.widget_id.clone(),
                    ActiveInteraction {
                        ctx: c.clone(),
                        lease_id: None,
                        last_activity: now,
                    },
                );
                c
            }
            Err(err) => {
                report_agent_error(writer_tx, env_seq, event, &err);
                return;
            }
        }
    };

    let raw = event.value.unwrap_or(0);
    let clamped = raw.clamp(0, i32::from(MAX_VOLUME_LEVEL)) as u16;
    let cmd = AgentCommand::VolumeSet {
        target: target.clone(),
        level_0_to_1000: clamped,
    };
    match hub_state.targets.dispatch(&ctx, cmd).await {
        Ok(_) => record_latency(hub_state, device_id, started),
        Err(err) => report_agent_error(writer_tx, env_seq, event, &err),
    }
}

fn refresh_ctx_deadline(ctx: &ActionContext, deadline: Option<SystemTime>) -> ActionContext {
    ActionContext {
        deck_id: ctx.deck_id.clone(),
        interaction_id: ctx.interaction_id,
        scene_revision: ctx.scene_revision,
        target_id: ctx.target_id.clone(),
        target_session: ctx.target_session,
        deadline,
    }
}

fn attach_fresh_lease_if_hold(cmd: AgentCommand) -> (AgentCommand, Option<Uuid>) {
    match cmd {
        AgentCommand::KeyHold {
            keys, mods, ttl_ms, ..
        } => {
            let lease_id = Uuid::new_v4();
            (
                AgentCommand::KeyHold {
                    lease_id,
                    keys,
                    mods,
                    ttl_ms,
                },
                Some(lease_id),
            )
        }
        AgentCommand::Hotkey {
            physical_or_logical,
            mods,
            press_or_tap: HotkeyMode::Press { ttl_ms, .. },
        } => {
            let lease_id = Uuid::new_v4();
            (
                AgentCommand::Hotkey {
                    physical_or_logical,
                    mods,
                    press_or_tap: HotkeyMode::Press { lease_id, ttl_ms },
                },
                Some(lease_id),
            )
        }
        AgentCommand::NamedHotkey {
            id,
            press_or_tap: HotkeyMode::Press { ttl_ms, .. },
        } => {
            let lease_id = Uuid::new_v4();
            (
                AgentCommand::NamedHotkey {
                    id,
                    press_or_tap: HotkeyMode::Press { lease_id, ttl_ms },
                },
                Some(lease_id),
            )
        }
        other => (other, None),
    }
}

fn record_latency(hub_state: &HubState, device_id: &str, started: Instant) {
    let micros = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    hub_state.update_device_status(device_id, |st| {
        st.latency.record_us(micros);
    });
}

fn truncate_utf8(mut s: String, max_bytes: usize) -> String {
    if s.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

fn report_agent_error(
    writer_tx: &mpsc::Sender<WriterCommand>,
    ref_seq: u64,
    event: &InputEvent,
    err: &AgentError,
) {
    tracing::warn!(
        widget_id = %event.widget_id,
        event_id = event.event_id,
        error = %err,
        "agent dispatch failed"
    );
    let msg = truncate_utf8(
        format!("{}: {err}", err.error_code()),
        cyd_protocol::MAX_MESSAGE_LEN,
    );
    let proto_err = Payload::Error(ProtoError {
        code: err.to_proto_error_code(),
        ref_seq: Some(ref_seq),
        message: Some(msg),
    });
    let _ = writer_tx.try_send(WriterCommand::Enqueue(proto_err));
}

fn signal_writer_nonblocking(
    writer_tx: &mpsc::Sender<WriterCommand>,
    writer_cancel: &CancellationToken,
    cmd: WriterCommand,
) {
    if writer_tx.try_send(cmd).is_err() {
        writer_cancel.cancel();
    }
}

async fn await_writer_drain(
    handle: tokio::task::JoinHandle<()>,
    writer_cancel: &CancellationToken,
) {
    await_writer_drain_timeout(handle, writer_cancel, WRITER_DRAIN_TIMEOUT).await;
}

async fn await_writer_drain_timeout(
    mut handle: tokio::task::JoinHandle<()>,
    writer_cancel: &CancellationToken,
    timeout: Duration,
) {
    if tokio::time::timeout(timeout, &mut handle).await.is_err() {
        writer_cancel.cancel();
        handle.abort();
        let _ = handle.await;
    }
}

fn load_ack(last_rx_seq: &AtomicU64) -> Option<u64> {
    let seq = last_rx_seq.load(Ordering::Acquire);
    (seq > 0).then_some(seq)
}

fn utc_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn utc_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

async fn send_envelope<W: FrameWriter>(
    framed_write: &mut W,
    env: &Envelope,
) -> Result<(), SessionError> {
    let cbor = encode_envelope(env)?;
    framed_write
        .send_frame(Bytes::from(cbor))
        .await
        .map_err(|err| match err {
            FrameError::Io(io_err) => SessionError::Io(io_err),
            other => SessionError::HandshakeFailed(other.to_string()),
        })
}

async fn flush_writer<W: FrameWriter>(framed_write: &mut W) {
    framed_write.flush_writer().await;
}

fn enqueue_payload_to_scheduler(scheduler: &mut PriorityScheduler<Payload>, payload: Payload) {
    let msg_type = payload.msg_type();
    let res = if msg_type.is_credit_exempt() {
        scheduler.enqueue_exempt(payload)
    } else {
        scheduler.enqueue(msg_type.lane(), payload)
    };
    if let Err(err) = res {
        tracing::warn!(error = %err, "outbound scheduler full; dropping frame");
    }
}

fn pump_coalesced_scene(
    scheduler: &mut PriorityScheduler<Payload>,
    active_scene: &mut Option<VecDeque<Payload>>,
    queued_scene: &mut Option<Vec<Payload>>,
) {
    if scheduler.pending_len(Lane::Bulk) > 0 {
        return;
    }
    if active_scene.as_ref().is_none_or(VecDeque::is_empty) {
        *active_scene = queued_scene.take().map(VecDeque::from);
    }
    if let Some(queue) = active_scene.as_mut()
        && let Some(next_frame) = queue.pop_front()
    {
        enqueue_payload_to_scheduler(scheduler, next_frame);
        if queue.is_empty() {
            *active_scene = None;
        }
    }
}

async fn run_writer_loop<W>(
    mut framed_write: W,
    mut rx: mpsc::Receiver<WriterCommand>,
    flow_config: FlowConfig,
    last_rx_seq: Arc<AtomicU64>,
    writer_cancel: CancellationToken,
) where
    W: FrameWriter,
{
    let Ok(mut credits) = CreditWindow::new(flow_config) else {
        return;
    };
    let mut scheduler: PriorityScheduler<Payload> = PriorityScheduler::new(128, 256);
    let mut active_scene: Option<VecDeque<Payload>> = None;
    let mut queued_scene: Option<Vec<Payload>> = None;
    let mut next_seq: u64 = 1;

    loop {
        if writer_cancel.is_cancelled() {
            break;
        }

        let mut shutdown_requested = false;
        let mut immediate_final: Option<Payload> = None;

        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                WriterCommand::Enqueue(payload) => {
                    enqueue_payload_to_scheduler(&mut scheduler, payload);
                }
                WriterCommand::QueueScene(payloads) => {
                    if active_scene.is_none() {
                        active_scene = Some(VecDeque::from(payloads));
                    } else {
                        // Coalesce concurrent resync requests into the latest pending transfer
                        // so Bulk queues never overflow or interleave chunks from two revisions.
                        queued_scene = Some(payloads);
                    }
                }
                WriterCommand::PeerCreditGrant(grant) => {
                    credits.on_credit_grant(grant);
                }
                WriterCommand::SendImmediateAndClose(payload) => {
                    immediate_final = Some(payload);
                    shutdown_requested = true;
                    break;
                }
                WriterCommand::Shutdown => {
                    shutdown_requested = true;
                    break;
                }
            }
        }

        if let Some(payload) = immediate_final {
            let env = Envelope::new(next_seq, load_ack(&last_rx_seq), payload);
            let _ = send_envelope(&mut framed_write, &env).await;
            flush_writer(&mut framed_write).await;
            break;
        }

        pump_coalesced_scene(&mut scheduler, &mut active_scene, &mut queued_scene);

        if let Some((_lane, payload)) = scheduler.pop_next_sendable(&mut credits) {
            // Assign wire `seq` strictly at actual transmit time so reordering/drops stay monotonic.
            let seq = next_seq;
            next_seq = next_seq.saturating_add(1);
            let env = Envelope::new(seq, load_ack(&last_rx_seq), payload);
            if let Err(err) = send_envelope(&mut framed_write, &env).await {
                tracing::debug!(error = %err, "outbound writer stopped on transport error");
                break;
            }
            continue;
        }

        if shutdown_requested {
            flush_writer(&mut framed_write).await;
            break;
        }

        let next_cmd = tokio::select! {
            biased;
            () = writer_cancel.cancelled() => break,
            msg = rx.recv() => msg,
        };

        match next_cmd {
            Some(WriterCommand::Enqueue(payload)) => {
                enqueue_payload_to_scheduler(&mut scheduler, payload);
            }
            Some(WriterCommand::QueueScene(payloads)) => {
                if active_scene.is_none() {
                    active_scene = Some(VecDeque::from(payloads));
                } else {
                    queued_scene = Some(payloads);
                }
            }
            Some(WriterCommand::PeerCreditGrant(grant)) => {
                credits.on_credit_grant(grant);
            }
            Some(WriterCommand::SendImmediateAndClose(payload)) => {
                let env = Envelope::new(next_seq, load_ack(&last_rx_seq), payload);
                let _ = send_envelope(&mut framed_write, &env).await;
                flush_writer(&mut framed_write).await;
                break;
            }
            Some(WriterCommand::Shutdown) | None => {
                flush_writer(&mut framed_write).await;
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_tracker_computes_percentiles_accurately() {
        let mut tracker = LatencyTracker::new(100);
        assert_eq!(tracker.snapshot(), LatencyStats::default());

        for v in 1..=100u64 {
            tracker.record_us(v * 10);
        }
        let snap = tracker.snapshot();
        assert_eq!(snap.sample_count, 100);
        assert_eq!(snap.p50_us, 500);
        assert_eq!(snap.p95_us, 950);
        assert_eq!(snap.p99_us, 990);
        assert_eq!(snap.max_us, 1000);
    }

    #[test]
    fn event_deduplicator_dedupes_discrete_events_and_allows_slider_moves() {
        let mut dedup = EventDeduplicator::new(4);
        assert!(!dedup.is_duplicate_or_record(1, InputKind::Press));
        assert!(dedup.is_duplicate_or_record(1, InputKind::Press));
        assert!(!dedup.is_duplicate_or_record(1, InputKind::Release));
        assert!(dedup.is_duplicate_or_record(1, InputKind::Release));
        assert!(!dedup.is_duplicate_or_record(99, InputKind::SliderMove));
        assert!(!dedup.is_duplicate_or_record(99, InputKind::SliderMove));
    }

    #[test]
    fn truncate_utf8_never_panics_on_multibyte_boundaries() {
        let emoji = "err: 🔥🔥🔥🔥".to_owned();
        for max in 0..=emoji.len() + 2 {
            let truncated = truncate_utf8(emoji.clone(), max);
            assert!(truncated.len() <= max);
            assert!(std::str::from_utf8(truncated.as_bytes()).is_ok());
        }
    }
}
