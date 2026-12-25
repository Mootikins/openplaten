import {
  buildActiveStateEditor,
  buildDefaultIconField,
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
  findSwapCandidate,
  isGridRectFree,
  renderDeckCanvas,
  setActiveDeckDrag,
  updateDeckChromeTelemetry,
} from "./scenePreview.ts";
import { createSplitHandle } from "./splitter.ts";
import {
  findFirstFreeRect,
  instantiateMetaWidgetForScene,
  isBuiltinMetaWidgetId,
  validateCompositeNodesClient,
} from "./studio.ts";
import {
  applySceneThemePreset,
  buildBindingPicker,
  buildColorFieldWithSwatches,
  buildCustomAssetSection,
  buildInlineColorSwatches,
  buildSharedActionEditor,
  classifyFullAction,
  closeActiveOverlay,
  createCollapsibleSection,
  createContrastBadge,
  createUiIcon,
  describeBindingFriendly,
  isEditableElement,
  isValidBindKey,
  openAnchoredPopover,
  openContextMenu,
  SCENE_THEMES,
  UndoStack,
  type ContextMenuItem,
} from "./ui.ts";
import {
  DEFAULT_LONG_PRESS_MS,
  MAX_COLS_PER_TAB,
  MAX_COMPOSITE_NODES_PER_TAB,
  MAX_LABEL_LEN,
  MAX_NODE_BORDER_PX,
  MAX_NODE_RADIUS_PX,
  MAX_NODES_PER_COMPOSITE,
  MAX_RGB_COLOR,
  MAX_ROWS_PER_TAB,
  MAX_TABS_PER_SCENE,
  MAX_WIDGET_ID_LEN,
  MAX_WIDGETS_PER_TAB,
  type AssetMetadata,
  type ButtonAction,
  type DeviceSummary,
  type DisplayProfileId,
  type LiveStateSnapshot,
  type MetaWidgetTemplate,
  type SceneDocument,
  type SyncMetaWidgetInstancesRequest,
  type TabDef,
  type TabScope,
  type TargetSummary,
  type UploadAssetRequest,
  type WidgetDef,
  type WidgetKind,
} from "./types.ts";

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
  if (containsNul(scene.name)) errors.push("Scene name cannot contain NUL characters.");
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
      errors.push(`Tab "${tab.id}" has ${tab.widgets.length} widgets (max ${MAX_WIDGETS_PER_TAB}).`);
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

      if (utf8ByteLen(w.label) > MAX_LABEL_LEN || containsNul(w.label)) {
        errors.push(`Widget "${w.id}" label exceeds ${MAX_LABEL_LEN} UTF-8 bytes or contains NUL.`);
      }
      if (w.sublabel !== null && (utf8ByteLen(w.sublabel) > MAX_LABEL_LEN || containsNul(w.sublabel))) {
        errors.push(`Widget "${w.id}" sublabel exceeds ${MAX_LABEL_LEN} UTF-8 bytes or contains NUL.`);
      }
      if (w.bind && !isValidBindKey(w.bind)) {
        errors.push(
          `Widget "${w.id}" bind "${w.bind}" must be a built-in binding key or lua:<key> (1..=64 [a-z0-9._:-]).`
        );
      }
      if (w.col_span < 1 || w.row_span < 1) {
        errors.push(`Widget "${w.id}" span must be >= 1.`);
      }
      if (w.col < 0 || w.col + w.col_span > tab.cols) {
        errors.push(`Widget "${w.id}" exceeds tab "${tab.id}" column bounds (${w.col}+${w.col_span} > ${tab.cols}).`);
      }
      if (w.row < 0 || w.row + w.row_span > tab.rows) {
        errors.push(`Widget "${w.id}" exceeds tab "${tab.id}" row bounds (${w.row}+${w.row_span} > ${tab.rows}).`);
      }
      if (w.bg_rgb !== null && (w.bg_rgb < 0 || w.bg_rgb > MAX_RGB_COLOR)) {
        errors.push(`Widget "${w.id}" bg_rgb out of 24-bit RGB range.`);
      }
      if (w.fg_rgb !== null && (w.fg_rgb < 0 || w.fg_rgb > MAX_RGB_COLOR)) {
        errors.push(`Widget "${w.id}" fg_rgb out of 24-bit RGB range.`);
      }
      if (typeof w.radius_px === "number" && (w.radius_px < 0 || w.radius_px > MAX_NODE_RADIUS_PX)) {
        errors.push(`Widget "${w.id}" radius_px must be in 0..=${MAX_NODE_RADIUS_PX}.`);
      }
      if (typeof w.border_px === "number" && (w.border_px < 0 || w.border_px > MAX_NODE_BORDER_PX)) {
        errors.push(`Widget "${w.id}" border_px must be in 0..=${MAX_NODE_BORDER_PX}.`);
      }
      if (typeof w.border_rgb === "number" && (w.border_rgb < 0 || w.border_rgb > MAX_RGB_COLOR)) {
        errors.push(`Widget "${w.id}" border_rgb out of 24-bit RGB range.`);
      }
      if (w.min_value !== null && !isValidI32(w.min_value)) errors.push(`Widget "${w.id}" min_value out of i32 range.`);
      if (w.max_value !== null && !isValidI32(w.max_value)) errors.push(`Widget "${w.id}" max_value out of i32 range.`);
      if (w.value !== null && !isValidI32(w.value)) errors.push(`Widget "${w.id}" value out of i32 range.`);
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
      if (typeof w.active_label === "string" && (utf8ByteLen(w.active_label) > MAX_LABEL_LEN || containsNul(w.active_label))) {
        errors.push(`Widget "${w.id}" active_label exceeds ${MAX_LABEL_LEN} UTF-8 bytes or contains NUL.`);
      }
      if (typeof w.active_bg_rgb === "number" && (w.active_bg_rgb < 0 || w.active_bg_rgb > MAX_RGB_COLOR)) {
        errors.push(`Widget "${w.id}" active_bg_rgb out of 24-bit RGB range.`);
      }
      if (typeof w.active_fg_rgb === "number" && (w.active_fg_rgb < 0 || w.active_fg_rgb > MAX_RGB_COLOR)) {
        errors.push(`Widget "${w.id}" active_fg_rgb out of 24-bit RGB range.`);
      }
      if (
        w.template_id !== undefined &&
        w.template_id !== null &&
        (w.template_id.length === 0 || utf8ByteLen(w.template_id) > MAX_WIDGET_ID_LEN || containsNul(w.template_id))
      ) {
        errors.push(`Widget "${w.id}" template_id is invalid or out of bounds.`);
      }

      if (w.kind === "composite") {
        const compNodes = w.nodes ?? [];
        errors.push(...validateCompositeNodesClient(compNodes, widgetIds, `Widget "${w.id}"`));
        totalCompositeNodes += compNodes.length;
        if (totalCompositeNodes > MAX_COMPOSITE_NODES_PER_TAB) {
          errors.push(`Tab "${tab.id}" exceeds ${MAX_COMPOSITE_NODES_PER_TAB} total composite nodes (${totalCompositeNodes}).`);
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
      errors.push(`Action for "${actionWidgetId}" targets deleted/missing tab "${act.tab_id}".`);
    }
  }

  return errors;
}

function isIdUsedByOtherWidget(scene: SceneDocument, self: WidgetDef, candidateId: string): boolean {
  for (const tab of scene.tabs) {
    for (const w of tab.widgets) {
      if (w !== self && w.id === candidateId) return true;
      if (w.nodes) {
        for (const n of w.nodes) {
          if (n.id === candidateId) return true;
        }
      }
    }
  }
  return false;
}

/**
 * Returns the first unoccupied cell on `tab`, or `null` if the tab grid is completely full.
 */
export function findFirstFreeCell(tab: TabDef): { row: number; col: number } | null {
  return findFirstFreeRect(tab, 1, 1);
}

export function generateUniqueWidgetId(scene: SceneDocument, prefix = "btn_custom"): string {
  const used = new Set<string>();
  for (const tab of scene.tabs) {
    for (const w of tab.widgets) {
      used.add(w.id);
      if (w.nodes) {
        for (const n of w.nodes) {
          if (n.id) used.add(n.id);
        }
      }
    }
  }
  for (let n = 1; n < 10000; n++) {
    const candidate = `${prefix}_${n}`;
    if (!used.has(candidate)) return candidate;
  }
  return `${prefix}_${Date.now()}`;
}

export function generateUniqueTabId(scene: SceneDocument): string {
  const used = new Set(scene.tabs.map((t) => t.id));
  for (let n = 2; n < 1000; n++) {
    const candidate = `tab_${n}`;
    if (!used.has(candidate)) return candidate;
  }
  return `tab_${Date.now()}`;
}

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  className?: string,
  text?: string
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

// --- Interactive Deck Editor View ---

export interface DeckEditorCallbacks {
  readonly onPushScene: (scene: SceneDocument) => Promise<void>;
  readonly onRevertScene: () => void;
  readonly onUploadAsset: (req: UploadAssetRequest) => Promise<AssetMetadata>;
  readonly onResyncDevice: (deviceId: string) => void;
  readonly onEditCompositeInStudio: (widget: WidgetDef, tabId: string) => void;
  readonly onSyncTemplateInstances: (templateId: string, req: SyncMetaWidgetInstancesRequest) => Promise<void>;
  readonly onNotify: (variant: "info" | "ok" | "warn" | "error", text: string) => void;
}

const TAB_GRID_PRESETS: ReadonlyArray<readonly [number, number, string]> = [
  [4, 3, "4×3"],
  [5, 3, "5×3"],
  [5, 4, "5×4"],
  [6, 4, "6×4"],
  [8, 4, "8×4"],
  [9, 5, "9×5"],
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

interface DeckSnapshot {
  readonly scene: SceneDocument;
  readonly activeTabId: string;
  readonly selectedWidgetId: string | null;
}

interface CopiedWidgetBundle {
  readonly widget: WidgetDef;
  readonly actions: Record<string, ButtonAction>;
}

interface CopiedWidgetStyle {
  readonly bg_rgb: number | null;
  readonly fg_rgb: number | null;
  readonly radius_px?: number | null;
  readonly border_px?: number | null;
  readonly border_rgb?: number | null;
  readonly active_bg_rgb?: number;
  readonly active_fg_rgb?: number;
}

function getTemplateBadgeMeta(tpl: MetaWidgetTemplate): { readonly text: string; readonly cls: string } {
  const hasBuiltin = tpl.has_builtin_default === true || isBuiltinMetaWidgetId(tpl.id);
  if (tpl.source === "builtin") {
    return { text: "Starter", cls: "usb" };
  }
  if (tpl.source === "lua") {
    return { text: "Lua", cls: "wifi" };
  }
  if (hasBuiltin) {
    return { text: "Customized", cls: "ok" };
  }
  return { text: "Custom", cls: "ok" };
}

export interface DeckEditorProps {
  readonly isActivePage: boolean;
  readonly savedScene: SceneDocument;
  readonly draftScene: SceneDocument;
  readonly activeTabId: string;
  readonly selectedWidgetId: string | null;
  readonly assets: readonly AssetMetadata[];
  readonly metaWidgets: readonly MetaWidgetTemplate[];
  readonly devices: readonly DeviceSummary[];
  readonly targets: readonly TargetSummary[];
  readonly activeTarget: string | null;
  readonly liveState: LiveStateSnapshot | null;
  readonly connected: boolean;
  readonly pushBusy: boolean;
  readonly uploadBusy: boolean;
  readonly syncBusy: boolean;
  readonly editorError: string | null;
  readonly resyncDeviceId: string;
  readonly resyncBusy: boolean;
  readonly iconService: IconService;
  readonly onDraftMutated: () => void;
  readonly onReplaceDraftScene: (scene: SceneDocument, activeTabId: string, selectedWidgetId: string | null) => void;
  readonly onSelectTab: (tabId: string) => void;
  readonly onSelectWidget: (widgetId: string | null) => void;
  readonly onSelectedWidgetRenamed: (nextId: string) => void;
  readonly onSelectResyncDevice: (deviceId: string) => void;
  readonly onSetEditorError: (msg: string | null) => void;
}

export class DeckEditorView {
  private readonly callbacks: DeckEditorCallbacks;
  private props: DeckEditorProps;

  private leftSidebarW = 228;
  private rightInspectorW = 368;
  private leftVisible = true;
  private rightVisible = true;
  private previewActiveState = false;
  private previewLiveData = false;
  private highlightedWidgetIds = new Set<string>();
  private highlightTimer: number | null = null;
  private copiedWidget: CopiedWidgetBundle | null = null;
  private copiedStyle: CopiedWidgetStyle | null = null;
  private readonly inspectorSectionStates = new Map<string, boolean>();
  private readonly history: UndoStack<DeckSnapshot>;

  // Persistent sub-containers
  private readonly workspaceEl: HTMLDivElement;
  private readonly leftSidebarMount: HTMLElement;
  private readonly leftSplitHandle: HTMLElement;
  private readonly rightSplitHandle: HTMLElement;
  private readonly toolbarMount: HTMLDivElement;
  private readonly errorMount: HTMLDivElement;
  private readonly tabBarMount: HTMLDivElement;
  private readonly canvasHeaderMount: HTMLDivElement;
  private readonly canvasMount: HTMLDivElement;
  private readonly inspectorMount: HTMLElement;

  // Live-updated toolbar handles
  private dirtyBadgeEl: HTMLSpanElement | null = null;
  private deviceSyncPillEl: HTMLSpanElement | null = null;
  private pushBtnEl: HTMLButtonElement | null = null;
  private revertBtnEl: HTMLButtonElement | null = null;
  private undoBtnEl: HTMLButtonElement | null = null;
  private redoBtnEl: HTMLButtonElement | null = null;
  private resyncControlsMount: HTMLDivElement | null = null;
  private widgetPickerSelect: HTMLSelectElement | null = null;

  constructor(container: HTMLElement, initialProps: DeckEditorProps, callbacks: DeckEditorCallbacks) {
    this.props = initialProps;
    this.callbacks = callbacks;
    this.history = new UndoStack<DeckSnapshot>(
      {
        scene: cloneScene(initialProps.draftScene),
        activeTabId: initialProps.activeTabId,
        selectedWidgetId: initialProps.selectedWidgetId,
      },
      50
    );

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
      minPx: 180,
      maxPx: () => Math.max(180, this.workspaceEl.clientWidth - (this.rightVisible ? this.rightInspectorW : 0) - 360 - 16),
      defaultPx: 228,
      getSize: () => this.leftSidebarW,
      setSize: (px) => {
        this.leftSidebarW = px;
        applyWorkspaceColumns();
      },
      ariaLabel: "Resize Deck Left Sidebar",
    });
    this.leftSplitHandle = leftSplit;

    const rightSplit = createSplitHandle({
      orientation: "vertical",
      direction: -1,
      minPx: 300,
      maxPx: () => Math.max(300, this.workspaceEl.clientWidth - (this.leftVisible ? this.leftSidebarW : 0) - 360 - 16),
      defaultPx: 368,
      getSize: () => this.rightInspectorW,
      setSize: (px) => {
        this.rightInspectorW = px;
        applyWorkspaceColumns();
      },
      ariaLabel: "Resize Deck Right Inspector",
    });
    this.rightSplitHandle = rightSplit;

    workspace.append(this.leftSidebarMount, leftSplit, stage, rightSplit, this.inspectorMount);
    root.append(this.toolbarMount, this.errorMount, this.tabBarMount, workspace);
    container.replaceChildren(root);

    this.applyPanelVisibility();

    if (typeof ResizeObserver !== "undefined") {
      const ro = new ResizeObserver(() => {
        const w = this.workspaceEl.clientWidth;
        if (w <= 0) return;
        const maxLeft = Math.max(180, w - (this.rightVisible ? this.rightInspectorW : 0) - 360 - 16);
        if (this.leftSidebarW > maxLeft) this.leftSidebarW = maxLeft;
        const maxRight = Math.max(300, w - (this.leftVisible ? this.leftSidebarW : 0) - 360 - 16);
        if (this.rightInspectorW > maxRight) this.rightInspectorW = maxRight;
        applyWorkspaceColumns();
      });
      ro.observe(this.workspaceEl);
    }

    document.addEventListener("keydown", (evt) => this.handleKeyDown(evt));

    this.renderAll();
  }

  private captureHistory(coalesce = false): void {
    this.history.record(
      {
        scene: cloneScene(this.props.draftScene),
        activeTabId: this.props.activeTabId,
        selectedWidgetId: this.props.selectedWidgetId,
      },
      coalesce
    );
    this.syncUndoRedoButtons();
  }

  resetHistoryFromCurrent(): void {
    this.history.reset({
      scene: cloneScene(this.props.draftScene),
      activeTabId: this.props.activeTabId,
      selectedWidgetId: this.props.selectedWidgetId,
    });
    this.syncUndoRedoButtons();
  }

  private syncUndoRedoButtons(): void {
    if (this.undoBtnEl) this.undoBtnEl.disabled = !this.history.canUndo();
    if (this.redoBtnEl) this.redoBtnEl.disabled = !this.history.canRedo();
  }

  private performUndo(): void {
    const prev = this.history.undo();
    if (prev) {
      this.props.onReplaceDraftScene(cloneScene(prev.scene), prev.activeTabId, prev.selectedWidgetId);
      this.callbacks.onNotify("info", "Undid last Deck change.");
    }
  }

  private performRedo(): void {
    const next = this.history.redo();
    if (next) {
      this.props.onReplaceDraftScene(cloneScene(next.scene), next.activeTabId, next.selectedWidgetId);
      this.callbacks.onNotify("info", "Redid Deck change.");
    }
  }

  private handleKeyDown(evt: KeyboardEvent): void {
    if (!this.props.isActivePage) return;
    if (document.querySelector(".icon-modal-backdrop")) return;

    const mod = evt.ctrlKey || evt.metaKey;

    if (mod && evt.key.toLowerCase() === "s") {
      evt.preventDefault();
      if (this.props.connected && !this.props.pushBusy) {
        const clientErrors = validateSceneClient(this.props.draftScene);
        if (clientErrors.length > 0) {
          this.props.onSetEditorError(clientErrors.join(" · "));
          this.renderErrorBanner();
        } else {
          this.props.onSetEditorError(null);
          void this.callbacks.onPushScene(cloneScene(this.props.draftScene));
        }
      }
      return;
    }

    if (isEditableElement(evt.target)) return;

    if (mod && evt.key.toLowerCase() === "z") {
      evt.preventDefault();
      if (evt.shiftKey) this.performRedo();
      else this.performUndo();
      return;
    }
    if (mod && evt.key.toLowerCase() === "y") {
      evt.preventDefault();
      this.performRedo();
      return;
    }

    const activeTab = this.getActiveTab();
    const selected = this.getSelectedWidget(activeTab);

    if (mod && evt.key.toLowerCase() === "d") {
      if (selected) {
        evt.preventDefault();
        this.duplicateWidget(activeTab, selected);
      }
      return;
    }
    if (mod && evt.key.toLowerCase() === "c") {
      const sel = window.getSelection();
      if (sel && !sel.isCollapsed) return;
      if (selected) {
        evt.preventDefault();
        this.copyWidget(selected);
      }
      return;
    }
    if (mod && evt.key.toLowerCase() === "v") {
      if (this.copiedWidget) {
        evt.preventDefault();
        this.pasteCopiedWidget(activeTab);
      }
      return;
    }
    if (evt.key === "Delete" || evt.key === "Backspace") {
      if (selected) {
        evt.preventDefault();
        this.deleteWidget(activeTab, selected);
      }
      return;
    }
    if (evt.key === "Escape") {
      if (this.props.selectedWidgetId !== null) {
        evt.preventDefault();
        this.props.onSelectWidget(null);
      }
      return;
    }

    // Arrow nudge / Shift+Arrow span resize
    if (
      selected &&
      (evt.key === "ArrowLeft" ||
        evt.key === "ArrowRight" ||
        evt.key === "ArrowUp" ||
        evt.key === "ArrowDown")
    ) {
      evt.preventDefault();
      const dx = evt.key === "ArrowLeft" ? -1 : evt.key === "ArrowRight" ? 1 : 0;
      const dy = evt.key === "ArrowUp" ? -1 : evt.key === "ArrowDown" ? 1 : 0;

      if (evt.shiftKey) {
        const nextCs = Math.max(1, Math.min(activeTab.cols - selected.col, selected.col_span + dx));
        const nextRs = Math.max(1, Math.min(activeTab.rows - selected.row, selected.row_span + dy));
        if (
          (nextCs !== selected.col_span || nextRs !== selected.row_span) &&
          isGridRectFree(activeTab, selected.col, selected.row, nextCs, nextRs, selected.id)
        ) {
          selected.col_span = nextCs;
          selected.row_span = nextRs;
          this.captureHistory(false);
          this.props.onDraftMutated();
          this.renderAll();
        }
      } else {
        const nextCol = selected.col + dx;
        const nextRow = selected.row + dy;
        if (
          nextCol >= 0 &&
          nextRow >= 0 &&
          nextCol + selected.col_span <= activeTab.cols &&
          nextRow + selected.row_span <= activeTab.rows
        ) {
          if (isGridRectFree(activeTab, nextCol, nextRow, selected.col_span, selected.row_span, selected.id)) {
            selected.col = nextCol;
            selected.row = nextRow;
            this.captureHistory(false);
            this.props.onDraftMutated();
            this.renderAll();
          } else {
            const swapTarget = findSwapCandidate(
              activeTab,
              selected.id,
              nextCol,
              nextRow,
              selected.col_span,
              selected.row_span
            );
            if (swapTarget) {
              this.swapWidgets(activeTab, selected.id, swapTarget.id);
            }
          }
        }
      }
    }
  }

  update(nextProps: DeckEditorProps): void {
    this.props = nextProps;
    this.renderAll();
  }

  updateTelemetryOnly(
    devices: readonly DeviceSummary[],
    targets: readonly TargetSummary[],
    activeTarget: string | null,
    liveState: LiveStateSnapshot | null,
    connected: boolean,
    resyncDeviceId: string,
    resyncBusy: boolean
  ): void {
    const liveChanged = this.props.liveState !== liveState;
    this.props = {
      ...this.props,
      devices,
      targets,
      activeTarget,
      liveState,
      connected,
      resyncDeviceId,
      resyncBusy,
    };
    updateDeckChromeTelemetry(this.canvasMount, activeTarget, devices, resyncDeviceId);
    this.syncToolbarButtonsOnly();
    this.renderToolbarResyncControls();
    if (this.previewLiveData && liveChanged) {
      this.renderCanvasOnly();
    }
  }

  syncPushState(savedScene: SceneDocument, pushBusy: boolean, editorError: string | null): void {
    this.props = { ...this.props, savedScene, pushBusy, editorError };
    this.syncToolbarButtonsOnly();
    this.renderErrorBanner();
  }

  private isDirty(): boolean {
    return !scenesEqual(this.props.draftScene, this.props.savedScene);
  }

  private getActiveTab(): TabDef {
    const found = this.props.draftScene.tabs.find((t) => t.id === this.props.activeTabId);
    if (found) return found;
    const first = this.props.draftScene.tabs[0];
    if (first) return first;
    throw new Error("SceneDocument must contain at least one tab");
  }

  private getSelectedWidget(tab: TabDef): WidgetDef | null {
    if (!this.props.selectedWidgetId) return null;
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

  // --- Guarded Grid Resize (Phase 0 Fix: blocks shrinking over existing widgets!) ---

  private tryResizeTabGrid(tab: TabDef, nextCols: number, nextRows: number): boolean {
    const clampedCols = Math.max(2, Math.min(MAX_COLS_PER_TAB, nextCols));
    const clampedRows = Math.max(2, Math.min(MAX_ROWS_PER_TAB, nextRows));
    const offenders = tab.widgets.filter(
      (w) => w.col + w.col_span > clampedCols || w.row + w.row_span > clampedRows
    );
    if (offenders.length > 0) {
      this.flashHighlightedWidgets(offenders.map((w) => w.id));
      const names = offenders.slice(0, 3).map((w) => `"${w.label || w.id}"`).join(", ");
      const more = offenders.length > 3 ? ` +${offenders.length - 3} more` : "";
      this.callbacks.onNotify(
        "warn",
        `Cannot shrink grid to ${clampedCols}×${clampedRows}: ${names}${more} would fall out of bounds. Move or resize them first.`
      );
      return false;
    }
    tab.cols = clampedCols;
    tab.rows = clampedRows;
    this.captureHistory(false);
    this.props.onDraftMutated();
    this.renderAll();
    return true;
  }

  private flashHighlightedWidgets(ids: readonly string[]): void {
    this.highlightedWidgetIds = new Set(ids);
    if (this.highlightTimer !== null) {
      window.clearTimeout(this.highlightTimer);
    }
    this.renderCanvasOnly();
    this.highlightTimer = window.setTimeout(() => {
      this.highlightedWidgetIds.clear();
      this.highlightTimer = null;
      this.renderCanvasOnly();
    }, 2400);
  }

  // --- Widget Lifecycle Helpers (Create, Duplicate, Copy/Paste, Swap, Delete) ---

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

  private collectUsedSceneIds(scene: SceneDocument): Set<string> {
    const used = new Set<string>();
    for (const tab of scene.tabs) {
      for (const w of tab.widgets) {
        used.add(w.id);
        if (w.nodes) {
          for (const n of w.nodes) {
            if (n.id) used.add(n.id);
          }
        }
      }
    }
    return used;
  }

  private allocateUniqueId(used: Set<string>, rawPrefix: string): string {
    const base = rawPrefix.replace(/_\d+$/, "").slice(0, 56) || "widget";
    for (let n = 1; n < 10000; n++) {
      const cand = `${base}_${n}`;
      if (!used.has(cand)) {
        used.add(cand);
        return cand;
      }
    }
    const fallback = `${base}_${Date.now()}`;
    used.add(fallback);
    return fallback;
  }

  private countTabCompositeNodes(tab: TabDef): number {
    let total = 0;
    for (const w of tab.widgets) {
      if (w.kind === "composite" && w.nodes) {
        total += w.nodes.length;
      }
    }
    return total;
  }

  private duplicateWidget(tab: TabDef, src: WidgetDef): void {
    if (tab.widgets.length >= MAX_WIDGETS_PER_TAB) {
      this.callbacks.onNotify("warn", `Maximum ${MAX_WIDGETS_PER_TAB} widgets per tab reached.`);
      return;
    }
    if (src.kind === "composite" && src.nodes) {
      const existingNodes = this.countTabCompositeNodes(tab);
      if (existingNodes + src.nodes.length > MAX_COMPOSITE_NODES_PER_TAB) {
        this.callbacks.onNotify(
          "warn",
          `Cannot duplicate "${src.label || src.id}": would exceed ${MAX_COMPOSITE_NODES_PER_TAB} composite nodes on this tab (${existingNodes} + ${src.nodes.length}).`
        );
        return;
      }
    }
    const cell = findFirstFreeRect(tab, src.row_span, src.col_span);
    if (!cell) {
      this.callbacks.onNotify("warn", "No free space on this tab — resize or free cells first.");
      return;
    }
    const scene = this.props.draftScene;
    const usedIds = this.collectUsedSceneIds(scene);
    const copy = JSON.parse(JSON.stringify(src)) as WidgetDef;
    copy.id = this.allocateUniqueId(usedIds, src.id);
    copy.col = cell.col;
    copy.row = cell.row;

    if (scene.actions[src.id]) {
      scene.actions[copy.id] = JSON.parse(JSON.stringify(scene.actions[src.id])) as ButtonAction;
    }
    if (copy.kind === "composite" && copy.nodes) {
      const remappedNodeIds: Record<string, string> = {};
      for (const n of copy.nodes) {
        if (n.id) {
          const origSubId = n.id;
          const nextSubId = this.allocateUniqueId(usedIds, origSubId);
          n.id = nextSubId;
          remappedNodeIds[origSubId] = nextSubId;
          if (scene.actions[origSubId]) {
            scene.actions[nextSubId] = JSON.parse(JSON.stringify(scene.actions[origSubId])) as ButtonAction;
          }
        }
      }
      if (copy.template_node_ids) {
        const nextMap: Record<string, string> = {};
        for (const [tplKey, oldSceneId] of Object.entries(copy.template_node_ids)) {
          nextMap[tplKey] = remappedNodeIds[oldSceneId] ?? oldSceneId;
        }
        copy.template_node_ids = nextMap;
      }
    }

    tab.widgets.push(copy);
    this.captureHistory(false);
    this.props.onDraftMutated();
    this.props.onSelectWidget(copy.id);
    this.callbacks.onNotify("ok", `Duplicated "${src.label || src.id}" at c${cell.col},r${cell.row}.`);
  }

  private copyWidget(src: WidgetDef): void {
    const scene = this.props.draftScene;
    const actions: Record<string, ButtonAction> = {};
    if (scene.actions[src.id]) {
      actions[src.id] = JSON.parse(JSON.stringify(scene.actions[src.id])) as ButtonAction;
    }
    if (src.nodes) {
      for (const n of src.nodes) {
        if (n.id && scene.actions[n.id]) {
          actions[n.id] = JSON.parse(JSON.stringify(scene.actions[n.id])) as ButtonAction;
        }
      }
    }
    this.copiedWidget = {
      widget: JSON.parse(JSON.stringify(src)) as WidgetDef,
      actions,
    };
    this.callbacks.onNotify("info", `Copied "${src.label || src.id}".`);
  }

  private pasteCopiedWidget(tab: TabDef, targetCell?: { col: number; row: number }): void {
    const bundle = this.copiedWidget;
    if (!bundle) return;
    if (tab.widgets.length >= MAX_WIDGETS_PER_TAB) {
      this.callbacks.onNotify("warn", `Maximum ${MAX_WIDGETS_PER_TAB} widgets per tab reached.`);
      return;
    }
    if (bundle.widget.kind === "composite" && bundle.widget.nodes) {
      const existingNodes = this.countTabCompositeNodes(tab);
      if (existingNodes + bundle.widget.nodes.length > MAX_COMPOSITE_NODES_PER_TAB) {
        this.callbacks.onNotify(
          "warn",
          `Cannot paste "${bundle.widget.label || bundle.widget.id}": would exceed ${MAX_COMPOSITE_NODES_PER_TAB} composite nodes on this tab (${existingNodes} + ${bundle.widget.nodes.length}).`
        );
        return;
      }
    }
    const cs = Math.min(tab.cols, bundle.widget.col_span);
    const rs = Math.min(tab.rows, bundle.widget.row_span);
    const cell =
      targetCell && isGridRectFree(tab, targetCell.col, targetCell.row, cs, rs)
        ? targetCell
        : findFirstFreeRect(tab, rs, cs);
    if (!cell) {
      this.callbacks.onNotify("warn", "No free space on this tab — resize or free cells first.");
      return;
    }

    const scene = this.props.draftScene;
    const usedIds = this.collectUsedSceneIds(scene);
    const copy = JSON.parse(JSON.stringify(bundle.widget)) as WidgetDef;
    const origId = copy.id;
    copy.id = this.allocateUniqueId(usedIds, origId);
    copy.col = cell.col;
    copy.row = cell.row;
    copy.col_span = cs;
    copy.row_span = rs;

    if (bundle.actions[origId]) {
      scene.actions[copy.id] = JSON.parse(JSON.stringify(bundle.actions[origId])) as ButtonAction;
    }
    if (copy.kind === "composite" && copy.nodes) {
      const remappedNodeIds: Record<string, string> = {};
      for (const n of copy.nodes) {
        if (n.id) {
          const origSubId = n.id;
          const nextSubId = this.allocateUniqueId(usedIds, origSubId);
          n.id = nextSubId;
          remappedNodeIds[origSubId] = nextSubId;
          if (bundle.actions[origSubId]) {
            scene.actions[nextSubId] = JSON.parse(JSON.stringify(bundle.actions[origSubId])) as ButtonAction;
          }
        }
      }
      if (copy.template_node_ids) {
        const nextMap: Record<string, string> = {};
        for (const [tplKey, oldSceneId] of Object.entries(copy.template_node_ids)) {
          nextMap[tplKey] = remappedNodeIds[oldSceneId] ?? oldSceneId;
        }
        copy.template_node_ids = nextMap;
      }
    }

    tab.widgets.push(copy);
    this.captureHistory(false);
    this.props.onDraftMutated();
    this.props.onSelectWidget(copy.id);
  }

  private swapWidgets(tab: TabDef, fromId: string, targetId: string): void {
    const a = tab.widgets.find((w) => w.id === fromId);
    const b = tab.widgets.find((w) => w.id === targetId);
    if (!a || !b || a.col_span !== b.col_span || a.row_span !== b.row_span) return;
    const tmpCol = a.col;
    const tmpRow = a.row;
    a.col = b.col;
    a.row = b.row;
    b.col = tmpCol;
    b.row = tmpRow;
    this.captureHistory(false);
    this.props.onDraftMutated();
    this.props.onSelectWidget(a.id);
  }

  private applyPanelVisibility(): void {
    this.workspaceEl.classList.toggle("hide-left", !this.leftVisible);
    this.workspaceEl.classList.toggle("hide-right", !this.rightVisible);
    this.leftSidebarMount.classList.toggle("view-hidden", !this.leftVisible);
    this.leftSplitHandle.classList.toggle("view-hidden", !this.leftVisible);
    this.inspectorMount.classList.toggle("view-hidden", !this.rightVisible);
    this.rightSplitHandle.classList.toggle("view-hidden", !this.rightVisible);
  }

  private copyWidgetStyle(src: WidgetDef): void {
    this.copiedStyle = {
      bg_rgb: src.bg_rgb,
      fg_rgb: src.fg_rgb,
      ...(src.radius_px !== undefined ? { radius_px: src.radius_px } : {}),
      ...(src.border_px !== undefined ? { border_px: src.border_px } : {}),
      ...(src.border_rgb !== undefined ? { border_rgb: src.border_rgb } : {}),
      ...(src.active_bg_rgb !== undefined ? { active_bg_rgb: src.active_bg_rgb } : {}),
      ...(src.active_fg_rgb !== undefined ? { active_fg_rgb: src.active_fg_rgb } : {}),
    };
    this.callbacks.onNotify("info", `Copied style from "${src.label || src.id}".`);
  }

  private pasteWidgetStyle(dest: WidgetDef): void {
    const st = this.copiedStyle;
    if (!st) return;
    dest.bg_rgb = st.bg_rgb;
    dest.fg_rgb = st.fg_rgb;
    if (st.radius_px !== undefined) dest.radius_px = st.radius_px;
    else delete dest.radius_px;
    if (st.border_px !== undefined) dest.border_px = st.border_px;
    else delete dest.border_px;
    if (st.border_rgb !== undefined) dest.border_rgb = st.border_rgb;
    else delete dest.border_rgb;
    if (st.active_bg_rgb !== undefined) dest.active_bg_rgb = st.active_bg_rgb;
    else delete dest.active_bg_rgb;
    if (st.active_fg_rgb !== undefined) dest.active_fg_rgb = st.active_fg_rgb;
    else delete dest.active_fg_rgb;

    this.captureHistory(false);
    this.props.onDraftMutated();
    this.renderAll();
    this.callbacks.onNotify("ok", `Pasted style onto "${dest.label || dest.id}".`);
  }

  private resetWidgetColors(widget: WidgetDef): void {
    widget.bg_rgb = widget.kind === "button" ? 0x001e_293b : 0x000f_172a;
    widget.fg_rgb =
      widget.kind === "slider"
        ? 0x0038_bdf8
        : widget.kind === "gauge"
          ? 0x0022_c55e
          : 0x00f8_fafc;
    delete widget.border_px;
    delete widget.border_rgb;
    delete widget.radius_px;
    delete widget.active_bg_rgb;
    delete widget.active_fg_rgb;
    this.captureHistory(false);
    this.props.onDraftMutated();
    this.renderAll();
    this.callbacks.onNotify("info", `Reset colors for "${widget.label || widget.id}".`);
  }

  private moveWidgetToTab(fromTab: TabDef, widget: WidgetDef, targetTabId: string): void {
    const destTab = this.props.draftScene.tabs.find((t) => t.id === targetTabId);
    if (!destTab || destTab.id === fromTab.id) return;
    if (destTab.widgets.length >= MAX_WIDGETS_PER_TAB) {
      this.callbacks.onNotify("warn", `Tab "${destTab.title}" already has ${MAX_WIDGETS_PER_TAB} widgets.`);
      return;
    }
    if (widget.kind === "composite" && widget.nodes) {
      const existingNodes = this.countTabCompositeNodes(destTab);
      if (existingNodes + widget.nodes.length > MAX_COMPOSITE_NODES_PER_TAB) {
        this.callbacks.onNotify(
          "warn",
          `Tab "${destTab.title}" cannot fit ${widget.nodes.length} more composite nodes.`
        );
        return;
      }
    }
    const cs = Math.max(1, Math.min(destTab.cols, widget.col_span));
    const rs = Math.max(1, Math.min(destTab.rows, widget.row_span));
    const cell = findFirstFreeRect(destTab, rs, cs);
    if (!cell) {
      this.callbacks.onNotify("warn", `No free space on tab "${destTab.title}" for a ${cs}×${rs} tile.`);
      return;
    }
    const idx = fromTab.widgets.indexOf(widget);
    if (idx === -1) return;
    fromTab.widgets.splice(idx, 1);
    widget.col = cell.col;
    widget.row = cell.row;
    widget.col_span = cs;
    widget.row_span = rs;
    destTab.widgets.push(widget);

    this.captureHistory(false);
    this.props.onDraftMutated();
    this.props.onReplaceDraftScene(this.props.draftScene, destTab.id, widget.id);
    this.callbacks.onNotify("ok", `Moved "${widget.label || widget.id}" to tab "${destTab.title}".`);
  }

  private deleteWidget(tab: TabDef, widget: WidgetDef): void {
    const scene = this.props.draftScene;
    const idx = tab.widgets.indexOf(widget);
    if (idx !== -1) tab.widgets.splice(idx, 1);
    if (!isIdUsedByOtherWidget(scene, widget, widget.id)) {
      delete scene.actions[widget.id];
    }
    if (widget.nodes) {
      for (const n of widget.nodes) {
        if (n.id) delete scene.actions[n.id];
      }
    }
    const nextSel = tab.widgets[Math.max(0, idx - 1)]?.id ?? tab.widgets[0]?.id ?? null;
    this.captureHistory(false);
    this.props.onDraftMutated();
    this.props.onSelectWidget(nextSel);
  }

  // --- Left Sidebar: Quick Widgets + Meta-Widgets ---

  private renderLeftSidebar(): void {
    this.leftSidebarMount.replaceChildren();
    const activeTab = this.getActiveTab();
    const atCap = activeTab.widgets.length >= MAX_WIDGETS_PER_TAB;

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
          if (!cell) {
            this.callbacks.onNotify("warn", "No free space on this tab — resize or free cells first.");
            return;
          }
          const widget = this.createWidgetOfKind(spec.kind, cell.col, cell.row, desiredColSpan, desiredRowSpan);
          activeTab.widgets.push(widget);
          this.captureHistory(false);
          this.props.onDraftMutated();
          this.props.onSelectWidget(widget.id);
        });
      }

      quickGrid.appendChild(btn);
    });

    quickBox.append(quickHead, quickGrid);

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
        const badgeMeta = getTemplateBadgeMeta(tpl);
        badges.append(
          el("span", `tag ${badgeMeta.cls}`, badgeMeta.text),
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
              this.callbacks.onNotify("warn", result.error);
              return;
            }
            this.props.onSetEditorError(null);
            this.captureHistory(false);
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
    this.captureHistory(true);
    this.props.onDraftMutated();
    this.syncToolbarButtonsOnly();
    this.renderErrorBanner();
    this.renderCanvasHeader();
    this.renderCanvasOnly();
  }

  private buildDeviceSyncPillText(): { readonly text: string; readonly cls: string } {
    const connectedDevs = this.props.devices.filter((d) => d.connected);
    if (connectedDevs.length === 0) {
      return { text: "0 decks online", cls: "tag" };
    }
    const targetRev = this.props.savedScene.revision;
    const syncedCount = connectedDevs.filter((d) => d.applied_scene_rev === targetRev).length;
    if (syncedCount === connectedDevs.length) {
      return { text: `${syncedCount}/${connectedDevs.length} decks @ rev ${targetRev}`, cls: "tag ok" };
    }
    return { text: `${syncedCount}/${connectedDevs.length} @ rev ${targetRev}`, cls: "tag warn" };
  }

  private syncToolbarButtonsOnly(): void {
    this.syncUndoRedoButtons();
    const dirty = this.isDirty();
    if (this.dirtyBadgeEl) {
      this.dirtyBadgeEl.textContent = dirty
        ? "Unsaved"
        : `Saved · rev ${this.props.savedScene.revision}`;
      this.dirtyBadgeEl.className = dirty ? "tag warn" : "tag ok";
    }
    if (this.deviceSyncPillEl) {
      const info = this.buildDeviceSyncPillText();
      this.deviceSyncPillEl.textContent = info.text;
      this.deviceSyncPillEl.className = info.cls;
    }
    if (this.pushBtnEl) {
      this.pushBtnEl.disabled = this.props.pushBusy || !this.props.connected;
      this.pushBtnEl.textContent = this.props.pushBusy ? "Pushing…" : "Push to Deck";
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

    // Workspace panel toggles (Library + Inspector)
    const panelToggleGroup = el("div", "btn-icon-group");
    const leftToggleBtn = el("button", `btn btn-xs btn-ghost panel-toggle-btn${this.leftVisible ? " active" : ""}`);
    leftToggleBtn.type = "button";
    leftToggleBtn.setAttribute("aria-pressed", this.leftVisible ? "true" : "false");
    leftToggleBtn.title = this.leftVisible ? "Hide Library sidebar" : "Show Library sidebar";
    leftToggleBtn.append(createUiIcon("panel-left", 13), el("span", undefined, "Library"));
    leftToggleBtn.addEventListener("click", () => {
      this.leftVisible = !this.leftVisible;
      this.applyPanelVisibility();
      this.renderToolbar();
    });

    const rightToggleBtn = el("button", `btn btn-xs btn-ghost panel-toggle-btn${this.rightVisible ? " active" : ""}`);
    rightToggleBtn.type = "button";
    rightToggleBtn.setAttribute("aria-pressed", this.rightVisible ? "true" : "false");
    rightToggleBtn.title = this.rightVisible ? "Hide Inspector panel" : "Show Inspector panel";
    rightToggleBtn.append(createUiIcon("panel-right", 13), el("span", undefined, "Inspector"));
    rightToggleBtn.addEventListener("click", () => {
      this.rightVisible = !this.rightVisible;
      this.applyPanelVisibility();
      this.renderToolbar();
    });
    panelToggleGroup.append(leftToggleBtn, rightToggleBtn);
    leftGroup.appendChild(panelToggleGroup);

    // Undo / Redo
    const histGroup = el("div", "btn-icon-group");
    const undoBtn = el("button", "btn btn-xs btn-ghost btn-icon-only");
    undoBtn.type = "button";
    undoBtn.title = "Undo (Ctrl+Z)";
    undoBtn.setAttribute("aria-label", "Undo");
    undoBtn.disabled = !this.history.canUndo();
    undoBtn.appendChild(createUiIcon("undo", 13));
    undoBtn.addEventListener("click", () => this.performUndo());
    this.undoBtnEl = undoBtn;

    const redoBtn = el("button", "btn btn-xs btn-ghost btn-icon-only");
    redoBtn.type = "button";
    redoBtn.title = "Redo (Ctrl+Y)";
    redoBtn.setAttribute("aria-label", "Redo");
    redoBtn.disabled = !this.history.canRedo();
    redoBtn.appendChild(createUiIcon("redo", 13));
    redoBtn.addEventListener("click", () => this.performRedo());
    this.redoBtnEl = redoBtn;
    histGroup.append(undoBtn, redoBtn);
    leftGroup.appendChild(histGroup);

    // Scene Name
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
    const profileGroup = el("div", "segmented-group segmented-group-xs");
    profileGroup.setAttribute("role", "group");
    profileGroup.setAttribute("aria-label", "Target display resolution");
    (Object.keys(DISPLAY_PROFILES) as DisplayProfileId[]).forEach((pid) => {
      const spec = DISPLAY_PROFILES[pid];
      const matches = scene.screen_w === spec.width && scene.screen_h === spec.height;
      const btn = el("button", "segmented-btn segmented-btn-xs", spec.label);
      btn.type = "button";
      btn.setAttribute("aria-pressed", matches ? "true" : "false");
      btn.addEventListener("click", () => {
        scene.screen_w = spec.width;
        scene.screen_h = spec.height;
        this.captureHistory(false);
        this.props.onDraftMutated();
        this.renderAll();
      });
      profileGroup.appendChild(btn);
    });
    leftGroup.appendChild(profileGroup);

    // 1-Click Scene Theme Preset button (anchored popover escaping overflow:hidden)
    const themeBtn = el("button", "btn btn-sm btn-ghost");
    themeBtn.type = "button";
    const activeTheme = SCENE_THEMES.find((t) => t.id === scene.theme);
    themeBtn.append(
      createUiIcon("palette", 13),
      el("span", undefined, activeTheme ? `Theme: ${activeTheme.name}` : "Theme"),
      createUiIcon("chevron-down", 12)
    );
    themeBtn.title = "Apply a 1-click hardware color theme across all scene widgets";
    themeBtn.addEventListener("click", (evt) => {
      evt.stopPropagation();
      const popBody = el("div", "theme-popover-list");
      popBody.appendChild(el("div", "swatch-pop-title", "1-Click Scene Theme Presets"));
      SCENE_THEMES.forEach((preset) => {
        const item = el("button", `theme-preset-item${scene.theme === preset.id ? " active" : ""}`);
        item.type = "button";
        const dots = el("span", "theme-dots");
        [preset.cardBg, preset.buttonBg, preset.accentBg, preset.fg].forEach((c) => {
          const d = el("span", "theme-dot");
          d.style.backgroundColor = `#${c.toString(16).padStart(6, "0")}`;
          dots.appendChild(d);
        });
        item.append(dots, el("span", "theme-preset-name", preset.name));
        item.addEventListener("click", () => {
          applySceneThemePreset(scene, preset);
          closeActiveOverlay();
          this.captureHistory(false);
          this.props.onDraftMutated();
          this.renderAll();
          this.callbacks.onNotify("ok", `Applied "${preset.name}" theme preset. Push to Deck to sync.`);
        });
        popBody.appendChild(item);
      });
      openAnchoredPopover(themeBtn, popBody, { align: "left", widthPx: 230 });
    });
    leftGroup.appendChild(themeBtn);

    // Dirty + Device Sync pills
    const statusBadge = el(
      "span",
      dirty ? "tag warn" : "tag ok",
      dirty ? "Unsaved" : `Saved · rev ${this.props.savedScene.revision}`
    );
    this.dirtyBadgeEl = statusBadge;

    const syncInfo = this.buildDeviceSyncPillText();
    const syncPill = el("span", syncInfo.cls, syncInfo.text);
    this.deviceSyncPillEl = syncPill;

    leftGroup.append(statusBadge, syncPill);

    // Right actions
    const rightGroup = el("div", "editor-toolbar-group");

    const revertBtn = el("button", "btn btn-sm btn-ghost", "Revert");
    revertBtn.type = "button";
    revertBtn.disabled = this.props.pushBusy || !dirty;
    revertBtn.title = "Discard local unsaved edits and restore Hub scene";
    revertBtn.addEventListener("click", () => this.callbacks.onRevertScene());
    this.revertBtnEl = revertBtn;

    const pushBtn = el("button", "btn btn-sm btn-primary", this.props.pushBusy ? "Pushing…" : "Push to Deck");
    pushBtn.type = "button";
    pushBtn.disabled = this.props.pushBusy || !this.props.connected;
    pushBtn.title = this.props.connected
      ? "Validate, persist via PUT /api/v1/scene, and broadcast to all decks (Ctrl+S)"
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
    if (!mount) return;
    mount.replaceChildren();

    const connectedDevices = this.props.devices.filter((d) => d.connected);
    if (connectedDevices.length === 0) return;

    const activeDev =
      connectedDevices.find((d) => d.device_id === this.props.resyncDeviceId) ?? connectedDevices[0];

    if (connectedDevices.length > 1) {
      const devSelect = el("select", "compact-select compact-select-xs");
      devSelect.setAttribute("aria-label", "Device to resync");
      connectedDevices.forEach((dev) => {
        const opt = el("option", undefined, dev.name);
        opt.value = dev.device_id;
        opt.selected = dev.device_id === activeDev?.device_id;
        devSelect.appendChild(opt);
      });
      devSelect.addEventListener("change", () => this.props.onSelectResyncDevice(devSelect.value));
      mount.appendChild(devSelect);
    }

    if (activeDev) {
      const resyncBtn = el("button", "btn btn-sm btn-ghost");
      resyncBtn.type = "button";
      resyncBtn.disabled = this.props.resyncBusy;
      resyncBtn.append(
        createUiIcon("refresh", 13),
        el("span", undefined, this.props.resyncBusy ? "Resyncing…" : "Resync")
      );
      resyncBtn.title = `POST /api/v1/devices/${activeDev.device_id}/scene/resync`;
      resyncBtn.addEventListener("click", () => this.callbacks.onResyncDevice(activeDev.device_id));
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
        errRow.append(el("strong", undefined, "Hub validation error: "), el("span", undefined, serverError));
        box.appendChild(errRow);
      }
      if (clientErrors.length > 0) {
        const warnRow = el("div", "editor-validation-line");
        warnRow.append(el("strong", undefined, "Scene checks: "), el("span", undefined, clientErrors.join(" · ")));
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

    const row = el("div", "tab-strip-single");
    const pillsRow = el("div", "tab-pills-row");
    scene.tabs.forEach((tab) => {
      const isCurrent = tab.id === activeTab.id;
      const isDefault = tab.id === scene.active_tab;
      const btn = el("button", `tab-pill-btn${isCurrent ? " active" : ""}`);
      btn.type = "button";
      btn.setAttribute("aria-pressed", isCurrent ? "true" : "false");
      btn.appendChild(el("span", undefined, tab.title));
      if (isDefault) {
        const star = createUiIcon("star", 11);
        star.classList.add("tab-startup-icon");
        btn.appendChild(star);
      }
      btn.title = `${tab.title} (${tab.cols}×${tab.rows}, ${tab.widgets.length}/${MAX_WIDGETS_PER_TAB} tiles)${isDefault ? " · Startup tab" : ""}`;
      btn.addEventListener("click", () => this.props.onSelectTab(tab.id));
      pillsRow.appendChild(btn);
    });

    const addTabBtn = el("button", "btn btn-xs btn-ghost");
    addTabBtn.type = "button";
    addTabBtn.disabled = scene.tabs.length >= MAX_TABS_PER_SCENE;
    addTabBtn.append(
      createUiIcon("plus", 12),
      el("span", undefined, "New Tab")
    );
    addTabBtn.title = `Add a new tab (${scene.tabs.length}/${MAX_TABS_PER_SCENE})`;
    addTabBtn.addEventListener("click", () => {
      if (scene.tabs.length >= MAX_TABS_PER_SCENE) return;
      const newId = generateUniqueTabId(scene);
      scene.tabs.push({
        id: newId,
        title: `Tab ${scene.tabs.length + 1}`,
        scope: "global",
        cols: 5,
        rows: 4,
        widgets: [],
      });
      this.captureHistory(false);
      this.props.onDraftMutated();
      this.props.onSelectTab(newId);
    });
    pillsRow.appendChild(addTabBtn);

    // Compact Tab Settings popover trigger (keeps tab bar a single ultra-clean row!)
    const tabSettingsBtn = el("button", "btn btn-xs btn-ghost");
    tabSettingsBtn.type = "button";
    tabSettingsBtn.append(
      createUiIcon("sliders", 12),
      el("span", undefined, "Tab Settings"),
      createUiIcon("chevron-down", 11)
    );
    tabSettingsBtn.title = `Rename, change scope, set startup, or delete "${activeTab.title}"`;
    tabSettingsBtn.addEventListener("click", (evt) => {
      evt.stopPropagation();
      const pop = el("div", "tab-settings-popover");
      pop.appendChild(el("div", "swatch-pop-title", `Tab: ${activeTab.title}`));

      const titleField = el("div", "field");
      titleField.appendChild(el("label", undefined, "Tab Name"));
      const titleInput = el("input");
      titleInput.type = "text";
      titleInput.maxLength = MAX_WIDGET_ID_LEN;
      titleInput.value = activeTab.title;
      titleInput.addEventListener("input", () => {
        activeTab.title = titleInput.value;
        this.notifyLightMutation();
        const currentPillSpan = this.tabBarMount.querySelector<HTMLSpanElement>(".tab-pill-btn.active > span");
        if (currentPillSpan) currentPillSpan.textContent = activeTab.title;
      });
      titleField.appendChild(titleInput);

      const scopeField = el("div", "field");
      scopeField.appendChild(el("label", undefined, "Tab Scope"));
      const scopeSelect = el("select", "inspector-select");
      const scopeOpts: ReadonlyArray<readonly [TabScope, string]> = [
        ["global", "Global (Always Available)"],
        ["target_bound", "Per-Computer Target"],
      ];
      scopeOpts.forEach(([val, lbl]) => {
        const opt = el("option", undefined, lbl);
        opt.value = val;
        opt.selected = activeTab.scope === val;
        scopeSelect.appendChild(opt);
      });
      scopeField.appendChild(scopeSelect);

      // Bound Computer (`target_id`) input + quick chips for online targets (visible when scope === "target_bound")
      const boundTargetField = el("div", "field");
      boundTargetField.classList.toggle("view-hidden", activeTab.scope !== "target_bound");
      boundTargetField.appendChild(el("label", undefined, "Bound Computer (target_id)"));
      const targetIdInput = el("input");
      targetIdInput.type = "text";
      targetIdInput.maxLength = MAX_WIDGET_ID_LEN;
      targetIdInput.value = activeTab.target_id ?? "";
      targetIdInput.placeholder = "e.g. local or impulse";
      targetIdInput.spellcheck = false;
      targetIdInput.addEventListener("input", () => {
        const clean = targetIdInput.value.trim();
        if (clean.length > 0) activeTab.target_id = clean;
        else delete activeTab.target_id;
        this.notifyLightMutation();
      });
      boundTargetField.appendChild(targetIdInput);

      const onlineTargets = this.props.targets.filter((t) => t.online);
      const chipTargets = onlineTargets.length > 0 ? onlineTargets : this.props.targets;
      if (chipTargets.length > 0) {
        const targetChips = el("div", "preset-chips");
        chipTargets.forEach((t) => {
          const chip = el(
            "button",
            `preset-chip${activeTab.target_id === t.target_id ? " active" : ""}`,
            t.target_id
          );
          chip.type = "button";
          chip.title = t.online ? `Bind tab to online target "${t.target_id}"` : `Bind tab to target "${t.target_id}"`;
          chip.addEventListener("click", () => {
            activeTab.target_id = t.target_id;
            targetIdInput.value = t.target_id;
            targetChips.querySelectorAll<HTMLButtonElement>(".preset-chip").forEach((b) => {
              b.classList.toggle("active", b === chip);
            });
            this.notifyLightMutation();
          });
          targetChips.appendChild(chip);
        });
        boundTargetField.appendChild(targetChips);
      }

      scopeSelect.addEventListener("change", () => {
        const nextScope: TabScope =
          scopeSelect.value === "target_bound" ? "target_bound" : "global";
        activeTab.scope = nextScope;
        if (nextScope === "global") {
          delete activeTab.target_id;
        } else if (!activeTab.target_id && chipTargets.length > 0) {
          const defaultTarget = chipTargets[0]?.target_id;
          if (defaultTarget) {
            activeTab.target_id = defaultTarget;
            targetIdInput.value = defaultTarget;
          }
        }
        boundTargetField.classList.toggle("view-hidden", nextScope !== "target_bound");
        this.notifyLightMutation();
      });

      const popActions = el("div", "tab-pop-actions");
      const setDefaultBtn = el("button", "btn btn-xs btn-ghost");
      setDefaultBtn.type = "button";
      setDefaultBtn.disabled = scene.active_tab === activeTab.id;
      setDefaultBtn.append(
        createUiIcon("star", 11),
        el("span", undefined, scene.active_tab === activeTab.id ? "Startup Tab" : "Set as Startup")
      );
      setDefaultBtn.addEventListener("click", () => {
        scene.active_tab = activeTab.id;
        closeActiveOverlay();
        this.captureHistory(false);
        this.props.onDraftMutated();
        this.renderAll();
      });

      const delTabBtn = el("button", "btn btn-xs btn-danger");
      delTabBtn.type = "button";
      delTabBtn.disabled = scene.tabs.length <= 1;
      delTabBtn.append(createUiIcon("trash", 11), el("span", undefined, "Delete Tab"));
      delTabBtn.addEventListener("click", () => {
        if (scene.tabs.length <= 1) return;
        closeActiveOverlay();
        if (!window.confirm(`Delete tab "${activeTab.title}" and its ${activeTab.widgets.length} tile(s)?`)) return;
        const idx = scene.tabs.findIndex((t) => t.id === activeTab.id);
        if (idx === -1) return;
        const removed = scene.tabs[idx];
        if (removed) {
          for (const w of removed.widgets) {
            delete scene.actions[w.id];
            if (w.nodes) {
              for (const n of w.nodes) if (n.id) delete scene.actions[n.id];
            }
          }
          for (const [actWidgetId, act] of Object.entries(scene.actions)) {
            if (act.action === "switch_tab" && act.tab_id === removed.id) {
              delete scene.actions[actWidgetId];
            }
          }
        }
        scene.tabs.splice(idx, 1);
        const fallbackTab = scene.tabs[Math.max(0, idx - 1)] ?? scene.tabs[0];
        if (fallbackTab) {
          if (scene.active_tab === activeTab.id) scene.active_tab = fallbackTab.id;
          this.captureHistory(false);
          this.props.onDraftMutated();
          this.props.onSelectTab(fallbackTab.id);
        }
      });

      popActions.append(setDefaultBtn, delTabBtn);
      pop.append(titleField, scopeField, boundTargetField, popActions);
      openAnchoredPopover(tabSettingsBtn, pop, { align: "right", widthPx: 272 });
    });

    row.append(pillsRow, tabSettingsBtn);
    this.tabBarMount.appendChild(row);
  }

  private renderCanvasHeader(): void {
    this.canvasHeaderMount.replaceChildren();
    const activeTab = this.getActiveTab();
    const atCap = activeTab.widgets.length >= MAX_WIDGETS_PER_TAB;

    const leftCluster = el("div", "canvas-subbar-left");

    // Compact Grid Size (`5×4 ▾`) Popover Button
    const gridBtn = el("button", "btn btn-xs btn-ghost grid-size-trigger");
    gridBtn.type = "button";
    gridBtn.append(
      createUiIcon("grid", 12),
      el("span", "mono-val", `${activeTab.cols}×${activeTab.rows}`),
      createUiIcon("chevron-down", 11)
    );
    gridBtn.title = "Change grid columns and rows for this tab";
    gridBtn.addEventListener("click", (evt) => {
      evt.stopPropagation();
      const pop = el("div", "grid-size-popover");
      pop.appendChild(el("div", "swatch-pop-title", `Grid Size (${activeTab.title})`));

      const makeDimRow = (
        lbl: string,
        val: number,
        minVal: number,
        maxVal: number,
        onApply: (n: number) => boolean
      ): HTMLElement => {
        const f = el("div", "field");
        f.appendChild(el("label", undefined, lbl));
        const st = el("div", "num-stepper num-stepper-xs");
        const minus = el("button", "stepper-btn");
        minus.type = "button";
        minus.disabled = val <= minVal;
        minus.appendChild(createUiIcon("minus", 11));
        const inp = el("input", "stepper-input");
        inp.type = "number";
        inp.min = String(minVal);
        inp.max = String(maxVal);
        inp.value = String(val);
        const plus = el("button", "stepper-btn");
        plus.type = "button";
        plus.disabled = val >= maxVal;
        plus.appendChild(createUiIcon("plus", 11));

        const readCur = (): number => {
          const p = Number.parseInt(inp.value, 10);
          return Number.isInteger(p) ? p : val;
        };
        minus.addEventListener("click", () => {
          if (onApply(Math.max(minVal, readCur() - 1))) closeActiveOverlay();
        });
        plus.addEventListener("click", () => {
          if (onApply(Math.min(maxVal, readCur() + 1))) closeActiveOverlay();
        });
        inp.addEventListener("change", () => {
          const p = Number.parseInt(inp.value, 10);
          if (!Number.isInteger(p) || p < minVal || p > maxVal || !onApply(p)) {
            inp.value = String(lbl === "Columns" ? activeTab.cols : activeTab.rows);
          } else {
            closeActiveOverlay();
          }
        });
        st.append(minus, inp, plus);
        f.appendChild(st);
        return f;
      };

      const stepPair = el("div", "field-pair");
      stepPair.append(
        makeDimRow("Columns", activeTab.cols, 2, MAX_COLS_PER_TAB, (n) =>
          this.tryResizeTabGrid(activeTab, n, activeTab.rows)
        ),
        makeDimRow("Rows", activeTab.rows, 2, MAX_ROWS_PER_TAB, (n) =>
          this.tryResizeTabGrid(activeTab, activeTab.cols, n)
        )
      );

      const presetsTitle = el("div", "swatch-pop-title", "Quick Presets");
      const presetGrid = el("div", "preset-chips");
      TAB_GRID_PRESETS.forEach(([c, r, lbl]) => {
        const isMatch = activeTab.cols === c && activeTab.rows === r;
        const chip = el("button", `preset-chip${isMatch ? " active" : ""}`, lbl);
        chip.type = "button";
        chip.addEventListener("click", () => {
          if (this.tryResizeTabGrid(activeTab, c, r)) {
            closeActiveOverlay();
          }
        });
        presetGrid.appendChild(chip);
      });

      pop.append(stepPair, presetsTitle, presetGrid);
      openAnchoredPopover(gridBtn, pop, { align: "left", widthPx: 244 });
    });

    const info = el(
      "span",
      "mono-label canvas-count",
      `${activeTab.widgets.length} / ${MAX_WIDGETS_PER_TAB} tiles`
    );
    leftCluster.append(gridBtn, info);

    const actionRow = el("div", "canvas-subbar-actions");

    const liveToggle = el(
      "button",
      `btn btn-xs btn-ghost active-state-toggle${this.previewLiveData ? " active" : ""}`
    );
    liveToggle.type = "button";
    liveToggle.setAttribute("aria-pressed", this.previewLiveData ? "true" : "false");
    liveToggle.append(createUiIcon("radio", 12), el("span", undefined, "Live Data"));
    liveToggle.title = "Preview live song title, CPU/RAM, and volume values from your computer";
    liveToggle.addEventListener("click", () => {
      this.previewLiveData = !this.previewLiveData;
      this.renderCanvasHeader();
      this.renderCanvasOnly();
    });

    const activeStateToggle = el(
      "button",
      `btn btn-xs btn-ghost active-state-toggle${this.previewActiveState ? " active" : ""}`
    );
    activeStateToggle.type = "button";
    activeStateToggle.setAttribute("aria-pressed", this.previewActiveState ? "true" : "false");
    activeStateToggle.append(createUiIcon("eye", 12), el("span", undefined, "Active State"));
    activeStateToggle.title = "Preview how buttons look while playing, muted, or active";
    activeStateToggle.addEventListener("click", () => {
      this.previewActiveState = !this.previewActiveState;
      this.renderCanvasHeader();
      this.renderCanvasOnly();
    });

    // Insert Meta-Widget via anchored popover (escapes overflow:hidden cleanly!)
    const metaPickerBtn = el("button", "btn btn-xs btn-meta");
    metaPickerBtn.type = "button";
    metaPickerBtn.disabled = atCap || this.props.metaWidgets.length === 0;
    metaPickerBtn.append(
      createUiIcon("layers", 12),
      el("span", undefined, "Insert Meta-Widget"),
      createUiIcon("chevron-down", 12)
    );
    metaPickerBtn.addEventListener("click", (evt) => {
      evt.stopPropagation();
      const menuBody = el("div", "meta-popover-body");
      this.props.metaWidgets.forEach((tpl) => {
        const itemBtn = el("button", "meta-picker-item");
        itemBtn.type = "button";
        const top = el("div", "meta-picker-item-top");
        top.appendChild(el("span", "meta-picker-item-name", tpl.name));
        const badges = el("div", "meta-picker-item-badges");
        const badgeMeta = getTemplateBadgeMeta(tpl);
        badges.append(
          el("span", `tag ${badgeMeta.cls}`, badgeMeta.text),
          el("span", "tag", `${tpl.default_col_span}×${tpl.default_row_span}`)
        );
        top.appendChild(badges);
        const sub = el("div", "meta-picker-item-sub", tpl.description || `${tpl.id} · ${tpl.nodes.length} items`);
        itemBtn.append(top, sub);
        itemBtn.addEventListener("click", () => {
          closeActiveOverlay();
          const result = instantiateMetaWidgetForScene(this.props.draftScene, activeTab, tpl);
          if (!result.ok) {
            this.callbacks.onNotify("warn", result.error);
            return;
          }
          this.props.onSetEditorError(null);
          this.captureHistory(false);
          this.props.onDraftMutated();
          this.props.onSelectWidget(result.widget.id);
        });
        menuBody.appendChild(itemBtn);
      });
      openAnchoredPopover(metaPickerBtn, menuBody, { align: "right", widthPx: 320 });
    });

    const addWidgetBtn = el("button", "btn btn-xs btn-primary");
    addWidgetBtn.type = "button";
    addWidgetBtn.disabled = atCap;
    addWidgetBtn.append(createUiIcon("plus", 12), el("span", undefined, "Add Button"));
    addWidgetBtn.addEventListener("click", () => {
      if (activeTab.widgets.length >= MAX_WIDGETS_PER_TAB) return;
      const cell = findFirstFreeCell(activeTab);
      if (!cell) {
        this.callbacks.onNotify("warn", "No free space on this tab — resize or free cells first.");
        return;
      }
      const newWidget = this.createWidgetOfKind("button", cell.col, cell.row, 1, 1);
      activeTab.widgets.push(newWidget);
      this.captureHistory(false);
      this.props.onDraftMutated();
      this.props.onSelectWidget(newWidget.id);
    });

    actionRow.append(liveToggle, activeStateToggle, metaPickerBtn, addWidgetBtn);
    this.canvasHeaderMount.append(leftCluster, actionRow);
  }

  private renderCanvasOnly(): void {
    const activeTab = this.getActiveTab();
    renderDeckCanvas(this.canvasMount, {
      scene: this.props.draftScene,
      activeTab,
      selectedWidgetId: this.props.selectedWidgetId,
      highlightedWidgetIds: this.highlightedWidgetIds,
      activeTarget: this.props.activeTarget,
      devices: this.props.devices,
      metaWidgets: this.props.metaWidgets,
      selectedDeviceId: this.props.resyncDeviceId,
      iconService: this.props.iconService,
      liveState: this.props.liveState,
      previewActiveState: this.previewActiveState,
      previewLiveData: this.previewLiveData,
      onSelectTab: (tabId) => this.props.onSelectTab(tabId),
      onSelectWidget: (widgetId) => this.props.onSelectWidget(widgetId),
      onMoveWidget: (widgetId, col, row) => {
        const w = activeTab.widgets.find((item) => item.id === widgetId);
        if (!w) return;
        if (!isGridRectFree(activeTab, col, row, w.col_span, w.row_span, w.id)) return;
        w.col = col;
        w.row = row;
        this.captureHistory(false);
        this.props.onDraftMutated();
        this.props.onSelectWidget(w.id);
      },
      onSwapWidgets: (fromId, targetId) => {
        this.swapWidgets(activeTab, fromId, targetId);
      },
      onResizeWidget: (widgetId, colSpan, rowSpan) => {
        const w = activeTab.widgets.find((item) => item.id === widgetId);
        if (!w) return;
        if (!isGridRectFree(activeTab, w.col, w.row, colSpan, rowSpan, w.id)) return;
        w.col_span = colSpan;
        w.row_span = rowSpan;
        this.captureHistory(false);
        this.props.onDraftMutated();
        this.renderAll();
      },
      onDropMetaTemplate: (templateId, col, row) => {
        const tpl = this.props.metaWidgets.find((t) => t.id === templateId);
        if (!tpl) return;
        const result = instantiateMetaWidgetForScene(this.props.draftScene, activeTab, tpl, { col, row });
        if (!result.ok) {
          this.callbacks.onNotify("warn", result.error);
          return;
        }
        this.props.onSetEditorError(null);
        this.captureHistory(false);
        this.props.onDraftMutated();
        this.props.onSelectWidget(result.widget.id);
      },
      onDropWidgetKind: (kind, col, row) => {
        if (activeTab.widgets.length >= MAX_WIDGETS_PER_TAB) {
          this.callbacks.onNotify("warn", `Maximum ${MAX_WIDGETS_PER_TAB} widgets per tab reached.`);
          return;
        }
        const spec = QUICK_WIDGET_PALETTE.find((s) => s.kind === kind);
        const colSpan = Math.max(1, Math.min(activeTab.cols - col, spec?.colSpan ?? 1));
        const rowSpan = Math.max(1, Math.min(activeTab.rows - row, spec?.rowSpan ?? 1));
        if (!isGridRectFree(activeTab, col, row, colSpan, rowSpan)) return;
        const widget = this.createWidgetOfKind(kind, col, row, colSpan, rowSpan);
        activeTab.widgets.push(widget);
        this.props.onSetEditorError(null);
        this.captureHistory(false);
        this.props.onDraftMutated();
        this.props.onSelectWidget(widget.id);
      },
      onContextMenuWidget: (widgetId, evt) => {
        const w = activeTab.widgets.find((item) => item.id === widgetId);
        if (!w) return;
        const tplMatch = w.template_id
          ? this.props.metaWidgets.find((t) => t.id === w.template_id)
          : undefined;
        const hasUpdate =
          w.kind === "composite" &&
          tplMatch !== undefined &&
          typeof tplMatch.revision === "number" &&
          (w.template_revision ?? 0) < tplMatch.revision;
        const atCap = activeTab.widgets.length >= MAX_WIDGETS_PER_TAB;

        const items: ContextMenuItem[] = [];

        if (w.kind === "composite") {
          items.push({
            label: "Edit Layout in Studio",
            icon: "external-link",
            onSelect: () => this.callbacks.onEditCompositeInStudio(w, activeTab.id),
          });
          if (hasUpdate && w.template_id) {
            const tid = w.template_id;
            items.push({
              label: `Sync to Template rev ${tplMatch?.revision ?? 1}`,
              icon: "refresh",
              disabled: !this.props.connected || this.props.syncBusy,
              onSelect: () => {
                void this.callbacks.onSyncTemplateInstances(tid, {
                  widget_ids: [w.id],
                  preserve_span: true,
                  preserve_custom_actions: true,
                });
              },
            });
          }
          items.push({ separator: true });
        }

        items.push(
          {
            label: "Duplicate",
            icon: "copy",
            shortcut: "Ctrl+D",
            disabled: atCap,
            onSelect: () => this.duplicateWidget(activeTab, w),
          },
          {
            label: "Copy",
            icon: "copy",
            shortcut: "Ctrl+C",
            onSelect: () => this.copyWidget(w),
          },
          {
            label: "Paste",
            icon: "clipboard",
            shortcut: "Ctrl+V",
            disabled: !this.copiedWidget || atCap,
            onSelect: () => this.pasteCopiedWidget(activeTab),
          },
          { separator: true },
          {
            label: "Copy Style",
            icon: "paintbrush",
            onSelect: () => this.copyWidgetStyle(w),
          },
          {
            label: "Paste Style",
            icon: "paintbrush",
            disabled: !this.copiedStyle,
            onSelect: () => this.pasteWidgetStyle(w),
          },
          {
            label: "Reset Colors",
            icon: "rotate-ccw",
            onSelect: () => this.resetWidgetColors(w),
          }
        );

        const otherTabs = this.props.draftScene.tabs.filter((t) => t.id !== activeTab.id);
        if (otherTabs.length > 0) {
          items.push({
            label: "Move to Tab",
            icon: "arrow-right",
            submenu: otherTabs.map((dest) => ({
              label: `${dest.title} (${dest.widgets.length}/${MAX_WIDGETS_PER_TAB})`,
              disabled: dest.widgets.length >= MAX_WIDGETS_PER_TAB,
              onSelect: () => this.moveWidgetToTab(activeTab, w, dest.id),
            })),
          });
        }

        items.push(
          { separator: true },
          {
            label: "Delete",
            icon: "trash",
            shortcut: "Del",
            danger: true,
            onSelect: () => this.deleteWidget(activeTab, w),
          }
        );

        openContextMenu(evt.clientX, evt.clientY, items);
      },
      onContextMenuCell: (col, row, evt) => {
        const atCap = activeTab.widgets.length >= MAX_WIDGETS_PER_TAB;
        const placeKind = (kind: WidgetKind, asVolumeSlider = false): void => {
          if (atCap) return;
          const spec = QUICK_WIDGET_PALETTE.find((s) => s.kind === kind);
          const cs = Math.max(1, Math.min(activeTab.cols - col, spec?.colSpan ?? 1));
          const rs = Math.max(1, Math.min(activeTab.rows - row, spec?.rowSpan ?? 1));
          const fitCs = isGridRectFree(activeTab, col, row, cs, rs) ? cs : 1;
          const fitRs = isGridRectFree(activeTab, col, row, fitCs, rs) ? rs : 1;
          if (!isGridRectFree(activeTab, col, row, fitCs, fitRs)) {
            this.callbacks.onNotify("warn", `Cell c${col},r${row} is occupied.`);
            return;
          }
          const w = this.createWidgetOfKind(kind, col, row, fitCs, fitRs);
          if (asVolumeSlider) {
            w.label = "Volume";
            w.bind = "audio.volume_level";
            this.props.draftScene.actions[w.id] = { action: "volume_slider", target: "master" };
          }
          activeTab.widgets.push(w);
          this.captureHistory(false);
          this.props.onDraftMutated();
          this.props.onSelectWidget(w.id);
        };

        const items: ContextMenuItem[] = [
          { label: "Add Button Here", icon: "plus", disabled: atCap, onSelect: () => placeKind("button") },
          { label: "Add Volume Slider Here", icon: "sliders", disabled: atCap, onSelect: () => placeKind("slider", true) },
          { label: "Add Gauge Here", icon: "radio", disabled: atCap, onSelect: () => placeKind("gauge") },
          { label: "Add Clock Here", icon: "eye", disabled: atCap, onSelect: () => placeKind("clock") },
        ];

        if (this.props.metaWidgets.length > 0) {
          items.push({ separator: true });
          // Prioritize Media Player, Volume Strip, System Monitor first, then any custom templates
          const priorityOrder = ["media_player", "volume_strip", "sys_monitor"];
          const sortedTpls = [...this.props.metaWidgets].sort((a, b) => {
            const ia = priorityOrder.indexOf(a.id);
            const ib = priorityOrder.indexOf(b.id);
            if (ia !== -1 && ib !== -1) return ia - ib;
            if (ia !== -1) return -1;
            if (ib !== -1) return 1;
            return a.name.localeCompare(b.name);
          });
          sortedTpls.slice(0, 6).forEach((tpl) => {
            items.push({
              label: `Place ${tpl.name} (${tpl.default_col_span}×${tpl.default_row_span})`,
              icon: "layers",
              disabled: atCap,
              onSelect: () => {
                const res = instantiateMetaWidgetForScene(this.props.draftScene, activeTab, tpl, { col, row });
                if (!res.ok) {
                  this.callbacks.onNotify("warn", res.error);
                  return;
                }
                this.captureHistory(false);
                this.props.onDraftMutated();
                this.props.onSelectWidget(res.widget.id);
              },
            });
          });
        }

        if (this.copiedWidget) {
          items.push(
            { separator: true },
            {
              label: `Paste "${this.copiedWidget.widget.label || this.copiedWidget.widget.id}" Here`,
              icon: "clipboard",
              shortcut: "Ctrl+V",
              disabled: atCap,
              onSelect: () => this.pasteCopiedWidget(activeTab, { col, row }),
            }
          );
        }

        openContextMenu(evt.clientX, evt.clientY, items);
      },
    });
  }

  private syncWidgetPickerOptions(tab: TabDef): void {
    const sel = this.widgetPickerSelect;
    if (!sel) return;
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

    let ownedActionKey: string | null =
      widget && widget.id.length > 0 && !isIdUsedByOtherWidget(scene, widget, widget.id)
        ? widget.id
        : null;

    const head = el("div", "inspector-head-row");
    head.appendChild(el("h3", "inspector-title", widget ? widget.label || widget.id : "Inspector"));

    if (widget) {
      const headActions = el("div", "inspector-head-actions");
      if (widget.kind === "composite") {
        const editStudioBtn = el("button", "btn btn-xs btn-primary");
        editStudioBtn.type = "button";
        editStudioBtn.append(createUiIcon("external-link", 12), el("span", undefined, "Edit Layout"));
        editStudioBtn.addEventListener("click", () => {
          this.callbacks.onEditCompositeInStudio(widget, activeTab.id);
        });
        headActions.appendChild(editStudioBtn);
      }
      const dupBtn = el("button", "btn btn-xs btn-ghost btn-icon-only");
      dupBtn.type = "button";
      dupBtn.title = "Duplicate (Ctrl+D)";
      dupBtn.setAttribute("aria-label", "Duplicate tile");
      dupBtn.appendChild(createUiIcon("copy", 12));
      dupBtn.addEventListener("click", () => this.duplicateWidget(activeTab, widget));

      const deleteBtn = el("button", "btn btn-xs btn-danger btn-icon-only");
      deleteBtn.type = "button";
      deleteBtn.title = "Delete (Del)";
      deleteBtn.setAttribute("aria-label", "Delete tile");
      deleteBtn.appendChild(createUiIcon("trash", 12));
      deleteBtn.addEventListener("click", () => this.deleteWidget(activeTab, widget));

      headActions.append(dupBtn, deleteBtn);
      head.appendChild(headActions);
    }

    this.inspectorMount.appendChild(head);

    if (!widget) {
      const emptyCard = el("div", "empty-hint-card");
      emptyCard.appendChild(el("strong", "empty-hint-title", "Pick a tile to customize it"));
      const tips = el("ul", "empty-hint-list");
      tips.append(
        el("li", undefined, "Click any tile on the deck to edit its label, icon, color, and action."),
        el("li", undefined, "Drag tiles to move or swap equal-sized tiles. Drag the corner handle to resize."),
        el("li", undefined, "Right-click any tile or empty cell to add buttons, copy styles, or place templates.")
      );
      emptyCard.appendChild(tips);
      this.inspectorMount.appendChild(emptyCard);
      return;
    }

    // =========================================================================
    // SECTION 1 (OPEN BY DEFAULT): Basics (80-90% of everyday customization)
    // =========================================================================
    const basicsAcc = createCollapsibleSection("Basics", true, `${widget.col_span}×${widget.row_span}`, {
      stateKey: "deck_basics",
      openStateMap: this.inspectorSectionStates,
    });

    // Label
    const labelField = el("div", "field");
    labelField.appendChild(el("label", undefined, "Label"));
    const labelInput = el("input");
    labelInput.type = "text";
    labelInput.maxLength = MAX_LABEL_LEN;
    labelInput.value = widget.label;
    labelInput.placeholder = "Button label";
    labelInput.addEventListener("input", () => {
      widget.label = labelInput.value;
      const titleNode = this.inspectorMount.querySelector<HTMLElement>(".inspector-title");
      if (titleNode) titleNode.textContent = widget.label || widget.id;
      this.syncWidgetPickerOptions(activeTab);
      this.notifyLightMutation();
    });
    labelField.appendChild(labelInput);
    basicsAcc.body.appendChild(labelField);

    if (widget.kind === "composite") {
      // Composite card quick summary & Studio CTA right inside Basics!
      const tplMatch = widget.template_id
        ? this.props.metaWidgets.find((t) => t.id === widget.template_id)
        : undefined;
      const hasUpdate =
        tplMatch !== undefined &&
        typeof tplMatch.revision === "number" &&
        (widget.template_revision ?? 0) < tplMatch.revision;

      if (hasUpdate && widget.template_id) {
        const tid = widget.template_id;
        const updBox = el("div", "template-update-banner");
        updBox.appendChild(
          el("span", undefined, `Template "${tplMatch?.name ?? tid}" has updates (rev ${tplMatch?.revision ?? 1}).`)
        );
        const syncBtn = el("button", "btn btn-xs btn-primary", this.props.syncBusy ? "Syncing…" : "Update Tile");
        syncBtn.type = "button";
        syncBtn.disabled = !this.props.connected || this.props.syncBusy;
        syncBtn.addEventListener("click", () => {
          void this.callbacks.onSyncTemplateInstances(tid, {
            widget_ids: [widget.id],
            preserve_span: true,
            preserve_custom_actions: true,
          });
        });
        updBox.appendChild(syncBtn);
        basicsAcc.body.appendChild(updBox);
      }

      const studioCta = el("button", "btn btn-sm btn-primary full-width-btn");
      studioCta.type = "button";
      studioCta.append(createUiIcon("external-link", 13), el("span", undefined, "Edit Layout in Studio"));
      studioCta.addEventListener("click", () => this.callbacks.onEditCompositeInStudio(widget, activeTab.id));
      basicsAcc.body.appendChild(studioCta);

      const subNodeBindings = (widget.nodes ?? []).filter((n) => Boolean(n.id));
      if (subNodeBindings.length > 0) {
        const list = el("div", "comp-inspector-nodelist");
        subNodeBindings.forEach((n) => {
          const nid = n.id ?? "";
          const boundAct = scene.actions[nid];
          const row = el("div", "comp-inspector-noderow");
          row.append(
            el("span", `studio-kind-pill kind-${n.kind}`, n.kind.toUpperCase()),
            el("span", "mono-val comp-inspector-nid", n.text || nid),
            el(
              "span",
              boundAct ? "tag ok" : "tag",
              boundAct ? classifyFullAction(boundAct) : n.bind ? describeBindingFriendly(n.bind) : "display"
            )
          );
          list.appendChild(row);
        });
        basicsAcc.body.appendChild(list);
      }
    } else {
      // Icon Picker Button right in Basics
      basicsAcc.body.appendChild(
        buildDefaultIconField({
          target: widget,
          defaultFgRgb: widget.fg_rgb ?? DEFAULT_FG_RGB,
          iconService: this.props.iconService,
          connected: this.props.connected,
          label: "Icon",
          onLightChange: () => this.notifyLightMutation(),
          onStructuralChange: () => {
            this.captureHistory(false);
            this.props.onDraftMutated();
            this.renderAll();
          },
        })
      );

      // Plain-English Action Selector right in Basics
      const currentAction = ownedActionKey !== null ? scene.actions[ownedActionKey] : undefined;
      basicsAcc.body.appendChild(
        buildSharedActionEditor({
          bare: true,
          currentAction,
          sceneTabs: scene.tabs,
          targets: this.props.targets,
          onSetAction: (nextAct, structural) => {
            if (ownedActionKey === null) {
              this.callbacks.onNotify("warn", "Assign a unique non-empty Widget ID in Advanced before binding an action.");
              return;
            }
            if (nextAct) scene.actions[ownedActionKey] = nextAct;
            else delete scene.actions[ownedActionKey];
            if (structural) {
              this.captureHistory(false);
              this.props.onDraftMutated();
              this.renderAll();
            } else {
              this.notifyLightMutation();
            }
          },
        })
      );
    }

    // Color Swatches (compact zero-jargon palette!)
    const fgSwatches: ReadonlyArray<readonly [number, string]> = [
      [0x00f8_fafc, "Snow"],
      [0x00e2_e8f0, "Silver"],
      [0x0094_a3b8, "Muted"],
      [0x0038_bdf8, "Sky"],
      [0x0022_c55e, "Green"],
      [0x00fb_bf24, "Amber"],
      [0x00f8_7171, "Coral"],
      [0x000f_172a, "Ink"],
    ];

    basicsAcc.body.append(
      buildInlineColorSwatches({
        label: "Tile Color",
        value: widget.bg_rgb,
        fallback: DEFAULT_BG_RGB,
        onChange: (rgb) => {
          widget.bg_rgb = rgb ?? DEFAULT_BG_RGB;
          this.notifyLightMutation();
        },
      }),
      buildInlineColorSwatches({
        label: "Text & Icon Color",
        value: widget.fg_rgb,
        fallback: DEFAULT_FG_RGB,
        swatches: fgSwatches,
        onChange: (rgb) => {
          widget.fg_rgb = rgb ?? DEFAULT_FG_RGB;
          this.notifyLightMutation();
        },
      })
    );

    // Quick Size (W×H) Span Chips
    const spanPresetsWrap = el("div", "field");
    spanPresetsWrap.appendChild(el("label", undefined, "Tile Size (W×H)"));
    const spanPresetsRow = el("div", "preset-chips");
    WIDGET_SPAN_PRESETS.forEach(([cs, rs, lbl]) => {
      const fitsTab = cs <= activeTab.cols && rs <= activeTab.rows;
      const isActive = widget.col_span === cs && widget.row_span === rs;
      const chip = el("button", `preset-chip${isActive ? " active" : ""}`, lbl);
      chip.type = "button";
      chip.disabled = !fitsTab;
      chip.addEventListener("click", () => {
        widget.col_span = cs;
        widget.row_span = rs;
        if (widget.col + cs > activeTab.cols) widget.col = Math.max(0, activeTab.cols - cs);
        if (widget.row + rs > activeTab.rows) widget.row = Math.max(0, activeTab.rows - rs);
        this.captureHistory(false);
        this.props.onDraftMutated();
        this.renderAll();
      });
      spanPresetsRow.appendChild(chip);
    });
    spanPresetsWrap.appendChild(spanPresetsRow);
    basicsAcc.body.appendChild(spanPresetsWrap);

    this.inspectorMount.appendChild(basicsAcc.section);

    // =========================================================================
    // SECTION 2 (COLLAPSED BY DEFAULT): Live Data & Active State
    // =========================================================================
    if (widget.kind !== "composite") {
      const hasActiveState =
        widget.active_icon !== undefined ||
        (widget.active_label !== undefined && widget.active_label.length > 0) ||
        widget.active_bg_rgb !== undefined ||
        widget.active_fg_rgb !== undefined;

      const liveSummaryParts: string[] = [];
      if (widget.bind) liveSummaryParts.push(describeBindingFriendly(widget.bind));
      if (hasActiveState) liveSummaryParts.push("Active style");
      const liveBadge = liveSummaryParts.length > 0 ? liveSummaryParts.join(" · ") : null;

      const liveAcc = createCollapsibleSection("Live Data & Active State", false, liveBadge, {
        stateKey: "deck_live_active",
        openStateMap: this.inspectorSectionStates,
      });

      liveAcc.body.appendChild(
        buildBindingPicker({
          value: widget.bind,
          liveState: this.props.liveState,
          onChange: (nextBind) => {
            widget.bind = nextBind;
            const nextParts: string[] = [];
            if (nextBind) nextParts.push(describeBindingFriendly(nextBind));
            if (hasActiveState) nextParts.push("Active style");
            liveAcc.setSummaryBadge(nextParts.length > 0 ? nextParts.join(" · ") : null);
            this.notifyLightMutation();
          },
        })
      );

      liveAcc.body.appendChild(
        buildActiveStateEditor({
          target: widget,
          defaultFgRgb: widget.fg_rgb ?? DEFAULT_FG_RGB,
          defaultBgRgb: widget.bg_rgb ?? DEFAULT_BG_RGB,
          iconService: this.props.iconService,
          connected: this.props.connected,
          onLightChange: () => this.notifyLightMutation(),
          onStructuralChange: () => {
            this.captureHistory(false);
            this.props.onDraftMutated();
            this.renderAll();
          },
        })
      );

      this.inspectorMount.appendChild(liveAcc.section);
    }

    // =========================================================================
    // SECTION 3 (COLLAPSED BY DEFAULT): Advanced Style & Technical
    // =========================================================================
    const advSummaryParts: string[] = [`c${widget.col},r${widget.row}`];
    if (typeof widget.radius_px === "number") advSummaryParts.push(`r${widget.radius_px}`);
    if (typeof widget.border_px === "number" && widget.border_px > 0) advSummaryParts.push(`b${widget.border_px}`);

    const advAcc = createCollapsibleSection(
      "Advanced Style & Technical",
      false,
      advSummaryParts.join(" · "),
      {
        stateKey: "deck_advanced",
        openStateMap: this.inspectorSectionStates,
      }
    );

    // Tab Widgets quick selector (helpful for overlapping tiles)
    if (activeTab.widgets.length > 1) {
      const pickerWrap = el("div", "field");
      pickerWrap.appendChild(el("label", undefined, `Jump to Tile (${activeTab.widgets.length})`));
      const pickerSel = el("select", "inspector-select");
      this.widgetPickerSelect = pickerSel;
      this.syncWidgetPickerOptions(activeTab);
      pickerSel.addEventListener("change", () => {
        const idx = Number.parseInt(pickerSel.value, 10);
        const chosen = activeTab.widgets[idx];
        if (chosen) this.props.onSelectWidget(chosen.id);
      });
      pickerWrap.appendChild(pickerSel);
      advAcc.body.appendChild(pickerWrap);
    }

    // Widget ID & Kind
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
        if (ownedActionKey !== null && Object.prototype.hasOwnProperty.call(scene.actions, ownedActionKey)) {
          const existingAction = scene.actions[ownedActionKey];
          if (existingAction) scene.actions[nextId] = existingAction;
          delete scene.actions[ownedActionKey];
        }
        ownedActionKey = nextId;
      }
      this.props = { ...this.props, selectedWidgetId: nextId };
      this.props.onSelectedWidgetRenamed(nextId);
      const titleNode = this.inspectorMount.querySelector<HTMLElement>(".inspector-title");
      if (titleNode) titleNode.textContent = widget.label || widget.id || "(empty id)";
      this.syncWidgetPickerOptions(activeTab);
      this.notifyLightMutation();
    });
    idField.appendChild(idInput);

    const kindField = el("div", "field");
    kindField.appendChild(el("label", undefined, "Tile Type"));
    const kindSelect = el("select", "inspector-select");
    const kindOptions: ReadonlyArray<readonly [WidgetKind, string]> = [
      ["button", "Button"],
      ["slider", "Slider"],
      ["gauge", "Gauge"],
      ["clock", "Clock"],
      ["media_card", "Media Card"],
      ["composite", "Meta-Widget Card"],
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
            { kind: "label", parent_idx: 0, text: widget.label || "Card", font_size: 16 },
          ];
        }
      } else {
        delete widget.nodes;
        delete widget.template_id;
        delete widget.template_revision;
        delete widget.template_node_ids;
      }
      this.captureHistory(false);
      this.props.onDraftMutated();
      this.renderAll();
    });
    kindField.appendChild(kindSelect);

    const rowIdKind = el("div", "field-pair");
    rowIdKind.append(idField, kindField);
    advAcc.body.appendChild(rowIdKind);

    // Sublabel
    const sublabelField = el("div", "field");
    sublabelField.appendChild(el("label", undefined, "Sublabel"));
    const sublabelInput = el("input");
    sublabelInput.type = "text";
    sublabelInput.maxLength = MAX_LABEL_LEN;
    sublabelInput.value = widget.sublabel ?? "";
    sublabelInput.placeholder = "Optional secondary line";
    sublabelInput.addEventListener("input", () => {
      widget.sublabel = sublabelInput.value.length > 0 ? sublabelInput.value : null;
      this.notifyLightMutation();
    });
    sublabelField.appendChild(sublabelInput);
    advAcc.body.appendChild(sublabelField);

    // Exact Grid Coordinates
    const gridCoords = el("div", "field-pair");
    const addCoordStepper = (
      lbl: string,
      value: number,
      min: number,
      max: number,
      onChange: (n: number) => void
    ): void => {
      const f = el("div", "field");
      f.appendChild(el("label", undefined, lbl));
      const st = el("div", "num-stepper");
      const minus = el("button", "stepper-btn");
      minus.type = "button";
      minus.disabled = value <= min;
      minus.appendChild(createUiIcon("minus", 11));
      const inp = el("input", "stepper-input");
      inp.type = "number";
      inp.min = String(min);
      inp.max = String(max);
      inp.value = String(value);
      const plus = el("button", "stepper-btn");
      plus.type = "button";
      plus.disabled = value >= max;
      plus.appendChild(createUiIcon("plus", 11));

      const applyStep = (next: number): void => {
        const clamped = Math.max(min, Math.min(max, next));
        onChange(clamped);
        this.captureHistory(false);
        this.props.onDraftMutated();
        this.renderAll();
      };
      const readCur = (): number => {
        const p = Number.parseInt(inp.value, 10);
        return Number.isInteger(p) ? p : value;
      };
      minus.addEventListener("click", () => applyStep(readCur() - 1));
      plus.addEventListener("click", () => applyStep(readCur() + 1));
      inp.addEventListener("input", () => {
        const p = Number.parseInt(inp.value, 10);
        if (Number.isInteger(p)) {
          const clamped = Math.max(min, Math.min(max, p));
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

    addCoordStepper("Col", widget.col, 0, Math.max(0, activeTab.cols - 1), (n) => { widget.col = Math.max(0, n); });
    addCoordStepper("Row", widget.row, 0, Math.max(0, activeTab.rows - 1), (n) => { widget.row = Math.max(0, n); });
    addCoordStepper(`Col Span (1..${activeTab.cols})`, widget.col_span, 1, activeTab.cols, (n) => { widget.col_span = Math.max(1, n); });
    addCoordStepper(`Row Span (1..${activeTab.rows})`, widget.row_span, 1, activeTab.rows, (n) => { widget.row_span = Math.max(1, n); });
    advAcc.body.appendChild(gridCoords);

    // Exact Hex Color Inputs + WCAG Contrast Badge
    const contrastRow = el("div", "inspector-section-head");
    contrastRow.appendChild(el("span", "inline-field-label", "Exact Hex & Contrast"));
    const contrastHost = el("div");
    const refreshContrast = (): void => {
      contrastHost.replaceChildren(
        createContrastBadge(widget.fg_rgb ?? DEFAULT_FG_RGB, widget.bg_rgb ?? DEFAULT_BG_RGB)
      );
    };
    refreshContrast();
    contrastRow.appendChild(contrastHost);
    advAcc.body.appendChild(contrastRow);

    const colorRow = el("div", "field-pair");
    colorRow.append(
      buildColorFieldWithSwatches({
        label: "Background Hex",
        value: widget.bg_rgb,
        fallback: DEFAULT_BG_RGB,
        onChange: (rgb) => {
          widget.bg_rgb = rgb ?? DEFAULT_BG_RGB;
          refreshContrast();
          this.notifyLightMutation();
        },
      }),
      buildColorFieldWithSwatches({
        label: "Foreground Hex",
        value: widget.fg_rgb,
        fallback: DEFAULT_FG_RGB,
        onChange: (rgb) => {
          widget.fg_rgb = rgb ?? DEFAULT_FG_RGB;
          refreshContrast();
          this.notifyLightMutation();
        },
      })
    );
    advAcc.body.appendChild(colorRow);

    // Radius & Border
    const borderRow = el("div", "field-triple");
    const addSmallNum = (lbl: string, val: number | null | undefined, max: number, onSet: (v: number | null) => void): void => {
      const f = el("div", "field");
      f.appendChild(el("label", undefined, lbl));
      const inp = el("input");
      inp.type = "number";
      inp.min = "0";
      inp.max = String(max);
      inp.value = typeof val === "number" ? String(val) : "";
      inp.placeholder = "auto";
      inp.addEventListener("input", () => {
        if (inp.value.trim() === "") onSet(null);
        else {
          const p = Number.parseInt(inp.value, 10);
          if (Number.isInteger(p)) onSet(Math.max(0, Math.min(max, p)));
        }
        this.notifyLightMutation();
      });
      f.appendChild(inp);
      borderRow.appendChild(f);
    };
    addSmallNum("Radius (px)", widget.radius_px, MAX_NODE_RADIUS_PX, (v) => { widget.radius_px = v; });
    addSmallNum("Border (px)", widget.border_px, MAX_NODE_BORDER_PX, (v) => { widget.border_px = v; });
    borderRow.appendChild(
      buildColorFieldWithSwatches({
        label: "Border RGB",
        value: widget.border_rgb,
        fallback: 0x0047_5569,
        optional: true,
        onChange: (rgb) => {
          widget.border_rgb = rgb;
          this.notifyLightMutation();
        },
      })
    );
    advAcc.body.appendChild(borderRow);

    // Value Range (Slider / Gauge) or Long-Press (Button)
    if (widget.kind === "slider" || widget.kind === "gauge") {
      const rangeRow = el("div", "field-triple");
      const addOptInt = (lbl: string, val: number | null, onVal: (v: number | null) => void): void => {
        const f = el("div", "field");
        f.appendChild(el("label", undefined, lbl));
        const inp = el("input");
        inp.type = "number";
        inp.value = val !== null ? String(val) : "";
        inp.addEventListener("input", () => {
          if (inp.value.trim() === "") onVal(null);
          else {
            const p = Number.parseInt(inp.value, 10);
            if (Number.isInteger(p)) onVal(p);
          }
          this.notifyLightMutation();
        });
        f.appendChild(inp);
        rangeRow.appendChild(f);
      };
      addOptInt("Min", widget.min_value, (v) => { widget.min_value = v; });
      addOptInt("Max", widget.max_value, (v) => { widget.max_value = v; });
      addOptInt("Value", widget.value, (v) => { widget.value = v; });
      advAcc.body.appendChild(rangeRow);
    } else if (widget.kind === "button") {
      const lpField = el("div", "field");
      lpField.appendChild(el("label", undefined, "Long-Press Threshold (ms)"));
      const lpInput = el("input");
      lpInput.type = "number";
      lpInput.min = "100";
      lpInput.max = "5000";
      lpInput.step = "50";
      lpInput.value = widget.long_press_ms !== null ? String(widget.long_press_ms) : "";
      lpInput.placeholder = `${scene.long_press_ms} (scene default)`;
      lpInput.addEventListener("input", () => {
        if (lpInput.value.trim() === "") widget.long_press_ms = null;
        else {
          const p = Number.parseInt(lpInput.value, 10);
          if (Number.isInteger(p) && p >= 0) widget.long_press_ms = p;
        }
        this.notifyLightMutation();
      });
      lpField.appendChild(lpInput);
      advAcc.body.appendChild(lpField);
    }

    // Template metadata (composite) or Custom LVGL Image Asset (non-composite)
    if (widget.kind === "composite") {
      const nodeCount = widget.nodes?.length ?? 0;
      const infoRow = el("div", "comp-tech-meta mono-val");
      const revTxt = typeof widget.template_revision === "number" ? ` · rev ${widget.template_revision}` : "";
      infoRow.textContent = `${widget.template_id ? `Template: ${widget.template_id}${revTxt} · ` : ""}${nodeCount} / ${MAX_NODES_PER_COMPOSITE} nodes`;
      advAcc.body.appendChild(infoRow);
    } else {
      advAcc.body.appendChild(
        buildCustomAssetSection({
          currentHash: widget.img_hash16,
          assets: this.props.assets,
          connected: this.props.connected,
          uploadBusy: this.props.uploadBusy,
          defaultDimPx: 96,
          onSelectHash: (hash) => {
            if (hash) widget.img_hash16 = hash;
            else delete widget.img_hash16;
            this.captureHistory(false);
            this.props.onDraftMutated();
            this.renderAll();
          },
          onUploadAsset: (req) => this.callbacks.onUploadAsset(req),
          onError: (msg) => this.callbacks.onNotify("error", msg),
        })
      );
    }

    this.inspectorMount.appendChild(advAcc.section);
  }
}
