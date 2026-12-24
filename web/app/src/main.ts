import "./styles.css";

import {
  bootstrapCredentialsFromSession,
  clearStoredToken,
  DEFAULT_RELEASE_TTL_SECS,
  HubApiClient,
  HubApiError,
  normalizeHubBaseUrl,
  persistCredentials,
} from "./api.ts";
import { cloneScene, DeckEditorView, scenesEqual } from "./editor.ts";
import { createDefaultSceneDocument, tickPreviewClocks } from "./scenePreview.ts";
import {
  MAX_MESSAGE_LEN,
  type AssetMetadata,
  type Capability,
  type CapabilityState,
  type DeviceSummary,
  type HealthResponse,
  type HubPairingInfo,
  type MeasurementSource,
  type PowerTelemetry,
  type SceneDocument,
  type TargetSummary,
  type UploadAssetRequest,
} from "./types.ts";

type ConnectionState = "idle" | "connecting" | "connected" | "error";

interface NoticeBanner {
  readonly variant: "info" | "ok" | "error";
  readonly text: string;
  readonly fromPoll?: boolean;
}

interface AppState {
  baseUrl: string;
  token: string;
  autoPoll: boolean;
  connectionState: ConnectionState;
  connectionDetail: string;
  lastSyncedAt: Date | null;
  health: HealthResponse | null;
  devices: readonly DeviceSummary[];
  targets: readonly TargetSummary[];
  activeTarget: string | null;
  pairing: HubPairingInfo | null;
  pairingFetched: boolean;
  assets: AssetMetadata[];
  savedScene: SceneDocument;
  draftScene: SceneDocument;
  sceneLoadedFromHub: boolean;
  activeTabId: string;
  selectedWidgetId: string | null;
  pushBusy: boolean;
  uploadBusy: boolean;
  toastBusy: boolean;
  editorError: string | null;
  notice: NoticeBanner | null;
  busyDevices: Set<string>;
  busyTargetId: string | null;
  resyncDeviceId: string;
}

const POLL_INTERVAL_MS = 5000;
const MIN_TOAST_DURATION_MS = 250;
const MAX_TOAST_DURATION_MS = 10000;
const utf8Encoder = new TextEncoder();

function utf8ByteLength(text: string): number {
  return utf8Encoder.encode(text).length;
}

function hasControlChars(text: string): boolean {
  for (let i = 0; i < text.length; i++) {
    const code = text.charCodeAt(i);
    if (code <= 0x1f || (code >= 0x7f && code <= 0x9f)) {
      return true;
    }
  }
  return false;
}

function assetsEqual(a: readonly AssetMetadata[], b: readonly AssetMetadata[]): boolean {
  if (a.length !== b.length) {
    return false;
  }
  for (let i = 0; i < a.length; i++) {
    const x = a[i];
    const y = b[i];
    if (
      !x ||
      !y ||
      x.hash16 !== y.hash16 ||
      x.byte_len !== y.byte_len ||
      x.width !== y.width ||
      x.height !== y.height ||
      x.format !== y.format
    ) {
      return false;
    }
  }
  return true;
}

const CAPABILITY_ORDER: readonly Capability[] = [
  "health_telemetry",
  "media_control",
  "volume_control",
  "window_metadata",
  "approved_app_launch",
  "named_hotkeys",
  "arbitrary_keyboard",
  "arbitrary_text",
  "arbitrary_process",
  "shell_execution",
];

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  className?: string,
  text?: string
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) {
    node.className = className;
  }
  if (text !== undefined) {
    node.textContent = text;
  }
  return node;
}

function formatKiB(bytes: number): string {
  return `${(bytes / 1024).toFixed(1)} KiB`;
}

function formatMem(bytes: number): string {
  if (bytes >= 1024 * 1024) {
    return `${(bytes / (1024 * 1024)).toFixed(2)} MiB`;
  }
  return formatKiB(bytes);
}

function formatUptime(ms: number): string {
  const totalSecs = Math.floor(ms / 1000);
  const hours = Math.floor(totalSecs / 3600);
  const mins = Math.floor((totalSecs % 3600) / 60);
  const secs = totalSecs % 60;
  if (hours > 0) {
    return `${hours}h ${mins}m ${secs}s`;
  }
  if (mins > 0) {
    return `${mins}m ${secs}s`;
  }
  return `${secs}s`;
}

function formatLatencyMs(us: number): string {
  return (us / 1000).toFixed(2);
}

function formatMeasurementSource(src: MeasurementSource): string {
  switch (src) {
    case "None":
      return "None";
    case "AdcDivider":
      return "ADC Divider";
    case "FuelGaugeI2c":
      return "I²C Fuel Gauge";
  }
}

function formatCapabilityLabel(cap: Capability): string {
  return cap.replace(/_/g, " ");
}

function formatCapabilityState(state: CapabilityState): string {
  return state.replace(/_/g, " ");
}

function formatErrorMessage(err: unknown): string {
  if (err instanceof HubApiError) {
    return err.status > 0 ? `[${err.status} ${err.code}] ${err.message}` : err.message;
  }
  if (err instanceof Error) {
    return err.message;
  }
  return String(err);
}

async function copyTextToClipboard(text: string): Promise<boolean> {
  if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      return false;
    }
  }
  return false;
}

class HubConsoleApp {
  private readonly state: AppState;
  private readonly api: HubApiClient;
  private pollTimer: number | null = null;
  private clockTimer: number | null = null;
  private refreshInFlight = false;

  // Persistent DOM mounts (keeps form inputs focused across polls & updates)
  private readonly connBadge: HTMLSpanElement;
  private readonly connBadgeText: HTMLSpanElement;
  private readonly lastSyncEl: HTMLSpanElement;
  private readonly urlInput: HTMLInputElement;
  private readonly tokenInput: HTMLInputElement;
  private readonly noticeMount: HTMLDivElement;
  private readonly metricsMount: HTMLElement;
  private readonly sceneMount: HTMLDivElement;
  private readonly devicesMount: HTMLDivElement;
  private readonly targetsMount: HTMLDivElement;
  private readonly pairingMount: HTMLDivElement;

  // Persistent Toast controls (never torn down on 5s poll)
  private readonly toastMsgInput: HTMLInputElement;
  private readonly toastDurInput: HTMLInputElement;
  private readonly toastDeviceSelect: HTMLSelectElement;
  private readonly toastSendBtn: HTMLButtonElement;
  private readonly toastStatusEl: HTMLDivElement;

  // Interactive Scene Editor view
  private readonly editorView: DeckEditorView;

  constructor(root: HTMLElement) {
    const initialCreds = bootstrapCredentialsFromSession();
    const fallbackScene = createDefaultSceneDocument();

    this.state = {
      baseUrl: initialCreds.baseUrl,
      token: initialCreds.token,
      autoPoll: true,
      connectionState: initialCreds.token ? "connecting" : "idle",
      connectionDetail: initialCreds.token ? "Connecting…" : "Auth Required",
      lastSyncedAt: null,
      health: null,
      devices: [],
      targets: [],
      activeTarget: null,
      pairing: null,
      pairingFetched: false,
      assets: [],
      savedScene: cloneScene(fallbackScene),
      draftScene: cloneScene(fallbackScene),
      sceneLoadedFromHub: false,
      activeTabId: fallbackScene.active_tab,
      selectedWidgetId: fallbackScene.tabs[0]?.widgets[0]?.id ?? null,
      pushBusy: false,
      uploadBusy: false,
      toastBusy: false,
      editorError: null,
      notice: initialCreds.token
        ? null
        : {
            variant: "info",
            text: "Enter your cyd-hub Bearer token (or launch from tray with #token=...) to connect to the loopback Control API.",
          },
      busyDevices: new Set<string>(),
      busyTargetId: null,
      resyncDeviceId: "",
    };

    this.api = new HubApiClient(this.state.baseUrl, this.state.token);

    const shell = el("div", "app-shell");

    // --- 1. Auth Connection Bar ---
    const authBar = el("header", "auth-bar");
    const authTop = el("div", "auth-bar-top");

    const brand = el("div", "brand");
    const mark = el("div", "brand-mark", "CYD");
    mark.setAttribute("aria-hidden", "true");
    const brandText = el("div");
    brandText.append(
      el("h1", undefined, "cyd-deck Editor & Hub Console"),
      el("p", undefined, "Live Scene Editor · Asset Transcoder · Multi-Computer Deck Telemetry")
    );
    brand.append(mark, brandText);

    const statusCluster = el("div", "status-cluster");
    this.lastSyncEl = el("span", "tag", "Not synced");
    this.connBadge = el("span", "conn-badge");
    const dot = el("span", "conn-dot");
    dot.setAttribute("aria-hidden", "true");
    this.connBadgeText = el("span", undefined, this.state.connectionDetail);
    this.connBadge.append(dot, this.connBadgeText);
    statusCluster.append(this.lastSyncEl, this.connBadge);

    authTop.append(brand, statusCluster);

    const authForm = el("form", "auth-controls");
    authForm.addEventListener("submit", (evt) => {
      evt.preventDefault();
      this.applyCredentialsAndRefresh();
    });

    // Hub URL field
    const urlField = el("div", "field");
    const urlLabel = el("label", undefined, "Hub Loopback URL");
    urlLabel.htmlFor = "hub-url-input";
    this.urlInput = el("input");
    this.urlInput.id = "hub-url-input";
    this.urlInput.type = "url";
    this.urlInput.value = this.state.baseUrl;
    this.urlInput.placeholder = "http://127.0.0.1:4170";
    this.urlInput.autocomplete = "off";
    this.urlInput.spellcheck = false;
    urlField.append(urlLabel, this.urlInput);

    // Bearer Token field
    const tokenField = el("div", "field");
    const tokenLabel = el("label", undefined, "Bearer Token");
    tokenLabel.htmlFor = "hub-token-input";
    const tokenRow = el("div", "input-row");
    this.tokenInput = el("input");
    this.tokenInput.id = "hub-token-input";
    this.tokenInput.type = "password";
    this.tokenInput.value = this.state.token;
    this.tokenInput.placeholder = "Paste cyd-hub API Bearer token";
    this.tokenInput.autocomplete = "off";
    this.tokenInput.spellcheck = false;

    const toggleVisBtn = el("button", "btn btn-ghost", "Show");
    toggleVisBtn.type = "button";
    toggleVisBtn.addEventListener("click", () => {
      const hidden = this.tokenInput.type === "password";
      this.tokenInput.type = hidden ? "text" : "password";
      toggleVisBtn.textContent = hidden ? "Hide" : "Show";
    });

    const clearTokenBtn = el("button", "btn btn-ghost", "Clear");
    clearTokenBtn.type = "button";
    clearTokenBtn.title = "Clear Bearer token from session storage";
    clearTokenBtn.addEventListener("click", () => {
      this.tokenInput.value = "";
      this.state.token = "";
      clearStoredToken(this.state.baseUrl);
      this.api.setCredentials(this.state.baseUrl, "");
      this.state.connectionState = "idle";
      this.state.connectionDetail = "Auth Required";
      this.state.health = null;
      this.state.devices = [];
      this.state.targets = [];
      this.state.activeTarget = null;
      this.state.pairing = null;
      this.state.pairingFetched = false;
      this.state.assets = [];
      this.state.sceneLoadedFromHub = false;
      this.state.notice = {
        variant: "info",
        text: "Bearer token cleared from this browser session.",
      };
      this.renderTelemetryAndStatus();
      this.renderEditorFull();
    });

    tokenRow.append(this.tokenInput, toggleVisBtn, clearTokenBtn);
    tokenField.append(tokenLabel, tokenRow);

    // Connect / Refresh / Auto-poll controls
    const authActions = el("div", "auth-actions");
    const connectBtn = el("button", "btn btn-primary", "Connect / Refresh");
    connectBtn.type = "submit";

    const autoLabel = el("label", "toggle-inline");
    const autoCheck = el("input");
    autoCheck.type = "checkbox";
    autoCheck.checked = this.state.autoPoll;
    autoCheck.addEventListener("change", () => {
      this.state.autoPoll = autoCheck.checked;
      this.syncPollTimer();
    });
    autoLabel.append(autoCheck, document.createTextNode("Auto-poll 5s"));

    authActions.append(connectBtn, autoLabel);
    authForm.append(urlField, tokenField, authActions);
    authBar.append(authTop, authForm);

    // --- 2. Notice Banner Mount ---
    this.noticeMount = el("div");

    // --- 3. Overview Metrics Strip ---
    this.metricsMount = el("section", "metrics-strip");
    this.metricsMount.setAttribute("aria-label", "Hub Overview Metrics");

    // --- 4. Interactive Deck Layout Editor Panel ---
    const scenePanel = el("section", "panel");
    const sceneHead = el("div", "panel-head");
    const sceneHeadText = el("div");
    sceneHeadText.append(
      el("h2", undefined, "Interactive Deck Layout Editor"),
      el(
        "p",
        "panel-sub",
        "Edit tabs, grid widgets, colors, LVGL icons, and Hub-side action bindings — then Push to Deck via PUT /api/v1/scene."
      )
    );
    sceneHead.appendChild(sceneHeadText);
    this.sceneMount = el("div");
    scenePanel.append(sceneHead, this.sceneMount);

    // --- 5. Two-Column Operations Grid: Devices + Toast (left) | Targets + Hub WSS Pairing (right) ---
    const dashGrid = el("div", "dashboard-grid");

    const leftCol = el("div", "col-stack");
    const rightCol = el("div", "col-stack");

    // 5a. Devices & Telemetry Panel
    const devicesPanel = el("section", "panel");
    const devicesHead = el("div", "panel-head");
    const devicesHeadText = el("div");
    devicesHeadText.append(
      el("h2", undefined, "Devices & Power Telemetry"),
      el(
        "p",
        "panel-sub",
        "Active USB/Wi-Fi transports, honest battery reporting, SRAM/PSRAM health, latency percentiles, and WebSerial COM release."
      )
    );
    const releaseAllBtn = el("button", "btn btn-warn btn-sm", "Release All COM (5m)");
    releaseAllBtn.type = "button";
    releaseAllBtn.addEventListener("click", () => void this.handleReleaseSerial("all"));
    devicesHead.append(devicesHeadText, releaseAllBtn);
    this.devicesMount = el("div", "device-list");
    devicesPanel.append(devicesHead, this.devicesMount);

    // 5b. Quick Test Toast Panel (persistent inputs!)
    const toastPanel = el("section", "panel");
    const toastHead = el("div", "panel-head");
    const toastHeadText = el("div");
    toastHeadText.append(
      el("h2", undefined, "Quick Deck Toast"),
      el(
        "p",
        "panel-sub",
        "Send a live transient notification to connected decks via POST /api/v1/toast to verify end-to-end communication."
      )
    );
    toastHead.appendChild(toastHeadText);

    const toastForm = el("form", "toast-form");
    toastForm.addEventListener("submit", (evt) => {
      evt.preventDefault();
      void this.handleSendToast();
    });

    const msgField = el("div", "field toast-msg-field");
    const msgLbl = el("label", undefined, "Toast Message");
    msgLbl.htmlFor = "toast-msg-input";
    this.toastMsgInput = el("input");
    this.toastMsgInput.id = "toast-msg-input";
    this.toastMsgInput.type = "text";
    this.toastMsgInput.maxLength = MAX_MESSAGE_LEN;
    this.toastMsgInput.value = "Hello from cyd-hub!";
    this.toastMsgInput.placeholder = "Message to show on deck screen…";
    msgField.append(msgLbl, this.toastMsgInput);

    const durField = el("div", "field toast-dur-field");
    const durLbl = el("label", undefined, "Duration (ms)");
    durLbl.htmlFor = "toast-dur-input";
    this.toastDurInput = el("input");
    this.toastDurInput.id = "toast-dur-input";
    this.toastDurInput.type = "number";
    this.toastDurInput.min = String(MIN_TOAST_DURATION_MS);
    this.toastDurInput.max = String(MAX_TOAST_DURATION_MS);
    this.toastDurInput.step = "250";
    this.toastDurInput.value = "2500";
    durField.append(durLbl, this.toastDurInput);

    const devField = el("div", "field toast-dev-field");
    const devLbl = el("label", undefined, "Recipient");
    devLbl.htmlFor = "toast-device-select";
    this.toastDeviceSelect = el("select", "inspector-select");
    this.toastDeviceSelect.id = "toast-device-select";
    const allOpt = el("option", undefined, "All connected decks");
    allOpt.value = "";
    this.toastDeviceSelect.appendChild(allOpt);
    devField.append(devLbl, this.toastDeviceSelect);

    this.toastSendBtn = el("button", "btn btn-primary", "Send Test Toast");
    this.toastSendBtn.type = "submit";

    this.toastStatusEl = el("div", "toast-status mono-val");

    toastForm.append(msgField, durField, devField, this.toastSendBtn);
    toastPanel.append(toastHead, toastForm, this.toastStatusEl);

    leftCol.append(devicesPanel, toastPanel);

    // 5c. Multi-Computer Targets Panel
    const targetsPanel = el("section", "panel");
    const targetsHead = el("div", "panel-head");
    const targetsHeadText = el("div");
    targetsHeadText.append(
      el("h2", undefined, "Multi-Computer Targets"),
      el(
        "p",
        "panel-sub",
        "Switch active_target for new interactions without disrupting in-flight holds or macros."
      )
    );
    targetsHead.appendChild(targetsHeadText);
    this.targetsMount = el("div", "target-list");
    targetsPanel.append(targetsHead, this.targetsMount);

    // 5d. Hub Wi-Fi WSS Pairing Info Panel
    const pairingPanel = el("section", "panel");
    const pairingHead = el("div", "panel-head");
    const pairingHeadText = el("div");
    pairingHeadText.append(
      el("h2", undefined, "Hub Wi-Fi Pairing (wss:// TLS Pin)"),
      el(
        "p",
        "panel-sub",
        "Public TLS listener port and ECDSA P-256 certificate fingerprint from GET /api/v1/hub/pairing."
      )
    );
    pairingHead.appendChild(pairingHeadText);
    this.pairingMount = el("div", "pairing-body");
    pairingPanel.append(pairingHead, this.pairingMount);

    rightCol.append(targetsPanel, pairingPanel);

    dashGrid.append(leftCol, rightCol);

    shell.append(authBar, this.noticeMount, this.metricsMount, scenePanel, dashGrid);
    root.replaceChildren(shell);

    // Mount Interactive Editor View
    this.editorView = new DeckEditorView(
      this.sceneMount,
      this.buildEditorProps(),
      {
        onPushScene: (scene) => this.handlePushScene(scene),
        onRevertScene: () => this.handleRevertScene(),
        onUploadAsset: (req) => this.handleUploadAsset(req),
        onResyncDevice: (deviceId) => {
          void this.handleResyncScene(deviceId);
        },
      }
    );

    this.renderTelemetryAndStatus();
    this.startClockTimer();
    this.syncPollTimer();

    if (this.state.token) {
      void this.refreshAll(false, true);
    }
  }

  private buildEditorProps() {
    const resyncBusy =
      this.state.resyncDeviceId !== "" && this.state.busyDevices.has(this.state.resyncDeviceId);
    return {
      savedScene: this.state.savedScene,
      draftScene: this.state.draftScene,
      activeTabId: this.state.activeTabId,
      selectedWidgetId: this.state.selectedWidgetId,
      assets: this.state.assets,
      devices: this.state.devices,
      targets: this.state.targets,
      activeTarget: this.state.activeTarget,
      connected: this.state.connectionState === "connected",
      pushBusy: this.state.pushBusy,
      uploadBusy: this.state.uploadBusy,
      editorError: this.state.editorError,
      resyncDeviceId: this.state.resyncDeviceId,
      resyncBusy,
      onDraftMutated: () => {
        this.renderMetrics();
      },
      onSelectTab: (tabId: string) => {
        this.state.activeTabId = tabId;
        const tab = this.state.draftScene.tabs.find((t) => t.id === tabId);
        if (tab) {
          const stillExists =
            this.state.selectedWidgetId !== null &&
            tab.widgets.some((w) => w.id === this.state.selectedWidgetId);
          if (!stillExists) {
            this.state.selectedWidgetId = tab.widgets[0]?.id ?? null;
          }
        }
        this.renderEditorFull();
      },
      onSelectWidget: (widgetId: string | null) => {
        this.state.selectedWidgetId = widgetId;
        this.renderEditorFull();
      },
      onSelectedWidgetRenamed: (nextId: string) => {
        this.state.selectedWidgetId = nextId;
      },
      onSelectResyncDevice: (deviceId: string) => {
        this.state.resyncDeviceId = deviceId;
        this.syncEditorTelemetryOnly();
      },
      onSetEditorError: (msg: string | null) => {
        this.state.editorError = msg;
      },
    };
  }

  private syncEditorTelemetryOnly(): void {
    const resyncBusy =
      this.state.resyncDeviceId !== "" && this.state.busyDevices.has(this.state.resyncDeviceId);
    this.editorView.updateTelemetryOnly(
      this.state.devices,
      this.state.targets,
      this.state.activeTarget,
      this.state.connectionState === "connected",
      this.state.resyncDeviceId,
      resyncBusy
    );
  }

  private startClockTimer(): void {
    if (this.clockTimer !== null) {
      window.clearInterval(this.clockTimer);
    }
    this.clockTimer = window.setInterval(() => {
      tickPreviewClocks(this.sceneMount);
    }, 1000);
  }

  private syncPollTimer(): void {
    if (this.pollTimer !== null) {
      window.clearInterval(this.pollTimer);
      this.pollTimer = null;
    }
    if (this.state.autoPoll) {
      this.pollTimer = window.setInterval(() => {
        if (this.state.token && !document.hidden) {
          void this.refreshAll(true, false);
        }
      }, POLL_INTERVAL_MS);
    }
  }

  private applyCredentialsAndRefresh(): void {
    try {
      const normalizedUrl = normalizeHubBaseUrl(this.urlInput.value);
      const token = this.tokenInput.value.trim();
      this.urlInput.value = normalizedUrl;
      this.state.baseUrl = normalizedUrl;
      this.state.token = token;
      this.state.pairingFetched = false;
      this.api.setCredentials(normalizedUrl, token);
      persistCredentials({ baseUrl: normalizedUrl, token });

      if (!token) {
        this.state.connectionState = "idle";
        this.state.connectionDetail = "Auth Required";
        this.state.notice = {
          variant: "error",
          text: "Bearer token is required for all Hub Control API endpoints.",
        };
        this.renderTelemetryAndStatus();
        this.renderEditorFull();
        return;
      }

      void this.refreshAll(false, true);
    } catch (err) {
      this.state.connectionState = "error";
      this.state.connectionDetail = "Invalid URL";
      this.state.notice = {
        variant: "error",
        text: formatErrorMessage(err),
      };
      this.renderTelemetryAndStatus();
    }
  }

  private async refreshAll(silent = false, forceFetchSceneAndMeta = false): Promise<void> {
    if (this.refreshInFlight || !this.api.hasToken()) {
      return;
    }
    this.refreshInFlight = true;

    if (!silent) {
      this.state.connectionState = "connecting";
      this.state.connectionDetail = "Syncing…";
      this.renderStatusBar();
    }

    let needsEditorFullRender = false;
    const wasConnected = this.state.connectionState === "connected";

    try {
      const [health, devicesResp, targetsResp] = await Promise.all([
        this.api.getHealth(),
        this.api.listDevices(),
        this.api.listTargets(),
      ]);

      this.state.health = health;
      this.state.devices = devicesResp.devices;
      this.state.targets = targetsResp.targets;
      this.state.activeTarget = targetsResp.active_target ?? health.active_target;
      this.state.lastSyncedAt = new Date();
      this.state.connectionState = "connected";
      this.state.connectionDetail = `Connected · ${health.hub_id}`;

      if (!wasConnected) {
        needsEditorFullRender = true;
      }

      const firstConnected = devicesResp.devices.find((d) => d.connected);
      if (firstConnected) {
        if (
          !this.state.resyncDeviceId ||
          !devicesResp.devices.some((d) => d.device_id === this.state.resyncDeviceId && d.connected)
        ) {
          this.state.resyncDeviceId = firstConnected.device_id;
        }
      }

      // Fetch live scene on initial connect, forced refresh, or when Hub revision changed & no local unsaved edits.
      const isDirty = !scenesEqual(this.state.draftScene, this.state.savedScene);
      const shouldFetchScene =
        !this.state.sceneLoadedFromHub ||
        forceFetchSceneAndMeta ||
        (!isDirty && health.scene_revision !== this.state.savedScene.revision);

      const shouldFetchAssets = !this.state.sceneLoadedFromHub || forceFetchSceneAndMeta;
      const shouldFetchPairing = !this.state.pairingFetched || forceFetchSceneAndMeta;

      if (shouldFetchScene || shouldFetchAssets || shouldFetchPairing) {
        const [sceneRes, assetsRes, pairingRes] = await Promise.all([
          shouldFetchScene ? this.api.getScene() : Promise.resolve(null),
          shouldFetchAssets ? this.api.listAssets().catch(() => null) : Promise.resolve(null),
          shouldFetchPairing ? this.api.getHubPairing().catch(() => null) : Promise.resolve(null),
        ]);

        if (sceneRes) {
          const prevDirty = !scenesEqual(this.state.draftScene, this.state.savedScene);
          this.state.savedScene = cloneScene(sceneRes);
          if (!this.state.sceneLoadedFromHub || !prevDirty) {
            this.state.draftScene = cloneScene(sceneRes);
            this.syncValidSelection();
            needsEditorFullRender = true;
          }
          this.state.sceneLoadedFromHub = true;
        }

        if (assetsRes !== null && !assetsEqual(this.state.assets, assetsRes)) {
          this.state.assets = assetsRes;
          needsEditorFullRender = true;
        }

        if (shouldFetchPairing) {
          this.state.pairingFetched = true;
          if (pairingRes !== null) {
            this.state.pairing = pairingRes;
          }
        }
      }

      if (this.state.notice?.variant === "error" && (!silent || this.state.notice.fromPoll)) {
        this.state.notice = null;
      }
    } catch (err) {
      this.state.connectionState = "error";
      this.state.connectionDetail =
        err instanceof HubApiError && err.status === 401 ? "Unauthorized (401)" : "Offline";
      this.state.notice = {
        variant: "error",
        text: formatErrorMessage(err),
        fromPoll: silent,
      };
      if (wasConnected) {
        needsEditorFullRender = true;
      }
    } finally {
      this.refreshInFlight = false;
      this.renderTelemetryAndStatus();
      if (needsEditorFullRender) {
        this.renderEditorFull();
      } else {
        this.syncEditorTelemetryOnly();
      }
    }
  }

  private syncValidSelection(): void {
    const tabs = this.state.draftScene.tabs;
    let activeTab = tabs.find((t) => t.id === this.state.activeTabId);
    if (!activeTab) {
      activeTab = tabs.find((t) => t.id === this.state.draftScene.active_tab) ?? tabs[0];
    }
    if (activeTab) {
      this.state.activeTabId = activeTab.id;
      const widgetExists =
        this.state.selectedWidgetId !== null &&
        activeTab.widgets.some((w) => w.id === this.state.selectedWidgetId);
      if (!widgetExists) {
        this.state.selectedWidgetId = activeTab.widgets[0]?.id ?? null;
      }
    } else {
      this.state.selectedWidgetId = null;
    }
  }

  private async handlePushScene(scene: SceneDocument): Promise<void> {
    const pushedScene = cloneScene(scene);
    this.state.pushBusy = true;
    this.state.editorError = null;
    this.editorView.syncPushState(this.state.savedScene, true, null);
    let shouldRebuildEditor = false;
    try {
      const updated = await this.api.putScene(pushedScene);
      this.state.savedScene = cloneScene(updated);
      this.state.sceneLoadedFromHub = true;

      if (scenesEqual(this.state.draftScene, pushedScene)) {
        this.state.draftScene = cloneScene(updated);
        this.syncValidSelection();
        shouldRebuildEditor = true;
        this.state.notice = {
          variant: "ok",
          text: `Scene "${updated.name}" pushed to Hub (rev ${updated.revision}) and broadcast to connected decks.`,
        };
      } else {
        // User edited draftScene while PUT was in flight: preserve newer edits and sync revision.
        this.state.draftScene.revision = updated.revision;
        this.state.notice = {
          variant: "ok",
          text: `Scene pushed to Hub (rev ${updated.revision}). Your newer local edits were preserved — click "Push to Deck" again when ready.`,
        };
      }
      await this.refreshAll(true, false);
    } catch (err) {
      const msg = formatErrorMessage(err);
      this.state.editorError = msg;
      this.state.notice = {
        variant: "error",
        text: `Push scene failed: ${msg}`,
      };
    } finally {
      this.state.pushBusy = false;
      this.renderTelemetryAndStatus();
      if (shouldRebuildEditor) {
        this.renderEditorFull();
      } else {
        this.editorView.syncPushState(
          this.state.savedScene,
          false,
          this.state.editorError
        );
      }
    }
  }

  private handleRevertScene(): void {
    this.state.draftScene = cloneScene(this.state.savedScene);
    this.state.editorError = null;
    this.syncValidSelection();
    this.state.notice = {
      variant: "info",
      text: `Reverted local edits to Hub scene revision ${this.state.savedScene.revision}.`,
    };
    this.renderTelemetryAndStatus();
    this.renderEditorFull();
  }

  private async handleUploadAsset(req: UploadAssetRequest): Promise<AssetMetadata> {
    this.state.uploadBusy = true;
    this.state.editorError = null;
    this.renderEditorFull();
    try {
      const meta = await this.api.uploadAsset(req);
      const updatedList = await this.api.listAssets().catch(() => {
        const filtered = this.state.assets.filter((a) => a.hash16 !== meta.hash16);
        return [meta, ...filtered];
      });
      this.state.assets = updatedList;
      this.state.notice = {
        variant: "ok",
        text: `Icon transcoded (${meta.width}×${meta.height} ${meta.format}, ${formatKiB(meta.byte_len)}, hash ${meta.hash16.slice(0, 12)}…). Click "Push to Deck" to apply.`,
      };
      return meta;
    } catch (err) {
      const msg = formatErrorMessage(err);
      this.state.editorError = `Icon upload failed: ${msg}`;
      this.state.notice = {
        variant: "error",
        text: `Icon upload failed: ${msg}`,
      };
      throw err;
    } finally {
      this.state.uploadBusy = false;
      this.renderTelemetryAndStatus();
      this.renderEditorFull();
    }
  }

  private async handleSendToast(): Promise<void> {
    const message = this.toastMsgInput.value.trim();
    if (!message) {
      this.toastStatusEl.textContent = "Enter a toast message first.";
      this.toastStatusEl.className = "toast-status mono-val warn-text";
      return;
    }
    if (utf8ByteLength(message) > MAX_MESSAGE_LEN) {
      this.toastStatusEl.textContent = `Toast message exceeds ${MAX_MESSAGE_LEN} UTF-8 bytes (${utf8ByteLength(message)} bytes).`;
      this.toastStatusEl.className = "toast-status mono-val danger-text";
      return;
    }
    if (hasControlChars(message)) {
      this.toastStatusEl.textContent = "Toast message cannot contain control characters.";
      this.toastStatusEl.className = "toast-status mono-val danger-text";
      return;
    }
    const rawDur = this.toastDurInput.value.trim();
    const parsedDur = Number.parseInt(rawDur, 10);
    if (
      !/^\d+$/.test(rawDur) ||
      !Number.isInteger(parsedDur) ||
      parsedDur < MIN_TOAST_DURATION_MS ||
      parsedDur > MAX_TOAST_DURATION_MS
    ) {
      this.toastStatusEl.textContent = `Duration must be between ${MIN_TOAST_DURATION_MS} and ${MAX_TOAST_DURATION_MS} ms.`;
      this.toastStatusEl.className = "toast-status mono-val danger-text";
      return;
    }
    const durationMs = parsedDur;
    const deviceId = this.toastDeviceSelect.value || null;

    this.state.toastBusy = true;
    this.syncToastControls();
    try {
      const res = await this.api.sendToast(message, durationMs, deviceId);
      if (res.delivered_devices > 0) {
        this.toastStatusEl.textContent = `Delivered to ${res.delivered_devices} deck(s) (${durationMs} ms).`;
        this.toastStatusEl.className = "toast-status mono-val ok-text";
      } else {
        this.toastStatusEl.textContent = "No connected decks received the toast (0 delivered).";
        this.toastStatusEl.className = "toast-status mono-val warn-text";
      }
    } catch (err) {
      this.toastStatusEl.textContent = `Toast failed: ${formatErrorMessage(err)}`;
      this.toastStatusEl.className = "toast-status mono-val danger-text";
    } finally {
      this.state.toastBusy = false;
      this.syncToastControls();
    }
  }

  private async handleReleaseSerial(deviceId: string): Promise<void> {
    this.state.busyDevices.add(deviceId);
    this.renderTelemetryAndStatus();
    try {
      const res = await this.api.releaseSerial(deviceId, DEFAULT_RELEASE_TTL_SECS);
      this.state.notice = {
        variant: res.all_handles_closed ? "ok" : "info",
        text: `COM released for "${res.device_id}" (TTL ${res.ttl_secs}s · closed ${res.closed_sessions} session(s) · all_handles_closed=${String(res.all_handles_closed)}). Ready for WebSerial flashing.`,
      };
      await this.refreshAll(true, false);
    } catch (err) {
      this.state.notice = {
        variant: "error",
        text: `Release COM failed: ${formatErrorMessage(err)}`,
      };
    } finally {
      this.state.busyDevices.delete(deviceId);
      this.renderTelemetryAndStatus();
    }
  }

  private async handleReclaimSerial(deviceId: string): Promise<void> {
    this.state.busyDevices.add(deviceId);
    this.renderTelemetryAndStatus();
    try {
      const res = await this.api.reclaimSerial(deviceId);
      this.state.notice = {
        variant: "ok",
        text: `COM reclaimed for "${res.device_id}" (had_lease=${String(res.had_lease)}). Hub USB scanner will reconnect automatically.`,
      };
      await this.refreshAll(true, false);
    } catch (err) {
      this.state.notice = {
        variant: "error",
        text: `Reclaim COM failed: ${formatErrorMessage(err)}`,
      };
    } finally {
      this.state.busyDevices.delete(deviceId);
      this.renderTelemetryAndStatus();
    }
  }

  private async handleResyncScene(deviceId: string): Promise<void> {
    this.state.busyDevices.add(deviceId);
    this.renderTelemetryAndStatus();
    this.syncEditorTelemetryOnly();
    try {
      const res = await this.api.resyncScene(deviceId);
      this.state.notice = {
        variant: "ok",
        text: `Scene revision ${res.scene_revision} resync queued for "${res.device_id}".`,
      };
      await this.refreshAll(true, false);
    } catch (err) {
      this.state.notice = {
        variant: "error",
        text: `Scene resync failed: ${formatErrorMessage(err)}`,
      };
    } finally {
      this.state.busyDevices.delete(deviceId);
      this.renderTelemetryAndStatus();
      this.syncEditorTelemetryOnly();
    }
  }

  private async handleSwitchTarget(targetId: string): Promise<void> {
    this.state.busyTargetId = targetId;
    this.renderTelemetryAndStatus();
    try {
      const res = await this.api.setActiveTarget(targetId);
      this.state.activeTarget = res.active_target;
      this.state.notice = {
        variant: "ok",
        text: `Active target switched to "${res.active_target}" (applies to new interactions only).`,
      };
      await this.refreshAll(true, false);
    } catch (err) {
      this.state.notice = {
        variant: "error",
        text: `Switch target failed: ${formatErrorMessage(err)}`,
      };
    } finally {
      this.state.busyTargetId = null;
      this.renderTelemetryAndStatus();
    }
  }

  private renderEditorFull(): void {
    this.editorView.update(this.buildEditorProps());
  }

  private renderTelemetryAndStatus(): void {
    this.renderStatusBar();
    this.renderNotice();
    this.renderMetrics();
    this.renderDevices();
    this.syncToastControls();
    this.renderTargets();
    this.renderPairing();
  }

  private renderStatusBar(): void {
    this.connBadge.classList.remove("connected", "connecting", "error");
    if (this.state.connectionState !== "idle") {
      this.connBadge.classList.add(this.state.connectionState);
    }
    this.connBadgeText.textContent = this.state.connectionDetail;

    if (this.state.lastSyncedAt) {
      this.lastSyncEl.textContent = `Synced ${this.state.lastSyncedAt.toLocaleTimeString()}`;
    } else {
      this.lastSyncEl.textContent = "Not synced";
    }
  }

  private renderNotice(): void {
    this.noticeMount.replaceChildren();
    if (!this.state.notice) {
      return;
    }
    const bar = el("div", `notice-banner ${this.state.notice.variant}`);
    bar.setAttribute("role", "status");
    const msg = el("span", undefined, this.state.notice.text);
    const dismiss = el("button", "btn btn-ghost btn-sm", "Dismiss");
    dismiss.type = "button";
    dismiss.addEventListener("click", () => {
      this.state.notice = null;
      this.renderNotice();
    });
    bar.append(msg, dismiss);
    this.noticeMount.appendChild(bar);
  }

  private renderMetrics(): void {
    this.metricsMount.replaceChildren();
    const h = this.state.health;
    const dirty = !scenesEqual(this.state.draftScene, this.state.savedScene);

    const revText = h
      ? dirty
        ? `rev ${h.scene_revision} (edited)`
        : `rev ${h.scene_revision}`
      : "—";

    const items: ReadonlyArray<readonly [string, string]> = [
      ["Hub Identity", h ? h.hub_id : "—"],
      ["Active Devices", h ? `${h.active_devices} / ${this.state.devices.length}` : "—"],
      ["Targets", h ? String(h.target_count) : "—"],
      ["Active Target", this.state.activeTarget ?? "None"],
      ["Scene Revision", revText],
    ];

    items.forEach(([label, value]) => {
      const card = el("div", "metric-card");
      card.append(el("span", "metric-label", label), el("span", "metric-value", value));
      this.metricsMount.appendChild(card);
    });
  }

  private syncToastControls(): void {
    const connected = this.state.connectionState === "connected";
    this.toastSendBtn.disabled = !connected || this.state.toastBusy;
    this.toastSendBtn.textContent = this.state.toastBusy ? "Sending…" : "Send Test Toast";

    // Update recipient options only when the device list changes to avoid disturbing selection
    const prevValue = this.toastDeviceSelect.value;
    const connectedDevs = this.state.devices.filter((d) => d.connected);
    const expectedIds = ["", ...connectedDevs.map((d) => d.device_id)];
    const currentIds = Array.from(this.toastDeviceSelect.options).map((o) => o.value);

    const optionsChanged =
      expectedIds.length !== currentIds.length ||
      expectedIds.some((id, idx) => currentIds[idx] !== id);

    if (optionsChanged) {
      this.toastDeviceSelect.replaceChildren();
      const allOpt = el(
        "option",
        undefined,
        `All connected decks (${connectedDevs.length})`
      );
      allOpt.value = "";
      this.toastDeviceSelect.appendChild(allOpt);
      connectedDevs.forEach((dev) => {
        const opt = el("option", undefined, `${dev.name} (${dev.device_id})`);
        opt.value = dev.device_id;
        this.toastDeviceSelect.appendChild(opt);
      });
      this.toastDeviceSelect.value = expectedIds.includes(prevValue) ? prevValue : "";
    }
  }

  private renderPowerBox(power: PowerTelemetry | null): HTMLElement {
    const box = el("div", "sub-box");
    const head = el("div", "sub-box-title");
    head.append(
      el("span", undefined, "Power Telemetry"),
      el(
        "span",
        "mono-val",
        power ? `Measurement: ${formatMeasurementSource(power.measurement_source)}` : "No telemetry"
      )
    );
    box.appendChild(head);

    if (!power) {
      box.appendChild(el("span", "panel-sub", "Waiting for device Telemetry frame…"));
      return box;
    }

    // Honest PowerTelemetry rule (§3.4): ONLY show battery % when state_of_charge is non-null.
    if (power.state_of_charge !== null) {
      const soc = Math.max(0, Math.min(100, power.state_of_charge));
      const wrap = el("div", "soc-bar-wrap");
      const bar = el("div", "soc-bar");
      const fill = el("div", "soc-fill");
      fill.style.width = `${soc}%`;
      bar.appendChild(fill);
      wrap.appendChild(bar);
      box.appendChild(wrap);
    }

    const dl = el("dl", "kv-list");
    const addKv = (k: string, v: string, cls?: string): void => {
      dl.append(el("dt", undefined, k), el("dd", cls, v));
    };

    if (power.state_of_charge !== null) {
      addKv("Charge", `${power.state_of_charge}%`);
    }

    addKv("USB Bus", power.usb_bus_active ? "USB Host Active" : "USB Bus Idle");
    addKv("Measurement", formatMeasurementSource(power.measurement_source));

    if (power.battery_present !== null) {
      addKv("Battery Present", power.battery_present ? "Yes" : "No");
    }
    if (power.external_power !== null) {
      addKv("External Power", power.external_power ? "Yes" : "No");
    }
    if (power.charging !== null) {
      addKv("Charging", power.charging ? "Charging" : "Not Charging");
    }
    if (power.voltage_mv !== null) {
      addKv("Voltage", `${(power.voltage_mv / 1000).toFixed(2)} V (${power.voltage_mv} mV)`);
    }
    if (power.current_ma !== null) {
      addKv("Current", `${power.current_ma} mA`);
    }
    addKv("Sample Age", `${power.sample_age_ms} ms`);

    box.appendChild(dl);
    return box;
  }

  private renderDiagnosticsBox(device: DeviceSummary): HTMLElement {
    const box = el("div", "sub-box");
    const t = device.latest_telemetry;
    const head = el("div", "sub-box-title");
    head.append(
      el("span", undefined, "SRAM / PSRAM / Latency"),
      el("span", "mono-val", t ? `Display: ${t.display_state}` : "Idle")
    );
    box.appendChild(head);

    const dl = el("dl", "kv-list");
    const addKv = (k: string, v: string, cls?: string): void => {
      dl.append(el("dt", undefined, k), el("dd", cls, v));
    };

    if (t) {
      addKv(
        "Free SRAM / DMA",
        `${formatKiB(t.free_internal_sram_bytes)} / ${formatKiB(t.largest_dma_block_bytes)}`
      );
      addKv("Free PSRAM", formatMem(t.free_psram_bytes));
      addKv(
        "RGB Underruns",
        String(t.rgb_underrun_count),
        t.rgb_underrun_count > 0 ? "danger-text" : undefined
      );
      if (t.wifi_rssi_dbm !== null) {
        addKv("Wi-Fi RSSI", `${t.wifi_rssi_dbm} dBm`);
      }
      addKv("Uptime", formatUptime(t.uptime_ms));
    } else {
      addKv("Device Memory", "Awaiting telemetry");
    }

    if (device.latency.sample_count > 0) {
      addKv(
        "p50 / p95 / p99",
        `${formatLatencyMs(device.latency.p50_us)} / ${formatLatencyMs(device.latency.p95_us)} / ${formatLatencyMs(device.latency.p99_us)} ms (n=${device.latency.sample_count})`
      );
    } else {
      addKv("p50 / p95 / p99", "— (no events yet)");
    }

    const totalErrs = device.framing_errors + device.protocol_errors;
    addKv(
      "Frame / Proto Errs",
      `${device.framing_errors} / ${device.protocol_errors}`,
      totalErrs > 0 ? "warn-text" : undefined
    );
    addKv("Events (Deduped)", `${device.events_processed} (${device.events_deduplicated})`);

    box.appendChild(dl);
    return box;
  }

  private renderDevices(): void {
    this.devicesMount.replaceChildren();

    if (this.state.devices.length === 0) {
      const empty = el("div", "empty-state");
      empty.append(
        el(
          "strong",
          undefined,
          this.state.connectionState === "connected"
            ? "No Paired Decks Reported Yet"
            : "Connect to cyd-hub to Inspect Devices"
        ),
        el(
          "span",
          undefined,
          this.state.connectionState === "connected"
            ? "Plug your Waveshare ESP32-S3-Touch-LCD-5B via USB-C or pair over Wi-Fi WSS. Use the standalone Web Flasher for first-time firmware installs."
            : "Authenticate with your Hub loopback URL and Bearer token above."
        )
      );
      this.devicesMount.appendChild(empty);
      return;
    }

    this.state.devices.forEach((device) => {
      const card = el("article", "device-card");
      const busy = this.state.busyDevices.has(device.device_id);

      const head = el("div", "device-head");
      const titleRow = el("div", "device-title-row");
      titleRow.appendChild(el("span", "device-name", device.name));
      titleRow.appendChild(el("span", "tag", device.device_id));

      if (device.connected) {
        titleRow.appendChild(el("span", "tag ok", "Connected"));
      } else {
        titleRow.appendChild(el("span", "tag", "Offline"));
      }

      if (device.transport === "Usb") {
        titleRow.appendChild(
          el("span", "tag usb", device.port_name ? `USB · ${device.port_name}` : "USB")
        );
      } else if (device.transport === "Wifi") {
        const rssi = device.latest_telemetry?.wifi_rssi_dbm;
        titleRow.appendChild(
          el("span", "tag wifi", rssi !== null && rssi !== undefined ? `Wi-Fi · ${rssi} dBm` : "Wi-Fi")
        );
      }

      if (device.serial_released) {
        titleRow.appendChild(el("span", "tag warn", "COM Released for Flash"));
      }

      head.appendChild(titleRow);

      const subMeta = el("div", "device-submeta");
      const resText =
        device.screen_w !== null && device.screen_h !== null
          ? `${device.screen_w}×${device.screen_h}`
          : "Resolution unknown";
      subMeta.append(
        el("span", undefined, `FW: ${device.fw_version ?? "—"}`),
        el("span", undefined, `Display: ${resText}`),
        el("span", undefined, `Session: ${device.session_id !== null ? `#${device.session_id}` : "—"}`),
        el(
          "span",
          undefined,
          `Applied Scene: ${device.applied_scene_rev !== null ? `rev ${device.applied_scene_rev}` : "—"}`
        )
      );

      const telemetryGrid = el("div", "telemetry-grid");
      telemetryGrid.append(
        this.renderPowerBox(device.latest_telemetry?.power ?? null),
        this.renderDiagnosticsBox(device)
      );

      const actions = el("div", "device-actions");

      const releaseBtn = el("button", "btn btn-warn btn-sm", "Release COM for Flash");
      releaseBtn.type = "button";
      releaseBtn.disabled = busy;
      releaseBtn.addEventListener("click", () => void this.handleReleaseSerial(device.device_id));

      const reclaimBtn = el("button", "btn btn-success btn-sm", "Reclaim COM");
      reclaimBtn.type = "button";
      reclaimBtn.disabled = busy;
      reclaimBtn.addEventListener("click", () => void this.handleReclaimSerial(device.device_id));

      const resyncBtn = el("button", "btn btn-sm", "Resync Scene");
      resyncBtn.type = "button";
      resyncBtn.disabled = busy || !device.connected;
      resyncBtn.addEventListener("click", () => void this.handleResyncScene(device.device_id));

      actions.append(releaseBtn, reclaimBtn, resyncBtn);

      card.append(head, subMeta, telemetryGrid, actions);
      this.devicesMount.appendChild(card);
    });
  }

  private renderTargets(): void {
    this.targetsMount.replaceChildren();

    if (this.state.targets.length === 0) {
      const empty = el("div", "empty-state");
      empty.append(
        el(
          "strong",
          undefined,
          this.state.connectionState === "connected"
            ? "No Target Agents Registered"
            : "No Targets Loaded"
        ),
        el(
          "span",
          undefined,
          "Standalone mode registers a local user-session Agent automatically. Remote Windows/macOS/Linux Agents dial out over mutual-auth TLS."
        )
      );
      this.targetsMount.appendChild(empty);
      return;
    }

    this.state.targets.forEach((target: TargetSummary) => {
      const card = el("article", `target-card${target.active ? " active" : ""}`);
      const isBusy = this.state.busyTargetId === target.target_id;

      const head = el("div", "target-head");
      const idGroup = el("div", "device-title-row");
      idGroup.appendChild(el("span", "target-id", target.target_id));
      idGroup.appendChild(
        el("span", target.online ? "tag ok" : "tag danger", target.online ? "Online" : "Offline")
      );
      if (target.active) {
        idGroup.appendChild(el("span", "tag usb", "Active Target"));
      }

      const switchBtn = el(
        "button",
        target.active ? "btn btn-sm btn-ghost" : "btn btn-sm btn-primary",
        target.active ? "Active" : isBusy ? "Switching…" : "Set Active"
      );
      switchBtn.type = "button";
      switchBtn.disabled = target.active || isBusy;
      switchBtn.addEventListener("click", () => void this.handleSwitchTarget(target.target_id));

      head.append(idGroup, switchBtn);

      const meta = el(
        "div",
        "device-submeta",
        `target_session #${target.target_session} · Agent-enforced capability map`
      );

      const capGrid = el("div", "cap-grid");
      CAPABILITY_ORDER.forEach((cap) => {
        const capState = target.capabilities[cap];
        if (!capState) {
          return;
        }
        const chip = el("span", `cap-chip ${capState}`, formatCapabilityLabel(cap));
        chip.title = `${cap}: ${formatCapabilityState(capState)}`;
        capGrid.appendChild(chip);
      });

      card.append(head, meta, capGrid);
      this.targetsMount.appendChild(card);
    });
  }

  private renderPairing(): void {
    this.pairingMount.replaceChildren();
    const p = this.state.pairing;

    if (!p) {
      const empty = el("div", "empty-state");
      empty.append(
        el(
          "strong",
          undefined,
          this.state.connectionState === "connected"
            ? "Pairing Info Unavailable"
            : "Connect to Inspect Hub TLS Pin"
        ),
        el(
          "span",
          undefined,
          "Authenticate above to load the Hub's wss:// port and leaf certificate SHA-256 fingerprint for Wi-Fi deck provisioning."
        )
      );
      this.pairingMount.appendChild(empty);
      return;
    }

    const metaRow = el("div", "pairing-meta-row");
    const portBadge = el(
      "span",
      p.wss_port !== null ? "tag ok" : "tag warn",
      p.wss_port !== null ? `wss:// listening on TCP ${p.wss_port}` : "wss:// Listener Disabled"
    );
    metaRow.appendChild(portBadge);
    this.pairingMount.appendChild(metaRow);

    if (p.cert_sha256_hex) {
      const fpBox = el("div", "sub-box");
      const fpHead = el("div", "sub-box-title");
      fpHead.appendChild(el("span", undefined, "Cert SHA-256 Fingerprint"));
      const copyFpBtn = el("button", "btn btn-ghost btn-xs", "Copy SHA-256");
      copyFpBtn.type = "button";
      const fpValue = p.cert_sha256_hex;
      copyFpBtn.addEventListener("click", () => {
        void copyTextToClipboard(fpValue).then((ok) => {
          copyFpBtn.textContent = ok ? "Copied!" : "Copy failed";
          window.setTimeout(() => {
            copyFpBtn.textContent = "Copy SHA-256";
          }, 1800);
        });
      });
      fpHead.appendChild(copyFpBtn);

      const fpCode = el("code", "pairing-fingerprint", fpValue);
      fpBox.append(fpHead, fpCode);
      this.pairingMount.appendChild(fpBox);
    }

    if (p.cert_pem) {
      const details = el("details", "pairing-pem-details");
      const summary = el("summary", "pairing-pem-summary", "Show Public Hub Certificate (PEM)");
      const pemActions = el("div", "pairing-pem-actions");
      const copyPemBtn = el("button", "btn btn-ghost btn-xs", "Copy PEM");
      copyPemBtn.type = "button";
      const pemValue = p.cert_pem;
      copyPemBtn.addEventListener("click", () => {
        void copyTextToClipboard(pemValue).then((ok) => {
          copyPemBtn.textContent = ok ? "Copied!" : "Copy failed";
          window.setTimeout(() => {
            copyPemBtn.textContent = "Copy PEM";
          }, 1800);
        });
      });
      pemActions.appendChild(copyPemBtn);
      const pre = el("pre", "pairing-pem-pre", pemValue);
      details.append(summary, pemActions, pre);
      this.pairingMount.appendChild(details);
    }

    this.pairingMount.appendChild(
      el(
        "p",
        "pairing-security-note",
        "Public TLS pinning metadata only — device PSKs and Control API Bearer tokens are never exposed by /api/v1/hub/pairing."
      )
    );
  }
}

const appRoot = document.getElementById("app");
if (!appRoot) {
  throw new Error("Missing #app mount point");
}
new HubConsoleApp(appRoot);
