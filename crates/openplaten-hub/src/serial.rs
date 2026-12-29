//! USB serial candidate discovery, non-resetting port open, atomic port reservation,
//! and COM-port release leases with close-completion notification for `WebSerial` flashing
//! (`docs/ARCHITECTURE.md` §4.1 & §4.2).

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serialport::{DataBits, FlowControl, Parity, SerialPort, SerialPortType, StopBits};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;
#[cfg(not(windows))]
use tokio_serial::{SerialPortBuilderExt, SerialStream};
use tokio_util::sync::CancellationToken;

/// Espressif ESP32-S3 fixed-function USB-Serial-JTAG Vendor ID (discovery hint ONLY).
pub const ESP32_S3_USB_VID: u16 = 0x303A;

/// Espressif ESP32-S3 fixed-function USB-Serial-JTAG Product ID (discovery hint ONLY).
pub const ESP32_S3_USB_PID: u16 = 0x1001;

/// Nominal baud rate for opening ESP32-S3 USB-Serial-JTAG streams.
pub const DEFAULT_USB_BAUD_RATE: u32 = 115_200;

/// Minimum allowed serial-release lease TTL in seconds.
pub const MIN_RELEASE_TTL_SECS: u64 = 1;

/// Maximum allowed serial-release lease TTL in seconds (30 minutes).
pub const MAX_RELEASE_TTL_SECS: u64 = 1800;

/// Default serial-release lease TTL in seconds (5 minutes).
pub const DEFAULT_RELEASE_TTL_SECS: u64 = 300;

/// Maximum number of concurrent per-device or per-port release leases tracked.
pub const MAX_ACTIVE_LEASES: usize = 64;

/// Bounded wait duration for active USB serial handles to drop after cancellation.
pub const SERIAL_CLOSE_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Errors returned by USB serial discovery, open, and lease operations.
#[derive(Debug, Error)]
pub enum SerialError {
    /// Enumerating host serial ports failed.
    #[error("failed to enumerate serial ports: {0}")]
    Enumerate(String),

    /// Opening the specified serial port failed.
    #[error("failed to open USB serial port `{path}`: {source}")]
    Open {
        path: String,
        #[source]
        source: serialport::Error,
    },

    /// Configuring explicit non-toggling DTR/RTS control lines failed.
    #[error("failed to configure DTR/RTS lines on `{path}`: {source}")]
    LineControl {
        path: String,
        #[source]
        source: serialport::Error,
    },

    /// Active lease table reached [`MAX_ACTIVE_LEASES`].
    #[error("active serial release lease limit ({MAX_ACTIVE_LEASES}) exceeded")]
    TooManyLeases,
}

/// Normalize a host serial port identifier (ASCII case-insensitive on Windows: `com5` -> `COM5`).
#[must_use]
pub fn normalize_port_name(port: &str) -> String {
    #[cfg(target_os = "windows")]
    {
        port.trim().to_ascii_uppercase()
    }
    #[cfg(not(target_os = "windows"))]
    {
        port.trim().to_owned()
    }
}

/// Discovered USB serial candidate matching ESP32-S3 VID/PID (`303A:1001`).
///
/// **Security note:** VID/PID is strictly an untrusted discovery hint, never device identity.
/// Identity is only established after a valid 2-round mutual HMAC-SHA256 handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsbCandidate {
    /// Platform port path (e.g. `COM5`, `/dev/ttyACM0`, `/dev/cu.usbmodem...`).
    pub port_name: String,
    /// USB Vendor ID (`0x303A`).
    pub vid: u16,
    /// USB Product ID (`0x1001`).
    pub pid: u16,
    /// Optional USB serial string descriptor.
    pub serial_number: Option<String>,
    /// Optional USB product string descriptor.
    pub product: Option<String>,
    /// Optional USB manufacturer string descriptor.
    pub manufacturer: Option<String>,
}

/// Enumerate host serial ports and return candidates matching ESP32-S3 USB-Serial-JTAG
/// (`VID = 0x303A`, `PID = 0x1001`).
///
/// Discovery hint ONLY — never trusted as device identity.
pub fn scan_usb_candidates() -> Result<Vec<UsbCandidate>, SerialError> {
    let ports = serialport::available_ports().map_err(|e| SerialError::Enumerate(e.to_string()))?;
    let mut candidates = Vec::new();
    for port in ports {
        if let SerialPortType::UsbPort(info) = port.port_type
            && info.vid == ESP32_S3_USB_VID
            && info.pid == ESP32_S3_USB_PID
        {
            candidates.push(UsbCandidate {
                port_name: port.port_name,
                vid: info.vid,
                pid: info.pid,
                serial_number: info.serial_number,
                product: info.product,
                manufacturer: info.manufacturer,
            });
        }
    }
    Ok(candidates)
}

/// Cross-platform async USB serial stream for ESP32-S3 USB-Serial-JTAG.
///
/// - On Unix, wraps `tokio_serial::SerialStream` (`AsyncFd` over epoll/kqueue).
/// - On Windows, bridges `serialport::SerialPort` over a dedicated low-latency I/O thread
///   instead of `tokio-serial`'s `NamedPipeClient` wrapper, avoiding Windows `usbser.sys`
///   spurious 0-byte EOF completions and `mio-serial` double-open warnings while guaranteeing
///   deterministic OS COM handle closure on drop (critical for `release-serial`).
#[cfg(not(windows))]
#[derive(Debug)]
pub struct UsbSerialStream {
    inner: SerialStream,
}

#[cfg(not(windows))]
impl AsyncRead for UsbSerialStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

#[cfg(not(windows))]
impl AsyncWrite for UsbSerialStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Cross-platform async USB serial stream for ESP32-S3 USB-Serial-JTAG.
#[cfg(windows)]
pub struct UsbSerialStream {
    rx: tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    tx: Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
    write_waker: Arc<Mutex<Option<std::task::Waker>>>,
    read_buf: Vec<u8>,
    read_pos: usize,
    stop: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl std::fmt::Debug for UsbSerialStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsbSerialStream")
            .field(
                "buffered_rx",
                &(self.read_buf.len().saturating_sub(self.read_pos)),
            )
            .field("worker_alive", &self.worker.is_some())
            .finish_non_exhaustive()
    }
}

#[cfg(windows)]
impl Drop for UsbSerialStream {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = self.tx.take();
        self.rx.close();
        if let Some(handle) = self.worker.take() {
            // Worker polls `stop` every <= 2 ms, so joining guarantees the Windows COM
            // handle is closed before `UsbSessionGuard` reports `all_handles_closed = true`.
            let _ = handle.join();
        }
    }
}

#[cfg(windows)]
impl AsyncRead for UsbSerialStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.read_pos < self.read_buf.len() {
            let avail = &self.read_buf[self.read_pos..];
            let n = avail.len().min(buf.remaining());
            buf.put_slice(&avail[..n]);
            self.read_pos += n;
            if self.read_pos >= self.read_buf.len() {
                self.read_buf.clear();
                self.read_pos = 0;
            }
            return Poll::Ready(Ok(()));
        }

        match self.rx.poll_recv(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => Poll::Ready(Ok(())),
            Poll::Ready(Some(Err(err))) => Poll::Ready(Err(err)),
            Poll::Ready(Some(Ok(chunk))) => {
                if chunk.is_empty() {
                    return Poll::Pending;
                }
                let n = chunk.len().min(buf.remaining());
                buf.put_slice(&chunk[..n]);
                if n < chunk.len() {
                    self.read_buf = chunk;
                    self.read_pos = n;
                }
                Poll::Ready(Ok(()))
            }
        }
    }
}

#[cfg(windows)]
impl AsyncWrite for UsbSerialStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let Some(ref tx) = self.tx else {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "USB serial stream shut down",
            )));
        };
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        match tx.try_send(buf.to_vec()) {
            Ok(()) => Poll::Ready(Ok(buf.len())),
            Err(tokio::sync::mpsc::error::TrySendError::Full(unsent)) => {
                if let Ok(mut guard) = self.write_waker.lock() {
                    *guard = Some(cx.waker().clone());
                }
                // Double-check after registering the waker so a worker drain between the
                // first try_send and waker registration can NEVER cause a lost wakeup!
                match tx.try_send(unsent) {
                    Ok(()) => {
                        if let Ok(mut guard) = self.write_waker.lock() {
                            guard.take();
                        }
                        Poll::Ready(Ok(buf.len()))
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Poll::Pending,
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                        Poll::Ready(Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "USB serial worker exited",
                        )))
                    }
                }
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => Poll::Ready(Err(
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "USB serial worker exited"),
            )),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let _ = self.tx.take();
        Poll::Ready(Ok(()))
    }
}

#[cfg(windows)]
fn run_windows_serial_worker(
    mut port: Box<dyn SerialPort>,
    rx_tx: &tokio::sync::mpsc::Sender<std::io::Result<Vec<u8>>>,
    mut tx_rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    write_waker: &Mutex<Option<std::task::Waker>>,
    stop: &std::sync::atomic::AtomicBool,
) {
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::Ordering;

    let mut scratch = [0u8; 4096];
    while !stop.load(Ordering::Acquire) {
        let mut did_work = false;

        // 1. Drain outbound Hub -> ESP32 frames immediately.
        loop {
            match tx_rx.try_recv() {
                Ok(out) => {
                    did_work = true;
                    if let Ok(mut w) = write_waker.lock()
                        && let Some(waker) = w.take()
                    {
                        waker.wake();
                    }
                    if let Err(err) = port.write_all(&out).and_then(|()| port.flush()) {
                        let _ = rx_tx.try_send(Err(err));
                        return;
                    }
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return,
            }
        }

        // 2. Check inbound ESP32 -> Hub bytes (also detects USB unplug immediately).
        match port.bytes_to_read() {
            Ok(avail) if avail > 0 => {
                did_work = true;
                let to_read = usize::try_from(avail)
                    .unwrap_or(scratch.len())
                    .min(scratch.len());
                match port.read(&mut scratch[..to_read]) {
                    Ok(0) => {}
                    Ok(n) => {
                        let mut payload = scratch[..n].to_vec();
                        loop {
                            match rx_tx.try_send(Ok(payload)) {
                                Ok(()) => break,
                                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return,
                                Err(tokio::sync::mpsc::error::TrySendError::Full(Ok(returned))) => {
                                    if stop.load(Ordering::Acquire) {
                                        return;
                                    }
                                    payload = returned;
                                    std::thread::sleep(Duration::from_millis(1));
                                }
                                Err(tokio::sync::mpsc::error::TrySendError::Full(Err(_))) => {
                                    return;
                                }
                            }
                        }
                    }
                    Err(err)
                        if err.kind() == std::io::ErrorKind::TimedOut
                            || err.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(err) => {
                        let _ = rx_tx.try_send(Err(err));
                        return;
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                let io_err: std::io::Error = err.into();
                let _ = rx_tx.try_send(Err(io_err));
                return;
            }
        }

        if !did_work {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    drop(port);
}

/// Open an ESP32-S3 USB-Serial-JTAG port asynchronously with explicit non-toggling
/// `DTR = false` and `RTS = false` line state to avoid accidental auto-reset into ROM bootloader.
#[cfg(not(windows))]
pub fn open_usb_serial(path: &str) -> Result<UsbSerialStream, SerialError> {
    let mut stream = tokio_serial::new(path, DEFAULT_USB_BAUD_RATE)
        .data_bits(DataBits::Eight)
        .parity(Parity::None)
        .stop_bits(StopBits::One)
        .flow_control(FlowControl::None)
        .dtr_on_open(false)
        .open_native_async()
        .map_err(|source| SerialError::Open {
            path: path.to_owned(),
            source,
        })?;

    if let Err(source) = stream.write_data_terminal_ready(false) {
        return Err(SerialError::LineControl {
            path: path.to_owned(),
            source,
        });
    }
    if let Err(source) = stream.write_request_to_send(false) {
        return Err(SerialError::LineControl {
            path: path.to_owned(),
            source,
        });
    }

    Ok(UsbSerialStream { inner: stream })
}

/// Open an ESP32-S3 USB-Serial-JTAG port on Windows using synchronous `serialport::COMPort`
/// bridged onto a dedicated low-latency worker thread (zero `usbser.sys` spurious 0-byte EOF).
#[cfg(windows)]
pub fn open_usb_serial(path: &str) -> Result<UsbSerialStream, SerialError> {
    let mut port = serialport::new(path, DEFAULT_USB_BAUD_RATE)
        .data_bits(DataBits::Eight)
        .parity(Parity::None)
        .stop_bits(StopBits::One)
        .flow_control(FlowControl::None)
        .timeout(Duration::from_millis(20))
        .dtr_on_open(false)
        .open()
        .map_err(|source| SerialError::Open {
            path: path.to_owned(),
            source,
        })?;

    if let Err(source) = port.write_data_terminal_ready(false) {
        return Err(SerialError::LineControl {
            path: path.to_owned(),
            source,
        });
    }
    if let Err(source) = port.write_request_to_send(false) {
        return Err(SerialError::LineControl {
            path: path.to_owned(),
            source,
        });
    }
    // Flush stale pre-open Discovery `Hello` bytes so the first handshake doesn't see duplicates.
    let _ = port.clear(serialport::ClearBuffer::Input);

    let (rx_tx, rx) = tokio::sync::mpsc::channel(256);
    let (tx, tx_rx) = tokio::sync::mpsc::channel(256);
    let write_waker = Arc::new(Mutex::new(None));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let worker_stop = Arc::clone(&stop);
    let worker_waker = Arc::clone(&write_waker);
    let worker_name = format!("openplaten-usb-{}", normalize_port_name(path));
    let worker = std::thread::Builder::new()
        .name(worker_name)
        .spawn(move || {
            run_windows_serial_worker(port, &rx_tx, tx_rx, &worker_waker, &worker_stop);
        })
        .map_err(|err| SerialError::Open {
            path: path.to_owned(),
            source: serialport::Error::new(
                serialport::ErrorKind::Io(err.kind()),
                format!("failed to spawn USB serial worker thread: {err}"),
            ),
        })?;

    Ok(UsbSerialStream {
        rx,
        tx: Some(tx),
        write_waker,
        read_buf: Vec::new(),
        read_pos: 0,
        stop,
        worker: Some(worker),
    })
}

/// Clamp a requested serial release TTL into [`MIN_RELEASE_TTL_SECS`]..=[`MAX_RELEASE_TTL_SECS`].
#[must_use]
pub fn clamp_release_ttl(ttl: Duration) -> Duration {
    let secs = ttl
        .as_secs()
        .clamp(MIN_RELEASE_TTL_SECS, MAX_RELEASE_TTL_SECS);
    Duration::from_secs(secs)
}

/// Result returned when releasing serial port ownership for `WebSerial` flashing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerialReleaseOutcome {
    /// Requested target (`"all"`/`"*"` or specific device/port identifier).
    pub target: String,
    /// Clamped lease duration in seconds (`1..=1800`).
    pub ttl_secs: u64,
    /// Number of active USB sessions cancelled so OS COM handles close.
    pub closed_sessions: usize,
    /// Whether all cancelled USB sessions confirmed their OS stream handles dropped
    /// before returning.
    pub all_handles_closed: bool,
}

/// RAII guard for an atomically reserved USB serial port inside [`SerialLeaseManager`].
///
/// Guarantees port reservation cleanup even if the supervising task exits early or panics.
#[derive(Debug)]
pub struct PortReservationGuard {
    manager: Arc<SerialLeaseManager>,
    normalized_port: String,
}

impl PortReservationGuard {
    /// Normalized port name held by this reservation.
    #[must_use]
    pub fn normalized_port(&self) -> &str {
        &self.normalized_port
    }
}

impl Drop for PortReservationGuard {
    fn drop(&mut self) {
        self.manager.release_port_reservation(&self.normalized_port);
    }
}

/// RAII completion notifier for a registered USB session.
///
/// Dropping this handle signals `closed_tx.send(true)` and unregisters the session from
/// [`SerialLeaseManager`] ONLY after both stream halves have been dropped.
#[derive(Debug)]
pub struct UsbSessionGuard {
    manager: Arc<SerialLeaseManager>,
    session_id: u64,
    closed_tx: watch::Sender<bool>,
}

impl Drop for UsbSessionGuard {
    fn drop(&mut self) {
        let _ = self.closed_tx.send(true);
        self.manager.unregister_usb_session(self.session_id);
    }
}

#[derive(Debug, Clone)]
struct ActiveUsbSession {
    device_id: Option<String>,
    port_name: Option<String>,
    cancel: CancellationToken,
    closed_rx: watch::Receiver<bool>,
}

#[derive(Debug, Default)]
struct LeaseState {
    all_ports_until: Option<Instant>,
    device_leases: HashMap<String, Instant>,
    port_leases: HashMap<String, Instant>,
    device_last_port: HashMap<String, String>,
    reserved_ports: HashSet<String>,
    active_usb_sessions: HashMap<u64, ActiveUsbSession>,
}

impl LeaseState {
    fn prune_expired(&mut self, now: Instant) {
        if self.all_ports_until.is_some_and(|exp| exp <= now) {
            self.all_ports_until = None;
        }
        self.device_leases.retain(|_, exp| *exp > now);
        self.port_leases.retain(|_, exp| *exp > now);
    }
}

/// Coordinates exclusive USB COM-port handoff (`release-serial` / `reclaim-serial`),
/// atomic port reservation, and close-completion notification between the Hub and external
/// tools such as the `WebSerial` flasher.
///
/// Never holds its internal mutex across `.await`.
#[derive(Debug, Default)]
pub struct SerialLeaseManager {
    state: Mutex<LeaseState>,
}

impl SerialLeaseManager {
    /// Construct a new [`SerialLeaseManager`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Atomically check that `port_name` is neither released nor already open, and reserve it
    /// with an RAII [`PortReservationGuard`].
    #[must_use]
    pub fn try_reserve_port(self: &Arc<Self>, port_name: &str) -> Option<PortReservationGuard> {
        let norm = normalize_port_name(port_name);
        let reserved = if let Ok(mut guard) = self.state.lock() {
            let now = Instant::now();
            guard.prune_expired(now);
            if is_released_locked(&guard, None, Some(&norm), now)
                || guard.reserved_ports.contains(&norm)
            {
                false
            } else {
                guard.reserved_ports.insert(norm.clone());
                true
            }
        } else {
            false
        };

        reserved.then(|| PortReservationGuard {
            manager: Arc::clone(self),
            normalized_port: norm,
        })
    }

    fn release_port_reservation(&self, normalized_port: &str) {
        if let Ok(mut guard) = self.state.lock() {
            guard.reserved_ports.remove(normalized_port);
        }
    }

    /// Register a running USB session cancellation token and return an RAII [`UsbSessionGuard`]
    /// whose `Drop` signals handle-close completion to waiting `release-serial` callers.
    ///
    /// **Drop-order invariant:** keep the returned [`UsbSessionGuard`] alive until BOTH halves
    /// of the underlying `SerialStream` have been dropped!
    #[must_use]
    pub fn register_usb_session(
        self: &Arc<Self>,
        session_id: u64,
        device_id: Option<String>,
        port_name: Option<&str>,
        cancel: &CancellationToken,
    ) -> UsbSessionGuard {
        let norm_port = port_name.map(normalize_port_name);
        let (closed_tx, closed_rx) = watch::channel(false);

        let should_cancel_immediately = if let Ok(mut guard) = self.state.lock() {
            let now = Instant::now();
            guard.prune_expired(now);
            if let (Some(dev), Some(port)) = (device_id.as_ref(), norm_port.as_ref()) {
                record_last_port_bounded(&mut guard.device_last_port, dev, port);
            }
            let released =
                is_released_locked(&guard, device_id.as_deref(), norm_port.as_deref(), now);
            guard.active_usb_sessions.insert(
                session_id,
                ActiveUsbSession {
                    device_id,
                    port_name: norm_port,
                    cancel: cancel.clone(),
                    closed_rx,
                },
            );
            released
        } else {
            false
        };

        if should_cancel_immediately {
            cancel.cancel();
        }

        UsbSessionGuard {
            manager: Arc::clone(self),
            session_id,
            closed_tx,
        }
    }

    /// Associate a verified `device_id` with an already-registered USB session after handshake.
    ///
    /// Records `device_id -> port_name` so future `release_serial(device_id, ...)` calls also
    /// block the OS COM port directly. Returns `true` if currently released (cancelling immediately).
    pub fn attach_device_id(&self, session_id: u64, device_id: &str) -> bool {
        let token_to_cancel = if let Ok(mut guard) = self.state.lock() {
            let now = Instant::now();
            guard.prune_expired(now);
            let port_and_cancel = guard.active_usb_sessions.get_mut(&session_id).map(|entry| {
                entry.device_id = Some(device_id.to_owned());
                (entry.port_name.clone(), entry.cancel.clone())
            });

            if let Some((port_name, cancel)) = port_and_cancel {
                if let Some(ref port) = port_name {
                    record_last_port_bounded(&mut guard.device_last_port, device_id, port);
                }
                if is_released_locked(&guard, Some(device_id), port_name.as_deref(), now) {
                    Some(cancel)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        if let Some(token) = token_to_cancel {
            token.cancel();
            true
        } else {
            false
        }
    }

    fn unregister_usb_session(&self, session_id: u64) {
        if let Ok(mut guard) = self.state.lock() {
            guard.active_usb_sessions.remove(&session_id);
        }
    }

    /// Release USB serial ownership for `device_id_or_all`, cancel matching active USB sessions,
    /// and **await OS stream handle close completion** (bounded by [`SERIAL_CLOSE_WAIT_TIMEOUT`]).
    pub async fn release_serial_and_wait(
        &self,
        device_id_or_all: &str,
        ttl: Duration,
    ) -> Result<SerialReleaseOutcome, SerialError> {
        let (mut outcome, waiters) =
            self.release_serial_start_at(device_id_or_all, ttl, Instant::now())?;

        if !waiters.is_empty() {
            let wait_fut = join_all(waiters.into_iter().map(|mut rx| async move {
                let _ = rx.wait_for(|&closed| closed).await;
            }));
            outcome.all_handles_closed = tokio::time::timeout(SERIAL_CLOSE_WAIT_TIMEOUT, wait_fut)
                .await
                .is_ok();
            if !outcome.all_handles_closed {
                tracing::warn!(
                    target = device_id_or_all,
                    closed_sessions = outcome.closed_sessions,
                    "timed out waiting for all USB session handles to finish closing"
                );
            }
        }

        Ok(outcome)
    }

    /// Synchronous lease release helper (starts cancellation immediately without awaiting close).
    pub fn release_serial(
        &self,
        device_id_or_all: &str,
        ttl: Duration,
    ) -> Result<SerialReleaseOutcome, SerialError> {
        self.release_serial_start_at(device_id_or_all, ttl, Instant::now())
            .map(|(outcome, _)| outcome)
    }

    /// Deterministic variant accepting an explicit timestamp `now`.
    pub fn release_serial_at(
        &self,
        device_id_or_all: &str,
        ttl: Duration,
        now: Instant,
    ) -> Result<SerialReleaseOutcome, SerialError> {
        self.release_serial_start_at(device_id_or_all, ttl, now)
            .map(|(outcome, _)| outcome)
    }

    fn release_serial_start_at(
        &self,
        device_id_or_all: &str,
        ttl: Duration,
        now: Instant,
    ) -> Result<(SerialReleaseOutcome, Vec<watch::Receiver<bool>>), SerialError> {
        let clamped = clamp_release_ttl(ttl);
        let expires_at = now + clamped;
        let is_all = is_all_selector(device_id_or_all);
        let norm_target = normalize_port_name(device_id_or_all);

        let matched: Vec<(CancellationToken, watch::Receiver<bool>)> = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| SerialError::Enumerate("serial lease mutex poisoned".to_owned()))?;
            guard.prune_expired(now);

            if is_all {
                guard.all_ports_until = Some(expires_at);
                guard
                    .active_usb_sessions
                    .values()
                    .map(|s| (s.cancel.clone(), s.closed_rx.clone()))
                    .collect()
            } else {
                // Collect active & last-known port names mapped to this device_id.
                let mut mapped_ports: Vec<String> = Vec::new();
                if let Some(last) = guard.device_last_port.get(device_id_or_all) {
                    mapped_ports.push(last.clone());
                }
                for sess in guard.active_usb_sessions.values() {
                    if sess.device_id.as_deref() == Some(device_id_or_all)
                        && let Some(ref p) = sess.port_name
                        && !mapped_ports.contains(p)
                    {
                        mapped_ports.push(p.clone());
                    }
                }

                // Enforce MAX_ACTIVE_LEASES cap before inserting brand-new keys.
                let new_dev = usize::from(!guard.device_leases.contains_key(device_id_or_all));
                if guard.device_leases.len() + new_dev > MAX_ACTIVE_LEASES {
                    return Err(SerialError::TooManyLeases);
                }

                let mut ports_to_lease = vec![norm_target.clone()];
                for p in mapped_ports {
                    if !ports_to_lease.contains(&p) {
                        ports_to_lease.push(p);
                    }
                }
                let new_ports = ports_to_lease
                    .iter()
                    .filter(|p| !guard.port_leases.contains_key(*p))
                    .count();
                if guard.port_leases.len() + new_ports > MAX_ACTIVE_LEASES {
                    return Err(SerialError::TooManyLeases);
                }

                guard
                    .device_leases
                    .insert(device_id_or_all.to_owned(), expires_at);
                for p in &ports_to_lease {
                    guard.port_leases.insert(p.clone(), expires_at);
                }

                guard
                    .active_usb_sessions
                    .values()
                    .filter(|s| {
                        s.device_id.as_deref() == Some(device_id_or_all)
                            || s.port_name
                                .as_deref()
                                .is_some_and(|p| ports_to_lease.iter().any(|tp| tp == p))
                    })
                    .map(|s| (s.cancel.clone(), s.closed_rx.clone()))
                    .collect()
            }
        };

        let closed_sessions = matched.len();
        let mut waiters = Vec::with_capacity(closed_sessions);
        for (token, rx) in matched {
            token.cancel();
            waiters.push(rx);
        }

        tracing::info!(
            target = device_id_or_all,
            ttl_secs = clamped.as_secs(),
            closed_sessions,
            "serial port lease released for flashing"
        );

        Ok((
            SerialReleaseOutcome {
                target: device_id_or_all.to_owned(),
                ttl_secs: clamped.as_secs(),
                closed_sessions,
                all_handles_closed: closed_sessions == 0,
            },
            waiters,
        ))
    }

    /// End an active serial release lease early so the Hub can reclaim the COM port.
    ///
    /// Also clears any port lease mapped from `device_id -> last_known_port_name`.
    #[must_use]
    pub fn reclaim_serial(&self, device_id_or_all: &str) -> bool {
        let is_all = is_all_selector(device_id_or_all);
        let norm_target = normalize_port_name(device_id_or_all);

        if let Ok(mut guard) = self.state.lock() {
            guard.prune_expired(Instant::now());
            if is_all {
                let had = guard.all_ports_until.take().is_some()
                    || !guard.device_leases.is_empty()
                    || !guard.port_leases.is_empty();
                guard.device_leases.clear();
                guard.port_leases.clear();
                had
            } else {
                let had_dev = guard.device_leases.remove(device_id_or_all).is_some();
                let had_port = guard.port_leases.remove(&norm_target).is_some();
                let mapped_port = guard.device_last_port.get(device_id_or_all).cloned();
                let had_mapped = mapped_port
                    .as_deref()
                    .is_some_and(|p| guard.port_leases.remove(p).is_some());
                had_dev || had_port || had_mapped
            }
        } else {
            false
        }
    }

    /// Returns `true` if `device_id` or `port_name` (normalized) or all ports is released.
    #[must_use]
    pub fn is_released(&self, device_id: Option<&str>, port_name: Option<&str>) -> bool {
        self.is_released_at(device_id, port_name, Instant::now())
    }

    /// Deterministic variant of [`Self::is_released`] accepting an explicit timestamp `now`.
    #[must_use]
    pub fn is_released_at(
        &self,
        device_id: Option<&str>,
        port_name: Option<&str>,
        now: Instant,
    ) -> bool {
        let norm_port = port_name.map(normalize_port_name);
        if let Ok(mut guard) = self.state.lock() {
            guard.prune_expired(now);
            is_released_locked(&guard, device_id, norm_port.as_deref(), now)
        } else {
            false
        }
    }

    /// Return the last-known normalized port path observed for `device_id`, if any.
    #[must_use]
    pub fn last_known_port(&self, device_id: &str) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|g| g.device_last_port.get(device_id).cloned())
    }

    /// Number of currently tracked active USB sessions.
    #[must_use]
    pub fn active_usb_session_count(&self) -> usize {
        self.state.lock().map_or(0, |g| g.active_usb_sessions.len())
    }
}

fn record_last_port_bounded(map: &mut HashMap<String, String>, device_id: &str, norm_port: &str) {
    if !map.contains_key(device_id) && map.len() >= MAX_ACTIVE_LEASES {
        // Bound map growth cleanly by clearing an arbitrary stale mapping if full.
        if let Some(evict_key) = map.keys().next().cloned() {
            map.remove(&evict_key);
        }
    }
    map.insert(device_id.to_owned(), norm_port.to_owned());
}

fn is_all_selector(target: &str) -> bool {
    target == "*" || target.eq_ignore_ascii_case("all")
}

fn is_released_locked(
    guard: &LeaseState,
    device_id: Option<&str>,
    normalized_port: Option<&str>,
    now: Instant,
) -> bool {
    if guard.all_ports_until.is_some_and(|exp| exp > now) {
        return true;
    }
    if let Some(dev) = device_id
        && guard.device_leases.get(dev).is_some_and(|&exp| exp > now)
    {
        return true;
    }
    if let Some(port) = normalized_port
        && guard.port_leases.get(port).is_some_and(|&exp| exp > now)
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_by_device_id_blocks_mapped_port_and_reclaim_clears_both() {
        let mgr = Arc::new(SerialLeaseManager::new());
        let tok1 = CancellationToken::new();
        let tok2 = CancellationToken::new();

        #[cfg(windows)]
        let (port1_register, port1_query, port2) = ("com5", "COM5", "COM6");
        #[cfg(not(windows))]
        let (port1_register, port1_query, port2) = (
            "/dev/cu.usbmodem14101",
            "/dev/cu.usbmodem14101",
            "/dev/cu.usbmodem14201",
        );

        let _guard1 = mgr.register_usb_session(1, None, Some(port1_register), &tok1);
        assert!(!mgr.attach_device_id(1, "deck-1"));

        let _guard2 = mgr.register_usb_session(2, Some("deck-2".to_owned()), Some(port2), &tok2);

        let now = Instant::now();
        let outcome = mgr
            .release_serial_at("deck-1", Duration::from_secs(99_999), now)
            .expect("release");
        assert_eq!(outcome.ttl_secs, MAX_RELEASE_TTL_SECS);
        assert_eq!(outcome.closed_sessions, 1);
        assert!(tok1.is_cancelled());
        assert!(!tok2.is_cancelled());

        // Both device_id AND mapped port (case-insensitively on Windows) are released!
        assert!(mgr.is_released_at(Some("deck-1"), None, now));
        assert!(mgr.is_released_at(None, Some(port1_query), now));
        assert!(!mgr.is_released_at(Some("deck-2"), Some(port2), now));

        // Atomic port reservation refuses mapped port while released
        assert!(mgr.try_reserve_port(port1_query).is_none());

        // Reclaim by device_id clears BOTH device lease AND mapped port lease
        assert!(mgr.reclaim_serial("deck-1"));
        assert!(!mgr.is_released_at(Some("deck-1"), None, now));
        assert!(!mgr.is_released_at(None, Some(port1_query), now));

        let res = mgr
            .try_reserve_port(port1_query)
            .expect("reservation available");
        assert!(mgr.try_reserve_port(port1_query).is_none());
        drop(res);
        assert!(mgr.try_reserve_port(port1_query).is_some());
    }

    #[tokio::test]
    async fn release_serial_and_wait_blocks_until_session_guard_drops() {
        let mgr = Arc::new(SerialLeaseManager::new());
        let cancel = CancellationToken::new();
        let guard =
            mgr.register_usb_session(10, Some("deck-wait".to_owned()), Some("COM9"), &cancel);

        let mgr_clone = Arc::clone(&mgr);
        let waiter = tokio::spawn(async move {
            mgr_clone
                .release_serial_and_wait("deck-wait", Duration::from_secs(60))
                .await
        });

        // Wait for cancellation signal, then simulate closing stream halves & dropping guard.
        cancel.cancelled().await;
        drop(guard);

        let outcome = waiter
            .await
            .expect("join")
            .expect("release_serial_and_wait ok");
        assert_eq!(outcome.closed_sessions, 1);
        assert!(outcome.all_handles_closed);
        assert_eq!(mgr.active_usb_session_count(), 0);
    }

    #[test]
    fn enforces_max_active_leases_cap() {
        let mgr = Arc::new(SerialLeaseManager::new());
        let now = Instant::now();
        for i in 0..MAX_ACTIVE_LEASES {
            mgr.release_serial_at(&format!("dev-{i}"), Duration::from_secs(60), now)
                .expect("within limit");
        }
        assert!(matches!(
            mgr.release_serial_at("dev-overflow", Duration::from_secs(60), now),
            Err(SerialError::TooManyLeases)
        ));
    }
}
