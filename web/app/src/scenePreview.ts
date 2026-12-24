import {
  DEFAULT_LONG_PRESS_MS,
  DEFAULT_SCREEN_H,
  DEFAULT_SCREEN_W,
  MAX_RGB_COLOR,
  type ButtonAction,
  type DeviceSummary,
  type DisplayProfileId,
  type DisplayProfileSpec,
  type SceneDocument,
  type TabDef,
  type WidgetDef,
} from "./types.ts";

export const DEFAULT_BG_RGB = 0x001e_293b;
export const DEFAULT_FG_RGB = 0x00f8_fafc;

export const DISPLAY_PROFILES: Readonly<Record<DisplayProfileId, DisplayProfileSpec>> = {
  "1024x600": {
    id: "1024x600",
    label: "1024×600 (LCD-5B)",
    boardName: "Waveshare LCD-5B",
    width: 1024,
    height: 600,
  },
  "800x480": {
    id: "800x480",
    label: "800×480 (LCD-5)",
    boardName: "Waveshare LCD-5",
    width: 800,
    height: 480,
  },
};

export function rgbU32ToHex(rgb: number | null | undefined, fallback: number): string {
  const safe =
    typeof rgb === "number" && Number.isFinite(rgb)
      ? Math.max(0, Math.min(MAX_RGB_COLOR, Math.round(rgb)))
      : fallback;
  return `#${safe.toString(16).padStart(6, "0").toUpperCase()}`;
}

export function hexToRgbU32(hex: string): number | null {
  const cleaned = hex.trim().replace(/^#/, "");
  if (!/^[0-9a-fA-F]{6}$/.test(cleaned)) {
    return null;
  }
  const parsed = Number.parseInt(cleaned, 16);
  if (!Number.isInteger(parsed) || parsed < 0 || parsed > MAX_RGB_COLOR) {
    return null;
  }
  return parsed;
}

function makeDefaultButton(
  id: string,
  label: string,
  row: number,
  col: number,
  bg_rgb: number
): WidgetDef {
  return {
    id,
    kind: "button",
    label,
    sublabel: null,
    row,
    col,
    row_span: 1,
    col_span: 1,
    bg_rgb,
    fg_rgb: 0x00f8_fafc,
    min_value: null,
    max_value: null,
    value: null,
    long_press_ms: DEFAULT_LONG_PRESS_MS,
  };
}

/**
 * Mirrors `default_phase1b_scene()` in `crates/cyd-hub/src/scene.rs` 1:1.
 * Used as the offline fallback before `GET /api/v1/scene` completes.
 */
export function createDefaultSceneDocument(): SceneDocument {
  const widgets: WidgetDef[] = [
    makeDefaultButton("btn_play_pause", "Play/Pause", 0, 0, 0x0025_63eb),
    makeDefaultButton("btn_prev", "Prev", 0, 1, 0x001e_293b),
    makeDefaultButton("btn_next", "Next", 0, 2, 0x001e_293b),
    makeDefaultButton("btn_stop", "Stop", 0, 3, 0x0099_1b1b),
    makeDefaultButton("btn_mute", "Mute", 1, 0, 0x00b4_5309),
    makeDefaultButton("btn_vol_down", "Vol -", 1, 1, 0x001e_293b),
    makeDefaultButton("btn_vol_up", "Vol +", 1, 2, 0x001e_293b),
    makeDefaultButton("btn_hold_ptt", "Hold PTT", 1, 3, 0x0005_9669),
    makeDefaultButton("btn_hotkey_copy", "Copy", 2, 0, 0x0033_4155),
    makeDefaultButton("btn_hotkey_paste", "Paste", 2, 1, 0x0033_4155),
    makeDefaultButton("btn_host_stats", "Stats", 2, 2, 0x000f_766e),
    makeDefaultButton("btn_cycle_target", "Target", 2, 3, 0x007c_3aed),
    {
      id: "slider_master",
      kind: "slider",
      label: "Master",
      sublabel: "50%",
      row: 0,
      col: 4,
      row_span: 3,
      col_span: 1,
      bg_rgb: 0x000f_172a,
      fg_rgb: 0x0038_bdf8,
      min_value: 0,
      max_value: 1000,
      value: 500,
      long_press_ms: null,
    },
    {
      id: "gauge_cpu",
      kind: "gauge",
      label: "CPU",
      sublabel: "0%",
      row: 3,
      col: 0,
      row_span: 1,
      col_span: 2,
      bg_rgb: 0x000f_172a,
      fg_rgb: 0x0022_c55e,
      min_value: 0,
      max_value: 1000,
      value: 0,
      long_press_ms: null,
    },
    {
      id: "gauge_ram",
      kind: "gauge",
      label: "RAM",
      sublabel: "0%",
      row: 3,
      col: 2,
      row_span: 1,
      col_span: 2,
      bg_rgb: 0x000f_172a,
      fg_rgb: 0x00a8_55f7,
      min_value: 0,
      max_value: 1000,
      value: 0,
      long_press_ms: null,
    },
    {
      id: "clock_main",
      kind: "clock",
      label: "UTC",
      sublabel: null,
      row: 3,
      col: 4,
      row_span: 1,
      col_span: 1,
      bg_rgb: 0x000f_172a,
      fg_rgb: 0x00e2_e8f0,
      min_value: null,
      max_value: null,
      value: null,
      long_press_ms: null,
    },
  ];

  const actions: Record<string, ButtonAction> = {
    btn_play_pause: { action: "agent", type: "media", data: "play_pause" },
    btn_prev: { action: "agent", type: "media", data: "previous" },
    btn_next: { action: "agent", type: "media", data: "next" },
    btn_stop: { action: "agent", type: "media", data: "stop" },
    btn_mute: { action: "agent", type: "media", data: "mute_toggle" },
    btn_vol_down: {
      action: "agent",
      type: "volume_step",
      data: { target: "master", delta: -50 },
    },
    btn_vol_up: {
      action: "agent",
      type: "volume_step",
      data: { target: "master", delta: 50 },
    },
    btn_hold_ptt: {
      action: "hold_key",
      keys: [{ physical: "f13" }],
      mods: ["shift"],
      ttl_ms: 15000,
    },
    btn_hotkey_copy: {
      action: "agent",
      type: "named_hotkey",
      data: { id: "edit.copy", press_or_tap: "tap" },
    },
    btn_hotkey_paste: {
      action: "agent",
      type: "named_hotkey",
      data: { id: "edit.paste", press_or_tap: "tap" },
    },
    btn_host_stats: { action: "agent", type: "get_stats" },
    btn_cycle_target: { action: "cycle_target" },
    slider_master: { action: "volume_slider", target: "master" },
  };

  return {
    revision: 1,
    name: "Phase 1B Standalone Deck",
    screen_w: DEFAULT_SCREEN_W,
    screen_h: DEFAULT_SCREEN_H,
    long_press_ms: DEFAULT_LONG_PRESS_MS,
    active_tab: "main",
    tabs: [
      {
        id: "main",
        title: "Main",
        scope: "global",
        cols: 5,
        rows: 4,
        widgets,
      },
    ],
    actions,
  };
}

export interface DeckCanvasContext {
  readonly scene: SceneDocument;
  readonly activeTab: TabDef;
  readonly selectedWidgetId: string | null;
  readonly activeTarget: string | null;
  readonly devices: readonly DeviceSummary[];
  readonly onSelectTab: (tabId: string) => void;
  readonly onSelectWidget: (widgetId: string) => void;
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

function computePercent(value: number | null, min: number | null, max: number | null): number {
  const lo = min ?? 0;
  const hi = max ?? 1000;
  const cur = value ?? lo;
  if (hi <= lo) {
    return 0;
  }
  return Math.max(0, Math.min(100, Math.round(((cur - lo) / (hi - lo)) * 100)));
}

/**
 * Detects any widgets in `tab` that share at least one grid cell.
 */
export function findOverlappingWidgetIds(tab: TabDef): Set<string> {
  const cols = Math.max(1, tab.cols);
  const rows = Math.max(1, tab.rows);
  const cellOwners = new Map<string, string[]>();
  const overlapping = new Set<string>();

  for (const w of tab.widgets) {
    const startR = Math.max(0, w.row);
    const endR = Math.min(rows, w.row + Math.max(1, w.row_span));
    const startC = Math.max(0, w.col);
    const endC = Math.min(cols, w.col + Math.max(1, w.col_span));
    for (let r = startR; r < endR; r++) {
      for (let c = startC; c < endC; c++) {
        const key = `${r},${c}`;
        const list = cellOwners.get(key);
        if (list) {
          list.push(w.id);
          for (const id of list) {
            overlapping.add(id);
          }
        } else {
          cellOwners.set(key, [w.id]);
        }
      }
    }
  }
  return overlapping;
}

export function renderDeckCanvas(container: HTMLElement, ctx: DeckCanvasContext): void {
  container.replaceChildren();

  const screenW = Math.max(1, ctx.scene.screen_w || DEFAULT_SCREEN_W);
  const screenH = Math.max(1, ctx.scene.screen_h || DEFAULT_SCREEN_H);
  const activeDevice = ctx.devices.find((d) => d.connected) ?? ctx.devices[0];

  const bezel = el("div", "deck-bezel");

  const boardName =
    screenW === 1024 && screenH === 600
      ? "Waveshare LCD-5B"
      : screenW === 800 && screenH === 480
        ? "Waveshare LCD-5"
        : "Custom Deck";

  const bezelMeta = el("div", "deck-bezel-meta");
  bezelMeta.append(
    el("span", "mono-label", `${boardName} · ${screenW}×${screenH} RGB565`),
    el(
      "span",
      "mono-label",
      `rev ${ctx.scene.revision} · tab "${ctx.activeTab.id}" (${ctx.activeTab.cols}×${ctx.activeTab.rows}, ${ctx.activeTab.widgets.length} widgets)`
    )
  );

  const screen = el("div", "deck-screen");
  screen.style.aspectRatio = `${screenW} / ${screenH}`;

  // Top Chrome bar (§5.1)
  const chrome = el("div", "deck-chrome");
  const chromeLeft = el("div", "deck-chrome-group");

  const targetPill = el(
    "span",
    "chrome-pill target",
    `TARGET: ${ctx.activeTarget ?? "unassigned"}`
  );
  targetPill.setAttribute("data-chrome-target", "true");
  chromeLeft.appendChild(targetPill);

  // Interactive tab pills inside the hardware chrome strip
  ctx.scene.tabs.forEach((tab) => {
    const isCurrent = tab.id === ctx.activeTab.id;
    const pill = el("button", `chrome-pill chrome-tab-btn${isCurrent ? " tab-active" : ""}`, tab.title);
    pill.type = "button";
    pill.title = `Switch canvas to tab "${tab.id}" (${tab.scope})`;
    pill.addEventListener("click", () => ctx.onSelectTab(tab.id));
    chromeLeft.appendChild(pill);
  });

  const chromeRight = el("div", "deck-chrome-group");
  const now = new Date();
  const xportPill = el("span", "chrome-pill", buildChromeTransportLabel(activeDevice));
  xportPill.setAttribute("data-chrome-transport", "true");
  const pwrPill = el("span", "chrome-pill", buildChromePowerLabel(activeDevice));
  pwrPill.setAttribute("data-chrome-power", "true");
  const clockPill = el("span", "chrome-pill mono-val", `${formatUtcClock(now)} UTC`);
  clockPill.setAttribute("data-live-utc-clock", "true");
  chromeRight.append(xportPill, pwrPill, clockPill);
  chrome.append(chromeLeft, chromeRight);

  // Widget grid
  const cols = Math.max(1, ctx.activeTab.cols);
  const rows = Math.max(1, ctx.activeTab.rows);
  const overlappingIds = findOverlappingWidgetIds(ctx.activeTab);
  const grid = el("div", "deck-grid");
  grid.style.gridTemplateColumns = `repeat(${cols}, minmax(0, 1fr))`;
  grid.style.gridTemplateRows = `repeat(${rows}, minmax(0, 1fr))`;

  ctx.activeTab.widgets.forEach((widget) => {
    const isSelected = widget.id === ctx.selectedWidgetId;
    const isOverlapping = overlappingIds.has(widget.id);
    const outOfBounds =
      widget.col < 0 ||
      widget.row < 0 ||
      widget.col_span < 1 ||
      widget.row_span < 1 ||
      widget.col + widget.col_span > cols ||
      widget.row + widget.row_span > rows;

    const classes = [
      "deck-widget",
      `kind-${widget.kind}`,
      isSelected ? "selected" : "",
      outOfBounds ? "out-of-bounds" : "",
      isOverlapping ? "overlapping" : "",
    ]
      .filter(Boolean)
      .join(" ");

    const tile = el("button", classes);
    tile.type = "button";

    const safeCol = Math.max(0, Math.min(cols - 1, widget.col));
    const safeRow = Math.max(0, Math.min(rows - 1, widget.row));
    const safeColSpan = Math.max(1, Math.min(cols - safeCol, widget.col_span));
    const safeRowSpan = Math.max(1, Math.min(rows - safeRow, widget.row_span));

    tile.style.gridColumn = `${safeCol + 1} / span ${safeColSpan}`;
    tile.style.gridRow = `${safeRow + 1} / span ${safeRowSpan}`;
    tile.style.backgroundColor = rgbU32ToHex(widget.bg_rgb, DEFAULT_BG_RGB);
    tile.style.color = rgbU32ToHex(widget.fg_rgb, DEFAULT_FG_RGB);
    tile.setAttribute("aria-pressed", isSelected ? "true" : "false");
    tile.setAttribute("data-widget-id", widget.id);

    tile.addEventListener("click", () => ctx.onSelectWidget(widget.id));

    // Top-right badge cluster (OOB / OVERLAP / icon hash badge + bound action dot)
    const hasImg = typeof widget.img_hash16 === "string" && widget.img_hash16.length > 0;
    const hasAction = Object.prototype.hasOwnProperty.call(ctx.scene.actions, widget.id);

    if (hasImg || hasAction || outOfBounds || isOverlapping) {
      const badges = el("div", "widget-badges");
      if (outOfBounds) {
        badges.appendChild(el("span", "widget-badge badge-err", "OOB"));
      }
      if (isOverlapping) {
        const ovBadge = el("span", "widget-badge badge-warn", "OVERLAP");
        ovBadge.title = "This widget shares grid cells with another widget on this tab";
        badges.appendChild(ovBadge);
      }
      if (hasImg && widget.img_hash16) {
        const badge = el("span", "widget-badge badge-img", `IMG ${widget.img_hash16.slice(0, 4)}`);
        badge.title = `LVGL Asset hash16: ${widget.img_hash16}`;
        badges.appendChild(badge);
      }
      if (hasAction) {
        const dot = el("span", "widget-action-dot");
        dot.title = "Hub action bound";
        badges.appendChild(dot);
      }
      tile.appendChild(badges);
    }

    if (widget.kind === "button") {
      tile.appendChild(el("span", "widget-label", widget.label || "(untitled)"));
      if (widget.sublabel) {
        tile.appendChild(el("span", "widget-sublabel", widget.sublabel));
      }
    } else if (widget.kind === "slider") {
      const pct = computePercent(widget.value, widget.min_value, widget.max_value);
      const isHorizontal = safeColSpan > safeRowSpan;
      if (isHorizontal) {
        tile.classList.add("slider-horizontal");
      }

      const header = el("div", "slider-head");
      header.append(
        el("span", "widget-label", widget.label || "Slider"),
        el("span", "slider-pct mono-val", widget.sublabel || `${pct}%`)
      );

      const track = el("div", isHorizontal ? "slider-track-h" : "slider-track");
      const fill = el("div", isHorizontal ? "slider-fill-h" : "slider-fill");
      if (isHorizontal) {
        fill.style.width = `${pct}%`;
      } else {
        fill.style.height = `${pct}%`;
      }
      fill.style.backgroundColor = rgbU32ToHex(widget.fg_rgb, DEFAULT_FG_RGB);

      const thumb = el("div", isHorizontal ? "slider-thumb-h" : "slider-thumb");
      if (isHorizontal) {
        thumb.style.left = `calc(${pct}% - 6px)`;
      } else {
        thumb.style.bottom = `calc(${pct}% - 6px)`;
      }
      track.append(fill, thumb);

      tile.append(header, track);
    } else if (widget.kind === "gauge") {
      const pct = computePercent(widget.value, widget.min_value, widget.max_value);
      const rowHead = el("div", "gauge-head");
      rowHead.append(
        el("span", "widget-label", widget.label || "Gauge"),
        el("span", "gauge-val mono-val", widget.sublabel || `${pct}%`)
      );
      const bar = el("div", "gauge-bar");
      const fill = el("div", "gauge-fill");
      fill.style.width = `${pct}%`;
      fill.style.backgroundColor = rgbU32ToHex(widget.fg_rgb, DEFAULT_FG_RGB);
      bar.appendChild(fill);

      tile.append(rowHead, bar);
    } else if (widget.kind === "media_card") {
      const art = el("div", "media-card-art");
      art.setAttribute("aria-hidden", "true");
      art.textContent = hasImg && widget.img_hash16 ? widget.img_hash16.slice(0, 4).toUpperCase() : "ART";
      if (hasImg) {
        art.classList.add("has-asset");
      }

      const meta = el("div", "media-card-meta");
      meta.append(
        el("span", "media-card-title", widget.label || "Now Playing"),
        el("span", "media-card-sub", widget.sublabel || "No media active")
      );

      tile.append(art, meta);
    } else {
      const timeNode = el("span", "clock-time mono-val", formatUtcClock(now));
      timeNode.setAttribute("data-live-utc-clock", "short");
      tile.append(timeNode, el("span", "widget-sublabel", widget.label || "UTC"));
    }

    grid.appendChild(tile);
  });

  if (ctx.activeTab.widgets.length === 0) {
    const emptyGrid = el("div", "deck-grid-empty", 'Empty tab — click "+ Add Widget" to place controls.');
    emptyGrid.style.gridColumn = `1 / -1`;
    emptyGrid.style.gridRow = `1 / -1`;
    grid.appendChild(emptyGrid);
  }

  screen.append(chrome, grid);
  bezel.append(bezelMeta, screen);
  container.appendChild(bezel);
}

/**
 * Updates live telemetry pills in the deck chrome without touching inspector inputs.
 */
export function updateDeckChromeTelemetry(
  root: ParentNode,
  activeTarget: string | null,
  devices: readonly DeviceSummary[]
): void {
  const activeDevice = devices.find((d) => d.connected) ?? devices[0];
  const targetEl = root.querySelector<HTMLElement>("[data-chrome-target]");
  if (targetEl) {
    targetEl.textContent = `TARGET: ${activeTarget ?? "unassigned"}`;
  }
  const xportEl = root.querySelector<HTMLElement>("[data-chrome-transport]");
  if (xportEl) {
    xportEl.textContent = buildChromeTransportLabel(activeDevice);
  }
  const pwrEl = root.querySelector<HTMLElement>("[data-chrome-power]");
  if (pwrEl) {
    pwrEl.textContent = buildChromePowerLabel(activeDevice);
  }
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
