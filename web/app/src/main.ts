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
import { IconService } from "./iconPicker.ts";
import { createDefaultSceneDocument, tickPreviewClocks } from "./scenePreview.ts";
import {
  createBuiltinMetaWidgetTemplates,
  instantiateMetaWidgetForScene,
  MetaWidgetStudioView,
  templateFromCompositeWidget,
  type EditingDeckWidgetRef,
} from "./studio.ts";
import { closeActiveOverlay, createUiIcon, ToastManager } from "./ui.ts";
import {
  MAX_HUB_WSS_URL_LEN,
  MAX_MESSAGE_LEN,
  MAX_WIFI_PASS_LEN,
  MAX_WIFI_SSID_LEN,
  type AssetMetadata,
  type Capability,
  type CapabilityState,
  type DeviceSummary,
  type HealthResponse,
  type HubPairingInfo,
  type LiveStateSnapshot,
  type MeasurementSource,
  type MetaWidgetDeleteResponse,
  type MetaWidgetTemplate,
  type PowerTelemetry,
  type ProvisionNetRequest,
  type SceneDocument,
  type SyncMetaWidgetInstancesRequest,
  type TargetSummary,
  type UploadAssetRequest,
  type WidgetDef,
} from "./types.ts";

type ConnectionState = "idle" | "connecting" | "connected" | "error";
type AppPage = "deck_editor" | "meta_studio";

interface AppState {
  activePage: AppPage;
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
  liveState: LiveStateSnapshot | null;
  pairing: HubPairingInfo | null;
  pairingFetched: boolean;
  assets: AssetMetadata[];
  metaWidgets: MetaWidgetTemplate[];
  metaWidgetsFetched: boolean;
  studioSaveBusy: boolean;
  studioSyncBusy: boolean;
  studioDeleteBusyId: string | null;
  studioDirty: boolean;
  editingDeckWidgetRef: EditingDeckWidgetRef | null;
  savedScene: SceneDocument;
  draftScene: SceneDocument;
  sceneLoadedFromHub: boolean;
  activeTabId: string;
  selectedWidgetId: string | null;
  pushBusy: boolean;
  uploadBusy: boolean;
  toastBusy: boolean;
  provisionBusy: boolean;
  editorError: string | null;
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

function hasNulByte(text: string): boolean {
  return text.includes("\0");
}

function validateHubWssUrl(url: string): string | null {
  const bytes = utf8ByteLength(url);
  if (bytes === 0 || bytes > MAX_HUB_WSS_URL_LEN) {
    return `Hub wss:// URL must be 1..=${MAX_HUB_WSS_URL_LEN} UTF-8 bytes.`;
  }
  if (!url.startsWith("wss://")) {
    return "Hub URL must start with wss://.";
  }
  for (let i = 0; i < url.length; i++) {
    const ch = url.charAt(i);
    const code = url.charCodeAt(i);
    if (
      code <= 0x1f ||
      (code >= 0x7f && code <= 0x9f) ||
      /\s/.test(ch) ||
      ch === "#" ||
      ch === "@"
    ) {
      return "Hub wss:// URL cannot contain whitespace, #, @, or control characters.";
    }
  }
  const rest = url.slice("wss://".length);
  const authority = rest.split(/[/?]/, 1)[0] ?? "";
  if (authority.length === 0 || authority.startsWith(":")) {
    return "Hub wss:// URL must contain a valid host.";
  }
  return null;
}

function extractWssPort(url: string, fallbackPort: number | null): number {
  try {
    const parsed = new URL(url);
    if (parsed.port) {
      const port = Number.parseInt(parsed.port, 10);
      if (Number.isInteger(port) && port >= 1 && port <= 65535) {
        return port;
      }
    }
  } catch {
    // Fall back to pairing port or default 4171.
  }
  return fallbackPort ?? 4171;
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
  private readonly iconService: IconService;
  private readonly toasts: ToastManager;
  private pollTimer: number | null = null;
  private clockTimer: number | null = null;
  private refreshInFlight = false;
  private authDrawerOpen = false;
  private devicesDrawerOpen = false;
  private readonly authFormEl: HTMLFormElement;
  private readonly authToggleBtn: HTMLButtonElement;
  private readonly statusFooterBarEl: HTMLDivElement;
  private readonly statusFooterSummaryEl: HTMLDivElement;
  private readonly statusFooterToggleBtn: HTMLButtonElement;
  private readonly devicesDrawerEl: HTMLDivElement;
  private readonly pairingPanelEl: HTMLElement;

  // Persistent DOM mounts (keeps form inputs focused across polls & updates)
  private readonly connBadge: HTMLSpanElement;
  private readonly connBadgeText: HTMLSpanElement;
  private readonly lastSyncEl: HTMLSpanElement;
  private readonly urlInput: HTMLInputElement;
  private readonly tokenInput: HTMLInputElement;
  private readonly navDeckBtn: HTMLButtonElement;
  private readonly navStudioBtn: HTMLButtonElement;
  private readonly navDeckDirtyDot: HTMLSpanElement;
  private readonly navStudioDirtyDot: HTMLSpanElement;
  private readonly deckPageEl: HTMLDivElement;
  private readonly studioPageEl: HTMLDivElement;
  private readonly studioMount: HTMLDivElement;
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

  // Persistent Wi-Fi & WSS USB Provisioning controls (never torn down on 5s poll)
  private readonly provisionDeviceSelect: HTMLSelectElement;
  private readonly provisionUsbNoteEl: HTMLDivElement;
  private readonly provisionSsidInput: HTMLInputElement;
  private readonly provisionPassInput: HTMLInputElement;
  private readonly provisionPassToggleBtn: HTMLButtonElement;
  private readonly provisionWssUrlInput: HTMLInputElement;
  private readonly provisionSuggestionsEl: HTMLDivElement;
  private readonly provisionSubmitBtn: HTMLButtonElement;
  private readonly provisionStatusEl: HTMLDivElement;
  private provisionWssUrlTouched = false;
  private lastPairingRenderKey = "";
  private lastSuggestedUrlsKey = "";

  // Interactive Scene Editor & Meta-Widget Studio views
  private readonly editorView: DeckEditorView;
  private readonly studioView: MetaWidgetStudioView;

  constructor(root: HTMLElement) {
    const initialCreds = bootstrapCredentialsFromSession();
    const fallbackScene = createDefaultSceneDocument();
    const fallbackMetaWidgets = createBuiltinMetaWidgetTemplates();

    this.state = {
      activePage: "deck_editor",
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
      liveState: null,
      pairing: null,
      pairingFetched: false,
      assets: [],
      metaWidgets: fallbackMetaWidgets,
      metaWidgetsFetched: false,
      studioSaveBusy: false,
      studioSyncBusy: false,
      studioDeleteBusyId: null,
      studioDirty: false,
      editingDeckWidgetRef: null,
      savedScene: cloneScene(fallbackScene),
      draftScene: cloneScene(fallbackScene),
      sceneLoadedFromHub: false,
      activeTabId: fallbackScene.active_tab,
      selectedWidgetId: fallbackScene.tabs[0]?.widgets[0]?.id ?? null,
      pushBusy: false,
      uploadBusy: false,
      toastBusy: false,
      provisionBusy: false,
      editorError: null,
      busyDevices: new Set<string>(),
      busyTargetId: null,
      resyncDeviceId: "",
    };

    this.api = new HubApiClient(this.state.baseUrl, this.state.token);
    this.iconService = new IconService(this.api);
    this.toasts = new ToastManager();
    this.authDrawerOpen = !this.state.token;

    if (!this.state.token) {
      this.toasts.show({
        variant: "info",
        text: "Enter your cyd-hub Bearer token (or launch from tray with #token=...) to connect.",
        key: "auth_hint",
        durationMs: 7000,
      });
    }

    const shell = el("div", "app-shell");

    // --- 1. Compact Unified Header Bar (Brand + Workspace Tabs + Hub Status + Collapsible Auth) ---
    const authBar = el("header", "auth-bar");
    const authTop = el("div", "auth-bar-top");

    const brand = el("div", "brand");
    const mark = el("div", "brand-mark", "CYD");
    mark.setAttribute("aria-hidden", "true");
    const brandText = el("div");
    brandText.appendChild(el("h1", undefined, "cyd-deck Studio"));
    brand.append(mark, brandText);

    // Inline Workspace Switcher Tabs
    const navTabs = el("nav", "app-nav-tabs");
    navTabs.setAttribute("aria-label", "Primary Workspace Views");
    this.navDeckBtn = el("button", "app-nav-tab active");
    this.navDeckBtn.type = "button";
    this.navDeckDirtyDot = el("span", "nav-dirty-dot hidden");
    this.navDeckDirtyDot.title = "Unsaved Deck Editor changes";
    this.navDeckBtn.append(el("span", undefined, "Deck Editor"), this.navDeckDirtyDot);
    this.navDeckBtn.addEventListener("click", () => this.switchPage("deck_editor"));

    this.navStudioBtn = el("button", "app-nav-tab");
    this.navStudioBtn.type = "button";
    this.navStudioDirtyDot = el("span", "nav-dirty-dot hidden");
    this.navStudioDirtyDot.title = "Unsaved Meta-Widget Studio changes";
    this.navStudioBtn.append(el("span", undefined, "Meta-Widget Studio"), this.navStudioDirtyDot);
    this.navStudioBtn.addEventListener("click", () => this.switchPage("meta_studio"));
    navTabs.append(this.navDeckBtn, this.navStudioBtn);

    const statusCluster = el("div", "status-cluster");
    this.lastSyncEl = el("span", "tag", "Not synced");
    this.connBadge = el("span", "conn-badge");
    const dot = el("span", "conn-dot");
    dot.setAttribute("aria-hidden", "true");
    this.connBadgeText = el("span", undefined, this.state.connectionDetail);
    this.connBadge.append(dot, this.connBadgeText);

    this.authToggleBtn = el("button", "btn btn-xs btn-ghost");
    this.authToggleBtn.type = "button";
    this.authToggleBtn.title = "Toggle Hub URL & Bearer token connection bar";
    this.authToggleBtn.addEventListener("click", () => {
      this.authDrawerOpen = !this.authDrawerOpen;
      this.syncAuthDrawer();
    });
    statusCluster.append(this.lastSyncEl, this.connBadge, this.authToggleBtn);

    authTop.append(brand, navTabs, statusCluster);

    const authForm = el("form", "auth-controls");
    this.authFormEl = authForm;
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

    const toggleVisBtn = el("button", "btn btn-ghost btn-sm", "Show");
    toggleVisBtn.type = "button";
    toggleVisBtn.addEventListener("click", () => {
      const hidden = this.tokenInput.type === "password";
      this.tokenInput.type = hidden ? "text" : "password";
      toggleVisBtn.textContent = hidden ? "Hide" : "Show";
    });

    const clearTokenBtn = el("button", "btn btn-ghost btn-sm", "Clear");
    clearTokenBtn.type = "button";
    clearTokenBtn.title = "Clear Bearer token from session storage";
    clearTokenBtn.addEventListener("click", () => {
      this.tokenInput.value = "";
      this.state.token = "";
      clearStoredToken(this.state.baseUrl);
      this.api.setCredentials(this.state.baseUrl, "");
      this.iconService.reset();
      this.authDrawerOpen = true;
      this.syncAuthDrawer();
      this.state.connectionState = "idle";
      this.state.connectionDetail = "Auth Required";
      this.state.health = null;
      this.state.devices = [];
      this.state.targets = [];
      this.state.activeTarget = null;
      this.state.pairing = null;
      this.state.pairingFetched = false;
      this.lastPairingRenderKey = "";
      this.lastSuggestedUrlsKey = "";
      this.provisionWssUrlTouched = false;
      this.provisionWssUrlInput.value = "";
      this.provisionPassInput.value = "";
      this.provisionPassInput.type = "password";
      this.provisionPassToggleBtn.textContent = "Show";
      this.provisionStatusEl.textContent = "";
      this.provisionStatusEl.className = "provision-status mono-val";
      this.state.assets = [];
      this.state.liveState = null;
      this.state.metaWidgets = createBuiltinMetaWidgetTemplates();
      this.state.metaWidgetsFetched = false;
      this.state.sceneLoadedFromHub = false;
      this.toasts.show({
        variant: "info",
        text: "Bearer token cleared from this browser session.",
      });
      this.renderTelemetryAndStatus();
      this.renderEditorFull();
      this.renderStudioProps();
    });

    tokenRow.append(this.tokenInput, toggleVisBtn, clearTokenBtn);
    tokenField.append(tokenLabel, tokenRow);

    // Connect / Refresh / Auto-poll controls
    const authActions = el("div", "auth-actions");
    const connectBtn = el("button", "btn btn-primary btn-sm", "Connect / Refresh");
    connectBtn.type = "submit";

    const autoLabel = el("label", "toggle-inline");
    const autoCheck = el("input");
    autoCheck.type = "checkbox";
    autoCheck.checked = this.state.autoPoll;
    autoCheck.addEventListener("change", () => {
      this.state.autoPoll = autoCheck.checked;
      this.syncPollTimer();
    });
    autoLabel.append(autoCheck, document.createTextNode("Poll 5s"));

    authActions.append(connectBtn, autoLabel);
    authForm.append(urlField, tokenField, authActions);
    authBar.append(authTop, authForm);
    this.syncAuthDrawer();

    // --- 2. Deck Editor Page Container ---
    this.deckPageEl = el("div", "page-view");

    // --- 3. Interactive Deck Layout Editor Panel (Hero Full-Height Workspace!) ---
    const scenePanel = el("section", "panel deck-editor-panel");
    this.sceneMount = el("div");
    scenePanel.appendChild(this.sceneMount);

    // --- 4. Sleek Compact Status Footer Bar (Bottom Devices/Telemetry/Wi-Fi Panel COLLAPSED by default!) ---
    this.statusFooterBarEl = el("div", "status-footer-bar");
    this.statusFooterSummaryEl = el("div", "status-footer-summary");

    const footerRight = el("div", "status-footer-actions");
    const wifiQuickBtn = el("button", "btn btn-xs btn-ghost status-footer-btn");
    wifiQuickBtn.type = "button";
    wifiQuickBtn.append(createUiIcon("wifi", 12), el("span", undefined, "Wi-Fi Setup"));
    wifiQuickBtn.title = "Open 1-click USB Wi-Fi & Hub TLS setup";
    wifiQuickBtn.addEventListener("click", () => {
      this.devicesDrawerOpen = true;
      this.syncDevicesDrawer();
      this.pairingPanelEl.scrollIntoView({ behavior: "smooth", block: "nearest" });
    });

    this.statusFooterToggleBtn = el("button", "btn btn-xs btn-ghost status-footer-btn");
    this.statusFooterToggleBtn.type = "button";
    this.statusFooterToggleBtn.addEventListener("click", () => {
      this.devicesDrawerOpen = !this.devicesDrawerOpen;
      this.syncDevicesDrawer();
    });

    footerRight.append(wifiQuickBtn, this.statusFooterToggleBtn);
    this.statusFooterBarEl.append(this.statusFooterSummaryEl, footerRight);

    // --- 5. Two-Column Operations Grid (Hidden by default inside collapsible drawer) ---
    const dashGrid = el("div", "dashboard-grid devices-drawer view-hidden");
    this.devicesDrawerEl = dashGrid;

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
    this.pairingPanelEl = pairingPanel;
    const pairingHead = el("div", "panel-head");
    const pairingHeadText = el("div");
    pairingHeadText.append(
      el("h2", undefined, "Hub Wi-Fi Pairing (wss:// TLS Pin)"),
      el(
        "p",
        "panel-sub",
        "Public TLS listener port, ECDSA P-256 certificate pin, and 1-click USB provisioning for untethered Wi-Fi operation."
      )
    );
    pairingHead.appendChild(pairingHeadText);
    this.pairingMount = el("div", "pairing-body");

    // Persistent Wi-Fi & WSS USB Provisioning Form (mounted once, survives 5s polls)
    const provisionSection = el("div", "provision-section");
    const provisionHead = el("div", "provision-head");
    provisionHead.append(
      el("h3", "provision-title", "1-Click Wi-Fi & WSS Provisioning (USB)"),
      el(
        "p",
        "provision-sub",
        "Push Wi-Fi credentials, Hub wss:// URL, and pinned TLS certificate directly to NVS over USB."
      )
    );

    const provisionForm = el("form", "provision-form");
    provisionForm.autocomplete = "off";
    provisionForm.addEventListener("submit", (evt) => {
      evt.preventDefault();
      void this.handleProvisionNet();
    });

    const provDevField = el("div", "field");
    const provDevLbl = el("label", undefined, "Target USB Device");
    provDevLbl.htmlFor = "provision-device-select";
    this.provisionDeviceSelect = el("select", "inspector-select");
    this.provisionDeviceSelect.id = "provision-device-select";
    const emptyUsbOpt = el("option", undefined, "No USB deck connected");
    emptyUsbOpt.value = "";
    this.provisionDeviceSelect.appendChild(emptyUsbOpt);
    this.provisionDeviceSelect.disabled = true;
    this.provisionUsbNoteEl = el(
      "div",
      "provision-hint warn-text",
      "No USB deck connected. Plug your deck in via USB-C to push Wi-Fi & WSS settings."
    );
    provDevField.append(provDevLbl, this.provisionDeviceSelect, this.provisionUsbNoteEl);

    const wifiRow = el("div", "field-pair provision-wifi-row");

    const ssidField = el("div", "field");
    const ssidLbl = el("label", undefined, "Wi-Fi SSID (optional if WSS only)");
    ssidLbl.htmlFor = "provision-ssid-input";
    this.provisionSsidInput = el("input");
    this.provisionSsidInput.id = "provision-ssid-input";
    this.provisionSsidInput.type = "text";
    this.provisionSsidInput.maxLength = MAX_WIFI_SSID_LEN;
    this.provisionSsidInput.placeholder = "Your Wi-Fi network name";
    this.provisionSsidInput.autocomplete = "off";
    this.provisionSsidInput.spellcheck = false;
    ssidField.append(ssidLbl, this.provisionSsidInput);

    const passField = el("div", "field");
    const passLbl = el("label", undefined, "Wi-Fi Password");
    passLbl.htmlFor = "provision-pass-input";
    const passInputRow = el("div", "input-row");
    this.provisionPassInput = el("input");
    this.provisionPassInput.id = "provision-pass-input";
    this.provisionPassInput.type = "password";
    this.provisionPassInput.maxLength = MAX_WIFI_PASS_LEN;
    this.provisionPassInput.placeholder = "Wi-Fi password (blank if open)";
    this.provisionPassInput.autocomplete = "off";
    this.provisionPassInput.spellcheck = false;

    this.provisionPassToggleBtn = el("button", "btn btn-ghost btn-sm", "Show");
    this.provisionPassToggleBtn.type = "button";
    this.provisionPassToggleBtn.addEventListener("click", () => {
      const hidden = this.provisionPassInput.type === "password";
      this.provisionPassInput.type = hidden ? "text" : "password";
      this.provisionPassToggleBtn.textContent = hidden ? "Hide" : "Show";
    });
    passInputRow.append(this.provisionPassInput, this.provisionPassToggleBtn);
    passField.append(passLbl, passInputRow);

    wifiRow.append(ssidField, passField);

    const wssField = el("div", "field");
    const wssLbl = el("label", undefined, "Hub wss:// URL");
    wssLbl.htmlFor = "provision-wss-url-input";
    this.provisionWssUrlInput = el("input");
    this.provisionWssUrlInput.id = "provision-wss-url-input";
    this.provisionWssUrlInput.type = "text";
    this.provisionWssUrlInput.maxLength = MAX_HUB_WSS_URL_LEN;
    this.provisionWssUrlInput.placeholder = "wss://192.168.x.x:4171/ws/deck";
    this.provisionWssUrlInput.autocomplete = "off";
    this.provisionWssUrlInput.spellcheck = false;
    this.provisionWssUrlInput.addEventListener("input", () => {
      this.provisionWssUrlTouched = this.provisionWssUrlInput.value.trim().length > 0;
    });
    this.provisionSuggestionsEl = el("div", "provision-suggestions");
    wssField.append(wssLbl, this.provisionWssUrlInput, this.provisionSuggestionsEl);

    const provisionActions = el("div", "provision-actions");
    this.provisionSubmitBtn = el("button", "btn btn-primary", "Push Wi-Fi & WSS to Deck (USB)");
    this.provisionSubmitBtn.type = "submit";
    this.provisionSubmitBtn.disabled = true;
    provisionActions.appendChild(this.provisionSubmitBtn);

    this.provisionStatusEl = el("div", "provision-status mono-val");
    this.provisionStatusEl.setAttribute("role", "status");
    this.provisionStatusEl.setAttribute("aria-live", "polite");

    provisionForm.append(
      provDevField,
      wifiRow,
      wssField,
      provisionActions,
      this.provisionStatusEl
    );
    provisionSection.append(provisionHead, provisionForm);

    pairingPanel.append(pairingHead, this.pairingMount, provisionSection);

    rightCol.append(targetsPanel, pairingPanel);

    dashGrid.append(leftCol, rightCol);

    this.deckPageEl.append(scenePanel, this.statusFooterBarEl, dashGrid);
    this.syncDevicesDrawer();

    // --- 6. Dedicated Meta-Widget Studio Page Container ---
    this.studioPageEl = el("div", "page-view view-hidden");
    const studioPanel = el("section", "panel studio-page-panel");
    this.studioMount = el("div");
    studioPanel.appendChild(this.studioMount);
    this.studioPageEl.appendChild(studioPanel);

    shell.append(authBar, this.deckPageEl, this.studioPageEl);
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
        onEditCompositeInStudio: (widget, tabId) => this.handleEditCompositeInStudio(widget, tabId),
        onSyncTemplateInstances: (id, req) => this.handleSyncMetaWidgetInstances(id, req),
        onNotify: (variant, text) => this.toasts.show({ variant, text }),
      }
    );

    // Mount Dedicated Meta-Widget Studio View
    this.studioView = new MetaWidgetStudioView(
      this.studioMount,
      this.buildStudioProps(),
      {
        onSaveMetaWidget: (id, tpl) => this.handleSaveMetaWidget(id, tpl),
        onDeleteMetaWidget: (id) => this.handleDeleteMetaWidget(id),
        onEvalLua: (luaCode) => this.api.evalMetaWidgetLua(luaCode),
        onAddToActiveDeckTab: (tpl) => this.handleAddStudioTemplateToDeck(tpl),
        onSyncInstances: (id, req) => this.handleSyncMetaWidgetInstances(id, req),
        onUploadAsset: (req) => this.handleUploadAsset(req),
        onNotify: (variant, text) => this.toasts.show({ variant, text }),
        onDirtyStateChanged: (dirty) => {
          this.state.studioDirty = dirty;
          this.syncNavTabs();
        },
        onBackToDeck: () => {
          const ref = this.state.editingDeckWidgetRef;
          if (ref) {
            this.state.activeTabId = ref.tabId;
            this.state.selectedWidgetId = ref.widgetId;
          }
          this.switchPage("deck_editor");
          this.renderEditorFull();
        },
      }
    );

    // Unsaved changes browser close/refresh guard
    window.addEventListener("beforeunload", (evt) => {
      const deckDirty = !scenesEqual(this.state.draftScene, this.state.savedScene);
      if (deckDirty || this.state.studioDirty) {
        evt.preventDefault();
        evt.returnValue = "";
      }
    });

    this.syncNavTabs();
    this.renderTelemetryAndStatus();
    this.startClockTimer();
    this.syncPollTimer();

    if (this.state.token) {
      void this.refreshAll(false, true);
    }
  }

  private syncAuthDrawer(): void {
    this.authFormEl.classList.toggle("auth-controls-collapsed", !this.authDrawerOpen);
    this.authToggleBtn.replaceChildren(
      el("span", undefined, this.authDrawerOpen ? "Hide Auth" : "Hub Auth"),
      createUiIcon(this.authDrawerOpen ? "chevron-up" : "chevron-down", 12)
    );
    this.authToggleBtn.setAttribute("aria-expanded", this.authDrawerOpen ? "true" : "false");
  }

  private syncDevicesDrawer(): void {
    this.devicesDrawerEl.classList.toggle("view-hidden", !this.devicesDrawerOpen);
    this.statusFooterBarEl.classList.toggle("expanded", this.devicesDrawerOpen);
    const connectedCount = this.state.devices.filter((d) => d.connected).length;
    const label = connectedCount > 0 ? `Devices (${connectedCount})` : "Devices";
    this.statusFooterToggleBtn.replaceChildren(
      el("span", undefined, label),
      createUiIcon(this.devicesDrawerOpen ? "chevron-down" : "chevron-up", 12)
    );
    this.statusFooterToggleBtn.setAttribute("aria-expanded", this.devicesDrawerOpen ? "true" : "false");
  }

  private switchPage(page: AppPage): void {
    closeActiveOverlay();
    this.state.activePage = page;
    this.syncNavTabs();
    this.renderEditorFull();
    this.renderStudioProps();
  }

  private syncNavTabs(): void {
    const isDeck = this.state.activePage === "deck_editor";
    this.navDeckBtn.classList.toggle("active", isDeck);
    this.navStudioBtn.classList.toggle("active", !isDeck);
    this.navDeckBtn.setAttribute("aria-current", isDeck ? "page" : "false");
    this.navStudioBtn.setAttribute("aria-current", !isDeck ? "page" : "false");
    this.deckPageEl.classList.toggle("view-hidden", !isDeck);
    this.studioPageEl.classList.toggle("view-hidden", isDeck);

    const deckDirty = !scenesEqual(this.state.draftScene, this.state.savedScene);
    this.navDeckDirtyDot.classList.toggle("hidden", !deckDirty);
    this.navStudioDirtyDot.classList.toggle("hidden", !this.state.studioDirty);
  }

  private getActiveDraftTab() {
    return (
      this.state.draftScene.tabs.find((t) => t.id === this.state.activeTabId) ??
      this.state.draftScene.tabs[0]!
    );
  }

  private buildStudioProps() {
    return {
      isActivePage: this.state.activePage === "meta_studio",
      templates: this.state.metaWidgets,
      assets: this.state.assets,
      sceneTabs: this.state.draftScene.tabs,
      activeTab: this.getActiveDraftTab(),
      screenW: this.state.draftScene.screen_w,
      screenH: this.state.draftScene.screen_h,
      targets: this.state.targets,
      liveState: this.state.liveState,
      connected: this.state.connectionState === "connected",
      saveBusy: this.state.studioSaveBusy,
      syncBusy: this.state.studioSyncBusy,
      uploadBusy: this.state.uploadBusy,
      deleteBusyId: this.state.studioDeleteBusyId,
      editingDeckWidgetRef: this.state.editingDeckWidgetRef,
      iconService: this.iconService,
    };
  }

  private renderStudioProps(): void {
    this.studioView.updateProps(this.buildStudioProps());
  }

  private handleEditCompositeInStudio(widget: WidgetDef, tabId: string): void {
    this.state.editingDeckWidgetRef = {
      tabId,
      widgetId: widget.id,
      templateId: widget.template_id ?? null,
    };
    const existingTpl = widget.template_id
      ? this.state.metaWidgets.find((t) => t.id === widget.template_id)
      : undefined;
    if (existingTpl) {
      this.studioView.loadTemplateIntoDraft(existingTpl, true);
    } else {
      const existingIds = new Set(this.state.metaWidgets.map((t) => t.id));
      const tpl = templateFromCompositeWidget(widget, this.state.draftScene.actions, existingIds);
      this.studioView.loadTemplateIntoDraft(tpl, false);
    }
    this.switchPage("meta_studio");
  }

  private async handleSaveMetaWidget(
    id: string,
    template: MetaWidgetTemplate
  ): Promise<MetaWidgetTemplate> {
    this.state.studioSaveBusy = true;
    this.renderStudioProps();
    try {
      const saved = await this.api.putMetaWidget(id, template);
      const refreshed = await this.api.listMetaWidgets().catch(() => {
        const filtered = this.state.metaWidgets.filter((t) => t.id !== saved.id);
        return [...filtered, saved];
      });
      this.state.metaWidgets = refreshed;
      this.state.metaWidgetsFetched = true;
      this.toasts.show({
        variant: "ok",
        text: `Saved meta-widget "${saved.name}" (${saved.id}) to cyd-hub.`,
      });
      return saved;
    } catch (err) {
      const msg = formatErrorMessage(err);
      this.toasts.show({
        variant: "error",
        text: `Save meta-widget failed: ${msg}`,
      });
      throw err;
    } finally {
      this.state.studioSaveBusy = false;
      this.renderTelemetryAndStatus();
      this.renderEditorFull();
      this.renderStudioProps();
    }
  }

  private async handleSyncMetaWidgetInstances(
    id: string,
    req: SyncMetaWidgetInstancesRequest
  ): Promise<void> {
    this.state.studioSyncBusy = true;
    this.renderEditorFull();
    this.renderStudioProps();
    try {
      const res = await this.api.syncMetaWidgetInstances(id, req);
      if (res.scene) {
        this.state.savedScene = cloneScene(res.scene);
        this.state.draftScene = cloneScene(res.scene);
        this.syncValidSelection();
        this.editorView.resetHistoryFromCurrent();
      } else {
        const refreshedScene = await this.api.getScene().catch(() => null);
        if (refreshedScene) {
          this.state.savedScene = cloneScene(refreshedScene);
          this.state.draftScene = cloneScene(refreshedScene);
          this.syncValidSelection();
          this.editorView.resetHistoryFromCurrent();
        }
      }
      const count = res.updated_widget_ids.length;
      this.toasts.show({
        variant: "ok",
        text: `Synced ${count} placed instance${count === 1 ? "" : "s"} of "${res.template_id}" (rev ${res.template_revision}) and broadcast to decks.`,
      });
      await this.refreshAll(true, false);
    } catch (err) {
      this.toasts.show({
        variant: "error",
        text: `Sync instances failed: ${formatErrorMessage(err)}`,
      });
    } finally {
      this.state.studioSyncBusy = false;
      this.renderTelemetryAndStatus();
      this.syncNavTabs();
      this.renderEditorFull();
      this.renderStudioProps();
    }
  }

  private async handleDeleteMetaWidget(id: string): Promise<MetaWidgetDeleteResponse | null> {
    this.state.studioDeleteBusyId = id;
    this.renderStudioProps();
    try {
      const res = await this.api.deleteMetaWidget(id);
      const refreshed = await this.api.listMetaWidgets().catch(() => {
        if (res.reset_to_default && res.template) {
          return this.state.metaWidgets.map((t) => (t.id === id ? res.template! : t));
        }
        return this.state.metaWidgets.filter((t) => t.id !== id);
      });
      this.state.metaWidgets = refreshed;
      if (res.reset_to_default) {
        this.toasts.show({
          variant: "ok",
          text: `Reset "${id}" back to factory starter default.`,
        });
      } else {
        this.toasts.show({
          variant: "ok",
          text: `Deleted custom template "${id}".`,
        });
      }
      return res;
    } catch (err) {
      this.toasts.show({
        variant: "error",
        text: `Operation failed: ${formatErrorMessage(err)}`,
      });
      return null;
    } finally {
      this.state.studioDeleteBusyId = null;
      this.renderTelemetryAndStatus();
      this.renderEditorFull();
      this.renderStudioProps();
    }
  }

  private handleAddStudioTemplateToDeck(tpl: MetaWidgetTemplate): void {
    const activeTab =
      this.state.draftScene.tabs.find((t) => t.id === this.state.activeTabId) ??
      this.state.draftScene.tabs[0];
    if (!activeTab) return;
    const result = instantiateMetaWidgetForScene(this.state.draftScene, activeTab, tpl);
    if (!result.ok) {
      this.toasts.show({ variant: "warn", text: result.error });
      return;
    }
    this.state.selectedWidgetId = result.widget.id;
    this.toasts.show({
      variant: "ok",
      text: `Placed "${tpl.name}" (${result.widget.col_span}×${result.widget.row_span}) onto "${activeTab.title}". Click "Push to Deck" to sync.`,
    });
    this.renderTelemetryAndStatus();
    this.switchPage("deck_editor");
  }

  private buildEditorProps() {
    const resyncBusy =
      this.state.resyncDeviceId !== "" && this.state.busyDevices.has(this.state.resyncDeviceId);
    return {
      isActivePage: this.state.activePage === "deck_editor",
      savedScene: this.state.savedScene,
      draftScene: this.state.draftScene,
      activeTabId: this.state.activeTabId,
      selectedWidgetId: this.state.selectedWidgetId,
      assets: this.state.assets,
      metaWidgets: this.state.metaWidgets,
      devices: this.state.devices,
      targets: this.state.targets,
      activeTarget: this.state.activeTarget,
      liveState: this.state.liveState,
      connected: this.state.connectionState === "connected",
      pushBusy: this.state.pushBusy,
      uploadBusy: this.state.uploadBusy,
      syncBusy: this.state.studioSyncBusy,
      editorError: this.state.editorError,
      resyncDeviceId: this.state.resyncDeviceId,
      resyncBusy,
      iconService: this.iconService,
      onDraftMutated: () => {
        this.renderMetrics();
        this.syncNavTabs();
      },
      onReplaceDraftScene: (nextScene: SceneDocument, nextTabId: string, nextWidgetId: string | null) => {
        this.state.draftScene = nextScene;
        this.state.activeTabId = nextTabId;
        this.state.selectedWidgetId = nextWidgetId;
        this.syncValidSelection();
        this.renderMetrics();
        this.syncNavTabs();
        this.renderEditorFull();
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
      this.state.liveState,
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
      const hubChanged = normalizedUrl !== this.state.baseUrl;
      this.urlInput.value = normalizedUrl;
      this.state.baseUrl = normalizedUrl;
      this.state.token = token;
      this.state.pairingFetched = false;
      if (hubChanged) {
        this.provisionWssUrlTouched = false;
        this.provisionWssUrlInput.value = "";
        this.lastPairingRenderKey = "";
        this.lastSuggestedUrlsKey = "";
        this.iconService.reset();
      }
      this.api.setCredentials(normalizedUrl, token);
      persistCredentials({ baseUrl: normalizedUrl, token });

      if (!token) {
        this.state.connectionState = "idle";
        this.state.connectionDetail = "Auth Required";
        this.toasts.show({
          variant: "error",
          text: "Bearer token is required for all Hub Control API endpoints.",
        });
        this.renderTelemetryAndStatus();
        this.renderEditorFull();
        return;
      }

      void this.refreshAll(false, true);
    } catch (err) {
      this.state.connectionState = "error";
      this.state.connectionDetail = "Invalid URL";
      this.toasts.show({
        variant: "error",
        text: formatErrorMessage(err),
      });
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
      const [health, devicesResp, targetsResp, liveStateRes] = await Promise.all([
        this.api.getHealth(),
        this.api.listDevices(),
        this.api.listTargets(),
        this.api.getLiveState().catch(() => null),
      ]);

      this.state.health = health;
      this.state.devices = devicesResp.devices;
      this.state.targets = targetsResp.targets;
      this.state.activeTarget = targetsResp.active_target ?? health.active_target;
      if (liveStateRes !== null) {
        this.state.liveState = liveStateRes;
      }
      this.state.lastSyncedAt = new Date();
      this.state.connectionState = "connected";
      this.state.connectionDetail = `Connected · ${health.hub_id}`;
      this.toasts.dismissByKey("poll_err");
      this.toasts.dismissByKey("auth_hint");

      if (!wasConnected) {
        needsEditorFullRender = true;
        this.authDrawerOpen = false;
        this.syncAuthDrawer();
        this.iconService.clearFailedIcons();
        void this.iconService.ensureCatalog();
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
      const shouldFetchMetaWidgets = !this.state.metaWidgetsFetched || forceFetchSceneAndMeta;

      if (shouldFetchScene || shouldFetchAssets || shouldFetchPairing || shouldFetchMetaWidgets) {
        const [sceneRes, assetsRes, pairingRes, metaWidgetsRes] = await Promise.all([
          shouldFetchScene ? this.api.getScene() : Promise.resolve(null),
          shouldFetchAssets ? this.api.listAssets().catch(() => null) : Promise.resolve(null),
          shouldFetchPairing ? this.api.getHubPairing().catch(() => null) : Promise.resolve(null),
          shouldFetchMetaWidgets
            ? this.api.listMetaWidgets().catch(() => null)
            : Promise.resolve(null),
        ]);

        if (sceneRes) {
          const prevDirty = !scenesEqual(this.state.draftScene, this.state.savedScene);
          this.state.savedScene = cloneScene(sceneRes);
          if (!this.state.sceneLoadedFromHub || !prevDirty) {
            this.state.draftScene = cloneScene(sceneRes);
            this.syncValidSelection();
            this.editorView.resetHistoryFromCurrent();
            needsEditorFullRender = true;
          }
          this.state.sceneLoadedFromHub = true;
        }

        if (assetsRes !== null && !assetsEqual(this.state.assets, assetsRes)) {
          this.state.assets = assetsRes;
          needsEditorFullRender = true;
        }

        if (metaWidgetsRes !== null) {
          this.state.metaWidgetsFetched = true;
          if (JSON.stringify(this.state.metaWidgets) !== JSON.stringify(metaWidgetsRes)) {
            this.state.metaWidgets = metaWidgetsRes;
            needsEditorFullRender = true;
          }
        }

        if (shouldFetchPairing) {
          this.state.pairingFetched = true;
          if (pairingRes !== null) {
            this.state.pairing = pairingRes;
          }
        }
      }
    } catch (err) {
      this.state.connectionState = "error";
      this.state.connectionDetail =
        err instanceof HubApiError && err.status === 401 ? "Unauthorized (401)" : "Offline";
      this.toasts.show({
        variant: "error",
        text: formatErrorMessage(err),
        key: silent ? "poll_err" : undefined,
      });
      if (wasConnected) {
        needsEditorFullRender = true;
      }
      if (err instanceof HubApiError && err.status === 401) {
        this.authDrawerOpen = true;
        this.syncAuthDrawer();
      }
    } finally {
      this.refreshInFlight = false;
      this.renderTelemetryAndStatus();
      this.syncNavTabs();
      if (needsEditorFullRender) {
        this.renderEditorFull();
        this.renderStudioProps();
      } else {
        this.syncEditorTelemetryOnly();
        this.renderStudioProps();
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
        this.editorView.resetHistoryFromCurrent();
        shouldRebuildEditor = true;
        this.toasts.show({
          variant: "ok",
          text: `Scene "${updated.name}" pushed to Hub (rev ${updated.revision}) and broadcast to connected decks.`,
        });
      } else {
        this.state.draftScene.revision = updated.revision;
        this.toasts.show({
          variant: "ok",
          text: `Scene pushed (rev ${updated.revision}). Your newer local edits were preserved.`,
        });
      }
      await this.refreshAll(true, false);
    } catch (err) {
      const msg = formatErrorMessage(err);
      this.state.editorError = msg;
      this.toasts.show({
        variant: "error",
        text: `Push scene failed: ${msg}`,
      });
    } finally {
      this.state.pushBusy = false;
      this.renderTelemetryAndStatus();
      this.syncNavTabs();
      if (shouldRebuildEditor) {
        this.renderEditorFull();
        this.renderStudioProps();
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
    this.editorView.resetHistoryFromCurrent();
    this.toasts.show({
      variant: "info",
      text: `Reverted local edits to Hub scene revision ${this.state.savedScene.revision}.`,
    });
    this.renderTelemetryAndStatus();
    this.syncNavTabs();
    this.renderEditorFull();
    this.renderStudioProps();
  }

  private async handleUploadAsset(req: UploadAssetRequest): Promise<AssetMetadata> {
    this.state.uploadBusy = true;
    this.state.editorError = null;
    this.renderEditorFull();
    this.renderStudioProps();
    try {
      const meta = await this.api.uploadAsset(req);
      const updatedList = await this.api.listAssets().catch(() => {
        const filtered = this.state.assets.filter((a) => a.hash16 !== meta.hash16);
        return [meta, ...filtered];
      });
      this.state.assets = updatedList;
      this.toasts.show({
        variant: "ok",
        text: `Image transcoded (${meta.width}×${meta.height} ${meta.format}, ${formatKiB(meta.byte_len)}).`,
      });
      return meta;
    } catch (err) {
      const msg = formatErrorMessage(err);
      this.state.editorError = `Image upload failed: ${msg}`;
      this.toasts.show({
        variant: "error",
        text: `Image upload failed: ${msg}`,
      });
      throw err;
    } finally {
      this.state.uploadBusy = false;
      this.renderTelemetryAndStatus();
      this.renderEditorFull();
      this.renderStudioProps();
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

  private async handleProvisionNet(): Promise<void> {
    // Capture password into a local variable and IMMEDIATELY clear the input & mask visibility.
    const rawPass = this.provisionPassInput.value;
    this.provisionPassInput.value = "";
    this.provisionPassInput.type = "password";
    this.provisionPassToggleBtn.textContent = "Show";

    if (this.state.provisionBusy) {
      return;
    }

    if (this.state.connectionState !== "connected") {
      this.provisionStatusEl.textContent = "Connect to cyd-hub before provisioning a deck.";
      this.provisionStatusEl.className = "provision-status mono-val warn-text";
      return;
    }

    const deviceId = this.provisionDeviceSelect.value;
    const usbDevice = this.state.devices.find(
      (d) => d.device_id === deviceId && d.connected && d.transport === "Usb"
    );
    if (!usbDevice) {
      this.provisionStatusEl.textContent =
        "No connected USB deck selected. Connect your deck over USB-C to provision Wi-Fi & WSS.";
      this.provisionStatusEl.className = "provision-status mono-val warn-text";
      return;
    }

    if (this.state.pairing === null || this.state.pairing.wss_port === null) {
      this.provisionStatusEl.textContent =
        "Hub wss:// listener is not active (start cyd-hub with --wss-bind).";
      this.provisionStatusEl.className = "provision-status mono-val danger-text";
      return;
    }

    const wssUrl = this.provisionWssUrlInput.value.trim();
    const wssErr = validateHubWssUrl(wssUrl);
    if (wssErr !== null) {
      this.provisionStatusEl.textContent = wssErr;
      this.provisionStatusEl.className = "provision-status mono-val danger-text";
      return;
    }

    const rawSsid = this.provisionSsidInput.value;
    const ssid = rawSsid.trim().length === 0 ? "" : rawSsid;
    if (ssid.length === 0 && rawPass.length > 0) {
      this.provisionStatusEl.textContent =
        "Enter a Wi-Fi SSID when providing a Wi-Fi password.";
      this.provisionStatusEl.className = "provision-status mono-val danger-text";
      return;
    }
    if (ssid.length > 0) {
      if (utf8ByteLength(ssid) > MAX_WIFI_SSID_LEN) {
        this.provisionStatusEl.textContent = `Wi-Fi SSID exceeds ${MAX_WIFI_SSID_LEN} UTF-8 bytes (${utf8ByteLength(ssid)} bytes).`;
        this.provisionStatusEl.className = "provision-status mono-val danger-text";
        return;
      }
      if (hasNulByte(ssid)) {
        this.provisionStatusEl.textContent = "Wi-Fi SSID cannot contain NUL bytes.";
        this.provisionStatusEl.className = "provision-status mono-val danger-text";
        return;
      }
    }
    if (rawPass.length > 0) {
      if (utf8ByteLength(rawPass) > MAX_WIFI_PASS_LEN) {
        this.provisionStatusEl.textContent = `Wi-Fi password exceeds ${MAX_WIFI_PASS_LEN} UTF-8 bytes (${utf8ByteLength(rawPass)} bytes).`;
        this.provisionStatusEl.className = "provision-status mono-val danger-text";
        return;
      }
      if (hasNulByte(rawPass)) {
        this.provisionStatusEl.textContent = "Wi-Fi password cannot contain NUL bytes.";
        this.provisionStatusEl.className = "provision-status mono-val danger-text";
        return;
      }
    }

    const payload: ProvisionNetRequest =
      ssid.length > 0
        ? {
            wifi_ssid: ssid,
            wifi_pass: rawPass,
            hub_wss_url: wssUrl,
          }
        : {
            hub_wss_url: wssUrl,
          };

    this.state.provisionBusy = true;
    this.syncProvisionControls();
    this.provisionStatusEl.textContent = `Pushing network config to "${usbDevice.name}" over USB…`;
    this.provisionStatusEl.className = "provision-status mono-val";

    try {
      const res = await this.api.provisionNet(usbDevice.device_id, payload);
      if (res.ok) {
        const savedUrl = res.hub_wss_url ?? wssUrl;
        const port = extractWssPort(savedUrl, this.state.pairing?.wss_port ?? null);
        const ipPart = res.wifi_ip ? ` Deck Wi-Fi IP: ${res.wifi_ip}.` : "";
        const lead =
          res.wifi_configured && res.wss_configured
            ? "Wi-Fi & WSS saved to NVS!"
            : res.wss_configured
              ? "WSS URL & TLS pin saved to NVS!"
              : "Wi-Fi credentials saved to NVS!";
        this.provisionStatusEl.textContent = `${lead} Unplug USB anytime to run untethered over ${savedUrl}.${ipPart} (Make sure Windows Firewall allows inbound TCP ${port} on your Private network.)`;
        this.provisionStatusEl.className = "provision-status mono-val ok-text";
        void this.refreshAll(true, false);
      } else {
        this.provisionStatusEl.textContent = res.err
          ? `Provisioning rejected by deck: ${res.err}`
          : "Provisioning failed on deck.";
        this.provisionStatusEl.className = "provision-status mono-val danger-text";
      }
    } catch (err) {
      this.provisionStatusEl.textContent = formatErrorMessage(err);
      this.provisionStatusEl.className = "provision-status mono-val danger-text";
    } finally {
      this.state.provisionBusy = false;
      this.syncProvisionControls();
    }
  }

  private async handleReleaseSerial(deviceId: string): Promise<void> {
    this.state.busyDevices.add(deviceId);
    this.renderTelemetryAndStatus();
    try {
      const res = await this.api.releaseSerial(deviceId, DEFAULT_RELEASE_TTL_SECS);
      this.toasts.show({
        variant: res.all_handles_closed ? "ok" : "info",
        text: `COM released for "${res.device_id}" (TTL ${res.ttl_secs}s · closed ${res.closed_sessions} session(s)). Ready for WebSerial flashing.`,
      });
      await this.refreshAll(true, false);
    } catch (err) {
      this.toasts.show({
        variant: "error",
        text: `Release COM failed: ${formatErrorMessage(err)}`,
      });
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
      this.toasts.show({
        variant: "ok",
        text: `COM reclaimed for "${res.device_id}" (had_lease=${String(res.had_lease)}). Hub USB scanner will reconnect automatically.`,
      });
      await this.refreshAll(true, false);
    } catch (err) {
      this.toasts.show({
        variant: "error",
        text: `Reclaim COM failed: ${formatErrorMessage(err)}`,
      });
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
      this.toasts.show({
        variant: "ok",
        text: `Scene revision ${res.scene_revision} resync queued for "${res.device_id}".`,
      });
      await this.refreshAll(true, false);
    } catch (err) {
      this.toasts.show({
        variant: "error",
        text: `Scene resync failed: ${formatErrorMessage(err)}`,
      });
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
      this.toasts.show({
        variant: "ok",
        text: `Active target switched to "${res.active_target}" (applies to new interactions only).`,
      });
      await this.refreshAll(true, false);
    } catch (err) {
      this.toasts.show({
        variant: "error",
        text: `Switch target failed: ${formatErrorMessage(err)}`,
      });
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
    this.renderMetrics();
    this.renderDevices();
    this.syncToastControls();
    this.renderTargets();
    this.renderPairing();
    this.syncProvisionControls();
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

  private renderMetrics(): void {
    this.statusFooterSummaryEl.replaceChildren();
    const h = this.state.health;
    const dirty = !scenesEqual(this.state.draftScene, this.state.savedScene);
    const connectedDevs = this.state.devices.filter((d) => d.connected);
    const primaryDev = connectedDevs[0] ?? this.state.devices[0];

    const dot = el(
      "span",
      `footer-status-dot${connectedDevs.length > 0 ? " online" : this.state.connectionState === "connected" ? " idle" : ""}`
    );
    dot.setAttribute("aria-hidden", "true");

    let transportText = "No deck connected";
    if (primaryDev && primaryDev.connected) {
      if (primaryDev.transport === "Usb") {
        transportText = primaryDev.port_name ? `USB ${primaryDev.port_name}` : "USB Connected";
      } else if (primaryDev.transport === "Wifi") {
        const rssi = primaryDev.latest_telemetry?.wifi_rssi_dbm;
        transportText = rssi !== null && rssi !== undefined ? `Wi-Fi (${rssi} dBm)` : "Wi-Fi";
      } else {
        transportText = primaryDev.name;
      }
      if (connectedDevs.length > 1) {
        transportText += ` +${connectedDevs.length - 1}`;
      }
    }

    const primaryPill = el("span", "footer-status-primary mono-val");
    primaryPill.append(dot, el("span", undefined, transportText));
    this.statusFooterSummaryEl.appendChild(primaryPill);

    const sep = (): HTMLSpanElement => el("span", "footer-sep", "·");

    const screenW = primaryDev?.screen_w ?? this.state.draftScene.screen_w;
    const screenH = primaryDev?.screen_h ?? this.state.draftScene.screen_h;
    this.statusFooterSummaryEl.append(
      sep(),
      el("span", "footer-meta-item mono-val", `${screenW}×${screenH}`)
    );

    const revNum = h?.scene_revision ?? this.state.savedScene.revision;
    this.statusFooterSummaryEl.append(
      sep(),
      el(
        "span",
        `footer-meta-item mono-val${dirty ? " warn-text" : ""}`,
        dirty ? `rev ${revNum} (unsaved)` : `rev ${revNum}`
      )
    );

    if (this.state.activeTarget) {
      this.statusFooterSummaryEl.append(
        sep(),
        el("span", "footer-meta-item", `Target: ${this.state.activeTarget}`)
      );
    }

    this.syncDevicesDrawer();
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
    const p = this.state.pairing;
    const renderKey = p
      ? JSON.stringify([
          this.state.connectionState,
          p.wss_port,
          p.cert_sha256_hex,
          p.cert_pem,
          p.suggested_wss_urls ?? [],
        ])
      : `none:${this.state.connectionState}`;

    if (renderKey === this.lastPairingRenderKey) {
      return;
    }
    this.lastPairingRenderKey = renderKey;

    this.pairingMount.replaceChildren();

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

  private syncProvisionControls(): void {
    const connected = this.state.connectionState === "connected";
    const usbDevs = this.state.devices.filter((d) => d.connected && d.transport === "Usb");

    // Update USB device selector options only when connected USB devices change
    const prevSelected = this.provisionDeviceSelect.value;
    const expectedEntries =
      usbDevs.length > 0
        ? usbDevs.map((dev) => ({
            value: dev.device_id,
            label: `${dev.name} (${dev.device_id}${dev.port_name ? ` · ${dev.port_name}` : ""})`,
          }))
        : [{ value: "", label: "No USB deck connected" }];

    const currentOptions = Array.from(this.provisionDeviceSelect.options);
    const optionsChanged =
      expectedEntries.length !== currentOptions.length ||
      expectedEntries.some(
        (entry, idx) =>
          currentOptions[idx]?.value !== entry.value ||
          currentOptions[idx]?.textContent !== entry.label
      );

    if (optionsChanged) {
      this.provisionDeviceSelect.replaceChildren();
      expectedEntries.forEach((entry) => {
        const opt = el("option", undefined, entry.label);
        opt.value = entry.value;
        this.provisionDeviceSelect.appendChild(opt);
      });
      if (usbDevs.some((d) => d.device_id === prevSelected)) {
        this.provisionDeviceSelect.value = prevSelected;
      } else {
        this.provisionDeviceSelect.value = expectedEntries[0]?.value ?? "";
      }
    }

    const wssReady = this.state.pairing !== null && this.state.pairing.wss_port !== null;
    this.provisionDeviceSelect.disabled = !connected || usbDevs.length === 0 || this.state.provisionBusy;

    if (!connected) {
      this.provisionUsbNoteEl.textContent =
        "Connect to cyd-hub above to detect USB-connected decks and Hub wss:// endpoints.";
      this.provisionUsbNoteEl.className = "provision-hint";
    } else if (usbDevs.length === 0) {
      this.provisionUsbNoteEl.textContent =
        "No USB deck connected. Plug your deck in via USB-C to push Wi-Fi & WSS credentials.";
      this.provisionUsbNoteEl.className = "provision-hint warn-text";
    } else if (!wssReady) {
      this.provisionUsbNoteEl.textContent =
        "Hub wss:// listener is disabled. Start cyd-hub with --wss-bind to enable Wi-Fi provisioning.";
      this.provisionUsbNoteEl.className = "provision-hint warn-text";
    } else {
      this.provisionUsbNoteEl.textContent = "";
      this.provisionUsbNoteEl.className = "provision-hint hidden";
    }

    // Auto-pre-fill Hub wss:// URL from pairing.suggested_wss_urls[0] without disrupting user edits
    const suggestedUrls = this.state.pairing?.suggested_wss_urls ?? [];
    const firstSuggested = suggestedUrls[0];
    if (
      !this.provisionWssUrlTouched &&
      firstSuggested &&
      document.activeElement !== this.provisionWssUrlInput &&
      this.provisionWssUrlInput.value !== firstSuggested
    ) {
      this.provisionWssUrlInput.value = firstSuggested;
    }

    // Render quick-pick suggestion chips only when suggested_wss_urls changes
    const suggestedKey = suggestedUrls.join("\n");
    if (suggestedKey !== this.lastSuggestedUrlsKey) {
      this.lastSuggestedUrlsKey = suggestedKey;
      this.provisionSuggestionsEl.replaceChildren();
      if (suggestedUrls.length > 1) {
        const label = el("span", "provision-suggestions-label", "Detected LAN URLs:");
        this.provisionSuggestionsEl.appendChild(label);
        suggestedUrls.forEach((url) => {
          const chip = el("button", "preset-chip", url);
          chip.type = "button";
          chip.addEventListener("click", () => {
            this.provisionWssUrlInput.value = url;
            this.provisionWssUrlTouched = true;
            this.provisionWssUrlInput.focus();
          });
          this.provisionSuggestionsEl.appendChild(chip);
        });
      }
    }

    this.provisionSubmitBtn.disabled =
      !connected || !wssReady || usbDevs.length === 0 || this.state.provisionBusy;
    this.provisionSubmitBtn.textContent = this.state.provisionBusy
      ? "Pushing to Deck…"
      : "Push Wi-Fi & WSS to Deck (USB)";
  }
}

const appRoot = document.getElementById("app");
if (!appRoot) {
  throw new Error("Missing #app mount point");
}
new HubConsoleApp(appRoot);
