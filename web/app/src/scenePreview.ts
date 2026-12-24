import type {
  DeviceSummary,
  DisplayProfileId,
  DisplayProfileSpec,
  ScenePreviewLayout,
  ScenePreviewWidget,
} from "./types.ts";

export const DISPLAY_PROFILES: Readonly<Record<DisplayProfileId, DisplayProfileSpec>> = {
  "1024x600": {
    id: "1024x600",
    label: "1024×600 (16:9.375)",
    boardName: "Waveshare LCD-5B (Primary)",
    width: 1024,
    height: 600,
    chromeHeightPx: 40,
    aspectRatioCss: "1024 / 600",
  },
  "800x480": {
    id: "800x480",
    label: "800×480 (5:3)",
    boardName: "Waveshare LCD-5 (Fallback)",
    width: 800,
    height: 480,
    chromeHeightPx: 36,
    aspectRatioCss: "800 / 480",
  },
};

/**
 * Mirrors `default_phase1b_scene()` in `crates/cyd-hub/src/scene.rs` 1:1:
 * 12 tactile buttons + vertical Master Volume slider + CPU/RAM telemetry gauges + UTC RTC clock.
 */
export const DEFAULT_PHASE1B_LAYOUT: ScenePreviewLayout = {
  name: "Phase 1B Standalone Deck",
  tabId: "main",
  tabTitle: "Main",
  cols: 5,
  rows: 4,
  defaultLongPressMs: 500,
  widgets: [
    // Row 0: Media transport (4 buttons)
    {
      id: "btn_play_pause",
      kind: "button",
      label: "Play/Pause",
      sublabel: "MEDIA",
      row: 0,
      col: 0,
      rowSpan: 1,
      colSpan: 1,
      bgHex: "#2563EB",
      fgHex: "#F8FAFC",
      minValue: null,
      maxValue: null,
      value: null,
      longPressMs: 500,
      actionSummary: "AgentCommand::Media(PlayPause)",
      capabilityHint: "media_control",
    },
    {
      id: "btn_prev",
      kind: "button",
      label: "Prev",
      sublabel: "TRACK",
      row: 0,
      col: 1,
      rowSpan: 1,
      colSpan: 1,
      bgHex: "#1E293B",
      fgHex: "#F8FAFC",
      minValue: null,
      maxValue: null,
      value: null,
      longPressMs: 500,
      actionSummary: "AgentCommand::Media(Previous)",
      capabilityHint: "media_control",
    },
    {
      id: "btn_next",
      kind: "button",
      label: "Next",
      sublabel: "TRACK",
      row: 0,
      col: 2,
      rowSpan: 1,
      colSpan: 1,
      bgHex: "#1E293B",
      fgHex: "#F8FAFC",
      minValue: null,
      maxValue: null,
      value: null,
      longPressMs: 500,
      actionSummary: "AgentCommand::Media(Next)",
      capabilityHint: "media_control",
    },
    {
      id: "btn_stop",
      kind: "button",
      label: "Stop",
      sublabel: "MEDIA",
      row: 0,
      col: 3,
      rowSpan: 1,
      colSpan: 1,
      bgHex: "#991B1B",
      fgHex: "#F8FAFC",
      minValue: null,
      maxValue: null,
      value: null,
      longPressMs: 500,
      actionSummary: "AgentCommand::Media(Stop)",
      capabilityHint: "media_control",
    },
    // Row 1: Audio & momentary hold (4 buttons)
    {
      id: "btn_mute",
      kind: "button",
      label: "Mute",
      sublabel: "TOGGLE",
      row: 1,
      col: 0,
      rowSpan: 1,
      colSpan: 1,
      bgHex: "#B45309",
      fgHex: "#F8FAFC",
      minValue: null,
      maxValue: null,
      value: null,
      longPressMs: 500,
      actionSummary: "AgentCommand::Media(MuteToggle)",
      capabilityHint: "media_control",
    },
    {
      id: "btn_vol_down",
      kind: "button",
      label: "Vol -",
      sublabel: "-5%",
      row: 1,
      col: 1,
      rowSpan: 1,
      colSpan: 1,
      bgHex: "#1E293B",
      fgHex: "#F8FAFC",
      minValue: null,
      maxValue: null,
      value: null,
      longPressMs: 500,
      actionSummary: "AgentCommand::VolumeStep(Master, -50)",
      capabilityHint: "volume_control",
    },
    {
      id: "btn_vol_up",
      kind: "button",
      label: "Vol +",
      sublabel: "+5%",
      row: 1,
      col: 2,
      rowSpan: 1,
      colSpan: 1,
      bgHex: "#1E293B",
      fgHex: "#F8FAFC",
      minValue: null,
      maxValue: null,
      value: null,
      longPressMs: 500,
      actionSummary: "AgentCommand::VolumeStep(Master, +50)",
      capabilityHint: "volume_control",
    },
    {
      id: "btn_hold_ptt",
      kind: "button",
      label: "Hold PTT",
      sublabel: "LEASED",
      row: 1,
      col: 3,
      rowSpan: 1,
      colSpan: 1,
      bgHex: "#059669",
      fgHex: "#F8FAFC",
      minValue: null,
      maxValue: null,
      value: null,
      longPressMs: 500,
      actionSummary: "HoldKey(Shift + F13, ttl 15s, stuck-key safe)",
      capabilityHint: "arbitrary_keyboard",
    },
    // Row 2: Allowlisted hotkeys & hub controls (4 buttons)
    {
      id: "btn_hotkey_copy",
      kind: "button",
      label: "Copy",
      sublabel: "ALLOWLIST",
      row: 2,
      col: 0,
      rowSpan: 1,
      colSpan: 1,
      bgHex: "#334155",
      fgHex: "#F8FAFC",
      minValue: null,
      maxValue: null,
      value: null,
      longPressMs: 500,
      actionSummary: 'AgentCommand::NamedHotkey("edit.copy", Tap)',
      capabilityHint: "named_hotkeys",
    },
    {
      id: "btn_hotkey_paste",
      kind: "button",
      label: "Paste",
      sublabel: "ALLOWLIST",
      row: 2,
      col: 1,
      rowSpan: 1,
      colSpan: 1,
      bgHex: "#334155",
      fgHex: "#F8FAFC",
      minValue: null,
      maxValue: null,
      value: null,
      longPressMs: 500,
      actionSummary: 'AgentCommand::NamedHotkey("edit.paste", Tap)',
      capabilityHint: "named_hotkeys",
    },
    {
      id: "btn_host_stats",
      kind: "button",
      label: "Stats",
      sublabel: "TELEMETRY",
      row: 2,
      col: 2,
      rowSpan: 1,
      colSpan: 1,
      bgHex: "#0F766E",
      fgHex: "#F8FAFC",
      minValue: null,
      maxValue: null,
      value: null,
      longPressMs: 500,
      actionSummary: "AgentCommand::GetStats",
      capabilityHint: "health_telemetry",
    },
    {
      id: "btn_cycle_target",
      kind: "button",
      label: "Target",
      sublabel: "KVM CYCLE",
      row: 2,
      col: 3,
      rowSpan: 1,
      colSpan: 1,
      bgHex: "#7C3AED",
      fgHex: "#F8FAFC",
      minValue: null,
      maxValue: null,
      value: null,
      longPressMs: 500,
      actionSummary: "HubAction::CycleTarget (new interactions only)",
      capabilityHint: "hub_routing",
    },
    // Column 4 (spanning rows 0..3): Live Master Volume Slider
    {
      id: "slider_master_vol",
      kind: "slider",
      label: "Master",
      sublabel: "50%",
      row: 0,
      col: 4,
      rowSpan: 3,
      colSpan: 1,
      bgHex: "#0F172A",
      fgHex: "#38BDF8",
      minValue: 0,
      maxValue: 1000,
      value: 500,
      longPressMs: null,
      actionSummary: "VolumeSlider(Master, 0..=1000 per-mille)",
      capabilityHint: "volume_control",
    },
    // Row 3: Telemetry & Clock strip
    {
      id: "gauge_cpu",
      kind: "gauge",
      label: "CPU",
      sublabel: "0%",
      row: 3,
      col: 0,
      rowSpan: 1,
      colSpan: 2,
      bgHex: "#0F172A",
      fgHex: "#22C55E",
      minValue: 0,
      maxValue: 100,
      value: 24,
      longPressMs: null,
      actionSummary: "Telemetry Gauge (Hub WidgetPatch target)",
      capabilityHint: "health_telemetry",
    },
    {
      id: "gauge_ram",
      kind: "gauge",
      label: "RAM",
      sublabel: "0%",
      row: 3,
      col: 2,
      rowSpan: 1,
      colSpan: 2,
      bgHex: "#0F172A",
      fgHex: "#A855F7",
      minValue: 0,
      maxValue: 100,
      value: 41,
      longPressMs: null,
      actionSummary: "Telemetry Gauge (Hub WidgetPatch target)",
      capabilityHint: "health_telemetry",
    },
    {
      id: "clock_rtc",
      kind: "clock",
      label: "UTC",
      sublabel: null,
      row: 3,
      col: 4,
      rowSpan: 1,
      colSpan: 1,
      bgHex: "#0F172A",
      fgHex: "#E2E8F0",
      minValue: null,
      maxValue: null,
      value: null,
      longPressMs: null,
      actionSummary: "Local PCF85063 RTC (Hub UTC + POSIX TZ synced)",
      capabilityHint: "offline_local",
    },
  ],
};

export interface ScenePreviewContext {
  readonly layout: ScenePreviewLayout;
  readonly profileId: DisplayProfileId;
  readonly selectedWidgetId: string;
  readonly previewSliderValue: number;
  readonly sceneRevision: number | null;
  readonly activeTarget: string | null;
  readonly devices: readonly DeviceSummary[];
  readonly resyncDeviceId: string;
  readonly resyncBusy: boolean;
  readonly onSelectProfile: (profileId: DisplayProfileId) => void;
  readonly onSelectWidget: (widgetId: string) => void;
  readonly onPreviewSliderChange: (value: number) => void;
  readonly onSelectResyncDevice: (deviceId: string) => void;
  readonly onResyncScene: (deviceId: string) => void;
}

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

function formatUtcClock(now: Date): string {
  const hh = String(now.getUTCHours()).padStart(2, "0");
  const mm = String(now.getUTCMinutes()).padStart(2, "0");
  const ss = String(now.getUTCSeconds()).padStart(2, "0");
  return `${hh}:${mm}:${ss}`;
}

function buildChromePowerLabel(device: DeviceSummary | undefined): string {
  const pwr = device?.latest_telemetry?.power;
  if (!pwr) {
    return "PWR: --";
  }
  if (pwr.state_of_charge !== null) {
    return pwr.charging === true ? `BAT ${pwr.state_of_charge}% CHG` : `BAT ${pwr.state_of_charge}%`;
  }
  return pwr.usb_bus_active ? "USB HOST" : "PWR: N/A";
}

function buildChromeTransportLabel(device: DeviceSummary | undefined): string {
  if (!device || !device.connected) {
    return "OFFLINE";
  }
  if (device.transport === "Usb") {
    return "USB";
  }
  if (device.transport === "Wifi") {
    const rssi = device.latest_telemetry?.wifi_rssi_dbm;
    return rssi !== null && rssi !== undefined ? `WI-FI ${rssi}dBm` : "WI-FI";
  }
  return "LINK";
}

export function renderScenePreview(container: HTMLElement, ctx: ScenePreviewContext): void {
  container.replaceChildren();

  const profile = DISPLAY_PROFILES[ctx.profileId];
  const connectedDevices = ctx.devices.filter((d) => d.connected);
  const activeDevice =
    connectedDevices.find((d) => d.device_id === ctx.resyncDeviceId) ?? connectedDevices[0];

  // Top toolbar: Resolution switcher + Push/Resync Scene control
  const toolbar = el("div", "scene-toolbar");

  const profileGroup = el("div", "segmented-group");
  profileGroup.setAttribute("role", "group");
  profileGroup.setAttribute("aria-label", "Display resolution profile");

  (Object.keys(DISPLAY_PROFILES) as DisplayProfileId[]).forEach((pid) => {
    const spec = DISPLAY_PROFILES[pid];
    const btn = el("button", "segmented-btn", spec.label);
    btn.type = "button";
    btn.setAttribute("aria-pressed", pid === ctx.profileId ? "true" : "false");
    btn.addEventListener("click", () => ctx.onSelectProfile(pid));
    profileGroup.appendChild(btn);
  });

  const resyncControls = el("div", "scene-resync-controls");

  if (connectedDevices.length > 0) {
    const select = el("select", "compact-select");
    select.setAttribute("aria-label", "Select connected deck for scene resync");
    connectedDevices.forEach((dev) => {
      const opt = el("option", undefined, `${dev.name} (${dev.device_id})`);
      opt.value = dev.device_id;
      opt.selected = dev.device_id === (activeDevice?.device_id ?? "");
      select.appendChild(opt);
    });
    select.addEventListener("change", () => ctx.onSelectResyncDevice(select.value));
    resyncControls.appendChild(select);
  }

  const targetDevId = activeDevice?.device_id ?? "";
  const resyncBtn = el(
    "button",
    "btn btn-primary",
    ctx.resyncBusy ? "Pushing Scene…" : "Push / Resync Scene"
  );
  resyncBtn.type = "button";
  resyncBtn.disabled = ctx.resyncBusy || !targetDevId;
  resyncBtn.title = targetDevId
    ? `POST /api/v1/devices/${targetDevId}/scene/resync`
    : "Connect a deck to push/resync the active scene";
  resyncBtn.addEventListener("click", () => {
    if (targetDevId) {
      ctx.onResyncScene(targetDevId);
    }
  });
  resyncControls.appendChild(resyncBtn);

  toolbar.append(profileGroup, resyncControls);

  // Split layout: proportional hardware canvas + widget inspector
  const split = el("div", "scene-workspace");

  // Left: Hardware Bezel + Proportional Screen
  const stage = el("div", "deck-stage");
  const bezel = el("div", "deck-bezel");

  const bezelMeta = el("div", "deck-bezel-meta");
  bezelMeta.append(
    el("span", "mono-label", `${profile.boardName} · ${profile.width}×${profile.height} RGB565`),
    el(
      "span",
      "mono-label",
      `rev ${ctx.sceneRevision ?? 1} · ${ctx.layout.cols}×${ctx.layout.rows} grid`
    )
  );

  const screen = el("div", "deck-screen");
  screen.style.aspectRatio = profile.aspectRatioCss;

  // Top Chrome bar (§5.1: 40px pinned bar)
  const chrome = el("div", "deck-chrome");
  const chromeLeft = el("div", "deck-chrome-group");
  const targetPill = el(
    "span",
    "chrome-pill target",
    `TARGET: ${ctx.activeTarget ?? "unassigned"}`
  );
  const tabPill = el("span", "chrome-pill tab-active", ctx.layout.tabTitle);
  chromeLeft.append(targetPill, tabPill);

  const chromeRight = el("div", "deck-chrome-group");
  const now = new Date();
  const clockPill = el("span", "chrome-pill mono-val", `${formatUtcClock(now)} UTC`);
  clockPill.setAttribute("data-live-utc-clock", "true");
  const xportPill = el("span", "chrome-pill", buildChromeTransportLabel(activeDevice));
  const pwrPill = el("span", "chrome-pill", buildChromePowerLabel(activeDevice));
  chromeRight.append(xportPill, pwrPill, clockPill);
  chrome.append(chromeLeft, chromeRight);

  // Widget grid
  const grid = el("div", "deck-grid");
  grid.style.gridTemplateColumns = `repeat(${ctx.layout.cols}, minmax(0, 1fr))`;
  grid.style.gridTemplateRows = `repeat(${ctx.layout.rows}, minmax(0, 1fr))`;

  ctx.layout.widgets.forEach((widget) => {
    const isSelected = widget.id === ctx.selectedWidgetId;
    const tile = el("button", `deck-widget kind-${widget.kind}${isSelected ? " selected" : ""}`);
    tile.type = "button";
    tile.style.gridColumn = `${widget.col + 1} / span ${widget.colSpan}`;
    tile.style.gridRow = `${widget.row + 1} / span ${widget.rowSpan}`;
    tile.style.backgroundColor = widget.bgHex;
    tile.style.color = widget.fgHex;
    tile.setAttribute("aria-pressed", isSelected ? "true" : "false");
    tile.setAttribute("data-widget-id", widget.id);

    tile.addEventListener("click", () => ctx.onSelectWidget(widget.id));

    if (widget.kind === "button") {
      const labelEl = el("span", "widget-label", widget.label);
      tile.appendChild(labelEl);
      if (widget.sublabel) {
        tile.appendChild(el("span", "widget-sublabel", widget.sublabel));
      }
    } else if (widget.kind === "slider") {
      const pct = Math.round(
        ((ctx.previewSliderValue - (widget.minValue ?? 0)) /
          Math.max(1, (widget.maxValue ?? 1000) - (widget.minValue ?? 0))) *
          100
      );
      const header = el("div", "slider-head");
      header.append(
        el("span", "widget-label", widget.label),
        el("span", "slider-pct mono-val", `${pct}%`)
      );

      const track = el("div", "slider-track");
      const fill = el("div", "slider-fill");
      fill.style.height = `${pct}%`;
      fill.style.backgroundColor = widget.fgHex;
      const thumb = el("div", "slider-thumb");
      thumb.style.bottom = `calc(${pct}% - 6px)`;
      track.append(fill, thumb);

      tile.append(header, track);
    } else if (widget.kind === "gauge") {
      const val = widget.value ?? 0;
      const maxVal = widget.maxValue ?? 100;
      const pct = Math.max(0, Math.min(100, Math.round((val / Math.max(1, maxVal)) * 100)));

      const rowHead = el("div", "gauge-head");
      rowHead.append(
        el("span", "widget-label", widget.label),
        el("span", "gauge-val mono-val", `${pct}%`)
      );
      const bar = el("div", "gauge-bar");
      const fill = el("div", "gauge-fill");
      fill.style.width = `${pct}%`;
      fill.style.backgroundColor = widget.fgHex;
      bar.appendChild(fill);

      tile.append(rowHead, bar);
    } else {
      const timeNode = el("span", "clock-time mono-val", formatUtcClock(now));
      timeNode.setAttribute("data-live-utc-clock", "short");
      tile.append(timeNode, el("span", "widget-sublabel", widget.label));
    }

    grid.appendChild(tile);
  });

  screen.append(chrome, grid);
  bezel.append(bezelMeta, screen);
  stage.appendChild(bezel);

  // Right: Widget Metadata Inspector
  const inspector = el("aside", "widget-inspector");
  inspector.setAttribute("aria-label", "Widget Inspector");

  const selectedWidget: ScenePreviewWidget | undefined =
    ctx.layout.widgets.find((w) => w.id === ctx.selectedWidgetId) ?? ctx.layout.widgets[0];

  const inspHead = el("div", "inspector-head");
  inspHead.append(
    el("span", "inspector-kicker", "Widget Inspector"),
    el("h3", "inspector-title", selectedWidget ? selectedWidget.label : "No widget selected")
  );
  inspector.appendChild(inspHead);

  if (selectedWidget) {
    const dl = el("dl", "inspector-list");

    const addRow = (term: string, val: string, mono = false, swatchColor?: string): void => {
      const dt = el("dt", undefined, term);
      const dd = el("dd", mono ? "mono-val" : undefined);
      if (swatchColor) {
        const swatch = el("span", "color-swatch");
        swatch.style.backgroundColor = swatchColor;
        dd.appendChild(swatch);
      }
      dd.appendChild(document.createTextNode(val));
      dl.append(dt, dd);
    };

    addRow("Widget ID", selectedWidget.id, true);
    addRow("Kind", selectedWidget.kind, true);
    addRow(
      "Grid Cell",
      `col ${selectedWidget.col}, row ${selectedWidget.row} (${selectedWidget.colSpan}×${selectedWidget.rowSpan})`,
      true
    );
    addRow("Background", selectedWidget.bgHex, true, selectedWidget.bgHex);
    addRow("Foreground", selectedWidget.fgHex, true, selectedWidget.fgHex);

    if (selectedWidget.minValue !== null && selectedWidget.maxValue !== null) {
      const currentVal =
        selectedWidget.kind === "slider" ? ctx.previewSliderValue : (selectedWidget.value ?? 0);
      addRow(
        "Range / Value",
        `${currentVal} (${selectedWidget.minValue}..${selectedWidget.maxValue})`,
        true
      );
    }

    if (selectedWidget.longPressMs !== null) {
      addRow("Long-Press", `${selectedWidget.longPressMs} ms`, true);
    }

    addRow("Hub Action", selectedWidget.actionSummary, true);
    addRow("Capability", selectedWidget.capabilityHint, true);

    inspector.appendChild(dl);

    if (selectedWidget.kind === "slider") {
      const previewCtrl = el("div", "inspector-slider-box");
      const label = el(
        "label",
        "inspector-slider-label",
        `Preview Level: ${Math.round(ctx.previewSliderValue / 10)}%`
      );
      const range = el("input", "inspector-range");
      range.type = "range";
      range.min = String(selectedWidget.minValue ?? 0);
      range.max = String(selectedWidget.maxValue ?? 1000);
      range.step = "10";
      range.value = String(ctx.previewSliderValue);
      range.addEventListener("input", () => {
        ctx.onPreviewSliderChange(Number.parseInt(range.value, 10));
      });
      previewCtrl.append(label, range);
      inspector.appendChild(previewCtrl);
    }

    const secNote = el(
      "p",
      "inspector-note",
      "Action bindings stay strictly on cyd-hub; only visual widget geometry and labels are encoded into wire CBOR for the low-trust ESP32 deck."
    );
    inspector.appendChild(secNote);
  }

  split.append(stage, inspector);
  container.append(toolbar, split);
}

/**
 * Updates live UTC clock nodes inside the deck preview without forcing a full DOM re-render.
 */
export function tickPreviewClocks(root: ParentNode): void {
  const now = new Date();
  const shortTime = formatUtcClock(now);
  const fullTime = `${shortTime} UTC`;
  root.querySelectorAll<HTMLElement>("[data-live-utc-clock]").forEach((node) => {
    node.textContent = node.getAttribute("data-live-utc-clock") === "short" ? shortTime : fullTime;
  });
}
