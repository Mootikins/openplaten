const BOARD_PROFILES = {
  lcd5b: {
    id: "lcd5b",
    name: "Waveshare ESP32-S3-Touch-LCD-5B (1024×600)",
    manifest: "./manifests/waveshare-lcd5b-1024x600.json",
    resolution: "1024×600 RGB565",
    pclk: "16 MHz default (21 MHz max)",
    bounce: "15 lines (60 KiB DMA SRAM)",
    flash: "16 MiB Flash · 8 MiB OPI PSRAM",
  },
  lcd5: {
    id: "lcd5",
    name: "Waveshare ESP32-S3-Touch-LCD-5 (800×480)",
    manifest: "./manifests/waveshare-lcd5-800x480.json",
    resolution: "800×480 RGB565",
    pclk: "14 MHz default",
    bounce: "20 lines (62.5 KiB DMA SRAM)",
    flash: "16 MiB Flash · 8 MiB OPI PSRAM",
  },
};

const DEFAULT_HUB_URL = "http://127.0.0.1:4170";
const MIN_TTL_SECS = 1;
const MAX_TTL_SECS = 1800;
const DEFAULT_TTL_SECS = 300;
const TOKEN_STORAGE_PREFIX = "cyd_deck_token:";
const HUB_URL_SESSION_KEY = "cyd_flasher_hub_url";

let selectedBoardId = "lcd5b";
let leaseExpiresAtMs = null;
let leaseTimerId = null;

function byId(id) {
  const el = document.getElementById(id);
  if (!el) {
    throw new Error(`Missing required DOM element: #${id}`);
  }
  return el;
}

function isStrictLoopbackHostname(hostname) {
  const lower = hostname.toLowerCase();
  return lower === "127.0.0.1" || lower === "localhost" || lower === "[::1]";
}

/**
 * Validates and normalizes the Hub URL strictly to loopback HTTP origins:
 * `http://127.0.0.1[:port]`, `http://localhost[:port]`, or `http://[::1][:port]`.
 * Rejects non-loopback hosts, HTTPS/non-HTTP schemes, embedded credentials, port 0,
 * and unexpected paths/queries/fragments to prevent Bearer token exfiltration.
 */
function normalizeHubUrl(raw) {
  const trimmed = raw.trim().replace(/\/+$/, "");
  if (!trimmed) {
    throw new Error("Enter the Hub loopback URL (default: http://127.0.0.1:4170).");
  }

  let parsed;
  try {
    parsed = new URL(trimmed);
  } catch {
    throw new Error(
      "Hub URL is invalid. Expected http://127.0.0.1[:port], http://localhost[:port], or http://[::1][:port]."
    );
  }

  if (parsed.protocol !== "http:") {
    throw new Error(
      "Hub Control API URL must use http:// on loopback (127.0.0.1, localhost, or [::1])."
    );
  }

  if (parsed.username !== "" || parsed.password !== "") {
    throw new Error("Hub URL must not contain embedded credentials.");
  }

  if (!isStrictLoopbackHostname(parsed.hostname)) {
    throw new Error(
      "Hub URL must target a loopback address (127.0.0.1, localhost, or [::1]) only."
    );
  }

  if (parsed.port !== "") {
    const portNum = Number.parseInt(parsed.port, 10);
    if (!/^\d+$/.test(parsed.port) || !Number.isInteger(portNum) || portNum < 1 || portNum > 65535) {
      throw new Error("Hub URL port must be between 1 and 65535.");
    }
  }

  if ((parsed.pathname !== "" && parsed.pathname !== "/") || parsed.search !== "" || parsed.hash !== "") {
    throw new Error("Hub URL must be an origin only without path, query, or hash.");
  }

  return parsed.origin;
}

function tokenStorageKey(origin) {
  return `${TOKEN_STORAGE_PREFIX}${normalizeHubUrl(origin)}`;
}

function detectWebSerialCapability() {
  const banner = byId("capability-banner");
  const titleEl = byId("capability-title");
  const detailEl = byId("capability-detail");
  const pill = byId("webserial-pill");
  const pillText = byId("webserial-pill-text");

  const hasWebSerial = typeof navigator !== "undefined" && "serial" in navigator;
  const isSecure = Boolean(window.isSecureContext);

  banner.classList.remove("ok", "warn", "danger");
  pill.classList.remove("ok", "warn", "danger");

  if (!isSecure) {
    banner.classList.add("danger");
    pill.classList.add("danger");
    pillText.textContent = "HTTPS Required";
    titleEl.textContent = "Secure Context (HTTPS) Required for WebSerial";
    detailEl.textContent =
      "Browsers only expose WebSerial over HTTPS or localhost. Serve this flasher via GitHub Pages / static HTTPS (or http://localhost) and reload.";
    return;
  }

  if (!hasWebSerial) {
    banner.classList.add("warn");
    pill.classList.add("warn");
    pillText.textContent = "Unsupported Browser";
    titleEl.textContent = "WebSerial Not Available in This Browser";
    detailEl.textContent =
      "Safari, Firefox, and iOS browsers do not support WebSerial. Open this page in desktop Google Chrome, Microsoft Edge, or Brave to flash your ESP32-S3 over USB-C.";
    return;
  }

  banner.classList.add("ok");
  pill.classList.add("ok");
  pillText.textContent = "WebSerial Ready";
  titleEl.textContent = "Chromium WebSerial Detected — Ready to Flash";
  detailEl.textContent =
    "If cyd-hub is currently running on this machine, release the USB COM port in Step 1 first so Windows/macOS grants exclusive WebSerial access.";
}

function selectBoard(boardId) {
  const profile = BOARD_PROFILES[boardId] || BOARD_PROFILES.lcd5b;
  selectedBoardId = profile.id;

  const buttons = document.querySelectorAll("[data-board-id]");
  buttons.forEach((btn) => {
    const isSelected = btn.getAttribute("data-board-id") === profile.id;
    btn.setAttribute("aria-pressed", isSelected ? "true" : "false");
  });

  const installBtn = byId("esp-install-button");
  installBtn.setAttribute("manifest", profile.manifest);

  byId("active-manifest-path").textContent = profile.manifest;
  byId("active-board-resolution").textContent = profile.resolution;
  byId("active-board-timing").textContent = `${profile.pclk} · ${profile.bounce}`;
  byId("flash-button-label").textContent = `Flash ${profile.id === "lcd5b" ? "LCD-5B (1024×600)" : "LCD-5 (800×480)"}`;
}

function readLeaseInputs() {
  const hubUrl = normalizeHubUrl(byId("hub-url").value);
  const token = byId("hub-token").value.trim();
  if (!token) {
    throw new Error("Bearer token is required by the Hub's authenticated Control API.");
  }

  const rawDeviceId = byId("hub-device-id").value.trim();
  const deviceId = rawDeviceId || "all";

  const parsedTtl = Number.parseInt(byId("hub-ttl").value, 10);
  const ttlSecs = Number.isFinite(parsedTtl)
    ? Math.min(MAX_TTL_SECS, Math.max(MIN_TTL_SECS, parsedTtl))
    : DEFAULT_TTL_SECS;

  try {
    sessionStorage.setItem(HUB_URL_SESSION_KEY, hubUrl);
    sessionStorage.setItem(tokenStorageKey(hubUrl), token);
  } catch {
    // Ignore storage unavailability in private/restricted contexts.
  }

  return { hubUrl, token, deviceId, ttlSecs };
}

function setHubStatus(variant, title, meta, badgeText = "") {
  const box = byId("hub-status-box");
  box.classList.remove("ok", "warn", "error");
  if (variant) {
    box.classList.add(variant);
  }
  byId("hub-status-title").textContent = title;
  byId("hub-status-badge").textContent = badgeText;
  byId("hub-status-meta").textContent = meta;
}

function stopLeaseCountdown() {
  if (leaseTimerId !== null) {
    window.clearInterval(leaseTimerId);
    leaseTimerId = null;
  }
  leaseExpiresAtMs = null;
}

function startLeaseCountdown(ttlSecs) {
  stopLeaseCountdown();
  leaseExpiresAtMs = Date.now() + ttlSecs * 1000;

  const updateBadge = () => {
    if (leaseExpiresAtMs === null) {
      return;
    }
    const remaining = Math.max(0, Math.ceil((leaseExpiresAtMs - Date.now()) / 1000));
    if (remaining <= 0) {
      stopLeaseCountdown();
      byId("hub-status-badge").textContent = "Lease expired";
      return;
    }
    const mins = Math.floor(remaining / 60);
    const secs = remaining % 60;
    byId("hub-status-badge").textContent = `${mins}:${String(secs).padStart(2, "0")} left`;
  };

  updateBadge();
  leaseTimerId = window.setInterval(updateBadge, 1000);
}

async function callHubSerialEndpoint(action) {
  const releaseBtn = byId("btn-release-serial");
  const reclaimBtn = byId("btn-reclaim-serial");

  let inputs;
  try {
    inputs = readLeaseInputs();
  } catch (err) {
    setHubStatus("error", "Check Hub connection inputs", err instanceof Error ? err.message : String(err));
    return;
  }

  const encodedId = encodeURIComponent(inputs.deviceId);
  const endpoint =
    action === "release"
      ? `${inputs.hubUrl}/api/v1/devices/${encodedId}/release-serial`
      : `${inputs.hubUrl}/api/v1/devices/${encodedId}/reclaim-serial`;

  const body = action === "release" ? { ttl_secs: inputs.ttlSecs } : {};

  releaseBtn.disabled = true;
  reclaimBtn.disabled = true;
  setHubStatus(
    "",
    action === "release" ? "Releasing Hub USB COM handle…" : "Reclaiming Hub USB COM handle…",
    `POST ${endpoint}`
  );

  try {
    const response = await fetch(endpoint, {
      method: "POST",
      headers: {
        Authorization: `Bearer ${inputs.token}`,
        "Content-Type": "application/json",
      },
      body: JSON.stringify(body),
    });

    const contentType = response.headers.get("content-type") || "";
    const payload = contentType.includes("application/json")
      ? await response.json().catch(() => null)
      : null;

    if (!response.ok) {
      const errCode = payload && typeof payload.error === "string" ? payload.error : `HTTP ${response.status}`;
      const errMsg =
        payload && typeof payload.message === "string"
          ? payload.message
          : response.statusText || "Hub rejected the request.";
      setHubStatus("error", `Hub API Error (${errCode})`, errMsg, `HTTP ${response.status}`);
      return;
    }

    if (action === "release") {
      const closed = payload && typeof payload.closed_sessions === "number" ? payload.closed_sessions : 0;
      const allClosed = payload && typeof payload.all_handles_closed === "boolean" ? payload.all_handles_closed : true;
      const grantedTtl = payload && typeof payload.ttl_secs === "number" ? payload.ttl_secs : inputs.ttlSecs;
      const targetId = payload && typeof payload.device_id === "string" ? payload.device_id : inputs.deviceId;

      startLeaseCountdown(grantedTtl);
      setHubStatus(
        allClosed ? "ok" : "warn",
        allClosed
          ? "COM Port Released — Ready for WebSerial Flash"
          : "Release Lease Active — Waiting on OS Handle",
        `device_id=${targetId} · closed_sessions=${closed} · all_handles_closed=${String(allClosed)} · ttl_secs=${grantedTtl}`,
        ""
      );
    } else {
      stopLeaseCountdown();
      const hadLease = payload && typeof payload.had_lease === "boolean" ? payload.had_lease : false;
      const targetId = payload && typeof payload.device_id === "string" ? payload.device_id : inputs.deviceId;
      setHubStatus(
        "ok",
        "COM Port Reclaimed by Hub",
        `device_id=${targetId} · reclaimed=true · had_lease=${String(hadLease)}. Hub USB scanner will reconnect automatically.`,
        "Reclaimed"
      );
    }
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    const corsHint =
      window.location.protocol === "https:"
        ? ` If hosting over HTTPS (${window.location.origin}), add this origin to Hub config's allowed_flasher_origins and verify cyd-hub is running at ${inputs.hubUrl}.`
        : ` Ensure cyd-hub is running at ${inputs.hubUrl}.`;
    setHubStatus("error", "Could Not Reach cyd-hub Control API", `${msg}.${corsHint}`);
  } finally {
    releaseBtn.disabled = false;
    reclaimBtn.disabled = false;
  }
}

function hydrateSessionFields() {
  let hubUrl = DEFAULT_HUB_URL;

  try {
    const savedUrl = sessionStorage.getItem(HUB_URL_SESSION_KEY);
    if (savedUrl) {
      hubUrl = normalizeHubUrl(savedUrl);
    }
  } catch {
    // Ignore invalid/unavailable storage values and retain safe default.
  }

  let hashTokenToPersist = null;
  let rejectedHashHub = false;

  // Support optional #token=...&hub=... bootstrap hash from Hub/tray and strip immediately.
  if (window.location.hash.length > 1) {
    const params = new URLSearchParams(window.location.hash.slice(1));
    const hashToken = params.get("token");
    const hashHub = params.get("hub");

    if (hashToken !== null || hashHub !== null) {
      if (hashHub !== null) {
        try {
          hubUrl = normalizeHubUrl(hashHub);
        } catch {
          // Reject non-loopback or malformed #hub= unconditionally.
          rejectedHashHub = true;
        }
      }

      if (!rejectedHashHub && hashToken) {
        hashTokenToPersist = hashToken.trim();
      }

      const cleanUrl = `${window.location.pathname}${window.location.search}`;
      window.history.replaceState(null, "", cleanUrl);
    }
  }

  byId("hub-url").value = hubUrl;

  if (hashTokenToPersist !== null) {
    byId("hub-token").value = hashTokenToPersist;
    try {
      sessionStorage.setItem(HUB_URL_SESSION_KEY, hubUrl);
      sessionStorage.setItem(tokenStorageKey(hubUrl), hashTokenToPersist);
    } catch {
      // Ignore storage unavailability.
    }
  } else {
    // Strictly load token scoped to this exact normalized Hub origin only.
    try {
      const scopedToken = sessionStorage.getItem(tokenStorageKey(hubUrl));
      byId("hub-token").value = scopedToken || "";
    } catch {
      byId("hub-token").value = "";
    }
  }
}

function init() {
  detectWebSerialCapability();
  hydrateSessionFields();
  selectBoard(selectedBoardId);

  document.querySelectorAll("[data-board-id]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const id = btn.getAttribute("data-board-id");
      if (id) {
        selectBoard(id);
      }
    });
  });

  byId("btn-release-serial").addEventListener("click", () => {
    void callHubSerialEndpoint("release");
  });

  byId("btn-reclaim-serial").addEventListener("click", () => {
    void callHubSerialEndpoint("reclaim");
  });

  const toggleTokenBtn = byId("btn-toggle-token");
  const tokenInput = byId("hub-token");
  toggleTokenBtn.addEventListener("click", () => {
    const isPassword = tokenInput.type === "password";
    tokenInput.type = isPassword ? "text" : "password";
    toggleTokenBtn.textContent = isPassword ? "Hide" : "Show";
  });
}

document.addEventListener("DOMContentLoaded", init);
