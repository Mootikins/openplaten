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
import {
  DEFAULT_PHASE1B_LAYOUT,
  renderScenePreview,
  tickPreviewClocks,
} from "./scenePreview.ts";
import type {
  Capability,
  CapabilityState,
  DeviceSummary,
  DisplayProfileId,
  HealthResponse,
  MeasurementSource,
  PowerTelemetry,
  TargetSummary,
} from "./types.ts";

type ConnectionState = "idle" | "connecting" | "connected" | "error";

interface NoticeBanner {
  readonly variant: "info" | "ok" | "error";
  readonly text: string;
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
  notice: NoticeBanner | null;
  busyDevices: Set<string>;
  busyTargetId: string | null;
  profileId: DisplayProfileId;
  selectedWidgetId: string;
  previewSliderValue: number;
  resyncDeviceId: string;
}

const POLL_INTERVAL_MS = 5000;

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

function formatLatencyUs(us: number): string {
  if (us >= 1000) {
    return `${(us / 1000).toFixed(2)} ms`;
  }
  return `${us} µs`;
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

class HubConsoleApp {
  private readonly state: AppState;
  private readonly api: HubApiClient;
  private pollTimer: number | null = null;
  private clockTimer: number | null = null;
  private refreshInFlight = false;

  // Persistent DOM mounts (keeps auth inputs focused across state updates)
  private readonly connBadge: HTMLSpanElement;
  private readonly connBadgeText: HTMLSpanElement;
  private readonly lastSyncEl: HTMLSpanElement;
  private readonly urlInput: HTMLInputElement;
  private readonly tokenInput: HTMLInputElement;
  private readonly noticeMount: HTMLDivElement;
  private readonly metricsMount: HTMLElement;
  private readonly devicesMount: HTMLDivElement;
  private readonly targetsMount: HTMLDivElement;
  private readonly sceneMount: HTMLDivElement;

  constructor(root: HTMLElement) {
    const initialCreds = bootstrapCredentialsFromSession();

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
      notice: initialCreds.token
        ? null
        : {
            variant: "info",
            text: "Enter your cyd-hub Bearer token (or launch from tray with #token=...) to connect to the loopback Control API.",
          },
      busyDevices: new Set<string>(),
      busyTargetId: null,
      profileId: "1024x600",
      selectedWidgetId: "btn_play_pause",
      previewSliderValue: 500,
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
      el("h1", undefined, "cyd-deck Hub Console"),
      el("p", undefined, "Authenticated Loopback Control API · Multi-Computer Deck Manager")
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
      this.state.notice = {
        variant: "info",
        text: "Bearer token cleared from this browser session.",
      };
      this.render();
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

    // --- 4. Devices & Multi-Computer Targets Two-Column Grid ---
    const dashGrid = el("div", "dashboard-grid");

    const devicesPanel = el("section", "panel");
    const devicesHead = el("div", "panel-head");
    const devicesHeadText = el("div");
    devicesHeadText.append(
      el("h2", undefined, "Devices & Power Telemetry"),
      el(
        "p",
        "panel-sub",
        "Active USB/Wi-Fi transports, honest battery reporting, SRAM/PSRAM health, and WebSerial COM release."
      )
    );
    const releaseAllBtn = el("button", "btn btn-warn btn-sm", "Release All COM (5m)");
    releaseAllBtn.type = "button";
    releaseAllBtn.addEventListener("click", () => void this.handleReleaseSerial("all"));
    devicesHead.append(devicesHeadText, releaseAllBtn);
    this.devicesMount = el("div", "device-list");
    devicesPanel.append(devicesHead, this.devicesMount);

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
    targetsHead.append(targetsHeadText);
    this.targetsMount = el("div", "target-list");
    targetsPanel.append(targetsHead, this.targetsMount);

    dashGrid.append(devicesPanel, targetsPanel);

    // --- 5. Proportional Deck Layout Canvas Preview ---
    const scenePanel = el("section", "panel");
    const sceneHead = el("div", "panel-head");
    const sceneHeadText = el("div");
    sceneHeadText.append(
      el("h2", undefined, "Deck Layout Canvas Preview"),
      el(
        "p",
        "panel-sub",
        "Proportional 1024×600 (16:9.375) / 800×480 visual grid · Click any widget to inspect its metadata and Hub-side action."
      )
    );
    sceneHead.append(sceneHeadText);
    this.sceneMount = el("div");
    scenePanel.append(sceneHead, this.sceneMount);

    shell.append(authBar, this.noticeMount, this.metricsMount, dashGrid, scenePanel);
    root.replaceChildren(shell);

    this.render();
    this.startClockTimer();
    this.syncPollTimer();

    if (this.state.token) {
      void this.refreshAll();
    }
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
          void this.refreshAll(true);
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
      this.api.setCredentials(normalizedUrl, token);
      persistCredentials({ baseUrl: normalizedUrl, token });

      if (!token) {
        this.state.connectionState = "idle";
        this.state.connectionDetail = "Auth Required";
        this.state.notice = {
          variant: "error",
          text: "Bearer token is required for all Hub Control API endpoints.",
        };
        this.render();
        return;
      }

      void this.refreshAll(false);
    } catch (err) {
      this.state.connectionState = "error";
      this.state.connectionDetail = "Invalid URL";
      this.state.notice = {
        variant: "error",
        text: formatErrorMessage(err),
      };
      this.render();
    }
  }

  private async refreshAll(silent = false): Promise<void> {
    if (this.refreshInFlight || !this.api.hasToken()) {
      return;
    }
    this.refreshInFlight = true;

    if (!silent) {
      this.state.connectionState = "connecting";
      this.state.connectionDetail = "Syncing…";
      this.renderStatusBar();
    }

    try {
      const [health, devicesResp, targetsResp] = await Promise.all([
        this.api.getHealth(),
        this.api.getDevices(),
        this.api.getTargets(),
      ]);

      this.state.health = health;
      this.state.devices = devicesResp.devices;
      this.state.targets = targetsResp.targets;
      this.state.activeTarget = targetsResp.active_target ?? health.active_target;
      this.state.lastSyncedAt = new Date();
      this.state.connectionState = "connected";
      this.state.connectionDetail = `Connected · ${health.hub_id}`;

      const firstConnected = devicesResp.devices.find((d) => d.connected);
      if (firstConnected) {
        if (
          !this.state.resyncDeviceId ||
          !devicesResp.devices.some((d) => d.device_id === this.state.resyncDeviceId && d.connected)
        ) {
          this.state.resyncDeviceId = firstConnected.device_id;
        }
      }

      if (!silent && this.state.notice?.variant === "error") {
        this.state.notice = null;
      }
    } catch (err) {
      this.state.connectionState = "error";
      this.state.connectionDetail =
        err instanceof HubApiError && err.status === 401 ? "Unauthorized (401)" : "Offline";
      this.state.notice = {
        variant: "error",
        text: formatErrorMessage(err),
      };
    } finally {
      this.refreshInFlight = false;
      this.render();
    }
  }

  private async handleReleaseSerial(deviceId: string): Promise<void> {
    this.state.busyDevices.add(deviceId);
    this.render();
    try {
      const res = await this.api.releaseSerial(deviceId, DEFAULT_RELEASE_TTL_SECS);
      this.state.notice = {
        variant: res.all_handles_closed ? "ok" : "info",
        text: `COM released for "${res.device_id}" (TTL ${res.ttl_secs}s · closed ${res.closed_sessions} session(s) · all_handles_closed=${String(res.all_handles_closed)}). Ready for WebSerial flashing.`,
      };
      await this.refreshAll(true);
    } catch (err) {
      this.state.notice = {
        variant: "error",
        text: `Release COM failed: ${formatErrorMessage(err)}`,
      };
    } finally {
      this.state.busyDevices.delete(deviceId);
      this.render();
    }
  }

  private async handleReclaimSerial(deviceId: string): Promise<void> {
    this.state.busyDevices.add(deviceId);
    this.render();
    try {
      const res = await this.api.reclaimSerial(deviceId);
      this.state.notice = {
        variant: "ok",
        text: `COM reclaimed for "${res.device_id}" (had_lease=${String(res.had_lease)}). Hub USB scanner will reconnect automatically.`,
      };
      await this.refreshAll(true);
    } catch (err) {
      this.state.notice = {
        variant: "error",
        text: `Reclaim COM failed: ${formatErrorMessage(err)}`,
      };
    } finally {
      this.state.busyDevices.delete(deviceId);
      this.render();
    }
  }

  private async handleResyncScene(deviceId: string): Promise<void> {
    this.state.busyDevices.add(deviceId);
    this.render();
    try {
      const res = await this.api.resyncScene(deviceId);
      this.state.notice = {
        variant: "ok",
        text: `Scene revision ${res.scene_revision} resync queued for "${res.device_id}".`,
      };
      await this.refreshAll(true);
    } catch (err) {
      this.state.notice = {
        variant: "error",
        text: `Scene resync failed: ${formatErrorMessage(err)}`,
      };
    } finally {
      this.state.busyDevices.delete(deviceId);
      this.render();
    }
  }

  private async handleSwitchTarget(targetId: string): Promise<void> {
    this.state.busyTargetId = targetId;
    this.render();
    try {
      const res = await this.api.setActiveTarget(targetId);
      this.state.activeTarget = res.active_target;
      this.state.notice = {
        variant: "ok",
        text: `Active target switched to "${res.active_target}" (applies to new interactions only).`,
      };
      await this.refreshAll(true);
    } catch (err) {
      this.state.notice = {
        variant: "error",
        text: `Switch target failed: ${formatErrorMessage(err)}`,
      };
    } finally {
      this.state.busyTargetId = null;
      this.render();
    }
  }

  private render(): void {
    this.renderStatusBar();
    this.renderNotice();
    this.renderMetrics();
    this.renderDevices();
    this.renderTargets();
    this.renderScene();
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

    const items: ReadonlyArray<readonly [string, string]> = [
      ["Hub Identity", h ? h.hub_id : "—"],
      ["Active Devices", h ? `${h.active_devices} / ${this.state.devices.length}` : "—"],
      ["Targets", h ? String(h.target_count) : "—"],
      ["Active Target", this.state.activeTarget ?? "None"],
      ["Scene Revision", h ? `rev ${h.scene_revision}` : "—"],
    ];

    items.forEach(([label, value]) => {
      const card = el("div", "metric-card");
      card.append(el("span", "metric-label", label), el("span", "metric-value", value));
      this.metricsMount.appendChild(card);
    });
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
      box.appendChild(
        el("span", "panel-sub", "Waiting for device Telemetry frame…")
      );
      return box;
    }

    // Honest PowerTelemetry rule (§3.4): ONLY show battery % when state_of_charge is non-null!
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

    addKv(
      "USB Bus",
      power.usb_bus_active ? "USB Host Active" : "USB Bus Idle"
    );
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
      el("span", undefined, "SRAM / PSRAM / RGB Health"),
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
        "Touch→Agent p50/p95",
        `${formatLatencyUs(device.latency.p50_us)} / ${formatLatencyUs(device.latency.p95_us)} (n=${device.latency.sample_count})`
      );
    }

    const totalErrs = device.framing_errors + device.protocol_errors;
    addKv(
      "Frame / Proto Errs",
      `${device.framing_errors} / ${device.protocol_errors}`,
      totalErrs > 0 ? "warn-text" : undefined
    );
    addKv(
      "Events (Deduped)",
      `${device.events_processed} (${device.events_deduplicated})`
    );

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

  private renderScene(): void {
    const resyncBusy =
      this.state.resyncDeviceId !== "" && this.state.busyDevices.has(this.state.resyncDeviceId);

    renderScenePreview(this.sceneMount, {
      layout: DEFAULT_PHASE1B_LAYOUT,
      profileId: this.state.profileId,
      selectedWidgetId: this.state.selectedWidgetId,
      previewSliderValue: this.state.previewSliderValue,
      sceneRevision: this.state.health?.scene_revision ?? null,
      activeTarget: this.state.activeTarget,
      devices: this.state.devices,
      resyncDeviceId: this.state.resyncDeviceId,
      resyncBusy,
      onSelectProfile: (profileId: DisplayProfileId) => {
        this.state.profileId = profileId;
        this.renderScene();
      },
      onSelectWidget: (widgetId: string) => {
        this.state.selectedWidgetId = widgetId;
        this.renderScene();
      },
      onPreviewSliderChange: (value: number) => {
        this.state.previewSliderValue = value;
        this.renderScene();
      },
      onSelectResyncDevice: (deviceId: string) => {
        this.state.resyncDeviceId = deviceId;
        this.renderScene();
      },
      onResyncScene: (deviceId: string) => {
        void this.handleResyncScene(deviceId);
      },
    });
  }
}

const appRoot = document.getElementById("app");
if (!appRoot) {
  throw new Error("Missing #app mount point");
}
new HubConsoleApp(appRoot);
