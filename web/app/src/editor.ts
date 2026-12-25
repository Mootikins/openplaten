import {
  buildIconAndStateSection,
  validateIconSpecClient,
  type IconService,
} from "./iconPicker.ts";
import {
  DEFAULT_BG_RGB,
  DEFAULT_FG_RGB,
  DISPLAY_PROFILES,
  DND_MIME_META_TEMPLATE,
  DND_MIME_WIDGET_KIND,
  findOverlappingWidgetIds,
  hexToRgbU32,
  isGridRectFree,
  renderDeckCanvas,
  rgbU32ToHex,
  setActiveDeckDrag,
  updateDeckChromeTelemetry,
} from "./scenePreview.ts";
import { createSplitHandle } from "./splitter.ts";
import {
  findFirstFreeRect,
  instantiateMetaWidgetForScene,
  validateCompositeNodesClient,
} from "./studio.ts";
import {
  DEFAULT_LONG_PRESS_MS,
  MAX_CLIENT_ASSET_BYTES,
  MAX_COLS_PER_TAB,
  MAX_COMPOSITE_NODES_PER_TAB,
  MAX_LABEL_LEN,
  MAX_NODES_PER_COMPOSITE,
  MAX_RGB_COLOR,
  MAX_ROWS_PER_TAB,
  MAX_TABS_PER_SCENE,
  MAX_WIDGET_ID_LEN,
  MAX_WIDGETS_PER_TAB,
  type AssetFormat,
  type AssetMetadata,
  type ButtonAction,
  type DeviceSummary,
  type DisplayProfileId,
  type MediaCmd,
  type MetaWidgetTemplate,
  type Modifier,
  type NamedPhysicalKey,
  type SceneDocument,
  type TabDef,
  type TabScope,
  type TargetSummary,
  type UploadAssetRequest,
  type VolumeTarget,
  type WidgetDef,
  type WidgetKind,
} from "./types.ts";

// --- Scene Utility & Validation Helpers ---

const utf8Encoder = new TextEncoder();

const MIN_I32 = -2_147_483_648;
const MAX_I32 = 2_147_483_647;
const MAX_LONG_PRESS_MS = 5000;

function utf8ByteLen(value: string): number {
  return utf8Encoder.encode(value).length;
}

function containsNul(value: string): boolean {
  return value.includes("\0");
}

function isValidI32(v: number): boolean {
  return Number.isInteger(v) && v >= MIN_I32 && v <= MAX_I32;
}

function isValidLongPressMs(v: number): boolean {
  return Number.isInteger(v) && v >= 0 && v <= MAX_LONG_PRESS_MS;
}

export function cloneScene(scene: SceneDocument): SceneDocument {
  return JSON.parse(JSON.stringify(scene)) as SceneDocument;
}

function canonicalStringify(value: unknown): string {
  if (value === null || typeof value !== "object") {
    return JSON.stringify(value);
  }
  if (Array.isArray(value)) {
    return `[${value.map((item) => canonicalStringify(item)).join(",")}]`;
  }
  const obj = value as Record<string, unknown>;
  const keys = Object.keys(obj)
    .filter((k) => obj[k] !== undefined)
    .sort();
  return `{${keys.map((k) => `${JSON.stringify(k)}:${canonicalStringify(obj[k])}`).join(",")}}`;
}

export function scenesEqual(a: SceneDocument, b: SceneDocument): boolean {
  return canonicalStringify(a) === canonicalStringify(b);
}

export function validateSceneClient(scene: SceneDocument): string[] {
  const errors: string[] = [];

  if (!scene.name || utf8ByteLen(scene.name) > MAX_LABEL_LEN) {
    errors.push(`Scene name must be 1..=${MAX_LABEL_LEN} UTF-8 bytes.`);
  }
  if (containsNul(scene.name)) {
    errors.push("Scene name cannot contain NUL characters.");
  }
  if (!Number.isInteger(scene.screen_w) || scene.screen_w < 1 || scene.screen_w > 4096) {
    errors.push("Screen width must be between 1 and 4096 px.");
  }
  if (!Number.isInteger(scene.screen_h) || scene.screen_h < 1 || scene.screen_h > 4096) {
    errors.push("Screen height must be between 1 and 4096 px.");
  }
  if (!isValidLongPressMs(scene.long_press_ms)) {
    errors.push(`Scene long_press_ms must be between 0 and ${MAX_LONG_PRESS_MS} ms.`);
  }
  if (scene.tabs.length < 1 || scene.tabs.length > MAX_TABS_PER_SCENE) {
    errors.push(`Tab count must be between 1 and ${MAX_TABS_PER_SCENE}.`);
  }

  const tabIds = new Set<string>();
  const widgetIds = new Set<string>();

  for (const tab of scene.tabs) {
    if (!tab.id || utf8ByteLen(tab.id) > MAX_WIDGET_ID_LEN) {
      errors.push(`Tab ID "${tab.id}" must be 1..=${MAX_WIDGET_ID_LEN} UTF-8 bytes.`);
    } else if (containsNul(tab.id)) {
      errors.push(`Tab ID "${tab.id}" cannot contain NUL characters.`);
    } else if (tabIds.has(tab.id)) {
      errors.push(`Duplicate tab ID "${tab.id}".`);
    } else {
      tabIds.add(tab.id);
    }

    if (!tab.title || utf8ByteLen(tab.title) > MAX_WIDGET_ID_LEN) {
      errors.push(`Tab "${tab.id}" title must be 1..=${MAX_WIDGET_ID_LEN} UTF-8 bytes.`);
    } else if (containsNul(tab.title)) {
      errors.push(`Tab "${tab.id}" title cannot contain NUL characters.`);
    }
    if (!Number.isInteger(tab.cols) || tab.cols < 1 || tab.cols > MAX_COLS_PER_TAB) {
      errors.push(`Tab "${tab.id}" columns must be in 1..=${MAX_COLS_PER_TAB}.`);
    }
    if (!Number.isInteger(tab.rows) || tab.rows < 1 || tab.rows > MAX_ROWS_PER_TAB) {
      errors.push(`Tab "${tab.id}" rows must be in 1..=${MAX_ROWS_PER_TAB}.`);
    }
    if (tab.widgets.length > MAX_WIDGETS_PER_TAB) {
      errors.push(
        `Tab "${tab.id}" has ${tab.widgets.length} widgets (max ${MAX_WIDGETS_PER_TAB}).`
      );
    }

    let totalCompositeNodes = 0;

    for (const w of tab.widgets) {
      if (!w.id || utf8ByteLen(w.id) > MAX_WIDGET_ID_LEN) {
        errors.push(`Widget ID "${w.id}" must be 1..=${MAX_WIDGET_ID_LEN} UTF-8 bytes.`);
      } else if (containsNul(w.id)) {
        errors.push(`Widget ID "${w.id}" cannot contain NUL characters.`);
      } else if (widgetIds.has(w.id)) {
        errors.push(`Duplicate widget ID "${w.id}".`);
      } else {
        widgetIds.add(w.id);
      }

      if (utf8ByteLen(w.label) > MAX_LABEL_LEN) {
        errors.push(`Widget "${w.id}" label exceeds ${MAX_LABEL_LEN} UTF-8 bytes.`);
      } else if (containsNul(w.label)) {
        errors.push(`Widget "${w.id}" label cannot contain NUL characters.`);
      }
      if (w.sublabel !== null && utf8ByteLen(w.sublabel) > MAX_LABEL_LEN) {
        errors.push(`Widget "${w.id}" sublabel exceeds ${MAX_LABEL_LEN} UTF-8 bytes.`);
      } else if (w.sublabel !== null && containsNul(w.sublabel)) {
        errors.push(`Widget "${w.id}" sublabel cannot contain NUL characters.`);
      }
      if (w.col_span < 1 || w.row_span < 1) {
        errors.push(`Widget "${w.id}" span must be >= 1.`);
      }
      if (w.col < 0 || w.col + w.col_span > tab.cols) {
        errors.push(
          `Widget "${w.id}" exceeds tab "${tab.id}" column bounds (${w.col}+${w.col_span} > ${tab.cols}).`
        );
      }
      if (w.row < 0 || w.row + w.row_span > tab.rows) {
        errors.push(
          `Widget "${w.id}" exceeds tab "${tab.id}" row bounds (${w.row}+${w.row_span} > ${tab.rows}).`
        );
      }
      if (w.bg_rgb !== null && (w.bg_rgb < 0 || w.bg_rgb > MAX_RGB_COLOR)) {
        errors.push(`Widget "${w.id}" bg_rgb out of 24-bit RGB range.`);
      }
      if (w.fg_rgb !== null && (w.fg_rgb < 0 || w.fg_rgb > MAX_RGB_COLOR)) {
        errors.push(`Widget "${w.id}" fg_rgb out of 24-bit RGB range.`);
      }
      if (w.min_value !== null && !isValidI32(w.min_value)) {
        errors.push(`Widget "${w.id}" min_value out of i32 range.`);
      }
      if (w.max_value !== null && !isValidI32(w.max_value)) {
        errors.push(`Widget "${w.id}" max_value out of i32 range.`);
      }
      if (w.value !== null && !isValidI32(w.value)) {
        errors.push(`Widget "${w.id}" value out of i32 range.`);
      }
      if (w.long_press_ms !== null && !isValidLongPressMs(w.long_press_ms)) {
        errors.push(`Widget "${w.id}" long_press_ms must be between 0 and ${MAX_LONG_PRESS_MS} ms.`);
      }
      if (w.min_value !== null && w.max_value !== null && w.min_value > w.max_value) {
        errors.push(`Widget "${w.id}" min_value (${w.min_value}) > max_value (${w.max_value}).`);
      }
      if (w.img_hash16 && !/^[0-9a-fA-F]{32}$/.test(w.img_hash16)) {
        errors.push(`Widget "${w.id}" img_hash16 must be 32 hex characters.`);
      }
      errors.push(...validateIconSpecClient(w.icon, `Widget "${w.id}" icon`));
      errors.push(...validateIconSpecClient(w.active_icon, `Widget "${w.id}" active_icon`));
      if (typeof w.active_label === "string") {
        if (utf8ByteLen(w.active_label) > MAX_LABEL_LEN || containsNul(w.active_label)) {
          errors.push(
            `Widget "${w.id}" active_label exceeds ${MAX_LABEL_LEN} UTF-8 bytes or contains NUL.`
          );
        }
      }
      if (
        typeof w.active_bg_rgb === "number" &&
        (w.active_bg_rgb < 0 || w.active_bg_rgb > MAX_RGB_COLOR)
      ) {
        errors.push(`Widget "${w.id}" active_bg_rgb out of 24-bit RGB range.`);
      }
      if (
        typeof w.active_fg_rgb === "number" &&
        (w.active_fg_rgb < 0 || w.active_fg_rgb > MAX_RGB_COLOR)
      ) {
        errors.push(`Widget "${w.id}" active_fg_rgb out of 24-bit RGB range.`);
      }
      if (
        w.template_id !== undefined &&
        w.template_id !== null &&
        (w.template_id.length === 0 ||
          utf8ByteLen(w.template_id) > MAX_WIDGET_ID_LEN ||
          containsNul(w.template_id))
      ) {
        errors.push(`Widget "${w.id}" template_id is invalid or out of bounds.`);
      }

      if (w.kind === "composite") {
        const compNodes = w.nodes ?? [];
        errors.push(...validateCompositeNodesClient(compNodes, widgetIds, `Widget "${w.id}"`));
        totalCompositeNodes += compNodes.length;
        if (totalCompositeNodes > MAX_COMPOSITE_NODES_PER_TAB) {
          errors.push(
            `Tab "${tab.id}" exceeds ${MAX_COMPOSITE_NODES_PER_TAB} total composite nodes (${totalCompositeNodes}).`
          );
        }
      } else if (w.nodes && w.nodes.length > 0) {
        errors.push(`Widget "${w.id}" has composite nodes but kind is "${w.kind}".`);
      }
    }
  }

  if (!tabIds.has(scene.active_tab)) {
    errors.push(`active_tab "${scene.active_tab}" does not match any tab ID.`);
  }

  for (const [actionWidgetId, act] of Object.entries(scene.actions)) {
    if (act.action === "switch_tab" && !tabIds.has(act.tab_id)) {
      errors.push(
        `Action for "${actionWidgetId}" targets deleted/missing tab "${act.tab_id}".`
      );
    }
  }

  return errors;
}

function isIdUsedByOtherWidget(scene: SceneDocument, self: WidgetDef, candidateId: string): boolean {
  for (const tab of scene.tabs) {
    for (const w of tab.widgets) {
      if (w !== self && w.id === candidateId) {
        return true;
      }
      if (w.nodes) {
        for (const n of w.nodes) {
          if (n.id === candidateId) {
            return true;
          }
        }
      }
    }
  }
  return false;
}

export function findFirstFreeCell(tab: TabDef): { row: number; col: number } {
  const occupied: boolean[][] = Array.from({ length: tab.rows }, () =>
    Array.from({ length: tab.cols }, () => false)
  );
  for (const w of tab.widgets) {
    for (let r = w.row; r < w.row + w.row_span; r++) {
      const rowArr = occupied[r];
      if (!rowArr) {
        continue;
      }
      for (let c = w.col; c < w.col + w.col_span; c++) {
        if (c >= 0 && c < tab.cols) {
          rowArr[c] = true;
        }
      }
    }
  }
  for (let r = 0; r < tab.rows; r++) {
    const rowArr = occupied[r];
    if (!rowArr) {
      continue;
    }
    for (let c = 0; c < tab.cols; c++) {
      if (!rowArr[c]) {
        return { row: r, col: c };
      }
    }
  }
  return { row: 0, col: 0 };
}

export function generateUniqueWidgetId(scene: SceneDocument, prefix = "btn_custom"): string {
  const used = new Set<string>();
  for (const tab of scene.tabs) {
    for (const w of tab.widgets) {
      used.add(w.id);
      if (w.nodes) {
        for (const n of w.nodes) {
          if (n.id) {
            used.add(n.id);
          }
        }
      }
    }
  }
  for (let n = 1; n < 10000; n++) {
    const candidate = `${prefix}_${n}`;
    if (!used.has(candidate)) {
      return candidate;
    }
  }
  return `${prefix}_${Date.now()}`;
}

export function generateUniqueTabId(scene: SceneDocument): string {
  const used = new Set(scene.tabs.map((t) => t.id));
  for (let n = 2; n < 1000; n++) {
    const candidate = `tab_${n}`;
    if (!used.has(candidate)) {
      return candidate;
    }
  }
  return `tab_${Date.now()}`;
}

export function arrayBufferToBase64(buffer: ArrayBuffer): string {
  const bytes = new Uint8Array(buffer);
  const chunkSize = 0x8000;
  const parts: string[] = [];
  for (let i = 0; i < bytes.length; i += chunkSize) {
    const slice = bytes.subarray(i, Math.min(i + chunkSize, bytes.length));
    let chunkStr = "";
    for (let j = 0; j < slice.length; j++) {
      chunkStr += String.fromCharCode(slice[j] ?? 0);
    }
    parts.push(chunkStr);
  }
  return btoa(parts.join(""));
}

// --- Action Classification & Formatting Helpers ---

type ActionCategory =
  | "none"
  | "media"
  | "volume_slider"
  | "volume_step"
  | "volume_set"
  | "named_hotkey"
  | "hold_key"
  | "launch_app"
  | "telemetry"
  | "switch_target"
  | "cycle_target"
  | "switch_tab"
  | "release_all"
  | "custom";

const MEDIA_CMD_OPTIONS: ReadonlyArray<readonly [MediaCmd, string]> = [
  ["play_pause", "Play / Pause"],
  ["play", "Play (Explicit)"],
  ["pause", "Pause (Explicit)"],
  ["stop", "Stop"],
  ["next", "Next Track"],
  ["previous", "Previous Track"],
  ["mute_toggle", "Mute Toggle"],
];

const TELEMETRY_CMD_OPTIONS: ReadonlyArray<
  readonly ["get_stats" | "get_master_volume" | "get_idle_ms" | "get_foreground_app", string]
> = [
  ["get_stats", "Refresh Host CPU/RAM Stats"],
  ["get_master_volume", "Query Master Volume"],
  ["get_idle_ms", "Query User Idle Time"],
  ["get_foreground_app", "Query Foreground Window"],
];

const HOLD_KEY_OPTIONS: ReadonlyArray<readonly [NamedPhysicalKey, string]> = [
  ["f13", "F13"],
  ["f14", "F14"],
  ["f15", "F15"],
  ["f16", "F16"],
  ["f17", "F17"],
  ["f18", "F18"],
  ["f19", "F19"],
  ["f20", "F20"],
  ["f21", "F21"],
  ["f22", "F22"],
  ["f23", "F23"],
  ["f24", "F24"],
  ["f1", "F1"],
  ["f2", "F2"],
  ["f3", "F3"],
  ["f4", "F4"],
  ["f5", "F5"],
  ["f6", "F6"],
  ["f7", "F7"],
  ["f8", "F8"],
  ["f9", "F9"],
  ["f10", "F10"],
  ["f11", "F11"],
  ["f12", "F12"],
  ["space", "Space"],
  ["enter", "Enter"],
  ["tab", "Tab"],
  ["escape", "Escape"],
  ["key_a", "A"],
  ["key_c", "C"],
  ["key_m", "M"],
  ["key_p", "P"],
  ["key_s", "S"],
  ["key_v", "V"],
  ["key_x", "X"],
  ["key_z", "Z"],
];

const MODIFIER_OPTIONS: ReadonlyArray<readonly [Modifier, string]> = [
  ["ctrl", "Ctrl"],
  ["shift", "Shift"],
  ["alt", "Alt"],
  ["meta", "Meta"],
  ["mod", "Mod (Ctrl/Cmd)"],
];

const NAMED_HOTKEY_PRESETS: readonly string[] = [
  "edit.copy",
  "edit.paste",
  "edit.cut",
  "edit.undo",
  "edit.redo",
  "edit.save",
  "obs.toggle_mute",
  "obs.toggle_record",
];

function classifyAction(action: ButtonAction | undefined): ActionCategory {
  if (!action) {
    return "none";
  }
  switch (action.action) {
    case "volume_slider":
      return "volume_slider";
    case "hold_key":
      return "hold_key";
    case "switch_target":
      return "switch_target";
    case "cycle_target":
      return "cycle_target";
    case "switch_tab":
      return "switch_tab";
    case "agent":
      switch (action.type) {
        case "media":
          return "media";
        case "volume_step":
          return "volume_step";
        case "volume_set":
          return "volume_set";
        case "named_hotkey":
          return "named_hotkey";
        case "launch_app":
          return "launch_app";
        case "get_stats":
        case "get_master_volume":
        case "get_idle_ms":
        case "get_foreground_app":
          return "telemetry";
        case "release_all":
          return "release_all";
        default:
          return "custom";
      }
  }
}

function actionCapabilityHint(action: ButtonAction | undefined): string {
  if (!action) {
    return "No Hub action bound";
  }
  switch (action.action) {
    case "volume_slider":
      return "Requires capability: volume_control";
    case "hold_key":
      return "Requires capability: arbitrary_keyboard (leased, stuck-key safe)";
    case "switch_target":
    case "cycle_target":
      return "Hub routing action (affects new interactions only)";
    case "switch_tab":
      return "Hub / deck navigation action";
    case "agent":
      switch (action.type) {
        case "media":
          return "Requires capability: media_control";
        case "volume_step":
        case "volume_set":
          return "Requires capability: volume_control";
        case "named_hotkey":
          return "Requires capability: named_hotkeys (Agent allowlist)";
        case "launch_app":
          return "Requires capability: approved_app_launch";
        case "get_stats":
        case "get_master_volume":
        case "get_idle_ms":
          return "Requires capability: health_telemetry";
        case "get_foreground_app":
          return "Requires capability: window_metadata";
        case "release_all":
          return "Always permitted (stuck-key safety)";
        case "hotkey":
        case "key_hold":
          return "Requires capability: arbitrary_keyboard";
        case "type_text":
          return "Requires capability: arbitrary_text";
        case "run_process":
          return "Requires capability: arbitrary_process";
        case "run_shell":
          return "Requires capability: shell_execution";
        case "key_release":
          return "Always permitted (lease release)";
      }
  }
}

function defaultActionForCategory(
  category: ActionCategory,
  scene: SceneDocument,
  targets: readonly TargetSummary[]
): ButtonAction | undefined {
  switch (category) {
    case "none":
      return undefined;
    case "media":
      return { action: "agent", type: "media", data: "play_pause" };
    case "volume_slider":
      return { action: "volume_slider", target: "master" };
    case "volume_step":
      return {
        action: "agent",
        type: "volume_step",
        data: { target: "master", delta: 50 },
      };
    case "volume_set":
      return {
        action: "agent",
        type: "volume_set",
        data: { target: "master", level_0_to_1000: 500 },
      };
    case "named_hotkey":
      return {
        action: "agent",
        type: "named_hotkey",
        data: { id: "edit.copy", press_or_tap: "tap" },
      };
    case "hold_key":
      return {
        action: "hold_key",
        keys: [{ physical: "f13" }],
        mods: ["shift"],
        ttl_ms: 15000,
      };
    case "launch_app":
      return {
        action: "agent",
        type: "launch_app",
        data: { id_or_name: "notepad" },
      };
    case "telemetry":
      return { action: "agent", type: "get_stats" };
    case "switch_target":
      return {
        action: "switch_target",
        target_id: targets[0]?.target_id ?? "local",
      };
    case "cycle_target":
      return { action: "cycle_target" };
    case "switch_tab":
      return {
        action: "switch_tab",
        tab_id: scene.tabs[0]?.id ?? "main",
      };
    case "release_all":
      return { action: "agent", type: "release_all" };
    case "custom":
      return undefined;
  }
}

function volumeTargetKind(t: VolumeTarget): "master" | "app" {
  return t === "master" ? "master" : "app";
}

function volumeTargetAppName(t: VolumeTarget): string {
  return t === "master" ? "" : t.app;
}

// --- DOM Helper ---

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

function formatByteSize(bytes: number): string {
  if (bytes >= 1024) {
    return `${(bytes / 1024).toFixed(1)} KiB`;
  }
  return `${bytes} B`;
}

// --- Interactive Deck Editor View ---

export interface DeckEditorCallbacks {
  readonly onPushScene: (scene: SceneDocument) => Promise<void>;
  readonly onRevertScene: () => void;
  readonly onUploadAsset: (req: UploadAssetRequest) => Promise<AssetMetadata>;
  readonly onResyncDevice: (deviceId: string) => void;
  readonly onEditCompositeInStudio: (widget: WidgetDef) => void;
}

const TAB_GRID_PRESETS: ReadonlyArray<readonly [number, number, string]> = [
  [4, 3, "4×3"],
  [5, 3, "5×3"],
  [6, 4, "6×4"],
  [8, 4, "8×4"],
  [8, 6, "8×6"],
];

const WIDGET_SPAN_PRESETS: ReadonlyArray<readonly [number, number, string]> = [
  [1, 1, "1×1"],
  [1, 2, "1×2"],
  [1, 3, "1×3"],
  [2, 1, "2×1"],
  [2, 2, "2×2"],
  [2, 3, "2×3"],
  [3, 1, "3×1"],
  [3, 2, "3×2"],
  [3, 3, "3×3"],
  [4, 2, "4×2"],
];

interface QuickWidgetSpec {
  readonly kind: WidgetKind;
  readonly label: string;
  readonly badge: string;
  readonly colSpan: number;
  readonly rowSpan: number;
}

const QUICK_WIDGET_PALETTE: readonly QuickWidgetSpec[] = [
  { kind: "button", label: "Button", badge: "BTN", colSpan: 1, rowSpan: 1 },
  { kind: "slider", label: "Slider", badge: "SLD", colSpan: 1, rowSpan: 2 },
  { kind: "gauge", label: "Gauge", badge: "GAG", colSpan: 2, rowSpan: 1 },
  { kind: "clock", label: "Clock", badge: "CLK", colSpan: 1, rowSpan: 1 },
  { kind: "media_card", label: "Media Card", badge: "MED", colSpan: 2, rowSpan: 1 },
];

export interface DeckEditorProps {
  readonly savedScene: SceneDocument;
  readonly draftScene: SceneDocument;
  readonly activeTabId: string;
  readonly selectedWidgetId: string | null;
  readonly assets: readonly AssetMetadata[];
  readonly metaWidgets: readonly MetaWidgetTemplate[];
  readonly devices: readonly DeviceSummary[];
  readonly targets: readonly TargetSummary[];
  readonly activeTarget: string | null;
  readonly connected: boolean;
  readonly pushBusy: boolean;
  readonly uploadBusy: boolean;
  readonly editorError: string | null;
  readonly resyncDeviceId: string;
  readonly resyncBusy: boolean;
  readonly iconService: IconService;
  readonly onDraftMutated: () => void;
  readonly onSelectTab: (tabId: string) => void;
  readonly onSelectWidget: (widgetId: string | null) => void;
  readonly onSelectedWidgetRenamed: (nextId: string) => void;
  readonly onSelectResyncDevice: (deviceId: string) => void;
  readonly onSetEditorError: (msg: string | null) => void;
}

export class DeckEditorView {
  private readonly callbacks: DeckEditorCallbacks;
  private props: DeckEditorProps;

  // Resizable 3-pane split widths (px)
  private leftSidebarW = 224;
  private rightInspectorW = 360;
  private previewActiveState = false;

  // Persistent sub-containers so typing in inputs never tears down inspector focus
  private readonly workspaceEl: HTMLDivElement;
  private readonly leftSidebarMount: HTMLElement;
  private readonly toolbarMount: HTMLDivElement;
  private readonly errorMount: HTMLDivElement;
  private readonly tabBarMount: HTMLDivElement;
  private readonly canvasHeaderMount: HTMLDivElement;
  private readonly canvasMount: HTMLDivElement;
  private readonly inspectorMount: HTMLElement;

  // Quick live-updated toolbar badges & resync mount
  private dirtyBadgeEl: HTMLSpanElement | null = null;
  private pushBtnEl: HTMLButtonElement | null = null;
  private revertBtnEl: HTMLButtonElement | null = null;
  private resyncControlsMount: HTMLDivElement | null = null;
  private widgetPickerSelect: HTMLSelectElement | null = null;
  private metaMenuOpen = false;
  private readonly handleOutsideClick: (evt: MouseEvent) => void;

  constructor(container: HTMLElement, initialProps: DeckEditorProps, callbacks: DeckEditorCallbacks) {
    this.props = initialProps;
    this.callbacks = callbacks;

    this.handleOutsideClick = (evt: MouseEvent) => {
      if (!this.metaMenuOpen) {
        return;
      }
      const target = evt.target as Node | null;
      if (target && this.canvasHeaderMount.contains(target)) {
        return;
      }
      this.metaMenuOpen = false;
      this.renderCanvasHeader();
    };
    document.addEventListener("click", this.handleOutsideClick);

    const root = el("div", "editor-root");

    this.toolbarMount = el("div", "editor-toolbar");
    this.errorMount = el("div", "editor-error-mount");
    this.tabBarMount = el("div", "editor-tab-strip");

    const workspace = el("div", "scene-workspace");
    this.workspaceEl = workspace;

    const applyWorkspaceColumns = (): void => {
      workspace.style.setProperty("--deck-left-w", `${this.leftSidebarW}px`);
      workspace.style.setProperty("--deck-right-w", `${this.rightInspectorW}px`);
    };
    applyWorkspaceColumns();

    this.leftSidebarMount = el("aside", "deck-left-sidebar studio-scroll-pane");
    this.leftSidebarMount.setAttribute("aria-label", "Widget Palette and Meta-Widget Library");

    const stage = el("div", "deck-stage");
    this.canvasHeaderMount = el("div", "canvas-subbar");
    this.canvasMount = el("div", "canvas-bezel-mount");
    stage.append(this.canvasHeaderMount, this.canvasMount);

    this.inspectorMount = el("aside", "widget-inspector studio-scroll-pane");
    this.inspectorMount.setAttribute("aria-label", "Widget Inspector and Action Editor");

    const leftSplit = createSplitHandle({
      orientation: "vertical",
      direction: 1,
      minPx: 176,
      maxPx: () => Math.max(176, this.workspaceEl.clientWidth - this.rightInspectorW - 360 - 16),
      defaultPx: 224,
      getSize: () => this.leftSidebarW,
      setSize: (px) => {
        this.leftSidebarW = px;
        applyWorkspaceColumns();
      },
      ariaLabel: "Resize Deck Left Sidebar",
    });

    const rightSplit = createSplitHandle({
      orientation: "vertical",
      direction: -1,
      minPx: 280,
      maxPx: () => Math.max(280, this.workspaceEl.clientWidth - this.leftSidebarW - 360 - 16),
      defaultPx: 360,
      getSize: () => this.rightInspectorW,
      setSize: (px) => {
        this.rightInspectorW = px;
        applyWorkspaceColumns();
      },
      ariaLabel: "Resize Deck Right Inspector",
    });

    workspace.append(this.leftSidebarMount, leftSplit, stage, rightSplit, this.inspectorMount);
    root.append(this.toolbarMount, this.errorMount, this.tabBarMount, workspace);
    container.replaceChildren(root);

    if (typeof ResizeObserver !== "undefined") {
      const ro = new ResizeObserver(() => {
        const w = this.workspaceEl.clientWidth;
        if (w <= 0) {
          return;
        }
        const maxLeft = Math.max(176, w - this.rightInspectorW - 360 - 16);
        if (this.leftSidebarW > maxLeft) {
          this.leftSidebarW = maxLeft;
        }
        const maxRight = Math.max(280, w - this.leftSidebarW - 360 - 16);
        if (this.rightInspectorW > maxRight) {
          this.rightInspectorW = maxRight;
        }
        applyWorkspaceColumns();
      });
      ro.observe(this.workspaceEl);
    }

    this.renderAll();
  }

  /**
   * Full re-render when scene/tab/widget/asset/push state changes structurally.
   */
  update(nextProps: DeckEditorProps): void {
    this.props = nextProps;
    this.renderAll();
  }

  /**
   * Lightweight update called during 5s background polling so live telemetry updates
   * never rebuild or steal focus from active inspector inputs.
   */
  updateTelemetryOnly(
    devices: readonly DeviceSummary[],
    targets: readonly TargetSummary[],
    activeTarget: string | null,
    connected: boolean,
    resyncDeviceId: string,
    resyncBusy: boolean
  ): void {
    this.props = {
      ...this.props,
      devices,
      targets,
      activeTarget,
      connected,
      resyncDeviceId,
      resyncBusy,
    };
    updateDeckChromeTelemetry(this.canvasMount, activeTarget, devices, resyncDeviceId);
    this.syncToolbarButtonsOnly();
    this.renderToolbarResyncControls();
  }

  /**
   * Updates toolbar push/dirty status and validation banner without rebuilding inspector inputs
   * (preserves active focus during concurrent edits while PUT /api/v1/scene is in flight).
   */
  syncPushState(savedScene: SceneDocument, pushBusy: boolean, editorError: string | null): void {
    this.props = {
      ...this.props,
      savedScene,
      pushBusy,
      editorError,
    };
    this.syncToolbarButtonsOnly();
    this.renderErrorBanner();
  }

  private isDirty(): boolean {
    return !scenesEqual(this.props.draftScene, this.props.savedScene);
  }

  private getActiveTab(): TabDef {
    const found = this.props.draftScene.tabs.find((t) => t.id === this.props.activeTabId);
    if (found) {
      return found;
    }
    const first = this.props.draftScene.tabs[0];
    if (first) {
      return first;
    }
    throw new Error("SceneDocument must contain at least one tab");
  }

  private getSelectedWidget(tab: TabDef): WidgetDef | null {
    if (!this.props.selectedWidgetId) {
      return null;
    }
    return tab.widgets.find((w) => w.id === this.props.selectedWidgetId) ?? null;
  }

  private renderAll(): void {
    this.renderToolbar();
    this.renderErrorBanner();
    this.renderTabBar();
    this.renderLeftSidebar();
    this.renderCanvasHeader();
    this.renderCanvasOnly();
    this.renderInspector();
  }

  private createWidgetOfKind(
    kind: WidgetKind,
    col: number,
    row: number,
    colSpan: number,
    rowSpan: number
  ): WidgetDef {
    const prefix =
      kind === "slider"
        ? "slider"
        : kind === "gauge"
          ? "gauge"
          : kind === "clock"
            ? "clock"
            : kind === "media_card"
              ? "media"
              : "btn_custom";
    const id = generateUniqueWidgetId(this.props.draftScene, prefix);
    const label =
      kind === "slider"
        ? "Slider"
        : kind === "gauge"
          ? "Gauge"
          : kind === "clock"
            ? "UTC"
            : kind === "media_card"
              ? "Now Playing"
              : "New Button";
    return {
      id,
      kind,
      label,
      sublabel: kind === "slider" || kind === "gauge" ? "50%" : null,
      row,
      col,
      row_span: rowSpan,
      col_span: colSpan,
      bg_rgb: kind === "button" ? 0x001e_293b : 0x000f_172a,
      fg_rgb: kind === "slider" ? 0x0038_bdf8 : kind === "gauge" ? 0x0022_c55e : 0x00f8_fafc,
      min_value: kind === "slider" || kind === "gauge" ? 0 : null,
      max_value: kind === "slider" || kind === "gauge" ? 1000 : null,
      value: kind === "slider" || kind === "gauge" ? 500 : null,
      long_press_ms: kind === "button" ? DEFAULT_LONG_PRESS_MS : null,
    };
  }

  private renderLeftSidebar(): void {
    this.leftSidebarMount.replaceChildren();
    const activeTab = this.getActiveTab();
    const atCap = activeTab.widgets.length >= MAX_WIDGETS_PER_TAB;

    // Section 1: Draggable Quick-Add Widgets
    const quickBox = el("section", "deck-sidebar-card");
    const quickHead = el("div", "studio-card-head");
    quickHead.append(
      el("span", "inspector-section-title", "Widgets"),
      el("span", "studio-hint-pill", "Drag / Click")
    );
    const quickGrid = el("div", "deck-quick-palette");

    QUICK_WIDGET_PALETTE.forEach((spec) => {
      const btn = el("button", "studio-palette-item deck-quick-item");
      btn.type = "button";
      btn.disabled = atCap;
      btn.draggable = !atCap;
      btn.title = atCap
        ? `Maximum ${MAX_WIDGETS_PER_TAB} widgets reached`
        : `Drag onto grid or click to add ${spec.label} (${spec.colSpan}×${spec.rowSpan})`;

      btn.append(
        el("span", "studio-prim-badge", spec.badge),
        el("span", "studio-prim-name", spec.label)
      );

      if (!atCap) {
        btn.addEventListener("dragstart", (evt) => {
          setActiveDeckDrag({
            type: "widget-kind",
            kind: spec.kind,
            colSpan: Math.min(activeTab.cols, spec.colSpan),
            rowSpan: Math.min(activeTab.rows, spec.rowSpan),
            label: spec.label,
          });
          if (evt.dataTransfer) {
            evt.dataTransfer.effectAllowed = "copy";
            evt.dataTransfer.setData(DND_MIME_WIDGET_KIND, spec.kind);
          }
          btn.classList.add("dragging");
        });
        btn.addEventListener("dragend", () => {
          setActiveDeckDrag(null);
          btn.classList.remove("dragging");
        });
        btn.addEventListener("click", () => {
          if (activeTab.widgets.length >= MAX_WIDGETS_PER_TAB) return;
          const desiredColSpan = Math.max(1, Math.min(activeTab.cols, spec.colSpan));
          const desiredRowSpan = Math.max(1, Math.min(activeTab.rows, spec.rowSpan));
          const cell = findFirstFreeRect(activeTab, desiredRowSpan, desiredColSpan);
          const colSpan = Math.max(1, Math.min(activeTab.cols - cell.col, desiredColSpan));
          const rowSpan = Math.max(1, Math.min(activeTab.rows - cell.row, desiredRowSpan));
          const widget = this.createWidgetOfKind(spec.kind, cell.col, cell.row, colSpan, rowSpan);
          activeTab.widgets.push(widget);
          this.props.onDraftMutated();
          this.props.onSelectWidget(widget.id);
        });
      }

      quickGrid.appendChild(btn);
    });

    quickBox.append(quickHead, quickGrid);

    // Section 2: Draggable Meta-Widget Library
    const metaBox = el("section", "deck-sidebar-card");
    const metaHead = el("div", "studio-card-head");
    metaHead.append(
      el("span", "inspector-section-title", "Meta-Widgets"),
      el("span", "studio-hint-pill", "Drop on Grid")
    );
    const metaList = el("div", "deck-meta-library-list");

    if (this.props.metaWidgets.length === 0) {
      metaList.appendChild(el("div", "inspector-empty", "No meta-widgets loaded."));
    } else {
      this.props.metaWidgets.forEach((tpl) => {
        const card = el("button", "deck-meta-drag-card");
        card.type = "button";
        card.disabled = atCap;
        card.draggable = !atCap;
        card.title = atCap
          ? `Maximum ${MAX_WIDGETS_PER_TAB} widgets per tab reached`
          : `Drag "${tpl.name}" (${tpl.default_col_span}×${tpl.default_row_span}) onto any empty grid cell, or click to place`;

        const top = el("div", "meta-picker-item-top");
        top.appendChild(el("span", "meta-picker-item-name", tpl.name));
        const badges = el("div", "meta-picker-item-badges");
        const srcCls = tpl.source === "builtin" ? "usb" : tpl.source === "lua" ? "wifi" : "ok";
        const srcTxt = tpl.source === "builtin" ? "BI" : tpl.source === "lua" ? "LUA" : "USR";
        badges.append(
          el("span", `tag ${srcCls}`, srcTxt),
          el("span", "tag", `${tpl.default_col_span}×${tpl.default_row_span}`)
        );
        top.appendChild(badges);

        const sub = el("div", "meta-picker-item-sub", tpl.description || `${tpl.nodes.length} nodes`);
        card.append(top, sub);

        if (!atCap) {
          card.addEventListener("dragstart", (evt) => {
            setActiveDeckDrag({
              type: "template",
              templateId: tpl.id,
              colSpan: Math.min(activeTab.cols, tpl.default_col_span),
              rowSpan: Math.min(activeTab.rows, tpl.default_row_span),
              label: tpl.name,
            });
            if (evt.dataTransfer) {
              evt.dataTransfer.effectAllowed = "copy";
              evt.dataTransfer.setData(DND_MIME_META_TEMPLATE, tpl.id);
            }
            card.classList.add("dragging");
          });
          card.addEventListener("dragend", () => {
            setActiveDeckDrag(null);
            card.classList.remove("dragging");
          });
          card.addEventListener("click", () => {
            const result = instantiateMetaWidgetForScene(this.props.draftScene, activeTab, tpl);
            if (!result.ok) {
              this.props.onSetEditorError(result.error);
              this.renderErrorBanner();
              return;
            }
            this.props.onSetEditorError(null);
            this.props.onDraftMutated();
            this.props.onSelectWidget(result.widget.id);
          });
        }

        metaList.appendChild(card);
      });
    }

    metaBox.append(metaHead, metaList);
    this.leftSidebarMount.append(quickBox, metaBox);
  }

  private notifyLightMutation(): void {
    this.props.onDraftMutated();
    this.syncToolbarButtonsOnly();
    this.renderErrorBanner();
    this.renderCanvasHeader();
    this.renderCanvasOnly();
  }

  private syncToolbarButtonsOnly(): void {
    const dirty = this.isDirty();
    if (this.dirtyBadgeEl) {
      this.dirtyBadgeEl.textContent = dirty
        ? "Unsaved Changes"
        : `Saved · rev ${this.props.savedScene.revision}`;
      this.dirtyBadgeEl.className = dirty ? "tag warn" : "tag ok";
    }
    if (this.pushBtnEl) {
      this.pushBtnEl.disabled = this.props.pushBusy || !this.props.connected;
      this.pushBtnEl.textContent = this.props.pushBusy ? "Pushing to Deck…" : "Push to Deck";
    }
    if (this.revertBtnEl) {
      this.revertBtnEl.disabled = this.props.pushBusy || !dirty;
    }
  }

  private renderToolbar(): void {
    this.toolbarMount.replaceChildren();
    const scene = this.props.draftScene;
    const dirty = this.isDirty();

    const leftGroup = el("div", "editor-toolbar-group");

    // Scene Name inline input
    const nameWrap = el("label", "inline-field");
    nameWrap.appendChild(el("span", "inline-field-label", "Scene"));
    const nameInput = el("input", "scene-name-input");
    nameInput.type = "text";
    nameInput.maxLength = MAX_LABEL_LEN;
    nameInput.value = scene.name;
    nameInput.placeholder = "Scene name";
    nameInput.addEventListener("input", () => {
      scene.name = nameInput.value;
      this.notifyLightMutation();
    });
    nameWrap.appendChild(nameInput);
    leftGroup.appendChild(nameWrap);

    // Resolution profile switcher
    const profileGroup = el("div", "segmented-group");
    profileGroup.setAttribute("role", "group");
    profileGroup.setAttribute("aria-label", "Target display resolution");

    (Object.keys(DISPLAY_PROFILES) as DisplayProfileId[]).forEach((pid) => {
      const spec = DISPLAY_PROFILES[pid];
      const matches = scene.screen_w === spec.width && scene.screen_h === spec.height;
      const btn = el("button", "segmented-btn", spec.label);
      btn.type = "button";
      btn.setAttribute("aria-pressed", matches ? "true" : "false");
      btn.addEventListener("click", () => {
        scene.screen_w = spec.width;
        scene.screen_h = spec.height;
        this.props.onDraftMutated();
        this.renderAll();
      });
      profileGroup.appendChild(btn);
    });
    leftGroup.appendChild(profileGroup);

    // Dirty / Saved status pill
    const statusBadge = el(
      "span",
      dirty ? "tag warn" : "tag ok",
      dirty ? "Unsaved Changes" : `Saved · rev ${this.props.savedScene.revision}`
    );
    this.dirtyBadgeEl = statusBadge;
    leftGroup.appendChild(statusBadge);

    // Right actions: Revert + Push to Deck + Resync single deck
    const rightGroup = el("div", "editor-toolbar-group");

    const revertBtn = el("button", "btn btn-ghost", "Revert");
    revertBtn.type = "button";
    revertBtn.disabled = this.props.pushBusy || !dirty;
    revertBtn.title = "Discard local unsaved edits and restore Hub scene";
    revertBtn.addEventListener("click", () => this.callbacks.onRevertScene());
    this.revertBtnEl = revertBtn;

    const pushBtn = el(
      "button",
      "btn btn-primary",
      this.props.pushBusy ? "Pushing to Deck…" : "Push to Deck"
    );
    pushBtn.type = "button";
    pushBtn.disabled = this.props.pushBusy || !this.props.connected;
    pushBtn.title = this.props.connected
      ? "Validate, persist via PUT /api/v1/scene, and broadcast to all connected decks"
      : "Connect to cyd-hub to push scene changes";
    pushBtn.addEventListener("click", () => {
      const clientErrors = validateSceneClient(this.props.draftScene);
      if (clientErrors.length > 0) {
        this.props.onSetEditorError(clientErrors.join(" · "));
        this.renderErrorBanner();
        return;
      }
      this.props.onSetEditorError(null);
      void this.callbacks.onPushScene(cloneScene(this.props.draftScene));
    });
    this.pushBtnEl = pushBtn;

    rightGroup.append(revertBtn, pushBtn);

    const resyncMount = el("div", "editor-resync-mount");
    this.resyncControlsMount = resyncMount;
    rightGroup.appendChild(resyncMount);
    this.renderToolbarResyncControls();

    this.toolbarMount.append(leftGroup, rightGroup);
  }

  private renderToolbarResyncControls(): void {
    const mount = this.resyncControlsMount;
    if (!mount) {
      return;
    }
    mount.replaceChildren();

    const connectedDevices = this.props.devices.filter((d) => d.connected);
    if (connectedDevices.length === 0) {
      return;
    }

    const activeDev =
      connectedDevices.find((d) => d.device_id === this.props.resyncDeviceId) ??
      connectedDevices[0];

    if (connectedDevices.length > 1) {
      const devSelect = el("select", "compact-select");
      devSelect.setAttribute("aria-label", "Device to resync");
      connectedDevices.forEach((dev) => {
        const opt = el("option", undefined, dev.name);
        opt.value = dev.device_id;
        opt.selected = dev.device_id === activeDev?.device_id;
        devSelect.appendChild(opt);
      });
      devSelect.addEventListener("change", () =>
        this.props.onSelectResyncDevice(devSelect.value)
      );
      mount.appendChild(devSelect);
    }

    if (activeDev) {
      const resyncBtn = el(
        "button",
        "btn btn-sm",
        this.props.resyncBusy ? "Resyncing…" : "Resync Deck"
      );
      resyncBtn.type = "button";
      resyncBtn.disabled = this.props.resyncBusy;
      resyncBtn.title = `POST /api/v1/devices/${activeDev.device_id}/scene/resync`;
      resyncBtn.addEventListener("click", () =>
        this.callbacks.onResyncDevice(activeDev.device_id)
      );
      mount.appendChild(resyncBtn);
    }
  }

  private renderErrorBanner(): void {
    this.errorMount.replaceChildren();
    const clientErrors = validateSceneClient(this.props.draftScene);
    const serverError = this.props.editorError;
    const activeTab = this.getActiveTab();
    const overlappingIds = findOverlappingWidgetIds(activeTab);

    if (serverError || clientErrors.length > 0) {
      const box = el("div", "editor-validation-banner");
      box.setAttribute("role", "alert");

      if (serverError) {
        const errRow = el("div", "editor-validation-line");
        errRow.append(
          el("strong", undefined, "Hub validation error: "),
          el("span", undefined, serverError)
        );
        box.appendChild(errRow);
      }

      if (clientErrors.length > 0) {
        const warnRow = el("div", "editor-validation-line");
        warnRow.append(
          el("strong", undefined, "Scene checks: "),
          el("span", undefined, clientErrors.join(" · "))
        );
        box.appendChild(warnRow);
      }

      this.errorMount.appendChild(box);
    }

    if (overlappingIds.size > 0) {
      const warnBox = el("div", "editor-overlap-banner");
      warnBox.setAttribute("role", "status");
      warnBox.append(
        el("strong", undefined, "Overlapping grid cells: "),
        el(
          "span",
          undefined,
          `${Array.from(overlappingIds).join(", ")} share cells on tab "${activeTab.id}". Use the Inspector widget dropdown to select, move, or delete occluded widgets.`
        )
      );
      this.errorMount.appendChild(warnBox);
    }
  }

  private renderTabBar(): void {
    this.tabBarMount.replaceChildren();
    const scene = this.props.draftScene;
    const activeTab = this.getActiveTab();

    // Row 1: Tab switcher pills + "+ Add Tab"
    const pillsRow = el("div", "tab-pills-row");

    scene.tabs.forEach((tab) => {
      const isCurrent = tab.id === activeTab.id;
      const isDefault = tab.id === scene.active_tab;
      const btn = el(
        "button",
        `tab-pill-btn${isCurrent ? " active" : ""}`,
        isDefault ? `${tab.title} ★` : tab.title
      );
      btn.type = "button";
      btn.setAttribute("aria-pressed", isCurrent ? "true" : "false");
      btn.title = `Tab "${tab.id}" (${tab.cols}×${tab.rows}, ${tab.widgets.length}/${MAX_WIDGETS_PER_TAB} widgets)${isDefault ? " · Startup tab" : ""}`;
      btn.addEventListener("click", () => {
        this.props.onSelectTab(tab.id);
      });
      pillsRow.appendChild(btn);
    });

    const addTabBtn = el(
      "button",
      "btn btn-sm btn-ghost",
      `+ Add Tab (${scene.tabs.length}/${MAX_TABS_PER_SCENE})`
    );
    addTabBtn.type = "button";
    addTabBtn.disabled = scene.tabs.length >= MAX_TABS_PER_SCENE;
    addTabBtn.addEventListener("click", () => {
      if (scene.tabs.length >= MAX_TABS_PER_SCENE) {
        return;
      }
      const newId = generateUniqueTabId(scene);
      const newTab: TabDef = {
        id: newId,
        title: `Tab ${scene.tabs.length + 1}`,
        scope: "global",
        cols: 5,
        rows: 4,
        widgets: [],
      };
      scene.tabs.push(newTab);
      this.props.onDraftMutated();
      this.props.onSelectTab(newId);
    });
    pillsRow.appendChild(addTabBtn);

    // Row 2: Active tab properties (title, scope, cols, rows, startup default, delete)
    const tabPropsRow = el("div", "tab-props-row");

    const titleField = el("label", "inline-field");
    titleField.appendChild(el("span", "inline-field-label", "Tab Title"));
    const titleInput = el("input", "tab-title-input");
    titleInput.type = "text";
    titleInput.maxLength = MAX_WIDGET_ID_LEN;
    titleInput.value = activeTab.title;
    titleInput.addEventListener("input", () => {
      activeTab.title = titleInput.value;
      this.notifyLightMutation();
      // Update active pill text in-place without rebuilding tab props input
      const currentPill = this.tabBarMount.querySelector<HTMLButtonElement>(".tab-pill-btn.active");
      if (currentPill) {
        currentPill.textContent =
          activeTab.id === scene.active_tab ? `${activeTab.title} ★` : activeTab.title;
      }
    });
    titleField.appendChild(titleInput);

    const scopeField = el("label", "inline-field");
    scopeField.appendChild(el("span", "inline-field-label", "Scope"));
    const scopeSelect = el("select", "compact-select compact-select-xs");
    const scopeOpts: ReadonlyArray<readonly [TabScope, string]> = [
      ["global", "Global"],
      ["target_bound", "Target-Bound"],
    ];
    scopeOpts.forEach(([val, lbl]) => {
      const opt = el("option", undefined, lbl);
      opt.value = val;
      opt.selected = activeTab.scope === val;
      scopeSelect.appendChild(opt);
    });
    scopeSelect.addEventListener("change", () => {
      activeTab.scope = scopeSelect.value === "target_bound" ? "target_bound" : "global";
      this.notifyLightMutation();
    });
    scopeField.appendChild(scopeSelect);

    // Granular Tab Cols (2..=12, up to MAX_COLS_PER_TAB=16) & Rows (2..=8, up to MAX_ROWS_PER_TAB=12) + Quick Presets
    const makeTabDimStepper = (
      lbl: string,
      val: number,
      minVal: number,
      maxVal: number,
      onApply: (n: number) => void
    ): HTMLElement => {
      const wrap = el("div", "inline-field");
      wrap.appendChild(el("span", "inline-field-label", lbl));
      const st = el("div", "num-stepper num-stepper-xs");
      const minus = el("button", "stepper-btn", "−");
      minus.type = "button";
      minus.disabled = val <= minVal;
      const inp = el("input", "stepper-input");
      inp.type = "number";
      inp.min = String(minVal);
      inp.max = String(maxVal);
      inp.value = String(val);
      const plus = el("button", "stepper-btn", "+");
      plus.type = "button";
      plus.disabled = val >= maxVal;

      const readCurrent = (): number => {
        const parsed = Number.parseInt(inp.value, 10);
        return Number.isInteger(parsed) ? parsed : val;
      };
      minus.addEventListener("click", () => onApply(Math.max(minVal, readCurrent() - 1)));
      plus.addEventListener("click", () => onApply(Math.min(maxVal, readCurrent() + 1)));
      inp.addEventListener("input", () => {
        const parsed = Number.parseInt(inp.value, 10);
        if (Number.isInteger(parsed) && parsed >= minVal && parsed <= maxVal) {
          minus.disabled = parsed <= minVal;
          plus.disabled = parsed >= maxVal;
          if (lbl === "Cols") activeTab.cols = parsed;
          else activeTab.rows = parsed;
          this.notifyLightMutation();
        }
      });

      st.append(minus, inp, plus);
      wrap.appendChild(st);
      return wrap;
    };

    const colsField = makeTabDimStepper("Cols", activeTab.cols, 2, MAX_COLS_PER_TAB, (n) => {
      activeTab.cols = n;
      this.props.onDraftMutated();
      this.renderAll();
    });

    const rowsField = makeTabDimStepper("Rows", activeTab.rows, 2, MAX_ROWS_PER_TAB, (n) => {
      activeTab.rows = n;
      this.props.onDraftMutated();
      this.renderAll();
    });

    const gridPresetChips = el("div", "preset-chips");
    gridPresetChips.setAttribute("role", "group");
    gridPresetChips.setAttribute("aria-label", "Quick tab grid presets");
    TAB_GRID_PRESETS.forEach(([c, r, lbl]) => {
      const isMatch = activeTab.cols === c && activeTab.rows === r;
      const chip = el("button", `preset-chip${isMatch ? " active" : ""}`, lbl);
      chip.type = "button";
      chip.title = `Set tab grid to ${c} columns × ${r} rows`;
      chip.addEventListener("click", () => {
        activeTab.cols = c;
        activeTab.rows = r;
        this.props.onDraftMutated();
        this.renderAll();
      });
      gridPresetChips.appendChild(chip);
    });

    const tabActions = el("div", "tab-props-actions");

    const setDefaultBtn = el(
      "button",
      "btn btn-sm btn-ghost",
      scene.active_tab === activeTab.id ? "Startup Tab ★" : "Set Startup Tab"
    );
    setDefaultBtn.type = "button";
    setDefaultBtn.disabled = scene.active_tab === activeTab.id;
    setDefaultBtn.addEventListener("click", () => {
      scene.active_tab = activeTab.id;
      this.props.onDraftMutated();
      this.renderAll();
    });

    const delTabBtn = el("button", "btn btn-sm btn-danger", "Delete Tab");
    delTabBtn.type = "button";
    delTabBtn.disabled = scene.tabs.length <= 1;
    delTabBtn.title =
      scene.tabs.length <= 1 ? "Scene must keep at least 1 tab" : `Delete tab "${activeTab.title}"`;
    delTabBtn.addEventListener("click", () => {
      if (scene.tabs.length <= 1) {
        return;
      }
      const idx = scene.tabs.findIndex((t) => t.id === activeTab.id);
      if (idx === -1) {
        return;
      }
      const removed = scene.tabs[idx];
      if (removed) {
        for (const w of removed.widgets) {
          delete scene.actions[w.id];
          if (w.nodes) {
            for (const n of w.nodes) {
              if (n.id) {
                delete scene.actions[n.id];
              }
            }
          }
        }
        // Clean up any dangling switch_tab actions targeting the deleted tab
        for (const [actWidgetId, act] of Object.entries(scene.actions)) {
          if (act.action === "switch_tab" && act.tab_id === removed.id) {
            delete scene.actions[actWidgetId];
          }
        }
      }
      scene.tabs.splice(idx, 1);
      const fallbackTab = scene.tabs[Math.max(0, idx - 1)] ?? scene.tabs[0];
      if (fallbackTab) {
        if (scene.active_tab === activeTab.id) {
          scene.active_tab = fallbackTab.id;
        }
        this.props.onDraftMutated();
        this.props.onSelectTab(fallbackTab.id);
      }
    });

    tabActions.append(setDefaultBtn, delTabBtn);
    tabPropsRow.append(titleField, scopeField, colsField, rowsField, gridPresetChips, tabActions);

    this.tabBarMount.append(pillsRow, tabPropsRow);
  }

  private renderCanvasHeader(): void {
    this.canvasHeaderMount.replaceChildren();
    const activeTab = this.getActiveTab();
    const atCap = activeTab.widgets.length >= MAX_WIDGETS_PER_TAB;

    const info = el(
      "span",
      "mono-label canvas-count",
      `Tab "${activeTab.id}" · ${activeTab.widgets.length} / ${MAX_WIDGETS_PER_TAB} widgets`
    );

    const actionRow = el("div", "canvas-subbar-actions");

    const activeStateToggle = el(
      "button",
      `btn btn-sm btn-ghost active-state-toggle${this.previewActiveState ? " active" : ""}`,
      this.previewActiveState ? "Active State: ON" : "Preview Active State"
    );
    activeStateToggle.type = "button";
    activeStateToggle.setAttribute("aria-pressed", this.previewActiveState ? "true" : "false");
    activeStateToggle.title = "Toggle live preview of Active icons, labels, and colors on the deck grid";
    activeStateToggle.addEventListener("click", () => {
      this.previewActiveState = !this.previewActiveState;
      this.renderCanvasHeader();
      this.renderCanvasOnly();
    });
    actionRow.appendChild(activeStateToggle);

    // "Insert Meta-Widget ▾" toolbar picker
    const metaPickerWrap = el("div", "meta-picker-wrap");
    const metaPickerBtn = el("button", "btn btn-sm btn-meta", "Insert Meta-Widget ▾");
    metaPickerBtn.type = "button";
    metaPickerBtn.disabled = atCap || this.props.metaWidgets.length === 0;
    metaPickerBtn.setAttribute("aria-expanded", this.metaMenuOpen ? "true" : "false");
    metaPickerBtn.title = atCap
      ? `Maximum ${MAX_WIDGETS_PER_TAB} widgets per tab reached`
      : "Place a built-in, Lua, or custom composite meta-widget onto the active tab";
    metaPickerBtn.addEventListener("click", (evt) => {
      evt.stopPropagation();
      this.metaMenuOpen = !this.metaMenuOpen;
      this.renderCanvasHeader();
    });
    metaPickerWrap.appendChild(metaPickerBtn);

    if (this.metaMenuOpen && !atCap) {
      const menu = el("div", "meta-picker-menu studio-scroll-pane");
      menu.setAttribute("role", "menu");
      this.props.metaWidgets.forEach((tpl) => {
        const itemBtn = el("button", "meta-picker-item");
        itemBtn.type = "button";
        itemBtn.setAttribute("role", "menuitem");

        const top = el("div", "meta-picker-item-top");
        top.appendChild(el("span", "meta-picker-item-name", tpl.name));
        const badges = el("div", "meta-picker-item-badges");
        const srcCls = tpl.source === "builtin" ? "usb" : tpl.source === "lua" ? "wifi" : "ok";
        const srcTxt = tpl.source === "builtin" ? "BUILTIN" : tpl.source === "lua" ? "LUA" : "USER";
        badges.append(
          el("span", `tag ${srcCls}`, srcTxt),
          el("span", "tag", `${tpl.default_col_span}×${tpl.default_row_span}`)
        );
        top.appendChild(badges);

        const sub = el(
          "div",
          "meta-picker-item-sub",
          tpl.description || `${tpl.id} · ${tpl.nodes.length} nodes`
        );
        itemBtn.append(top, sub);

        itemBtn.addEventListener("click", (evt) => {
          evt.stopPropagation();
          this.metaMenuOpen = false;
          const result = instantiateMetaWidgetForScene(this.props.draftScene, activeTab, tpl);
          if (!result.ok) {
            this.props.onSetEditorError(result.error);
            this.renderErrorBanner();
            this.renderCanvasHeader();
            return;
          }
          this.props.onSetEditorError(null);
          this.props.onDraftMutated();
          this.props.onSelectWidget(result.widget.id);
        });

        menu.appendChild(itemBtn);
      });
      metaPickerWrap.appendChild(menu);
    }

    const addWidgetBtn = el("button", "btn btn-sm btn-primary", "+ Add Widget");
    addWidgetBtn.type = "button";
    addWidgetBtn.disabled = atCap;
    addWidgetBtn.title = atCap
      ? `Maximum ${MAX_WIDGETS_PER_TAB} widgets per tab reached`
      : "Add a new widget in the first free grid cell";
    addWidgetBtn.addEventListener("click", () => {
      if (activeTab.widgets.length >= MAX_WIDGETS_PER_TAB) {
        return;
      }
      const cell = findFirstFreeCell(activeTab);
      const newId = generateUniqueWidgetId(this.props.draftScene);
      const newWidget: WidgetDef = {
        id: newId,
        kind: "button",
        label: "New Button",
        sublabel: null,
        row: cell.row,
        col: cell.col,
        row_span: 1,
        col_span: 1,
        bg_rgb: 0x001e_293b,
        fg_rgb: 0x00f8_fafc,
        min_value: null,
        max_value: null,
        value: null,
        long_press_ms: DEFAULT_LONG_PRESS_MS,
      };
      activeTab.widgets.push(newWidget);
      this.props.onDraftMutated();
      this.props.onSelectWidget(newId);
    });

    actionRow.append(metaPickerWrap, addWidgetBtn);
    this.canvasHeaderMount.append(info, actionRow);
  }

  private renderCanvasOnly(): void {
    const activeTab = this.getActiveTab();
    renderDeckCanvas(this.canvasMount, {
      scene: this.props.draftScene,
      activeTab,
      selectedWidgetId: this.props.selectedWidgetId,
      activeTarget: this.props.activeTarget,
      devices: this.props.devices,
      selectedDeviceId: this.props.resyncDeviceId,
      iconService: this.props.iconService,
      previewActiveState: this.previewActiveState,
      onSelectTab: (tabId) => this.props.onSelectTab(tabId),
      onSelectWidget: (widgetId) => this.props.onSelectWidget(widgetId),
      onMoveWidget: (widgetId, col, row) => {
        const w = activeTab.widgets.find((item) => item.id === widgetId);
        if (!w) return;
        if (!isGridRectFree(activeTab, col, row, w.col_span, w.row_span, w.id)) {
          return;
        }
        w.col = col;
        w.row = row;
        this.props.onDraftMutated();
        this.props.onSelectWidget(w.id);
      },
      onResizeWidget: (widgetId, colSpan, rowSpan) => {
        const w = activeTab.widgets.find((item) => item.id === widgetId);
        if (!w) return;
        if (!isGridRectFree(activeTab, w.col, w.row, colSpan, rowSpan, w.id)) {
          return;
        }
        w.col_span = colSpan;
        w.row_span = rowSpan;
        this.props.onDraftMutated();
        this.renderAll();
      },
      onDropMetaTemplate: (templateId, col, row) => {
        const tpl = this.props.metaWidgets.find((t) => t.id === templateId);
        if (!tpl) return;
        const result = instantiateMetaWidgetForScene(this.props.draftScene, activeTab, tpl, {
          col,
          row,
        });
        if (!result.ok) {
          this.props.onSetEditorError(result.error);
          this.renderErrorBanner();
          return;
        }
        this.props.onSetEditorError(null);
        this.props.onDraftMutated();
        this.props.onSelectWidget(result.widget.id);
      },
      onDropWidgetKind: (kind, col, row) => {
        if (activeTab.widgets.length >= MAX_WIDGETS_PER_TAB) {
          this.props.onSetEditorError(`Maximum ${MAX_WIDGETS_PER_TAB} widgets per tab reached.`);
          this.renderErrorBanner();
          return;
        }
        const spec = QUICK_WIDGET_PALETTE.find((s) => s.kind === kind);
        const colSpan = Math.max(1, Math.min(activeTab.cols - col, spec?.colSpan ?? 1));
        const rowSpan = Math.max(1, Math.min(activeTab.rows - row, spec?.rowSpan ?? 1));
        if (!isGridRectFree(activeTab, col, row, colSpan, rowSpan)) {
          return;
        }
        const widget = this.createWidgetOfKind(kind, col, row, colSpan, rowSpan);
        activeTab.widgets.push(widget);
        this.props.onSetEditorError(null);
        this.props.onDraftMutated();
        this.props.onSelectWidget(widget.id);
      },
    });
  }

  private syncWidgetPickerOptions(tab: TabDef): void {
    const sel = this.widgetPickerSelect;
    if (!sel) {
      return;
    }
    const overlappingIds = findOverlappingWidgetIds(tab);
    const cols = Math.max(1, tab.cols);
    const rows = Math.max(1, tab.rows);
    sel.replaceChildren();
    tab.widgets.forEach((w, idx) => {
      const oob =
        w.col < 0 ||
        w.row < 0 ||
        w.col_span < 1 ||
        w.row_span < 1 ||
        w.col + w.col_span > cols ||
        w.row + w.row_span > rows;
      const flags: string[] = [];
      if (overlappingIds.has(w.id)) flags.push("OVERLAP");
      if (oob) flags.push("OOB");
      const suffix = flags.length > 0 ? ` [${flags.join(",")}]` : "";
      const text = `${w.label || "(untitled)"} (${w.id || "empty"}) · c${w.col},r${w.row}${suffix}`;
      const opt = el("option", undefined, text);
      opt.value = String(idx);
      opt.selected = w.id === this.props.selectedWidgetId;
      sel.appendChild(opt);
    });
  }

  private renderInspector(): void {
    this.inspectorMount.replaceChildren();
    this.widgetPickerSelect = null;
    const scene = this.props.draftScene;
    const activeTab = this.getActiveTab();
    const widget = this.getSelectedWidget(activeTab);

    // Track this widget's own action-map key independently of transient/colliding draft ID edits
    let ownedActionKey: string | null =
      widget &&
      widget.id.length > 0 &&
      !isIdUsedByOtherWidget(scene, widget, widget.id)
        ? widget.id
        : null;

    const getOwnedActionKey = (): string | null => ownedActionKey;

    const head = el("div", "inspector-head-row");
    const headText = el("div");
    headText.append(
      el("span", "inspector-kicker", "Widget Inspector"),
      el("h3", "inspector-title", widget ? widget.label || widget.id : "No Widget Selected")
    );
    head.appendChild(headText);

    if (widget) {
      const headActions = el("div", "inspector-head-actions");
      if (widget.kind === "composite") {
        const editStudioBtn = el("button", "btn btn-sm btn-primary", "Edit in Studio");
        editStudioBtn.type = "button";
        editStudioBtn.title = "Open this composite meta-widget inside Meta-Widget Studio";
        editStudioBtn.addEventListener("click", () => {
          this.callbacks.onEditCompositeInStudio(widget);
        });
        headActions.appendChild(editStudioBtn);
      }
      const deleteBtn = el("button", "btn btn-sm btn-danger", "Delete");
      deleteBtn.type = "button";
      deleteBtn.title = `Delete widget "${widget.id}" and its Hub action binding`;
      deleteBtn.addEventListener("click", () => {
        const idx = activeTab.widgets.indexOf(widget);
        if (idx !== -1) {
          activeTab.widgets.splice(idx, 1);
        }
        if (ownedActionKey && !isIdUsedByOtherWidget(scene, widget, ownedActionKey)) {
          delete scene.actions[ownedActionKey];
        }
        if (widget.nodes) {
          for (const n of widget.nodes) {
            if (n.id) {
              delete scene.actions[n.id];
            }
          }
        }
        const nextSel = activeTab.widgets[Math.max(0, idx - 1)]?.id ?? activeTab.widgets[0]?.id ?? null;
        this.props.onDraftMutated();
        this.props.onSelectWidget(nextSel);
      });
      headActions.appendChild(deleteBtn);
      head.appendChild(headActions);
    }

    this.inspectorMount.appendChild(head);

    // Compact widget selector for the active tab (guarantees occluded/overlapping widgets are always reachable)
    if (activeTab.widgets.length > 0) {
      const pickerWrap = el("div", "field inspector-widget-picker");
      pickerWrap.appendChild(
        el("label", undefined, `Select Widget on "${activeTab.title}" (${activeTab.widgets.length})`)
      );
      const pickerSel = el("select", "inspector-select");
      this.widgetPickerSelect = pickerSel;
      this.syncWidgetPickerOptions(activeTab);
      pickerSel.addEventListener("change", () => {
        const idx = Number.parseInt(pickerSel.value, 10);
        const chosen = activeTab.widgets[idx];
        if (chosen) {
          this.props.onSelectWidget(chosen.id);
        }
      });
      pickerWrap.appendChild(pickerSel);
      this.inspectorMount.appendChild(pickerWrap);
    }

    if (!widget) {
      this.inspectorMount.appendChild(
        el(
          "p",
          "inspector-empty",
          'Click any widget on the canvas to edit its geometry, colors, LVGL icon, and Hub action binding — or click "+ Add Widget" to create one.'
        )
      );
      return;
    }

    // --- Section 1: Identity & Visual Properties ---
    const formGrid = el("div", "inspector-form");

    // Widget ID (safely migrates ownedActionKey only when nextId is non-empty and collision-free)
    const idField = el("div", "field");
    idField.appendChild(el("label", undefined, "Widget ID"));
    const idInput = el("input");
    idInput.type = "text";
    idInput.maxLength = MAX_WIDGET_ID_LEN;
    idInput.value = widget.id;
    idInput.spellcheck = false;
    idInput.addEventListener("input", () => {
      const nextId = idInput.value;
      widget.id = nextId;

      if (
        nextId.length > 0 &&
        nextId !== ownedActionKey &&
        !isIdUsedByOtherWidget(scene, widget, nextId) &&
        !Object.prototype.hasOwnProperty.call(scene.actions, nextId)
      ) {
        if (
          ownedActionKey !== null &&
          Object.prototype.hasOwnProperty.call(scene.actions, ownedActionKey)
        ) {
          const existingAction = scene.actions[ownedActionKey];
          if (existingAction) {
            scene.actions[nextId] = existingAction;
          }
          delete scene.actions[ownedActionKey];
        }
        ownedActionKey = nextId;
      }

      this.props = { ...this.props, selectedWidgetId: nextId };
      this.props.onSelectedWidgetRenamed(nextId);
      const titleNode = this.inspectorMount.querySelector<HTMLElement>(".inspector-title");
      if (titleNode) {
        titleNode.textContent = widget.label || widget.id || "(empty id)";
      }
      this.syncWidgetPickerOptions(activeTab);
      this.notifyLightMutation();
    });
    idField.appendChild(idInput);

    // Kind selector
    const kindField = el("div", "field");
    kindField.appendChild(el("label", undefined, "Kind"));
    const kindSelect = el("select", "inspector-select");
    const kindOptions: ReadonlyArray<readonly [WidgetKind, string]> = [
      ["button", "Button"],
      ["slider", "Slider"],
      ["gauge", "Gauge"],
      ["clock", "Clock"],
      ["media_card", "Media Card"],
      ["composite", "Composite (Meta-Widget)"],
    ];
    kindOptions.forEach(([k, lbl]) => {
      const opt = el("option", undefined, lbl);
      opt.value = k;
      opt.selected = widget.kind === k;
      kindSelect.appendChild(opt);
    });
    kindSelect.addEventListener("change", () => {
      const nextKind = kindSelect.value as WidgetKind;
      widget.kind = nextKind;
      if (nextKind === "slider" || nextKind === "gauge") {
        if (widget.min_value === null) widget.min_value = 0;
        if (widget.max_value === null) widget.max_value = 1000;
        if (widget.value === null) widget.value = 500;
      }
      if (nextKind === "button" && widget.long_press_ms === null) {
        widget.long_press_ms = DEFAULT_LONG_PRESS_MS;
      }
      if (nextKind === "composite") {
        if (!widget.nodes || widget.nodes.length === 0) {
          widget.nodes = [
            { kind: "col", gap_px: 6, pad_px: 8 },
            { kind: "label", parent_idx: 0, text: widget.label || "Composite", font_size: 16 },
          ];
        }
      } else {
        delete widget.nodes;
        delete widget.template_id;
      }
      this.props.onDraftMutated();
      this.renderAll();
    });
    kindField.appendChild(kindSelect);

    const rowIdKind = el("div", "field-pair");
    rowIdKind.append(idField, kindField);
    formGrid.appendChild(rowIdKind);

    // Label & Sublabel
    const labelField = el("div", "field");
    labelField.appendChild(el("label", undefined, "Label"));
    const labelInput = el("input");
    labelInput.type = "text";
    labelInput.maxLength = MAX_LABEL_LEN;
    labelInput.value = widget.label;
    labelInput.addEventListener("input", () => {
      widget.label = labelInput.value;
      const titleNode = this.inspectorMount.querySelector<HTMLElement>(".inspector-title");
      if (titleNode) {
        titleNode.textContent = widget.label || widget.id;
      }
      this.syncWidgetPickerOptions(activeTab);
      this.notifyLightMutation();
    });
    labelField.appendChild(labelInput);

    const sublabelField = el("div", "field");
    sublabelField.appendChild(el("label", undefined, "Sublabel (optional)"));
    const sublabelInput = el("input");
    sublabelInput.type = "text";
    sublabelInput.maxLength = MAX_LABEL_LEN;
    sublabelInput.value = widget.sublabel ?? "";
    sublabelInput.placeholder = "None";
    sublabelInput.addEventListener("input", () => {
      const val = sublabelInput.value;
      widget.sublabel = val.length > 0 ? val : null;
      this.notifyLightMutation();
    });
    sublabelField.appendChild(sublabelInput);

    const rowLabels = el("div", "field-pair");
    rowLabels.append(labelField, sublabelField);
    formGrid.appendChild(rowLabels);

    // Grid position & spans (col, row, col_span, row_span) with granular -/+ steppers
    const gridCoords = el("div", "field-pair");

    const addCoordStepper = (
      lbl: string,
      value: number,
      min: number,
      max: number,
      onChange: (n: number) => void,
      rebuildOnStep: boolean
    ): void => {
      const f = el("div", "field");
      f.appendChild(el("label", undefined, lbl));
      const st = el("div", "num-stepper");
      const minus = el("button", "stepper-btn", "−");
      minus.type = "button";
      minus.disabled = value <= min;
      const inp = el("input", "stepper-input");
      inp.type = "number";
      inp.min = String(min);
      inp.max = String(max);
      inp.value = String(value);
      const plus = el("button", "stepper-btn", "+");
      plus.type = "button";
      plus.disabled = value >= max;

      const applyStep = (next: number): void => {
        const clamped = Math.max(min, Math.min(max, next));
        onChange(clamped);
        if (rebuildOnStep) {
          this.props.onDraftMutated();
          this.renderAll();
        } else {
          inp.value = String(clamped);
          this.syncWidgetPickerOptions(activeTab);
          this.notifyLightMutation();
        }
      };

      const readCurrent = (): number => {
        const parsed = Number.parseInt(inp.value, 10);
        return Number.isInteger(parsed) ? parsed : value;
      };
      minus.addEventListener("click", () => applyStep(readCurrent() - 1));
      plus.addEventListener("click", () => applyStep(readCurrent() + 1));
      inp.addEventListener("input", () => {
        const parsed = Number.parseInt(inp.value, 10);
        if (Number.isInteger(parsed)) {
          const clamped = Math.max(min, Math.min(max, parsed));
          minus.disabled = clamped <= min;
          plus.disabled = clamped >= max;
          onChange(clamped);
          this.syncWidgetPickerOptions(activeTab);
          this.notifyLightMutation();
        }
      });

      st.append(minus, inp, plus);
      f.appendChild(st);
      gridCoords.appendChild(f);
    };

    addCoordStepper(
      "Col",
      widget.col,
      0,
      Math.max(0, activeTab.cols - 1),
      (n) => {
        widget.col = Math.max(0, n);
      },
      true
    );
    addCoordStepper(
      "Row",
      widget.row,
      0,
      Math.max(0, activeTab.rows - 1),
      (n) => {
        widget.row = Math.max(0, n);
      },
      true
    );
    addCoordStepper(
      `Col Span (1..${activeTab.cols})`,
      widget.col_span,
      1,
      activeTab.cols,
      (n) => {
        widget.col_span = Math.max(1, n);
      },
      true
    );
    addCoordStepper(
      `Row Span (1..${activeTab.rows})`,
      widget.row_span,
      1,
      activeTab.rows,
      (n) => {
        widget.row_span = Math.max(1, n);
      },
      true
    );
    formGrid.appendChild(gridCoords);

    // Quick Span Presets (1x1..4x2, including 2x3)
    const spanPresetsWrap = el("div", "field");
    spanPresetsWrap.appendChild(el("label", undefined, "Quick Span Presets"));
    const spanPresetsRow = el("div", "preset-chips");
    WIDGET_SPAN_PRESETS.forEach(([cs, rs, lbl]) => {
      const fitsTab = cs <= activeTab.cols && rs <= activeTab.rows;
      const isActive = widget.col_span === cs && widget.row_span === rs;
      const chip = el("button", `preset-chip${isActive ? " active" : ""}`, lbl);
      chip.type = "button";
      chip.disabled = !fitsTab;
      chip.title = fitsTab
        ? `Set widget span to ${cs}×${rs}`
        : `Requires at least ${cs}×${rs} tab grid`;
      chip.addEventListener("click", () => {
        widget.col_span = cs;
        widget.row_span = rs;
        if (widget.col + cs > activeTab.cols) {
          widget.col = Math.max(0, activeTab.cols - cs);
        }
        if (widget.row + rs > activeTab.rows) {
          widget.row = Math.max(0, activeTab.rows - rs);
        }
        this.props.onDraftMutated();
        this.renderAll();
      });
      spanPresetsRow.appendChild(chip);
    });
    spanPresetsWrap.appendChild(spanPresetsRow);
    formGrid.appendChild(spanPresetsWrap);

    // Colors: bg_rgb & fg_rgb (color picker + hex readout)
    const colorRow = el("div", "field-pair");
    colorRow.append(
      this.buildColorField("Background (bg_rgb)", widget.bg_rgb, DEFAULT_BG_RGB, (rgb) => {
        widget.bg_rgb = rgb;
        this.notifyLightMutation();
      }),
      this.buildColorField("Foreground (fg_rgb)", widget.fg_rgb, DEFAULT_FG_RGB, (rgb) => {
        widget.fg_rgb = rgb;
        this.notifyLightMutation();
      })
    );
    formGrid.appendChild(colorRow);

    // Value range (Slider / Gauge) or Long-Press (Button)
    if (widget.kind === "slider" || widget.kind === "gauge") {
      const rangeRow = el("div", "field-triple");

      const addOptInt = (
        lbl: string,
        val: number | null,
        onVal: (v: number | null) => void
      ): void => {
        const f = el("div", "field");
        f.appendChild(el("label", undefined, lbl));
        const inp = el("input");
        inp.type = "number";
        inp.value = val !== null ? String(val) : "";
        inp.addEventListener("input", () => {
          if (inp.value.trim() === "") {
            onVal(null);
          } else {
            const parsed = Number.parseInt(inp.value, 10);
            if (Number.isInteger(parsed)) {
              onVal(parsed);
            }
          }
          this.notifyLightMutation();
        });
        f.appendChild(inp);
        rangeRow.appendChild(f);
      };

      addOptInt("Min", widget.min_value, (v) => {
        widget.min_value = v;
      });
      addOptInt("Max", widget.max_value, (v) => {
        widget.max_value = v;
      });
      addOptInt("Value", widget.value, (v) => {
        widget.value = v;
      });
      formGrid.appendChild(rangeRow);
    } else if (widget.kind === "button") {
      const lpField = el("div", "field");
      lpField.appendChild(el("label", undefined, "Long-Press Threshold (ms, optional)"));
      const lpInput = el("input");
      lpInput.type = "number";
      lpInput.min = "100";
      lpInput.max = "5000";
      lpInput.step = "50";
      lpInput.value = widget.long_press_ms !== null ? String(widget.long_press_ms) : "";
      lpInput.placeholder = `${scene.long_press_ms} (scene default)`;
      lpInput.addEventListener("input", () => {
        if (lpInput.value.trim() === "") {
          widget.long_press_ms = null;
        } else {
          const parsed = Number.parseInt(lpInput.value, 10);
          if (Number.isInteger(parsed) && parsed >= 0) {
            widget.long_press_ms = parsed;
          }
        }
        this.notifyLightMutation();
      });
      lpField.appendChild(lpInput);
      formGrid.appendChild(lpField);
    }

    this.inspectorMount.appendChild(formGrid);

    if (widget.kind === "composite") {
      const compBox = el("div", "inspector-section");
      const compHead = el("div", "inspector-section-head");
      compHead.appendChild(el("span", "inspector-section-title", "Composite Flexbox Structure"));
      const nodeCount = widget.nodes?.length ?? 0;
      compHead.appendChild(
        el("span", "tag usb", `${nodeCount} / ${MAX_NODES_PER_COMPOSITE} nodes`)
      );
      compBox.appendChild(compHead);

      if (widget.template_id) {
        compBox.appendChild(
          el("div", "asset-current-pill mono-val", `template_id: ${widget.template_id}`)
        );
      }

      const subNodeBindings = (widget.nodes ?? []).filter((n) => Boolean(n.id));
      if (subNodeBindings.length > 0) {
        const list = el("div", "comp-inspector-nodelist");
        subNodeBindings.forEach((n) => {
          const nid = n.id ?? "";
          const boundAct = scene.actions[nid];
          const row = el("div", "comp-inspector-noderow");
          row.append(
            el("span", `studio-kind-pill kind-${n.kind}`, n.kind.toUpperCase()),
            el("span", "mono-val comp-inspector-nid", nid),
            el("span", boundAct ? "tag ok" : "tag", boundAct ? classifyAction(boundAct) : "display")
          );
          list.appendChild(row);
        });
        compBox.appendChild(list);
      }

      const studioCta = el("button", "btn btn-sm btn-primary", "Open in Meta-Widget Studio");
      studioCta.type = "button";
      studioCta.addEventListener("click", () => this.callbacks.onEditCompositeInStudio(widget));
      compBox.appendChild(studioCta);

      this.inspectorMount.appendChild(compBox);
    } else {
      // --- Section 2: Lucide Icon Picker + Custom LVGL Asset Upload + Active State Overrides ---
      this.inspectorMount.appendChild(
        buildIconAndStateSection({
          target: widget,
          defaultFgRgb: widget.fg_rgb ?? DEFAULT_FG_RGB,
          defaultBgRgb: widget.bg_rgb ?? DEFAULT_BG_RGB,
          iconService: this.props.iconService,
          connected: this.props.connected,
          customAssetTabContent: this.buildIconSection(activeTab.id, widget),
          hasCustomAsset: Boolean(widget.img_hash16),
          onLightChange: () => this.notifyLightMutation(),
          onStructuralChange: () => {
            this.props.onDraftMutated();
            this.renderAll();
          },
        })
      );

      // --- Section 3: Hub-Side Action Binding Editor ---
      this.inspectorMount.appendChild(this.buildActionSection(getOwnedActionKey));
    }
  }

  private buildColorField(
    labelText: string,
    currentRgb: number | null,
    fallbackRgb: number,
    onChange: (rgb: number) => void
  ): HTMLElement {
    const field = el("div", "field");
    field.appendChild(el("label", undefined, labelText));
    const row = el("div", "color-input-row");

    const hexStr = rgbU32ToHex(currentRgb, fallbackRgb);

    const picker = el("input", "color-picker-native");
    picker.type = "color";
    picker.value = hexStr;

    const hexInput = el("input", "color-hex-input");
    hexInput.type = "text";
    hexInput.maxLength = 7;
    hexInput.value = hexStr;
    hexInput.spellcheck = false;

    picker.addEventListener("input", () => {
      const rgb = hexToRgbU32(picker.value);
      if (rgb !== null) {
        hexInput.value = rgbU32ToHex(rgb, fallbackRgb);
        onChange(rgb);
      }
    });

    hexInput.addEventListener("input", () => {
      const rgb = hexToRgbU32(hexInput.value);
      if (rgb !== null) {
        picker.value = rgbU32ToHex(rgb, fallbackRgb);
        onChange(rgb);
      }
    });

    row.append(picker, hexInput);
    field.appendChild(row);
    return field;
  }

  private buildIconSection(tabId: string, widget: WidgetDef): HTMLElement {
    const box = el("div", "custom-asset-pane");
    const head = el("div", "inspector-section-head");
    head.appendChild(el("span", "active-state-title", "Custom LVGL Asset (img_hash16)"));
    if (widget.img_hash16) {
      const clearBtn = el("button", "btn btn-ghost btn-xs", "Clear Asset");
      clearBtn.type = "button";
      clearBtn.addEventListener("click", () => {
        delete widget.img_hash16;
        this.props.onDraftMutated();
        this.renderAll();
      });
      head.appendChild(clearBtn);
    }
    box.appendChild(head);

    if (widget.img_hash16) {
      const activeMeta = this.props.assets.find((a) => a.hash16 === widget.img_hash16);
      const badgeText = activeMeta
        ? `${widget.img_hash16.slice(0, 16)}… (${activeMeta.width}×${activeMeta.height} ${activeMeta.format}, ${formatByteSize(activeMeta.byte_len)})`
        : `${widget.img_hash16.slice(0, 16)}…`;
      const currentRow = el("div", "asset-current-pill mono-val", badgeText);
      currentRow.title = `hash16: ${widget.img_hash16}`;
      box.appendChild(currentRow);
    }

    // Existing Hub asset library selector
    const pickerField = el("div", "field");
    pickerField.appendChild(el("label", undefined, "Pick Cached Hub Asset"));
    const assetSelect = el("select", "inspector-select");
    const noneOpt = el(
      "option",
      undefined,
      this.props.assets.length > 0 ? "— Select uploaded asset —" : "— No assets cached on Hub yet —"
    );
    noneOpt.value = "";
    noneOpt.selected = !widget.img_hash16;
    assetSelect.appendChild(noneOpt);

    this.props.assets.forEach((asset) => {
      const opt = el(
        "option",
        undefined,
        `${asset.hash16.slice(0, 12)}… · ${asset.width}×${asset.height} ${asset.format} (${formatByteSize(asset.byte_len)})`
      );
      opt.value = asset.hash16;
      opt.selected = widget.img_hash16 === asset.hash16;
      assetSelect.appendChild(opt);
    });

    assetSelect.addEventListener("change", () => {
      if (assetSelect.value) {
        widget.img_hash16 = assetSelect.value;
      } else {
        delete widget.img_hash16;
      }
      this.props.onDraftMutated();
      this.renderAll();
    });
    pickerField.appendChild(assetSelect);
    box.appendChild(pickerField);

    // Upload new PNG / JPEG / WebP / SVG
    const uploadRow = el("div", "asset-upload-row");

    const fmtSelect = el("select", "compact-select compact-select-xs");
    fmtSelect.setAttribute("aria-label", "LVGL pixel format");
    const fmtOpts: ReadonlyArray<readonly ["auto" | AssetFormat, string]> = [
      ["auto", "Format: Auto"],
      ["rgb565a8", "RGB565A8 (Alpha)"],
      ["rgb565", "RGB565 (Opaque)"],
    ];
    fmtOpts.forEach(([val, lbl]) => {
      const opt = el("option", undefined, lbl);
      opt.value = val;
      fmtSelect.appendChild(opt);
    });

    const fileInput = el("input", "file-input-hidden");
    fileInput.type = "file";
    fileInput.accept = "image/png,image/jpeg,image/webp,image/svg+xml";
    fileInput.disabled = this.props.uploadBusy || !this.props.connected;

    const uploadBtn = el(
      "button",
      "btn btn-sm",
      this.props.uploadBusy ? "Transcoding…" : "Upload Icon (96×96)"
    );
    uploadBtn.type = "button";
    uploadBtn.disabled = this.props.uploadBusy || !this.props.connected;
    uploadBtn.title = this.props.connected
      ? "Upload PNG/JPEG/WebP/SVG (max 1.4 MiB) -> POST /api/v1/assets"
      : "Connect to cyd-hub to upload icons";
    uploadBtn.addEventListener("click", () => fileInput.click());

    const statusLine = el("div", "asset-upload-hint", "PNG, JPEG, WebP, or SVG · max 1.4 MiB");

    fileInput.addEventListener("change", () => {
      const file = fileInput.files?.[0];
      fileInput.value = "";
      if (!file) {
        return;
      }
      if (file.size === 0) {
        this.props.onSetEditorError("Selected image file is empty.");
        this.renderErrorBanner();
        return;
      }
      if (file.size > MAX_CLIENT_ASSET_BYTES) {
        this.props.onSetEditorError(
          `Image "${file.name}" is ${(file.size / (1024 * 1024)).toFixed(2)} MiB (max 1.40 MiB client limit).`
        );
        this.renderErrorBanner();
        return;
      }

      const inferredMime = inferAssetMime(file);
      if (!inferredMime) {
        this.props.onSetEditorError(
          `Unsupported file type for "${file.name}". Use PNG, JPEG, WebP, or SVG.`
        );
        this.renderErrorBanner();
        return;
      }

      this.props.onSetEditorError(null);
      const targetTabId = tabId;
      const targetWidgetId = widget.id;
      void (async () => {
        try {
          const buf = await file.arrayBuffer();
          const base64 = arrayBufferToBase64(buf);
          const selectedFmt = fmtSelect.value;
          const req: UploadAssetRequest = {
            data_base64: base64,
            max_width: 96,
            max_height: 96,
            mime: inferredMime,
            ...(selectedFmt === "rgb565" || selectedFmt === "rgb565a8"
              ? { format: selectedFmt }
              : {}),
          };
          const meta = await this.callbacks.onUploadAsset(req);
          // Re-resolve widget in current draftScene by ID (avoid mutating a stale/reverted reference)
          const liveTab = this.props.draftScene.tabs.find((t) => t.id === targetTabId);
          const liveWidget =
            liveTab?.widgets.find((w) => w.id === targetWidgetId) ??
            this.props.draftScene.tabs
              .flatMap((t) => t.widgets)
              .find((w) => w.id === targetWidgetId);
          if (!liveWidget) {
            return;
          }
          liveWidget.img_hash16 = meta.hash16;
          this.props.onDraftMutated();
          this.renderAll();
        } catch {
          // Error surfaced by parent callback via editorError
        }
      })();
    });

    uploadRow.append(fmtSelect, uploadBtn, fileInput);
    box.append(uploadRow, statusLine);
    return box;
  }

  private buildActionSection(getActionKey: () => string | null): HTMLElement {
    const scene = this.props.draftScene;
    const initialKey = getActionKey();
    const currentAction = initialKey !== null ? scene.actions[initialKey] : undefined;
    const category = classifyAction(currentAction);

    const box = el("div", "inspector-section");
    const head = el("div", "inspector-section-head");
    head.appendChild(el("span", "inspector-section-title", "Hub Action Binding"));
    box.appendChild(head);

    const catField = el("div", "field");
    catField.appendChild(el("label", undefined, "Action Type"));
    const catSelect = el("select", "inspector-select");

    const catOptions: ReadonlyArray<readonly [ActionCategory, string]> = [
      ["none", "None (Visual / Display Only)"],
      ["media", "Media Control (Play/Pause/Mute/Skip)"],
      ["volume_slider", "Volume Slider (0..1000)"],
      ["volume_step", "Volume Step (+/- Delta)"],
      ["volume_set", "Volume Set (Absolute Level)"],
      ["named_hotkey", "Named Hotkey (Agent Allowlist)"],
      ["hold_key", "Hold Key (Momentary Leased Key)"],
      ["launch_app", "Launch Approved App"],
      ["telemetry", "Host Telemetry Query"],
      ["switch_target", "Switch Target Computer"],
      ["cycle_target", "Cycle Target Computer"],
      ["switch_tab", "Switch Deck Tab"],
      ["release_all", "Emergency Release All Keys"],
    ];

    catOptions.forEach(([val, lbl]) => {
      const opt = el("option", undefined, lbl);
      opt.value = val;
      opt.selected = category === val;
      catSelect.appendChild(opt);
    });

    if (category === "custom") {
      const customOpt = el("option", undefined, "Custom / Advanced Action (Preserved)");
      customOpt.value = "custom";
      customOpt.selected = true;
      catSelect.appendChild(customOpt);
    }

    catSelect.addEventListener("change", () => {
      const nextCat = catSelect.value as ActionCategory;
      if (nextCat === "custom") {
        return;
      }
      const actionKey = getActionKey();
      if (actionKey === null) {
        this.props.onSetEditorError(
          "Assign a unique non-empty Widget ID before binding an action."
        );
        this.renderErrorBanner();
        return;
      }
      const nextAct = defaultActionForCategory(nextCat, scene, this.props.targets);
      if (nextAct) {
        scene.actions[actionKey] = nextAct;
      } else {
        delete scene.actions[actionKey];
      }
      this.props.onDraftMutated();
      this.renderAll();
    });

    catField.appendChild(catSelect);
    box.appendChild(catField);

    // Variant-specific controls
    const details = el("div", "action-details");
    if (currentAction) {
      this.populateActionDetails(details, getActionKey, currentAction);
      box.appendChild(details);
    }

    const capHint = el("p", "inspector-note", actionCapabilityHint(currentAction));
    box.appendChild(capHint);

    return box;
  }

  private populateActionDetails(
    container: HTMLElement,
    getActionKey: () => string | null,
    action: ButtonAction
  ): void {
    const scene = this.props.draftScene;

    const setAction = (next: ButtonAction, rebuildInspector = false): void => {
      const actionKey = getActionKey();
      if (actionKey === null) {
        return;
      }
      scene.actions[actionKey] = next;
      if (rebuildInspector) {
        this.props.onDraftMutated();
        this.renderAll();
      } else {
        this.notifyLightMutation();
      }
    };

    if (action.action === "agent" && action.type === "media") {
      const f = el("div", "field");
      f.appendChild(el("label", undefined, "Media Command"));
      const sel = el("select", "inspector-select");
      MEDIA_CMD_OPTIONS.forEach(([cmd, lbl]) => {
        const opt = el("option", undefined, lbl);
        opt.value = cmd;
        opt.selected = action.data === cmd;
        sel.appendChild(opt);
      });
      sel.addEventListener("change", () => {
        setAction({ action: "agent", type: "media", data: sel.value as MediaCmd });
      });
      f.appendChild(sel);
      container.appendChild(f);
      return;
    }

    if (action.action === "volume_slider") {
      this.appendVolumeTargetEditor(container, action.target, (nextTarget, rebuild) => {
        setAction({ action: "volume_slider", target: nextTarget }, rebuild);
      });
      return;
    }

    if (action.action === "agent" && action.type === "volume_step") {
      this.appendVolumeTargetEditor(container, action.data.target, (nextTarget, rebuild) => {
        setAction(
          {
            action: "agent",
            type: "volume_step",
            data: { target: nextTarget, delta: action.data.delta },
          },
          rebuild
        );
      });
      const deltaField = el("div", "field");
      deltaField.appendChild(el("label", undefined, "Step Delta (-1000..1000, 50 = 5%)"));
      const deltaInp = el("input");
      deltaInp.type = "number";
      deltaInp.min = "-1000";
      deltaInp.max = "1000";
      deltaInp.step = "10";
      deltaInp.value = String(action.data.delta);
      deltaInp.addEventListener("input", () => {
        const parsed = Number.parseInt(deltaInp.value, 10);
        if (Number.isInteger(parsed)) {
          action.data.delta = Math.max(-1000, Math.min(1000, parsed));
          this.notifyLightMutation();
        }
      });
      deltaField.appendChild(deltaInp);
      container.appendChild(deltaField);
      return;
    }

    if (action.action === "agent" && action.type === "volume_set") {
      this.appendVolumeTargetEditor(container, action.data.target, (nextTarget, rebuild) => {
        setAction(
          {
            action: "agent",
            type: "volume_set",
            data: { target: nextTarget, level_0_to_1000: action.data.level_0_to_1000 },
          },
          rebuild
        );
      });
      const lvlField = el("div", "field");
      lvlField.appendChild(el("label", undefined, "Target Level (0..1000 per-mille)"));
      const lvlInp = el("input");
      lvlInp.type = "number";
      lvlInp.min = "0";
      lvlInp.max = "1000";
      lvlInp.step = "10";
      lvlInp.value = String(action.data.level_0_to_1000);
      lvlInp.addEventListener("input", () => {
        const parsed = Number.parseInt(lvlInp.value, 10);
        if (Number.isInteger(parsed)) {
          action.data.level_0_to_1000 = Math.max(0, Math.min(1000, parsed));
          this.notifyLightMutation();
        }
      });
      lvlField.appendChild(lvlInp);
      container.appendChild(lvlField);
      return;
    }

    if (action.action === "agent" && action.type === "named_hotkey") {
      const f = el("div", "field");
      f.appendChild(el("label", undefined, "Allowlisted Hotkey ID"));
      const inp = el("input");
      inp.type = "text";
      inp.value = action.data.id;
      inp.placeholder = "e.g. edit.copy";
      inp.spellcheck = false;
      inp.addEventListener("input", () => {
        action.data.id = inp.value;
        this.notifyLightMutation();
      });
      f.appendChild(inp);

      const presetRow = el("div", "preset-chips");
      NAMED_HOTKEY_PRESETS.forEach((preset) => {
        const chip = el("button", "preset-chip", preset);
        chip.type = "button";
        chip.addEventListener("click", () => {
          action.data.id = preset;
          inp.value = preset;
          this.notifyLightMutation();
        });
        presetRow.appendChild(chip);
      });
      container.append(f, presetRow);
      return;
    }

    if (action.action === "hold_key") {
      const firstKey = action.keys[0];
      const currentPhysical: NamedPhysicalKey =
        firstKey && "physical" in firstKey && typeof firstKey.physical === "string"
          ? firstKey.physical
          : "f13";

      const keyField = el("div", "field");
      keyField.appendChild(el("label", undefined, "Physical Scancode Key"));
      const keySel = el("select", "inspector-select");
      let matched = false;
      HOLD_KEY_OPTIONS.forEach(([pk, lbl]) => {
        const opt = el("option", undefined, lbl);
        opt.value = pk;
        if (pk === currentPhysical) {
          opt.selected = true;
          matched = true;
        }
        keySel.appendChild(opt);
      });
      if (!matched) {
        const extraOpt = el("option", undefined, currentPhysical);
        extraOpt.value = currentPhysical;
        extraOpt.selected = true;
        keySel.appendChild(extraOpt);
      }
      keySel.addEventListener("change", () => {
        action.keys = [{ physical: keySel.value as NamedPhysicalKey }];
        this.notifyLightMutation();
      });
      keyField.appendChild(keySel);

      const modsWrap = el("div", "field");
      modsWrap.appendChild(el("label", undefined, "Modifiers"));
      const modsRow = el("div", "mods-check-row");
      const activeMods = new Set<Modifier>(action.mods ?? []);
      MODIFIER_OPTIONS.forEach(([mod, lbl]) => {
        const modLabel = el("label", "mod-check");
        const cb = el("input");
        cb.type = "checkbox";
        cb.checked = activeMods.has(mod);
        cb.addEventListener("change", () => {
          if (cb.checked) {
            activeMods.add(mod);
          } else {
            activeMods.delete(mod);
          }
          action.mods = Array.from(activeMods);
          this.notifyLightMutation();
        });
        modLabel.append(cb, document.createTextNode(lbl));
        modsRow.appendChild(modLabel);
      });
      modsWrap.appendChild(modsRow);

      const ttlField = el("div", "field");
      ttlField.appendChild(el("label", undefined, "Max Lease TTL (ms, stuck-key safety)"));
      const ttlInp = el("input");
      ttlInp.type = "number";
      ttlInp.min = "500";
      ttlInp.max = "60000";
      ttlInp.step = "500";
      ttlInp.value = action.ttl_ms !== undefined && action.ttl_ms !== null ? String(action.ttl_ms) : "15000";
      ttlInp.addEventListener("input", () => {
        const parsed = Number.parseInt(ttlInp.value, 10);
        if (Number.isInteger(parsed) && parsed >= 100) {
          action.ttl_ms = parsed;
          this.notifyLightMutation();
        }
      });
      ttlField.appendChild(ttlInp);

      container.append(keyField, modsWrap, ttlField);
      return;
    }

    if (action.action === "agent" && action.type === "launch_app") {
      const f = el("div", "field");
      f.appendChild(el("label", undefined, "Approved App ID or Name"));
      const inp = el("input");
      inp.type = "text";
      inp.value = action.data.id_or_name;
      inp.placeholder = "e.g. vscode";
      inp.spellcheck = false;
      inp.addEventListener("input", () => {
        action.data.id_or_name = inp.value;
        this.notifyLightMutation();
      });
      f.appendChild(inp);
      container.appendChild(f);
      return;
    }

    if (
      action.action === "agent" &&
      (action.type === "get_stats" ||
        action.type === "get_master_volume" ||
        action.type === "get_idle_ms" ||
        action.type === "get_foreground_app")
    ) {
      const f = el("div", "field");
      f.appendChild(el("label", undefined, "Telemetry Command"));
      const sel = el("select", "inspector-select");
      TELEMETRY_CMD_OPTIONS.forEach(([cmd, lbl]) => {
        const opt = el("option", undefined, lbl);
        opt.value = cmd;
        opt.selected = action.type === cmd;
        sel.appendChild(opt);
      });
      sel.addEventListener("change", () => {
        const nextCmd = sel.value as
          | "get_stats"
          | "get_master_volume"
          | "get_idle_ms"
          | "get_foreground_app";
        setAction({ action: "agent", type: nextCmd });
      });
      f.appendChild(sel);
      container.appendChild(f);
      return;
    }

    if (action.action === "switch_target") {
      const f = el("div", "field");
      f.appendChild(el("label", undefined, "Target Computer ID"));
      const inp = el("input");
      inp.type = "text";
      inp.value = action.target_id;
      inp.placeholder = "e.g. local";
      inp.spellcheck = false;
      inp.addEventListener("input", () => {
        action.target_id = inp.value;
        this.notifyLightMutation();
      });
      f.appendChild(inp);
      if (this.props.targets.length > 0) {
        const chips = el("div", "preset-chips");
        this.props.targets.forEach((t) => {
          const chip = el("button", "preset-chip", t.target_id);
          chip.type = "button";
          chip.addEventListener("click", () => {
            action.target_id = t.target_id;
            inp.value = t.target_id;
            this.notifyLightMutation();
          });
          chips.appendChild(chip);
        });
        container.append(f, chips);
      } else {
        container.appendChild(f);
      }
      return;
    }

    if (action.action === "switch_tab") {
      const f = el("div", "field");
      f.appendChild(el("label", undefined, "Destination Tab"));
      const sel = el("select", "inspector-select");
      scene.tabs.forEach((t) => {
        const opt = el("option", undefined, `${t.title} (${t.id})`);
        opt.value = t.id;
        opt.selected = action.tab_id === t.id;
        sel.appendChild(opt);
      });
      sel.addEventListener("change", () => {
        action.tab_id = sel.value;
        this.notifyLightMutation();
      });
      f.appendChild(sel);
      container.appendChild(f);
      return;
    }

    if (action.action === "cycle_target" || (action.action === "agent" && action.type === "release_all")) {
      return;
    }

    // Read-only JSON preview for preserved custom/advanced action variants
    const pre = el("pre", "action-json-preview", JSON.stringify(action, null, 2));
    container.appendChild(pre);
  }

  private appendVolumeTargetEditor(
    container: HTMLElement,
    target: VolumeTarget,
    onChange: (nextTarget: VolumeTarget, rebuild: boolean) => void
  ): void {
    const kind = volumeTargetKind(target);

    const f = el("div", "field");
    f.appendChild(el("label", undefined, "Audio Target"));
    const sel = el("select", "inspector-select");
    const masterOpt = el("option", undefined, "System Master Volume");
    masterOpt.value = "master";
    masterOpt.selected = kind === "master";
    const appOpt = el("option", undefined, "Per-App Audio Session");
    appOpt.value = "app";
    appOpt.selected = kind === "app";
    sel.append(masterOpt, appOpt);
    sel.addEventListener("change", () => {
      if (sel.value === "master") {
        onChange("master", true);
      } else {
        onChange({ app: volumeTargetAppName(target) || "Spotify" }, true);
      }
    });
    f.appendChild(sel);
    container.appendChild(f);

    if (kind === "app") {
      const appField = el("div", "field");
      appField.appendChild(el("label", undefined, "Process / App Name"));
      const appInp = el("input");
      appInp.type = "text";
      appInp.value = volumeTargetAppName(target);
      appInp.placeholder = "e.g. Spotify.exe or Discord";
      appInp.spellcheck = false;
      appInp.addEventListener("input", () => {
        onChange({ app: appInp.value }, false);
      });
      appField.appendChild(appInp);
      container.appendChild(appField);
    }
  }
}

function inferAssetMime(file: File): string | null {
  const allowed = new Set(["image/png", "image/jpeg", "image/webp", "image/svg+xml"]);
  if (file.type && allowed.has(file.type.toLowerCase())) {
    return file.type.toLowerCase();
  }
  const lower = file.name.toLowerCase();
  if (lower.endsWith(".png")) return "image/png";
  if (lower.endsWith(".jpg") || lower.endsWith(".jpeg")) return "image/jpeg";
  if (lower.endsWith(".webp")) return "image/webp";
  if (lower.endsWith(".svg")) return "image/svg+xml";
  return null;
}
