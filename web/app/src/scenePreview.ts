import type { IconService } from "./iconPicker.ts";
import { resolveLiveBinding } from "./ui.ts";
import {
  DEFAULT_LONG_PRESS_MS,
  DEFAULT_SCREEN_H,
  DEFAULT_SCREEN_W,
  MAX_RGB_COLOR,
  type AlignCross,
  type AlignMain,
  type ButtonAction,
  type CompositeNode,
  type CompositeNodeKind,
  type DeviceSummary,
  type DisplayProfileId,
  type DisplayProfileSpec,
  type IconSpec,
  type LiveStateSnapshot,
  type MetaWidgetTemplate,
  type SceneDocument,
  type TabDef,
  type WidgetDef,
  type WidgetKind,
} from "./types.ts";

export const DEFAULT_BG_RGB = 0x001e_293b;
export const DEFAULT_FG_RGB = 0x00f8_fafc;

export const HARDWARE_CHROME_H_PX = 48;
export const HARDWARE_GRID_PAD_PX = 12;
export const HARDWARE_GRID_GAP_PX = 10;

export const DND_MIME_DECK_WIDGET = "application/x-cyd-deck-widget";
export const DND_MIME_META_TEMPLATE = "application/x-cyd-meta-template";
export const DND_MIME_WIDGET_KIND = "application/x-cyd-widget-kind";
export const DND_MIME_STUDIO_NODE = "application/x-cyd-studio-node";
export const DND_MIME_PRIMITIVE = "application/x-cyd-primitive";

export type DeckDragPayload =
  | {
      readonly type: "move";
      readonly widgetId: string;
      readonly colSpan: number;
      readonly rowSpan: number;
      readonly grabColOffset: number;
      readonly grabRowOffset: number;
      readonly label: string;
    }
  | {
      readonly type: "template";
      readonly templateId: string;
      readonly colSpan: number;
      readonly rowSpan: number;
      readonly label: string;
    }
  | {
      readonly type: "widget-kind";
      readonly kind: WidgetKind;
      readonly colSpan: number;
      readonly rowSpan: number;
      readonly label: string;
    };

let activeDeckDrag: DeckDragPayload | null = null;

export function setActiveDeckDrag(payload: DeckDragPayload | null): void {
  activeDeckDrag = payload;
}

export function getActiveDeckDrag(): DeckDragPayload | null {
  return activeDeckDrag;
}

export type StudioDragPayload =
  | { readonly type: "node"; readonly idx: number }
  | { readonly type: "primitive"; readonly kind: CompositeNodeKind };

let activeStudioDrag: StudioDragPayload | null = null;
let activeStudioIntentPill: HTMLDivElement | null = null;
let studioDragCleanupBound = false;

export function hideStudioDropIntentPill(): void {
  if (activeStudioIntentPill) {
    activeStudioIntentPill.remove();
    activeStudioIntentPill = null;
  }
}

function ensureStudioDragWindowFallback(): void {
  if (studioDragCleanupBound || typeof window === "undefined") {
    return;
  }
  studioDragCleanupBound = true;
  const cleanup = (): void => {
    hideStudioDropIntentPill();
  };
  window.addEventListener("dragend", cleanup, true);
  window.addEventListener("drop", cleanup, true);
}

function showStudioDropIntentPill(
  text: string,
  valid: boolean,
  clientX: number,
  clientY: number
): void {
  ensureStudioDragWindowFallback();
  if (!activeStudioIntentPill) {
    activeStudioIntentPill = document.createElement("div");
    activeStudioIntentPill.className = "studio-drop-intent-pill mono-val";
    document.body.appendChild(activeStudioIntentPill);
  }
  activeStudioIntentPill.textContent = text;
  activeStudioIntentPill.classList.toggle("valid", valid);
  activeStudioIntentPill.classList.toggle("invalid", !valid);
  activeStudioIntentPill.style.left = `${Math.min(window.innerWidth - 220, clientX + 14)}px`;
  activeStudioIntentPill.style.top = `${Math.max(8, clientY - 30)}px`;
}

export function setActiveStudioDrag(payload: StudioDragPayload | null): void {
  activeStudioDrag = payload;
  if (payload === null) {
    hideStudioDropIntentPill();
  } else {
    ensureStudioDragWindowFallback();
  }
}

export function getActiveStudioDrag(): StudioDragPayload | null {
  return activeStudioDrag;
}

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

// --- Exact Hardware Card Geometry & Overflow Analyzer ---

export interface HardwareCardPixels {
  readonly cardW: number;
  readonly cardH: number;
  readonly cellW: number;
  readonly cellH: number;
}

/**
 * Computes exact physical card pixel dimensions matching LVGL's deck layout:
 * 48px top chrome bar, 12px outer grid padding, 10px inter-cell gap.
 */
export function computeHardwareCardPixels(
  screenW: number,
  screenH: number,
  tabCols: number,
  tabRows: number,
  colSpan: number,
  rowSpan: number
): HardwareCardPixels {
  const sw = Math.max(320, screenW || DEFAULT_SCREEN_W);
  const sh = Math.max(240, screenH || DEFAULT_SCREEN_H);
  const cols = Math.max(1, tabCols);
  const rows = Math.max(1, tabRows);
  const cs = Math.max(1, Math.min(cols, colSpan));
  const rs = Math.max(1, Math.min(rows, rowSpan));

  const availW = sw - 2 * HARDWARE_GRID_PAD_PX;
  const availH = sh - HARDWARE_CHROME_H_PX - 2 * HARDWARE_GRID_PAD_PX;
  const cellW = (availW - (cols - 1) * HARDWARE_GRID_GAP_PX) / cols;
  const cellH = (availH - (rows - 1) * HARDWARE_GRID_GAP_PX) / rows;

  const cardW = Math.max(40, Math.round(cs * cellW + (cs - 1) * HARDWARE_GRID_GAP_PX));
  const cardH = Math.max(40, Math.round(rs * cellH + (rs - 1) * HARDWARE_GRID_GAP_PX));
  return { cardW, cardH, cellW, cellH };
}

export interface CompositeOverflowIssue {
  readonly containerIdx: number;
  readonly axis: "width" | "height";
  readonly requiredPx: number;
  readonly availablePx: number;
  readonly message: string;
}

/**
 * Statically checks fixed `w_px` / `h_px` children + padding + gaps against a card's
 * exact hardware pixel budget to catch LVGL clipping before pushing to hardware.
 */
export function analyzeCompositeOverflow(
  nodes: readonly CompositeNode[],
  cardW: number,
  cardH: number
): CompositeOverflowIssue[] {
  if (nodes.length === 0) {
    return [];
  }
  const childrenMap: number[][] = Array.from({ length: nodes.length }, () => []);
  for (let i = 1; i < nodes.length; i++) {
    const p = nodes[i]?.parent_idx;
    if (typeof p === "number" && p >= 0 && p < i) {
      childrenMap[p]?.push(i);
    }
  }

  const issues: CompositeOverflowIssue[] = [];

  const checkContainer = (idx: number, availW: number, availH: number): void => {
    const node = nodes[idx];
    if (!node || (node.kind !== "row" && node.kind !== "col")) {
      return;
    }
    const padX = node.pad_x_px ?? node.pad_px ?? 0;
    const padY = node.pad_y_px ?? node.pad_px ?? 0;
    const gap = node.gap_px ?? 0;
    const innerW = Math.max(0, availW - 2 * padX);
    const innerH = Math.max(0, availH - 2 * padY);

    const kids = childrenMap[idx] ?? [];
    if (kids.length === 0) {
      return;
    }

    const totalGap = Math.max(0, kids.length - 1) * gap;
    const isRow = node.kind === "row";

    let fixedMainSum = totalGap;
    let totalGrow = 0;

    for (const cIdx of kids) {
      const child = nodes[cIdx];
      if (!child) continue;
      const g = child.grow ?? (child.kind === "spacer" ? 1 : 0);
      if (isRow) {
        if (typeof child.w_px === "number" && child.w_px > 0) {
          fixedMainSum += child.w_px;
        } else if (g > 0) {
          totalGrow += g;
        }
        if (typeof child.h_px === "number" && child.h_px > innerH) {
          issues.push({
            containerIdx: idx,
            axis: "height",
            requiredPx: child.h_px,
            availablePx: Math.round(innerH),
            message: `Node #${cIdx} height (${child.h_px}px) exceeds #${idx} inner height (${Math.round(innerH)}px)`,
          });
        }
      } else {
        if (typeof child.h_px === "number" && child.h_px > 0) {
          fixedMainSum += child.h_px;
        } else if (g > 0) {
          totalGrow += g;
        }
        if (typeof child.w_px === "number" && child.w_px > innerW) {
          issues.push({
            containerIdx: idx,
            axis: "width",
            requiredPx: child.w_px,
            availablePx: Math.round(innerW),
            message: `Node #${cIdx} width (${child.w_px}px) exceeds #${idx} inner width (${Math.round(innerW)}px)`,
          });
        }
      }
    }

    if (isRow && fixedMainSum > innerW + 1) {
      issues.push({
        containerIdx: idx,
        axis: "width",
        requiredPx: Math.round(fixedMainSum),
        availablePx: Math.round(innerW),
        message: `Row #${idx} children need ${Math.round(fixedMainSum)}px width (budget ${Math.round(innerW)}px)`,
      });
    } else if (!isRow && fixedMainSum > innerH + 1) {
      issues.push({
        containerIdx: idx,
        axis: "height",
        requiredPx: Math.round(fixedMainSum),
        availablePx: Math.round(innerH),
        message: `Col #${idx} children need ${Math.round(fixedMainSum)}px height (budget ${Math.round(innerH)}px)`,
      });
    }

    const remMain = Math.max(0, (isRow ? innerW : innerH) - fixedMainSum);
    for (const cIdx of kids) {
      const child = nodes[cIdx];
      if (!child || (child.kind !== "row" && child.kind !== "col")) continue;
      const g = child.grow ?? 0;
      const childW = isRow
        ? typeof child.w_px === "number" && child.w_px > 0
          ? child.w_px
          : g > 0 && totalGrow > 0
            ? (remMain * g) / totalGrow
            : innerW
        : typeof child.w_px === "number" && child.w_px > 0
          ? child.w_px
          : innerW;
      const childH = !isRow
        ? typeof child.h_px === "number" && child.h_px > 0
          ? child.h_px
          : g > 0 && totalGrow > 0
            ? (remMain * g) / totalGrow
            : innerH
        : typeof child.h_px === "number" && child.h_px > 0
          ? child.h_px
          : innerH;
      checkContainer(cIdx, childW, childH);
    }
  };

  checkContainer(0, cardW, cardH);
  return issues;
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
      bind: "audio.volume_level",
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
      bind: "sys.cpu_bar",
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
      bind: "sys.ram_bar",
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
    theme: "slate_dark",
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
  readonly highlightedWidgetIds?: ReadonlySet<string>;
  readonly activeTarget: string | null;
  readonly devices: readonly DeviceSummary[];
  readonly metaWidgets?: readonly MetaWidgetTemplate[];
  readonly selectedDeviceId?: string;
  readonly iconService?: IconService;
  readonly liveState?: LiveStateSnapshot | null;
  readonly previewActiveState?: boolean;
  readonly previewLiveData?: boolean;
  readonly onSelectTab: (tabId: string) => void;
  readonly onSelectWidget: (widgetId: string | null) => void;
  readonly onMoveWidget?: (widgetId: string, col: number, row: number) => void;
  readonly onSwapWidgets?: (fromWidgetId: string, targetWidgetId: string) => void;
  readonly onResizeWidget?: (widgetId: string, colSpan: number, rowSpan: number) => void;
  readonly onDropMetaTemplate?: (templateId: string, col: number, row: number) => void;
  readonly onDropWidgetKind?: (kind: WidgetKind, col: number, row: number) => void;
  readonly onContextMenuWidget?: (widgetId: string, evt: MouseEvent) => void;
  readonly onContextMenuCell?: (col: number, row: number, evt: MouseEvent) => void;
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

function formatLocalHmClock(now: Date): string {
  const hh = String(now.getHours()).padStart(2, "0");
  const mm = String(now.getMinutes()).padStart(2, "0");
  return `${hh}:${mm}`;
}

type ChromePowerTone =
  | "pwr-charging"
  | "pwr-ok"
  | "pwr-usb"
  | "pwr-warn"
  | "pwr-danger"
  | "pwr-muted";

interface ChromePowerPillState {
  readonly label: string;
  readonly tone: ChromePowerTone;
  readonly title: string;
}

function resolvePreviewDevice(
  devices: readonly DeviceSummary[],
  selectedDeviceId?: string
): DeviceSummary | undefined {
  if (selectedDeviceId) {
    const selectedConnected = devices.find(
      (d) => d.device_id === selectedDeviceId && d.connected
    );
    if (selectedConnected) {
      return selectedConnected;
    }
  }
  return devices.find((d) => d.connected) ?? devices[0];
}

function buildChromePowerPillState(device: DeviceSummary | undefined): ChromePowerPillState {
  const pwr = device?.connected ? device.latest_telemetry?.power : undefined;
  if (!pwr) {
    return {
      label: "PWR --",
      tone: "pwr-muted",
      title: "Waiting for connected device power telemetry",
    };
  }

  const voltageNote =
    pwr.voltage_mv !== null ? ` · ${(pwr.voltage_mv / 1000).toFixed(2)} V` : "";

  if (pwr.state_of_charge !== null) {
    const soc = Math.max(0, Math.min(100, Math.round(pwr.state_of_charge)));
    if (pwr.charging === true) {
      return {
        label: `CHG ${soc}%`,
        tone: "pwr-charging",
        title: `Battery charging (${soc}%${voltageNote})`,
      };
    }
    const tone: ChromePowerTone =
      soc >= 50 ? "pwr-ok" : soc >= 20 ? "pwr-warn" : "pwr-danger";
    return {
      label: `BAT ${soc}%`,
      tone,
      title: `Battery level ${soc}%${voltageNote}`,
    };
  }

  if (pwr.usb_bus_active) {
    return {
      label: "PWR USB",
      tone: "pwr-usb",
      title: `USB bus powered (no fuel gauge${voltageNote})`,
    };
  }

  return {
    label: "BAT",
    tone: "pwr-warn",
    title: `Untethered battery power (no fuel gauge${voltageNote})`,
  };
}

function applyChromePowerPill(pill: HTMLElement, state: ChromePowerPillState): void {
  pill.textContent = state.label;
  pill.title = state.title;
  pill.className = `chrome-pill chrome-power ${state.tone}`;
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

function computePercent(
  value: number | null | undefined,
  min: number | null | undefined,
  max: number | null | undefined
): number {
  const lo = min ?? 0;
  const hi = max ?? 1000;
  const cur = value ?? lo;
  if (hi <= lo) {
    return 0;
  }
  return Math.max(0, Math.min(100, Math.round(((cur - lo) / (hi - lo)) * 100)));
}

export function isGridRectFree(
  tab: TabDef,
  col: number,
  row: number,
  colSpan: number,
  rowSpan: number,
  ignoreWidgetId?: string
): boolean {
  const cols = Math.max(1, tab.cols);
  const rows = Math.max(1, tab.rows);
  if (col < 0 || row < 0 || colSpan < 1 || rowSpan < 1) {
    return false;
  }
  if (col + colSpan > cols || row + rowSpan > rows) {
    return false;
  }
  for (const w of tab.widgets) {
    if (ignoreWidgetId !== undefined && w.id === ignoreWidgetId) {
      continue;
    }
    const wColEnd = w.col + Math.max(1, w.col_span);
    const wRowEnd = w.row + Math.max(1, w.row_span);
    const overlapsX = col < wColEnd && col + colSpan > w.col;
    const overlapsY = row < wRowEnd && row + rowSpan > w.row;
    if (overlapsX && overlapsY) {
      return false;
    }
  }
  return true;
}

/**
 * Finds an equal-span swap candidate when dragging a widget onto another tile of the exact same dimensions.
 */
export function findSwapCandidate(
  tab: TabDef,
  movingWidgetId: string,
  targetCol: number,
  targetRow: number,
  colSpan: number,
  rowSpan: number
): WidgetDef | null {
  const overlapping: WidgetDef[] = [];
  for (const w of tab.widgets) {
    if (w.id === movingWidgetId) continue;
    const wColEnd = w.col + Math.max(1, w.col_span);
    const wRowEnd = w.row + Math.max(1, w.row_span);
    const overlapsX = targetCol < wColEnd && targetCol + colSpan > w.col;
    const overlapsY = targetRow < wRowEnd && targetRow + rowSpan > w.row;
    if (overlapsX && overlapsY) {
      overlapping.push(w);
    }
  }
  if (overlapping.length === 1) {
    const candidate = overlapping[0];
    if (
      candidate &&
      candidate.col_span === colSpan &&
      candidate.row_span === rowSpan
    ) {
      return candidate;
    }
  }
  return null;
}

function mapAlignMainToCss(val: AlignMain | null | undefined): string {
  switch (val) {
    case "center":
      return "center";
    case "end":
      return "flex-end";
    case "space_between":
      return "space-between";
    case "space_evenly":
      return "space-evenly";
    case "space_around":
      return "space-around";
    case "start":
    default:
      return "flex-start";
  }
}

function mapAlignCrossToCss(val: AlignCross | null | undefined): string {
  switch (val) {
    case "start":
      return "flex-start";
    case "end":
      return "flex-end";
    case "stretch":
      return "stretch";
    case "center":
    default:
      // LVGL `lvgl_scene.cpp` defaults cross-axis alignment to CENTER!
      return "center";
  }
}

export interface DropValidationResult {
  readonly valid: boolean;
  readonly label: string;
}

export interface CompositeRenderOptions {
  /** Pixel scale factor applied to explicit px sizes, gaps, padding, and fonts (1.0 in Studio hardware canvas!). */
  readonly scale?: number;
  /** Currently selected node index (Studio preview highlighting). */
  readonly selectedNodeIdx?: number | null;
  /** Enable click-to-select & unified HTML5 drag-and-drop (Studio mode). */
  readonly interactive?: boolean;
  /** Fallback card foreground color (24-bit RGB). */
  readonly defaultFgRgb?: number | null;
  /** Optional map of node object OR node id -> bound action check (Studio indicators). */
  readonly actions?: Readonly<Record<string, ButtonAction>>;
  /** Optional predicate checking if a node has a bound action (object-identity safe in Studio!). */
  readonly hasNodeAction?: (node: CompositeNode, idx: number) => boolean;
  /** Optional Lucide icon service for rendering crisp SVG icons inside composite nodes. */
  readonly iconService?: IconService;
  /** Optional LiveStateSnapshot for live data preview. */
  readonly liveState?: LiveStateSnapshot | null;
  /** When true, resolve `bind` fields using liveState (or sample fallback). */
  readonly previewLiveData?: boolean;
  /** When true, preview active_icon / active_label / active_bg_rgb / active_fg_rgb overrides. */
  readonly previewActiveState?: boolean;
  /** Drop validation callback (returns valid flag + floating intent pill text). */
  readonly validateDrop?: (
    source: StudioDragPayload,
    targetIdx: number,
    mode: "into" | "before" | "after"
  ) => DropValidationResult;
  /** Callback when a node is clicked in interactive mode. */
  readonly onSelectNode?: (nodeIdx: number) => void;
  /** Callback when a node is right-clicked in interactive mode. */
  readonly onContextMenuNode?: (nodeIdx: number, evt: MouseEvent) => void;
  /** Callback when a primitive is dropped onto a container node in interactive mode. */
  readonly onDropPrimitive?: (targetContainerIdx: number, kind: CompositeNodeKind) => void;
  /** Callback when a primitive is dropped before/after a node in interactive mode. */
  readonly onDropPrimitiveRelative?: (
    targetNodeIdx: number,
    position: "before" | "after",
    kind: CompositeNodeKind
  ) => void;
  /** Callback when an existing canvas/tree node is dropped into a container node. */
  readonly onMoveNodeInto?: (fromIdx: number, targetContainerIdx: number) => void;
  /** Callback when an existing canvas/tree node is dropped before/after another node. */
  readonly onMoveNodeRelative?: (
    fromIdx: number,
    targetNodeIdx: number,
    position: "before" | "after"
  ) => void;
}

const VALID_PRIMITIVE_KINDS: ReadonlySet<string> = new Set<CompositeNodeKind>([
  "row",
  "col",
  "button",
  "slider",
  "label",
  "image",
  "bar",
  "spacer",
]);

export function parseDraggedPrimitiveKind(dt: DataTransfer | null): CompositeNodeKind | null {
  if (activeStudioDrag?.type === "primitive") {
    return activeStudioDrag.kind;
  }
  if (!dt) {
    return null;
  }
  const raw = dt.getData(DND_MIME_PRIMITIVE) || dt.getData("text/plain") || "";
  const trimmed = raw.trim();
  return VALID_PRIMITIVE_KINDS.has(trimmed) ? (trimmed as CompositeNodeKind) : null;
}

function scaledPx(value: number, scale: number, minPx = 1): string {
  return `${Math.max(minPx, Math.round(value * scale))}px`;
}

function resolveEffectiveIcon(
  icon: IconSpec | undefined,
  activeIcon: IconSpec | undefined,
  isActive: boolean
): IconSpec | undefined {
  if (isActive && activeIcon && activeIcon.name) {
    return activeIcon;
  }
  return icon && icon.name ? icon : undefined;
}

/**
 * Recursively renders a flat pre-order `CompositeNode[]` tree with LVGL-exact flexbox parity.
 * Shared by both the proportionally scaled Deck Canvas and the 1:1 hardware-pixel Studio Stage.
 */
export function renderCompositeNodeTree(
  container: HTMLElement,
  nodes: readonly CompositeNode[],
  options: CompositeRenderOptions = {}
): void {
  container.replaceChildren();
  if (options.interactive === true) {
    hideStudioDropIntentPill();
  }
  const scale = options.scale ?? 1.0;
  const interactive = options.interactive === true;
  const previewActive = options.previewActiveState === true;
  const previewLive = options.previewLiveData === true;
  const defaultFg = rgbU32ToHex(options.defaultFgRgb, DEFAULT_FG_RGB);

  if (nodes.length === 0) {
    container.appendChild(el("div", "comp-empty", "Empty Composite"));
    return;
  }

  const childrenMap: number[][] = Array.from({ length: nodes.length }, () => []);
  for (let i = 1; i < nodes.length; i++) {
    const node = nodes[i];
    const p = node?.parent_idx;
    if (typeof p === "number" && Number.isInteger(p) && p >= 0 && p < i) {
      childrenMap[p]?.push(i);
    }
  }

  const showIntentPill = (text: string, valid: boolean, clientX: number, clientY: number): void => {
    if (!interactive) return;
    showStudioDropIntentPill(text, valid, clientX, clientY);
  };
  const hideIntentPill = (): void => {
    hideStudioDropIntentPill();
  };

  const clearNodeDropClasses = (nodeEl: HTMLElement): void => {
    nodeEl.classList.remove(
      "comp-drop-active",
      "comp-drop-invalid",
      "comp-drop-before-x",
      "comp-drop-after-x",
      "comp-drop-before-y",
      "comp-drop-after-y"
    );
  };

  const buildNodeEl = (idx: number, parentDir: "row" | "col" | null): HTMLElement => {
    const node = nodes[idx];
    if (!node) {
      return el("div", "comp-node");
    }

    const isRoot = idx === 0;
    const isSelected = interactive && options.selectedNodeIdx === idx;
    const isContainer = node.kind === "row" || node.kind === "col";
    const isInteractiveKind = node.kind === "button" || node.kind === "slider";
    const hasAction = options.hasNodeAction
      ? options.hasNodeAction(node, idx)
      : Boolean(node.id) &&
        options.actions !== undefined &&
        Object.prototype.hasOwnProperty.call(options.actions, node.id as string);
    const missingBindingWarn =
      interactive && isInteractiveKind && (!node.id || !hasAction);

    // Live data resolution
    const liveBound = previewLive
      ? resolveLiveBinding(node.bind, options.liveState, true)
      : null;

    const effectiveActive =
      previewActive || (liveBound?.active === true);

    const effBgRgb =
      effectiveActive && node.active_bg_rgb !== undefined ? node.active_bg_rgb : node.bg_rgb;
    const effFgRgb =
      effectiveActive && node.active_fg_rgb !== undefined ? node.active_fg_rgb : node.fg_rgb;
    const baseText =
      liveBound?.text !== undefined && (node.kind === "label" || node.kind === "button")
        ? liveBound.text
        : node.text;
    const effText =
      effectiveActive && node.active_label && node.active_label.length > 0
        ? node.active_label
        : baseText;
    const effIcon = resolveEffectiveIcon(node.icon, node.active_icon, effectiveActive);
    const isActiveStyled =
      effectiveActive &&
      (node.active_icon !== undefined ||
        (node.active_label !== undefined && node.active_label.length > 0) ||
        node.active_bg_rgb !== undefined ||
        node.active_fg_rgb !== undefined);

    const classes = [
      "comp-node",
      `comp-kind-${node.kind}`,
      isRoot ? "comp-root" : "",
      interactive ? "comp-interactive" : "",
      isSelected ? "comp-selected" : "",
      isActiveStyled ? "comp-active-preview" : "",
    ]
      .filter(Boolean)
      .join(" ");

    const nodeEl = el("div", classes);
    nodeEl.setAttribute("data-node-idx", String(idx));

    // Flex grow & sizing
    const grow = node.grow ?? (isRoot ? 1 : node.kind === "spacer" ? 1 : 0);
    if (isRoot) {
      nodeEl.style.width = "100%";
      nodeEl.style.height = "100%";
      nodeEl.style.flex = "1 1 100%";
    } else if (grow > 0) {
      nodeEl.style.flexGrow = String(grow);
      nodeEl.style.flexShrink = "1";
      nodeEl.style.flexBasis = "0%";
    } else {
      nodeEl.style.flexGrow = "0";
      nodeEl.style.flexShrink = node.w_px != null || node.h_px != null ? "0" : "1";
    }

    if (node.w_px != null && node.w_px > 0) {
      nodeEl.style.width = scaledPx(node.w_px, scale, 4);
      if (parentDir === "row" && grow === 0) {
        nodeEl.style.flexBasis = scaledPx(node.w_px, scale, 4);
      }
    }
    if (node.h_px != null && node.h_px > 0) {
      nodeEl.style.height = scaledPx(node.h_px, scale, 4);
      if (parentDir === "col" && grow === 0) {
        nodeEl.style.flexBasis = scaledPx(node.h_px, scale, 4);
      }
    }

    // Square 1:1 aspect ratio
    if (node.square === true) {
      nodeEl.style.aspectRatio = "1 / 1";
    }

    // Radius & Border
    if (typeof node.radius_px === "number" && node.radius_px >= 0) {
      nodeEl.style.borderRadius = `${Math.max(0, Math.round(node.radius_px * scale))}px`;
    }
    if (typeof node.border_px === "number" && node.border_px > 0) {
      const bpx = Math.max(1, Math.round(node.border_px * scale));
      const bCol = rgbU32ToHex(node.border_rgb, 0x0047_5569);
      nodeEl.style.border = `${bpx}px solid ${bCol}`;
    }

    // Per-axis padding (applies cleanly to containers, buttons, labels, images)
    if (node.pad_x_px != null || node.pad_y_px != null || node.pad_px != null) {
      const px = node.pad_x_px ?? node.pad_px ?? 0;
      const py = node.pad_y_px ?? node.pad_px ?? 0;
      if (px > 0 || py > 0) {
        nodeEl.style.padding = `${Math.round(py * scale)}px ${Math.round(px * scale)}px`;
      } else if (isContainer) {
        nodeEl.style.padding = "0px";
      }
    }

    if (interactive) {
      nodeEl.addEventListener("click", (evt) => {
        evt.stopPropagation();
        options.onSelectNode?.(idx);
      });

      if (options.onContextMenuNode) {
        nodeEl.addEventListener("contextmenu", (evt) => {
          evt.preventDefault();
          evt.stopPropagation();
          options.onContextMenuNode?.(idx, evt);
        });
      }

      if (!isRoot && (options.onMoveNodeInto || options.onMoveNodeRelative)) {
        nodeEl.draggable = true;
        nodeEl.addEventListener("dragstart", (evt) => {
          evt.stopPropagation();
          setActiveStudioDrag({ type: "node", idx });
          if (evt.dataTransfer) {
            evt.dataTransfer.effectAllowed = "move";
            evt.dataTransfer.setData(DND_MIME_STUDIO_NODE, String(idx));
          }
          nodeEl.classList.add("comp-dragging");
        });
        nodeEl.addEventListener("dragend", (evt) => {
          evt.stopPropagation();
          setActiveStudioDrag(null);
          hideIntentPill();
          nodeEl.classList.remove("comp-dragging");
        });
      }

      const computeCanvasDropMode = (evt: DragEvent): "into" | "before" | "after" => {
        if (isRoot) return "into";
        const rect = nodeEl.getBoundingClientRect();
        const axis = parentDir ?? "col";
        const ratio =
          axis === "row"
            ? (evt.clientX - rect.left) / Math.max(1, rect.width)
            : (evt.clientY - rect.top) / Math.max(1, rect.height);
        if (isContainer) {
          if (ratio < 0.25) return "before";
          if (ratio > 0.75) return "after";
          return "into";
        }
        return ratio < 0.5 ? "before" : "after";
      };

      nodeEl.addEventListener("dragover", (evt) => {
        const drag = activeStudioDrag;
        if (!drag) return;
        if (drag.type === "node" && drag.idx === idx) return;

        evt.preventDefault();
        evt.stopPropagation();
        const mode = computeCanvasDropMode(evt);
        const validation: DropValidationResult = options.validateDrop
          ? options.validateDrop(drag, idx, mode)
          : { valid: true, label: mode === "into" ? `Drop into #${idx}` : `Insert ${mode} #${idx}` };

        if (evt.dataTransfer) {
          evt.dataTransfer.dropEffect = !validation.valid
            ? "none"
            : drag.type === "node"
              ? "move"
              : "copy";
        }

        clearNodeDropClasses(nodeEl);
        if (!validation.valid) {
          nodeEl.classList.add("comp-drop-invalid");
        } else if (mode === "into") {
          nodeEl.classList.add("comp-drop-active");
        } else {
          const axis = parentDir ?? "col";
          nodeEl.classList.add(
            mode === "before"
              ? axis === "row"
                ? "comp-drop-before-x"
                : "comp-drop-before-y"
              : axis === "row"
                ? "comp-drop-after-x"
                : "comp-drop-after-y"
          );
        }
        showIntentPill(validation.label, validation.valid, evt.clientX, evt.clientY);
      });

      nodeEl.addEventListener("dragleave", (evt) => {
        if (evt.relatedTarget instanceof Node && nodeEl.contains(evt.relatedTarget)) {
          return;
        }
        evt.stopPropagation();
        clearNodeDropClasses(nodeEl);
        if (!(evt.relatedTarget instanceof Node) || !container.contains(evt.relatedTarget)) {
          hideIntentPill();
        }
      });

      nodeEl.addEventListener("drop", (evt) => {
        evt.preventDefault();
        evt.stopPropagation();
        const mode = computeCanvasDropMode(evt);
        clearNodeDropClasses(nodeEl);
        hideIntentPill();

        const drag = activeStudioDrag;
        const rawDraggedIdx = evt.dataTransfer?.getData(DND_MIME_STUDIO_NODE);
        const fromIdx =
          drag?.type === "node"
            ? drag.idx
            : rawDraggedIdx && /^\d+$/.test(rawDraggedIdx)
              ? Number.parseInt(rawDraggedIdx, 10)
              : null;
        const droppedKind =
          drag?.type === "primitive" ? drag.kind : parseDraggedPrimitiveKind(evt.dataTransfer);
        setActiveStudioDrag(null);

        if (fromIdx !== null && fromIdx > 0 && fromIdx !== idx) {
          if (options.validateDrop && !options.validateDrop({ type: "node", idx: fromIdx }, idx, mode).valid) {
            return;
          }
          if (mode === "into" && isContainer) {
            options.onMoveNodeInto?.(fromIdx, idx);
          } else if (!isRoot) {
            options.onMoveNodeRelative?.(fromIdx, idx, mode === "after" ? "after" : "before");
          }
          return;
        }

        if (droppedKind) {
          if (
            options.validateDrop &&
            !options.validateDrop({ type: "primitive", kind: droppedKind }, idx, mode).valid
          ) {
            return;
          }
          if (mode === "into" && isContainer) {
            options.onDropPrimitive?.(idx, droppedKind);
          } else if (!isRoot && options.onDropPrimitiveRelative) {
            options.onDropPrimitiveRelative(idx, mode === "after" ? "after" : "before", droppedKind);
          } else if (isContainer) {
            options.onDropPrimitive?.(idx, droppedKind);
          }
        }
      });
    }

    if (isContainer) {
      nodeEl.style.flexDirection = node.kind === "row" ? "row" : "column";
      nodeEl.style.justifyContent = mapAlignMainToCss(node.align_main);
      nodeEl.style.alignItems = mapAlignCrossToCss(node.align_cross);

      if (node.gap_px != null && node.gap_px > 0) {
        nodeEl.style.gap = scaledPx(node.gap_px, scale, 1);
      }
      if (effBgRgb != null) {
        nodeEl.style.backgroundColor = rgbU32ToHex(effBgRgb, DEFAULT_BG_RGB);
        if (node.radius_px == null) {
          nodeEl.style.borderRadius = `${Math.max(3, Math.round(6 * scale))}px`;
        }
      }

      const kids = childrenMap[idx] ?? [];
      if (kids.length === 0 && interactive) {
        nodeEl.appendChild(
          el("div", "comp-drop-hint", `${node.kind.toUpperCase()} · Drop here`)
        );
      } else {
        for (const childIdx of kids) {
          const childEl = buildNodeEl(childIdx, node.kind === "row" ? "row" : "col");
          // In LVGL, children with grow > 0 or containers without explicit cross size stretch cleanly when align_cross is unset/center for bars/containers
          const childNode = nodes[childIdx];
          if (
            childNode &&
            node.align_cross == null &&
            (childNode.kind === "row" ||
              childNode.kind === "col" ||
              (childNode.kind === "bar" && !childNode.vertical && node.kind === "col") ||
              (childNode.kind === "slider" && !childNode.vertical && node.kind === "col") ||
              (childNode.kind === "button" && node.kind === "col" && childNode.w_px == null))
          ) {
            childEl.style.alignSelf = "stretch";
          }
          nodeEl.appendChild(childEl);
        }
      }
    } else if (node.kind === "button") {
      const fgHex = rgbU32ToHex(effFgRgb, DEFAULT_FG_RGB);
      nodeEl.style.backgroundColor = rgbU32ToHex(effBgRgb, DEFAULT_BG_RGB);
      nodeEl.style.color = fgHex;
      const fs = node.font_size && node.font_size > 0 ? node.font_size : 16;
      nodeEl.style.fontSize = `${Math.max(8, Math.round(fs * scale))}px`;

      // Icon position (`left` | `top` | `right` | `bottom`)
      const iconPos = node.icon_pos ?? "left";
      nodeEl.style.flexDirection =
        iconPos === "top"
          ? "column"
          : iconPos === "bottom"
            ? "column-reverse"
            : iconPos === "right"
              ? "row-reverse"
              : "row";

      if (node.text_align) {
        nodeEl.style.textAlign = node.text_align;
        nodeEl.style.justifyContent =
          node.text_align === "left"
            ? "flex-start"
            : node.text_align === "right"
              ? "flex-end"
              : "center";
      }

      if (effIcon && options.iconService) {
        const iconHost = el("span", "comp-lucide-host");
        options.iconService.mountIcon(iconHost, effIcon, {
          scale,
          fallbackColorHex: fgHex,
          minPx: 11,
          maxPx: 56,
        });
        nodeEl.appendChild(iconHost);
      }

      const textVal = effText ?? (effIcon ? "" : node.id ?? "Button");
      if (textVal.length > 0) {
        const lbl = el(
          "span",
          `comp-btn-text${node.scroll_text ? " comp-scroll-marquee" : ""}`,
          textVal
        );
        nodeEl.appendChild(lbl);
      }

      if (node.img_hash16 && !effIcon) {
        const badge = el("span", "comp-micro-badge", "IMG");
        badge.title = `hash16: ${node.img_hash16}`;
        nodeEl.appendChild(badge);
      }
    } else if (node.kind === "slider") {
      const isVert = node.vertical === true;
      const val = liveBound?.numeric !== undefined ? liveBound.numeric : node.value;
      const pct = computePercent(val, node.min_value, node.max_value);
      const trackBg = rgbU32ToHex(effBgRgb, DEFAULT_BG_RGB);
      const fillFg = rgbU32ToHex(effFgRgb, 0x0038_bdf8);
      nodeEl.classList.add(isVert ? "comp-slider-v" : "comp-slider-h");

      const track = el("div", isVert ? "comp-slider-track-v" : "comp-slider-track-h");
      track.style.backgroundColor = trackBg;

      const fill = el("div", isVert ? "comp-slider-fill-v" : "comp-slider-fill-h");
      fill.style.backgroundColor = fillFg;
      if (isVert) fill.style.height = `${pct}%`;
      else fill.style.width = `${pct}%`;

      const thumb = el("div", isVert ? "comp-slider-thumb-v" : "comp-slider-thumb-h");
      if (isVert) thumb.style.bottom = `calc(${pct}% - 5px)`;
      else thumb.style.left = `calc(${pct}% - 5px)`;

      track.append(fill, thumb);
      nodeEl.appendChild(track);
    } else if (node.kind === "label") {
      const fs = node.font_size && node.font_size > 0 ? node.font_size : 16;
      const fgHex = effFgRgb != null ? rgbU32ToHex(effFgRgb, DEFAULT_FG_RGB) : defaultFg;
      nodeEl.style.fontSize = `${Math.max(8, Math.round(fs * scale))}px`;
      nodeEl.style.color = fgHex;
      if (effBgRgb != null) {
        nodeEl.style.backgroundColor = rgbU32ToHex(effBgRgb, DEFAULT_BG_RGB);
        if (node.pad_px == null && node.pad_x_px == null && node.pad_y_px == null) {
          nodeEl.style.padding = "1px 4px";
        }
        if (node.radius_px == null) {
          nodeEl.style.borderRadius = "4px";
        }
      }
      if (fs >= 24) {
        nodeEl.classList.add("comp-label-lg");
      }
      const iconPos = node.icon_pos ?? "left";
      nodeEl.style.flexDirection =
        iconPos === "top"
          ? "column"
          : iconPos === "bottom"
            ? "column-reverse"
            : iconPos === "right"
              ? "row-reverse"
              : "row";

      if (node.text_align) {
        nodeEl.style.textAlign = node.text_align;
        nodeEl.style.justifyContent =
          node.text_align === "center"
            ? "center"
            : node.text_align === "right"
              ? "flex-end"
              : "flex-start";
      }

      if (effIcon && options.iconService) {
        const iconHost = el("span", "comp-lucide-host");
        options.iconService.mountIcon(iconHost, effIcon, {
          scale,
          fallbackColorHex: fgHex,
          minPx: 10,
          maxPx: 36,
        });
        nodeEl.appendChild(iconHost);
      }

      const lblSpan = el(
        "span",
        `comp-label-text${node.scroll_text ? " comp-scroll-marquee" : ""}`,
        effText ?? node.id ?? "Label"
      );
      if (node.max_lines && node.max_lines > 1) {
        lblSpan.classList.add("comp-label-multiline");
        lblSpan.style.webkitLineClamp = String(node.max_lines);
      }
      nodeEl.appendChild(lblSpan);
    } else if (node.kind === "image") {
      const fgHex = rgbU32ToHex(effFgRgb, 0x0094_a3b8);
      nodeEl.style.backgroundColor = rgbU32ToHex(effBgRgb, DEFAULT_BG_RGB);
      nodeEl.style.color = fgHex;
      if (node.w_px == null && grow === 0) {
        nodeEl.style.width = scaledPx(48, scale, 22);
      }
      if (node.h_px == null && grow === 0) {
        nodeEl.style.height = scaledPx(48, scale, 22);
      }
      const fit = node.image_fit ?? "auto";
      nodeEl.setAttribute("data-image-fit", fit);

      const effImgHash = liveBound?.imgHash16 ?? node.img_hash16;
      if (effIcon && options.iconService) {
        const iconHost = el("span", "comp-lucide-host");
        options.iconService.mountIcon(iconHost, effIcon, {
          scale,
          fallbackColorHex: fgHex,
          minPx: 14,
          maxPx: 72,
        });
        nodeEl.appendChild(iconHost);
      } else {
        const hasHash = typeof effImgHash === "string" && effImgHash.length > 0;
        if (hasHash) {
          nodeEl.classList.add("has-asset");
        }
        const fitTag = fit !== "auto" ? ` · ${fit}` : "";
        const imgBadge = el(
          "span",
          "comp-img-badge",
          hasHash && effImgHash ? `IMG ${effImgHash.slice(0, 4).toUpperCase()}${fitTag}` : `IMG${fitTag}`
        );
        nodeEl.appendChild(imgBadge);
      }
    } else if (node.kind === "bar") {
      const isVert = node.vertical === true;
      const val = liveBound?.numeric !== undefined ? liveBound.numeric : node.value;
      const pct = computePercent(val, node.min_value, node.max_value);
      nodeEl.classList.add(isVert ? "comp-bar-v" : "comp-bar-h");
      if (!isVert && node.h_px == null && grow === 0) {
        nodeEl.style.height = scaledPx(8, scale, 5);
      }
      if (isVert && node.w_px == null && grow === 0) {
        nodeEl.style.width = scaledPx(10, scale, 6);
      }
      nodeEl.style.backgroundColor = rgbU32ToHex(effBgRgb, DEFAULT_BG_RGB);
      const fill = el("div", isVert ? "comp-bar-fill-v" : "comp-bar-fill-h");
      fill.style.backgroundColor = rgbU32ToHex(effFgRgb, 0x0038_bdf8);
      if (isVert) fill.style.height = `${pct}%`;
      else fill.style.width = `${pct}%`;
      nodeEl.appendChild(fill);
    } else {
      if (interactive) {
        nodeEl.appendChild(el("span", "comp-spacer-tag", "SPACER"));
      }
    }

    if (interactive && hasAction) {
      const dot = el("span", "comp-action-dot");
      dot.title = `Bound action on "${node.id ?? ""}"`;
      nodeEl.appendChild(dot);
    } else if (missingBindingWarn) {
      const warnDot = el("span", "comp-warn-dot");
      warnDot.title = !node.id
        ? "Interactive node has no Node ID"
        : "Interactive node has no bound action";
      nodeEl.appendChild(warnDot);
    }

    return nodeEl;
  };

  container.appendChild(buildNodeEl(0, null));
}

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

function pointToGridCell(
  gridEl: HTMLElement,
  clientX: number,
  clientY: number,
  cols: number,
  rows: number
): { col: number; row: number } {
  const rect = gridEl.getBoundingClientRect();
  const relX = Math.max(0, Math.min(rect.width - 1, clientX - rect.left));
  const relY = Math.max(0, Math.min(rect.height - 1, clientY - rect.top));
  const col = Math.max(0, Math.min(cols - 1, Math.floor((relX / Math.max(1, rect.width)) * cols)));
  const row = Math.max(0, Math.min(rows - 1, Math.floor((relY / Math.max(1, rect.height)) * rows)));
  return { col, row };
}

const activeScreenObservers = new WeakMap<HTMLElement, ResizeObserver>();

export function renderDeckCanvas(container: HTMLElement, ctx: DeckCanvasContext): void {
  const prevRo = activeScreenObservers.get(container);
  if (prevRo) {
    prevRo.disconnect();
    activeScreenObservers.delete(container);
  }
  container.replaceChildren();

  const screenW = Math.max(1, ctx.scene.screen_w || DEFAULT_SCREEN_W);
  const screenH = Math.max(1, ctx.scene.screen_h || DEFAULT_SCREEN_H);
  const activeDevice = resolvePreviewDevice(ctx.devices, ctx.selectedDeviceId);
  const previewActive = ctx.previewActiveState === true;
  const previewLive = ctx.previewLiveData === true;

  const bezel = el("div", "deck-bezel");

  const boardName =
    screenW === 1024 && screenH === 600
      ? "Waveshare LCD-5B"
      : screenW === 800 && screenH === 480
        ? "Waveshare LCD-5"
        : "Custom Deck";

  const modeTags: string[] = [];
  if (previewLive) modeTags.push("LIVE DATA");
  if (previewActive) modeTags.push("ACTIVE STATE");

  const bezelMeta = el("div", "deck-bezel-meta");
  bezelMeta.append(
    el(
      "span",
      "mono-label",
      `${boardName} · ${screenW}×${screenH}${modeTags.length > 0 ? ` · ${modeTags.join(" · ")}` : ""}`
    ),
    el(
      "span",
      "mono-label",
      `rev ${ctx.scene.revision} · "${ctx.activeTab.id}" (${ctx.activeTab.cols}×${ctx.activeTab.rows}, ${ctx.activeTab.widgets.length} widgets)`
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
  const pwrPill = el("span", "chrome-pill chrome-power");
  pwrPill.setAttribute("data-chrome-power", "true");
  applyChromePowerPill(pwrPill, buildChromePowerPillState(activeDevice));
  const clockPill = el("span", "chrome-pill chrome-clock mono-val", formatLocalHmClock(now));
  clockPill.setAttribute("data-chrome-clock", "local");
  clockPill.title = "Local time";
  chromeRight.append(xportPill, pwrPill, clockPill);
  chrome.append(chromeLeft, chromeRight);

  // Widget grid
  const cols = Math.max(1, ctx.activeTab.cols);
  const rows = Math.max(1, ctx.activeTab.rows);
  const overlappingIds = findOverlappingWidgetIds(ctx.activeTab);
  const grid = el("div", "deck-grid");
  grid.style.gridTemplateColumns = `repeat(${cols}, minmax(0, 1fr))`;
  grid.style.gridTemplateRows = `repeat(${rows}, minmax(0, 1fr))`;

  // Clicking empty grid space deselects; right-clicking opens cell context menu
  grid.addEventListener("click", (evt) => {
    if (evt.target === grid || (evt.target instanceof HTMLElement && evt.target.classList.contains("deck-grid-cell-guide"))) {
      ctx.onSelectWidget(null);
    }
  });
  if (ctx.onContextMenuCell) {
    grid.addEventListener("contextmenu", (evt) => {
      if (evt.target instanceof HTMLElement && evt.target.closest(".deck-widget")) {
        return;
      }
      evt.preventDefault();
      const cell = pointToGridCell(grid, evt.clientX, evt.clientY, cols, rows);
      ctx.onContextMenuCell?.(cell.col, cell.row, evt);
    });
  }

  for (let r = 0; r < rows; r++) {
    for (let c = 0; c < cols; c++) {
      const guide = el("div", "deck-grid-cell-guide");
      guide.style.gridColumn = `${c + 1} / span 1`;
      guide.style.gridRow = `${r + 1} / span 1`;
      guide.setAttribute("aria-hidden", "true");
      grid.appendChild(guide);
    }
  }

  // Live Drop-Zone / Resize / Swap Ghost Overlay
  const dropGhost = el("div", "deck-drop-ghost hidden");
  const dropGhostLabel = el("span", "deck-drop-ghost-label mono-val");
  dropGhost.appendChild(dropGhostLabel);
  grid.appendChild(dropGhost);

  const showDropGhost = (
    col: number,
    row: number,
    colSpan: number,
    rowSpan: number,
    valid: boolean,
    label: string,
    isSwap = false
  ): void => {
    const safeCol = Math.max(0, Math.min(cols - 1, col));
    const safeRow = Math.max(0, Math.min(rows - 1, row));
    const safeColSpan = Math.max(1, Math.min(cols - safeCol, colSpan));
    const safeRowSpan = Math.max(1, Math.min(rows - safeRow, rowSpan));
    dropGhost.style.gridColumn = `${safeCol + 1} / span ${safeColSpan}`;
    dropGhost.style.gridRow = `${safeRow + 1} / span ${safeRowSpan}`;
    dropGhost.classList.remove("hidden", "valid", "invalid", "swap");
    dropGhost.classList.add(isSwap ? "swap" : valid ? "valid" : "invalid");
    dropGhostLabel.textContent = label;
  };

  const hideDropGhost = (): void => {
    dropGhost.classList.add("hidden");
    dropGhost.classList.remove("valid", "invalid", "swap");
  };

  const hasDeckDragHandler =
    Boolean(ctx.onMoveWidget) || Boolean(ctx.onDropMetaTemplate) || Boolean(ctx.onDropWidgetKind);

  if (hasDeckDragHandler) {
    const resolveDragTarget = (evt: DragEvent) => {
      const payload = activeDeckDrag;
      if (!payload) return null;
      const cell = pointToGridCell(grid, evt.clientX, evt.clientY, cols, rows);
      const colSpan = Math.max(1, Math.min(cols, payload.colSpan));
      const rowSpan = Math.max(1, Math.min(rows, payload.rowSpan));
      const grabC = payload.type === "move" ? payload.grabColOffset : 0;
      const grabR = payload.type === "move" ? payload.grabRowOffset : 0;
      const targetCol = Math.max(0, Math.min(cols - colSpan, cell.col - grabC));
      const targetRow = Math.max(0, Math.min(rows - rowSpan, cell.row - grabR));
      const ignoreId = payload.type === "move" ? payload.widgetId : undefined;
      const free = isGridRectFree(ctx.activeTab, targetCol, targetRow, colSpan, rowSpan, ignoreId);
      const swapTarget =
        !free && payload.type === "move" && ctx.onSwapWidgets
          ? findSwapCandidate(ctx.activeTab, payload.widgetId, targetCol, targetRow, colSpan, rowSpan)
          : null;
      return {
        payload,
        col: swapTarget ? swapTarget.col : targetCol,
        row: swapTarget ? swapTarget.row : targetRow,
        colSpan,
        rowSpan,
        valid: free || swapTarget !== null,
        swapTarget,
      };
    };

    grid.addEventListener("dragover", (evt) => {
      const target = resolveDragTarget(evt);
      if (!target) return;
      evt.preventDefault();
      if (evt.dataTransfer) {
        evt.dataTransfer.dropEffect = target.valid
          ? target.payload.type === "move"
            ? "move"
            : "copy"
          : "none";
      }
      const badgeText = target.swapTarget
        ? `Swap with "${target.swapTarget.label || target.swapTarget.id}"`
        : target.valid
          ? `${target.payload.label} -> c${target.col},r${target.row} (${target.colSpan}×${target.rowSpan})`
          : `Occupied at c${target.col},r${target.row}`;
      showDropGhost(
        target.col,
        target.row,
        target.colSpan,
        target.rowSpan,
        target.valid,
        badgeText,
        target.swapTarget !== null
      );
    });

    grid.addEventListener("dragleave", (evt) => {
      const related = evt.relatedTarget as Node | null;
      if (related && grid.contains(related)) return;
      hideDropGhost();
    });

    grid.addEventListener("drop", (evt) => {
      const target = resolveDragTarget(evt);
      hideDropGhost();
      setActiveDeckDrag(null);
      if (!target) return;
      evt.preventDefault();
      if (!target.valid) return;
      if (target.payload.type === "move") {
        if (target.swapTarget) {
          ctx.onSwapWidgets?.(target.payload.widgetId, target.swapTarget.id);
        } else {
          ctx.onMoveWidget?.(target.payload.widgetId, target.col, target.row);
        }
      } else if (target.payload.type === "template") {
        ctx.onDropMetaTemplate?.(target.payload.templateId, target.col, target.row);
      } else if (target.payload.type === "widget-kind") {
        ctx.onDropWidgetKind?.(target.payload.kind, target.col, target.row);
      }
    });
  }

  // Compute exact proportional scale (`clientWidth / screenW`) for LVGL fidelity
  const initialEstWidth = Math.max(420, container.clientWidth - 24);
  const initialScale = Math.min(1.0, Math.max(0.38, initialEstWidth / screenW));
  const compositeMounts: Array<{
    readonly host: HTMLElement;
    readonly widget: WidgetDef;
    readonly effFgRgb: number | null;
  }> = [];

  const templateMap = new Map<string, MetaWidgetTemplate>();
  if (ctx.metaWidgets) {
    for (const tpl of ctx.metaWidgets) {
      templateMap.set(tpl.id, tpl);
    }
  }

  ctx.activeTab.widgets.forEach((widget) => {
    const isSelected = widget.id === ctx.selectedWidgetId;
    const isHighlighted = ctx.highlightedWidgetIds?.has(widget.id) === true;
    const isOverlapping = overlappingIds.has(widget.id);
    const outOfBounds =
      widget.col < 0 ||
      widget.row < 0 ||
      widget.col_span < 1 ||
      widget.row_span < 1 ||
      widget.col + widget.col_span > cols ||
      widget.row + widget.row_span > rows;

    const liveBound = previewLive
      ? resolveLiveBinding(widget.bind, ctx.liveState, true)
      : null;
    const effActive = previewActive || liveBound?.active === true;

    const effBgRgb =
      effActive && widget.active_bg_rgb !== undefined ? widget.active_bg_rgb : widget.bg_rgb;
    const effFgRgb =
      effActive && widget.active_fg_rgb !== undefined ? widget.active_fg_rgb : widget.fg_rgb;
    const baseLabel =
      liveBound?.text !== undefined && widget.kind !== "slider" && widget.kind !== "gauge"
        ? liveBound.text
        : widget.label;
    const effLabel =
      effActive && widget.active_label && widget.active_label.length > 0
        ? widget.active_label
        : baseLabel;
    const effIcon = resolveEffectiveIcon(widget.icon, widget.active_icon, effActive);
    const hasActiveStyle =
      effActive &&
      (widget.active_icon !== undefined ||
        (widget.active_label !== undefined && widget.active_label.length > 0) ||
        widget.active_bg_rgb !== undefined ||
        widget.active_fg_rgb !== undefined);

    const tplMatch = widget.template_id ? templateMap.get(widget.template_id) : undefined;
    const hasTemplateUpdate =
      widget.kind === "composite" &&
      tplMatch !== undefined &&
      typeof tplMatch.revision === "number" &&
      (widget.template_revision ?? 0) < tplMatch.revision;

    const classes = [
      "deck-widget",
      `kind-${widget.kind}`,
      isSelected ? "selected" : "",
      isHighlighted ? "shrink-blocked-highlight" : "",
      outOfBounds ? "out-of-bounds" : "",
      isOverlapping ? "overlapping" : "",
      hasActiveStyle ? "active-state-preview" : "",
    ]
      .filter(Boolean)
      .join(" ");

    const tile = el("div", classes);
    tile.setAttribute("role", "button");
    tile.tabIndex = 0;

    const safeCol = Math.max(0, Math.min(cols - 1, widget.col));
    const safeRow = Math.max(0, Math.min(rows - 1, widget.row));
    const safeColSpan = Math.max(1, Math.min(cols - safeCol, widget.col_span));
    const safeRowSpan = Math.max(1, Math.min(rows - safeRow, widget.row_span));

    const fgHex = rgbU32ToHex(effFgRgb, DEFAULT_FG_RGB);
    tile.style.gridColumn = `${safeCol + 1} / span ${safeColSpan}`;
    tile.style.gridRow = `${safeRow + 1} / span ${safeRowSpan}`;
    tile.style.backgroundColor = rgbU32ToHex(effBgRgb, DEFAULT_BG_RGB);
    tile.style.color = fgHex;
    if (typeof widget.radius_px === "number") {
      tile.style.borderRadius = `${Math.max(0, Math.round(widget.radius_px * initialScale))}px`;
    }
    if (typeof widget.border_px === "number" && widget.border_px > 0) {
      const bCol = rgbU32ToHex(widget.border_rgb, 0x0047_5569);
      tile.style.border = `${Math.max(1, Math.round(widget.border_px * initialScale))}px solid ${bCol}`;
    }

    tile.setAttribute("aria-pressed", isSelected ? "true" : "false");
    tile.setAttribute("data-widget-id", widget.id);

    tile.addEventListener("click", (evt) => {
      evt.stopPropagation();
      ctx.onSelectWidget(widget.id);
    });
    tile.addEventListener("keydown", (evt) => {
      if (evt.key === "Enter" || evt.key === " ") {
        evt.preventDefault();
        ctx.onSelectWidget(widget.id);
      }
    });
    if (ctx.onContextMenuWidget) {
      tile.addEventListener("contextmenu", (evt) => {
        evt.preventDefault();
        evt.stopPropagation();
        ctx.onSelectWidget(widget.id);
        ctx.onContextMenuWidget?.(widget.id, evt);
      });
    }

    if (ctx.onMoveWidget) {
      tile.draggable = true;
      tile.addEventListener("dragstart", (evt) => {
        const rect = tile.getBoundingClientRect();
        const relX = Math.max(0, evt.clientX - rect.left);
        const relY = Math.max(0, evt.clientY - rect.top);
        const grabColOffset = Math.max(
          0,
          Math.min(safeColSpan - 1, Math.floor((relX / Math.max(1, rect.width)) * safeColSpan))
        );
        const grabRowOffset = Math.max(
          0,
          Math.min(safeRowSpan - 1, Math.floor((relY / Math.max(1, rect.height)) * safeRowSpan))
        );
        setActiveDeckDrag({
          type: "move",
          widgetId: widget.id,
          colSpan: safeColSpan,
          rowSpan: safeRowSpan,
          grabColOffset,
          grabRowOffset,
          label: widget.label || widget.id,
        });
        if (evt.dataTransfer) {
          evt.dataTransfer.effectAllowed = "move";
          evt.dataTransfer.setData(DND_MIME_DECK_WIDGET, widget.id);
        }
        tile.classList.add("is-dragging");
      });
      tile.addEventListener("dragend", () => {
        setActiveDeckDrag(null);
        hideDropGhost();
        tile.classList.remove("is-dragging");
      });
    }

    // Top-right badge cluster
    const hasImg = typeof widget.img_hash16 === "string" && widget.img_hash16.length > 0;
    const hasCompositeAction =
      widget.kind === "composite" &&
      Array.isArray(widget.nodes) &&
      widget.nodes.some(
        (n) =>
          typeof n.id === "string" && Object.prototype.hasOwnProperty.call(ctx.scene.actions, n.id)
      );
    const hasAction =
      Object.prototype.hasOwnProperty.call(ctx.scene.actions, widget.id) || hasCompositeAction;

    if (
      hasImg ||
      hasAction ||
      outOfBounds ||
      isOverlapping ||
      widget.kind === "composite" ||
      hasTemplateUpdate
    ) {
      const badges = el("div", "widget-badges");
      if (outOfBounds) {
        badges.appendChild(el("span", "widget-badge badge-err", "OOB"));
      }
      if (isOverlapping) {
        const ovBadge = el("span", "widget-badge badge-warn", "OVERLAP");
        ovBadge.title = "This widget shares grid cells with another widget on this tab";
        badges.appendChild(ovBadge);
      }
      if (hasTemplateUpdate) {
        const updBadge = el("span", "widget-badge badge-update", "UPDATE");
        updBadge.title = `Template "${widget.template_id ?? ""}" has a newer revision (rev ${tplMatch?.revision ?? 0}) available`;
        badges.appendChild(updBadge);
      }
      if (widget.kind === "composite") {
        const metaBadge = el("span", "widget-badge badge-meta", "META");
        metaBadge.title = widget.template_id
          ? `Composite meta-widget (${widget.template_id})`
          : "Composite meta-widget";
        badges.appendChild(metaBadge);
      }
      if (hasImg && widget.img_hash16 && !effIcon) {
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

    if (widget.kind === "composite") {
      const compHost = el("div", "deck-composite-host");
      renderCompositeNodeTree(compHost, widget.nodes ?? [], {
        scale: initialScale,
        interactive: false,
        defaultFgRgb: effFgRgb,
        actions: ctx.scene.actions,
        iconService: ctx.iconService,
        liveState: ctx.liveState,
        previewLiveData: previewLive,
        previewActiveState: previewActive,
      });
      compositeMounts.push({ host: compHost, widget, effFgRgb });
      tile.appendChild(compHost);
    } else if (widget.kind === "button") {
      if (effIcon && ctx.iconService) {
        const iconHost = el("div", "widget-lucide-host");
        ctx.iconService.mountIcon(iconHost, effIcon, {
          scale: initialScale,
          fallbackColorHex: fgHex,
          minPx: 14,
          maxPx: 54,
        });
        tile.appendChild(iconHost);
      }
      if (effLabel || !effIcon) {
        tile.appendChild(el("span", "widget-label", effLabel || "(untitled)"));
      }
      if (widget.sublabel) {
        tile.appendChild(el("span", "widget-sublabel", widget.sublabel));
      }
    } else if (widget.kind === "slider") {
      const curVal = liveBound?.numeric !== undefined ? liveBound.numeric : widget.value;
      const pct = computePercent(curVal, widget.min_value, widget.max_value);
      const isHorizontal = safeColSpan > safeRowSpan;
      if (isHorizontal) {
        tile.classList.add("slider-horizontal");
      }

      const header = el("div", "slider-head");
      if (effIcon && ctx.iconService) {
        const iconHost = el("span", "widget-lucide-inline");
        ctx.iconService.mountIcon(iconHost, effIcon, {
          scale: initialScale * 0.85,
          fallbackColorHex: fgHex,
          minPx: 12,
          maxPx: 26,
        });
        header.appendChild(iconHost);
      }
      header.append(
        el("span", "widget-label", effLabel || "Slider"),
        el("span", "slider-pct mono-val", liveBound?.text ?? widget.sublabel ?? `${pct}%`)
      );

      const track = el("div", isHorizontal ? "slider-track-h" : "slider-track");
      const fill = el("div", isHorizontal ? "slider-fill-h" : "slider-fill");
      if (isHorizontal) fill.style.width = `${pct}%`;
      else fill.style.height = `${pct}%`;
      fill.style.backgroundColor = fgHex;

      const thumb = el("div", isHorizontal ? "slider-thumb-h" : "slider-thumb");
      if (isHorizontal) thumb.style.left = `calc(${pct}% - 6px)`;
      else thumb.style.bottom = `calc(${pct}% - 6px)`;
      track.append(fill, thumb);

      tile.append(header, track);
    } else if (widget.kind === "gauge") {
      const curVal = liveBound?.numeric !== undefined ? liveBound.numeric : widget.value;
      const pct = computePercent(curVal, widget.min_value, widget.max_value);
      const rowHead = el("div", "gauge-head");
      const leftHead = el("span", "gauge-head-left");
      if (effIcon && ctx.iconService) {
        const iconHost = el("span", "widget-lucide-inline");
        ctx.iconService.mountIcon(iconHost, effIcon, {
          scale: initialScale * 0.85,
          fallbackColorHex: fgHex,
          minPx: 12,
          maxPx: 24,
        });
        leftHead.appendChild(iconHost);
      }
      leftHead.appendChild(el("span", "widget-label", effLabel || "Gauge"));
      rowHead.append(
        leftHead,
        el("span", "gauge-val mono-val", liveBound?.text ?? widget.sublabel ?? `${pct}%`)
      );

      const bar = el("div", "gauge-bar");
      const fill = el("div", "gauge-fill");
      fill.style.width = `${pct}%`;
      fill.style.backgroundColor = fgHex;
      bar.appendChild(fill);

      tile.append(rowHead, bar);
    } else if (widget.kind === "media_card") {
      const art = el("div", "media-card-art");
      art.setAttribute("aria-hidden", "true");
      const mediaTitle = previewLive
        ? resolveLiveBinding("media.title", ctx.liveState, true)?.text
        : undefined;
      const mediaArtist = previewLive
        ? resolveLiveBinding("media.artist", ctx.liveState, true)?.text
        : undefined;
      const mediaArtHash =
        (previewLive ? resolveLiveBinding("media.art", ctx.liveState, false)?.imgHash16 : undefined) ??
        widget.img_hash16;

      if (effIcon && ctx.iconService) {
        art.classList.add("has-asset");
        ctx.iconService.mountIcon(art, effIcon, {
          fixedPx: 24,
          fallbackColorHex: fgHex,
        });
      } else {
        art.textContent =
          mediaArtHash ? mediaArtHash.slice(0, 4).toUpperCase() : "ART";
        if (mediaArtHash) {
          art.classList.add("has-asset");
        }
      }

      const meta = el("div", "media-card-meta");
      meta.append(
        el("span", "media-card-title", mediaTitle || effLabel || "Now Playing"),
        el("span", "media-card-sub", mediaArtist || widget.sublabel || "No media active")
      );

      tile.append(art, meta);
    } else {
      if (effIcon && ctx.iconService) {
        const iconHost = el("div", "widget-lucide-host");
        ctx.iconService.mountIcon(iconHost, effIcon, {
          scale: initialScale * 0.85,
          fallbackColorHex: fgHex,
          minPx: 12,
          maxPx: 28,
        });
        tile.appendChild(iconHost);
      }
      const timeNode = el("span", "clock-time mono-val", formatUtcClock(now));
      timeNode.setAttribute("data-live-utc-clock", "short");
      tile.append(timeNode, el("span", "widget-sublabel", effLabel || "UTC"));
    }

    // Bottom-right drag-resize handle on the selected widget
    if (isSelected && ctx.onResizeWidget) {
      const resizeHandle = el("div", "widget-resize-handle");
      resizeHandle.title = `Drag to resize span (currently ${widget.col_span}×${widget.row_span})`;
      resizeHandle.setAttribute("aria-label", "Resize widget span");

      let resizing = false;
      let resizePointerId: number | null = null;
      let pendingColSpan = safeColSpan;
      let pendingRowSpan = safeRowSpan;
      let pendingValid = true;

      resizeHandle.addEventListener("pointerdown", (evt: PointerEvent) => {
        if (evt.button !== 0 || resizing) return;
        evt.preventDefault();
        evt.stopPropagation();
        resizing = true;
        resizePointerId = evt.pointerId;
        tile.draggable = false;
        pendingColSpan = safeColSpan;
        pendingRowSpan = safeRowSpan;
        pendingValid = true;
        resizeHandle.classList.add("active");
        try {
          resizeHandle.setPointerCapture(evt.pointerId);
        } catch {
          // Ignore if unsupported.
        }
        showDropGhost(safeCol, safeRow, pendingColSpan, pendingRowSpan, true, `${pendingColSpan}×${pendingRowSpan}`);
      });

      resizeHandle.addEventListener("pointermove", (evt: PointerEvent) => {
        if (!resizing || evt.pointerId !== resizePointerId) return;
        evt.stopPropagation();
        const cell = pointToGridCell(grid, evt.clientX, evt.clientY, cols, rows);
        const nextColSpan = Math.max(1, Math.min(cols - safeCol, cell.col - safeCol + 1));
        const nextRowSpan = Math.max(1, Math.min(rows - safeRow, cell.row - safeRow + 1));
        const valid = isGridRectFree(ctx.activeTab, safeCol, safeRow, nextColSpan, nextRowSpan, widget.id);
        pendingColSpan = nextColSpan;
        pendingRowSpan = nextRowSpan;
        pendingValid = valid;
        showDropGhost(
          safeCol,
          safeRow,
          nextColSpan,
          nextRowSpan,
          valid,
          valid ? `Resize ${nextColSpan}×${nextRowSpan}` : `Blocked (${nextColSpan}×${nextRowSpan})`
        );
      });

      const finishResize = (evt: PointerEvent, commit: boolean): void => {
        if (!resizing || (resizePointerId !== null && evt.pointerId !== resizePointerId)) return;
        evt.stopPropagation();
        const pid = resizePointerId ?? evt.pointerId;
        resizing = false;
        resizePointerId = null;
        tile.draggable = Boolean(ctx.onMoveWidget);
        resizeHandle.classList.remove("active");
        hideDropGhost();
        try {
          if (resizeHandle.hasPointerCapture(pid)) {
            resizeHandle.releasePointerCapture(pid);
          }
        } catch {
          // Ignore release errors.
        }
        if (commit && pendingValid && (pendingColSpan !== widget.col_span || pendingRowSpan !== widget.row_span)) {
          ctx.onResizeWidget?.(widget.id, pendingColSpan, pendingRowSpan);
        }
      };

      resizeHandle.addEventListener("pointerup", (evt) => finishResize(evt, true));
      resizeHandle.addEventListener("pointercancel", (evt) => finishResize(evt, false));
      resizeHandle.addEventListener("lostpointercapture", (evt) => finishResize(evt, false));
      resizeHandle.addEventListener("click", (evt) => evt.stopPropagation());

      tile.appendChild(resizeHandle);
    }

    grid.appendChild(tile);
  });

  if (ctx.activeTab.widgets.length === 0) {
    const emptyGrid = el(
      "div",
      "deck-grid-empty",
      "Empty tab — drag a widget or Meta-Widget from the left sidebar onto any cell, or right-click to add."
    );
    emptyGrid.style.gridColumn = "1 / -1";
    emptyGrid.style.gridRow = "1 / -1";
    grid.appendChild(emptyGrid);
  }

  screen.append(chrome, grid);
  bezel.append(bezelMeta, screen);
  container.appendChild(bezel);

  // Dynamically re-scale composite cards to exact `screen.clientWidth / screenW` on mount & resize!
  if (compositeMounts.length > 0 && typeof ResizeObserver !== "undefined") {
    let lastScale = initialScale;
    const ro = new ResizeObserver(() => {
      const w = screen.clientWidth;
      if (w <= 0) return;
      const nextScale = Math.min(1.0, Math.max(0.35, w / screenW));
      if (Math.abs(nextScale - lastScale) < 0.03) return;
      lastScale = nextScale;
      for (const m of compositeMounts) {
        renderCompositeNodeTree(m.host, m.widget.nodes ?? [], {
          scale: nextScale,
          interactive: false,
          defaultFgRgb: m.effFgRgb,
          actions: ctx.scene.actions,
          iconService: ctx.iconService,
          liveState: ctx.liveState,
          previewLiveData: previewLive,
          previewActiveState: previewActive,
        });
      }
    });
    ro.observe(screen);
    activeScreenObservers.set(container, ro);
  }
}

export function updateDeckChromeTelemetry(
  root: ParentNode,
  activeTarget: string | null,
  devices: readonly DeviceSummary[],
  selectedDeviceId?: string
): void {
  const activeDevice = resolvePreviewDevice(devices, selectedDeviceId);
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
    applyChromePowerPill(pwrEl, buildChromePowerPillState(activeDevice));
  }
  const clockEl = root.querySelector<HTMLElement>("[data-chrome-clock]");
  if (clockEl) {
    const localHm = formatLocalHmClock(new Date());
    if (clockEl.textContent !== localHm) {
      clockEl.textContent = localHm;
    }
  }
}

export function tickPreviewClocks(root: ParentNode): void {
  const now = new Date();
  const localHm = formatLocalHmClock(now);
  root.querySelectorAll<HTMLElement>("[data-chrome-clock]").forEach((node) => {
    if (node.textContent !== localHm) {
      node.textContent = localHm;
    }
  });
  const shortTime = formatUtcClock(now);
  const fullTime = `${shortTime} UTC`;
  root.querySelectorAll<HTMLElement>("[data-live-utc-clock]").forEach((node) => {
    const nextText = node.getAttribute("data-live-utc-clock") === "short" ? shortTime : fullTime;
    if (node.textContent !== nextText) {
      node.textContent = nextText;
    }
  });
}
