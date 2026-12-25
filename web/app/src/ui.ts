import {
  MAX_CLIENT_ASSET_BYTES,
  MAX_RGB_COLOR,
  type AssetFormat,
  type AssetMetadata,
  type ButtonAction,
  type CompositeNode,
  type HotkeyMode,
  type LiveStateSnapshot,
  type MediaCmd,
  type Modifier,
  type NamedPhysicalKey,
  type SceneDocument,
  type TabDef,
  type TargetSummary,
  type UploadAssetRequest,
  type VolumeTarget,
} from "./types.ts";

const SVG_NS = "http://www.w3.org/2000/svg";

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

// ============================================================================
// 1. Crisp Uniform-Stroke SVG UI Icons (Lucide Geometry, Zero Unicode/Emoji)
// ============================================================================

export type UiIconName =
  | "undo"
  | "redo"
  | "plus"
  | "minus"
  | "x"
  | "check"
  | "check-circle"
  | "alert-triangle"
  | "info"
  | "chevron-down"
  | "chevron-up"
  | "chevron-right"
  | "chevron-left"
  | "copy"
  | "trash"
  | "git-fork"
  | "lock"
  | "refresh"
  | "sliders"
  | "layers"
  | "columns"
  | "rows"
  | "arrow-up"
  | "arrow-down"
  | "keyboard"
  | "palette"
  | "radio"
  | "eye"
  | "upload"
  | "star"
  | "external-link"
  | "swap"
  | "unwrap"
  | "square"
  | "search"
  | "link"
  | "panel-left"
  | "panel-right"
  | "code"
  | "grid"
  | "rotate-ccw"
  | "clipboard"
  | "paintbrush"
  | "arrow-right"
  | "wifi"
  | "usb"
  | "monitor";

interface SvgGeom {
  readonly tag: "path" | "circle" | "rect" | "line" | "polyline";
  readonly attrs: Readonly<Record<string, string>>;
}

const UI_ICON_PATHS: Readonly<Record<UiIconName, readonly SvgGeom[]>> = {
  undo: [
    { tag: "path", attrs: { d: "M3 7v6h6" } },
    { tag: "path", attrs: { d: "M21 17a9 9 0 0 0-9-9 9 9 0 0 0-6 2.3L3 13" } },
  ],
  redo: [
    { tag: "path", attrs: { d: "M21 7v6h-6" } },
    { tag: "path", attrs: { d: "M3 17a9 9 0 0 1 9-9 9 9 0 0 1 6 2.3l3 2.7" } },
  ],
  plus: [
    { tag: "line", attrs: { x1: "12", y1: "5", x2: "12", y2: "19" } },
    { tag: "line", attrs: { x1: "5", y1: "12", x2: "19", y2: "12" } },
  ],
  minus: [{ tag: "line", attrs: { x1: "5", y1: "12", x2: "19", y2: "12" } }],
  x: [
    { tag: "line", attrs: { x1: "18", y1: "6", x2: "6", y2: "18" } },
    { tag: "line", attrs: { x1: "6", y1: "6", x2: "18", y2: "18" } },
  ],
  check: [{ tag: "polyline", attrs: { points: "20 6 9 17 4 12" } }],
  "check-circle": [
    { tag: "circle", attrs: { cx: "12", cy: "12", r: "10" } },
    { tag: "path", attrs: { d: "m9 12 2 2 4-4" } },
  ],
  "alert-triangle": [
    {
      tag: "path",
      attrs: {
        d: "m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3Z",
      },
    },
    { tag: "line", attrs: { x1: "12", y1: "9", x2: "12", y2: "13" } },
    { tag: "line", attrs: { x1: "12", y1: "17", x2: "12.01", y2: "17" } },
  ],
  info: [
    { tag: "circle", attrs: { cx: "12", cy: "12", r: "10" } },
    { tag: "line", attrs: { x1: "12", y1: "16", x2: "12", y2: "12" } },
    { tag: "line", attrs: { x1: "12", y1: "8", x2: "12.01", y2: "8" } },
  ],
  "chevron-down": [{ tag: "polyline", attrs: { points: "6 9 12 15 18 9" } }],
  "chevron-up": [{ tag: "polyline", attrs: { points: "18 15 12 9 6 15" } }],
  "chevron-right": [{ tag: "polyline", attrs: { points: "9 18 15 12 9 6" } }],
  "chevron-left": [{ tag: "polyline", attrs: { points: "15 18 9 12 15 6" } }],
  copy: [
    { tag: "rect", attrs: { x: "9", y: "9", width: "13", height: "13", rx: "2", ry: "2" } },
    { tag: "path", attrs: { d: "M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" } },
  ],
  trash: [
    { tag: "polyline", attrs: { points: "3 6 5 6 21 6" } },
    {
      tag: "path",
      attrs: { d: "M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2" },
    },
  ],
  "git-fork": [
    { tag: "circle", attrs: { cx: "12", cy: "18", r: "3" } },
    { tag: "circle", attrs: { cx: "6", cy: "6", r: "3" } },
    { tag: "circle", attrs: { cx: "18", cy: "6", r: "3" } },
    { tag: "path", attrs: { d: "M18 9v2c0 .6-.4 1-1 1H7c-.6 0-1-.4-1-1V9" } },
    { tag: "path", attrs: { d: "M12 12v3" } },
  ],
  lock: [
    { tag: "rect", attrs: { x: "3", y: "11", width: "18", height: "11", rx: "2", ry: "2" } },
    { tag: "path", attrs: { d: "M7 11V7a5 5 0 0 1 10 0v4" } },
  ],
  refresh: [
    { tag: "path", attrs: { d: "M21 12a9 9 0 0 0-9-9 9.75 9.75 0 0 0-6.74 2.74L3 8" } },
    { tag: "path", attrs: { d: "M3 3v5h5" } },
    { tag: "path", attrs: { d: "M3 12a9 9 0 0 0 9 9 9.75 9.75 0 0 0 6.74-2.74L21 16" } },
    { tag: "path", attrs: { d: "M16 16h5v5" } },
  ],
  sliders: [
    { tag: "line", attrs: { x1: "4", y1: "21", x2: "4", y2: "14" } },
    { tag: "line", attrs: { x1: "4", y1: "10", x2: "4", y2: "3" } },
    { tag: "line", attrs: { x1: "12", y1: "21", x2: "12", y2: "12" } },
    { tag: "line", attrs: { x1: "12", y1: "8", x2: "12", y2: "3" } },
    { tag: "line", attrs: { x1: "20", y1: "21", x2: "20", y2: "16" } },
    { tag: "line", attrs: { x1: "20", y1: "12", x2: "20", y2: "3" } },
    { tag: "line", attrs: { x1: "1", y1: "14", x2: "7", y2: "14" } },
    { tag: "line", attrs: { x1: "9", y1: "8", x2: "15", y2: "8" } },
    { tag: "line", attrs: { x1: "17", y1: "16", x2: "23", y2: "16" } },
  ],
  layers: [
    { tag: "path", attrs: { d: "m12.83 2.18a2 2 0 0 0-1.66 0L2.6 6.08a1 1 0 0 0 0 1.83l8.58 3.91a2 2 0 0 0 1.66 0l8.58-3.9a1 1 0 0 0 0-1.83Z" } },
    { tag: "path", attrs: { d: "m22 12.65-9.17 4.16a2 2 0 0 1-1.66 0L2 12.65" } },
    { tag: "path", attrs: { d: "m22 17.65-9.17 4.16a2 2 0 0 1-1.66 0L2 17.65" } },
  ],
  columns: [
    { tag: "rect", attrs: { x: "3", y: "3", width: "18", height: "18", rx: "2" } },
    { tag: "line", attrs: { x1: "12", y1: "3", x2: "12", y2: "21" } },
  ],
  rows: [
    { tag: "rect", attrs: { x: "3", y: "3", width: "18", height: "18", rx: "2" } },
    { tag: "line", attrs: { x1: "3", y1: "12", x2: "21", y2: "12" } },
  ],
  "arrow-up": [
    { tag: "line", attrs: { x1: "12", y1: "19", x2: "12", y2: "5" } },
    { tag: "polyline", attrs: { points: "5 12 12 5 19 12" } },
  ],
  "arrow-down": [
    { tag: "line", attrs: { x1: "12", y1: "5", x2: "12", y2: "19" } },
    { tag: "polyline", attrs: { points: "19 12 12 19 5 12" } },
  ],
  keyboard: [
    { tag: "rect", attrs: { x: "2", y: "4", width: "20", height: "16", rx: "2" } },
    { tag: "path", attrs: { d: "M6 8h.01M10 8h.01M14 8h.01M18 8h.01M8 12h.01M12 12h.01M16 12h.01M7 16h10" } },
  ],
  palette: [
    { tag: "circle", attrs: { cx: "13.5", cy: "6.5", r: ".5" } },
    { tag: "circle", attrs: { cx: "17.5", cy: "10.5", r: ".5" } },
    { tag: "circle", attrs: { cx: "8.5", cy: "7.5", r: ".5" } },
    { tag: "circle", attrs: { cx: "6.5", cy: "12.5", r: ".5" } },
    {
      tag: "path",
      attrs: {
        d: "M12 2C6.5 2 2 6.5 2 12s4.5 10 10 10c.926 0 1.648-.746 1.648-1.688 0-.437-.18-.835-.437-1.125-.29-.289-.438-.652-.438-1.125a1.64 1.64 0 0 1 1.668-1.668h1.996c3.051 0 5.555-2.503 5.555-5.554C21.965 6.012 17.461 2 12 2z",
      },
    },
  ],
  radio: [
    { tag: "circle", attrs: { cx: "12", cy: "12", r: "2" } },
    { tag: "path", attrs: { d: "M16.24 7.76a6 6 0 0 1 0 8.49m-8.48-.01a6 6 0 0 1 0-8.49m11.31-2.82a10 10 0 0 1 0 14.14m-14.14 0a10 10 0 0 1 0-14.14" } },
  ],
  eye: [
    { tag: "path", attrs: { d: "M2 12s3-7 10-7 10 7 10 7-3 7-10 7-10-7-10-7Z" } },
    { tag: "circle", attrs: { cx: "12", cy: "12", r: "3" } },
  ],
  upload: [
    { tag: "path", attrs: { d: "M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4" } },
    { tag: "polyline", attrs: { points: "17 8 12 3 7 8" } },
    { tag: "line", attrs: { x1: "12", y1: "3", x2: "12", y2: "15" } },
  ],
  star: [
    {
      tag: "path",
      attrs: {
        d: "m12 2 3.09 6.26L22 9.27l-5 4.87 1.18 6.88L12 17.77l-6.18 3.25L7 14.14 2 9.27l6.91-1.01L12 2z",
      },
    },
  ],
  "external-link": [
    { tag: "path", attrs: { d: "M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6" } },
    { tag: "polyline", attrs: { points: "15 3 21 3 21 9" } },
    { tag: "line", attrs: { x1: "10", y1: "14", x2: "21", y2: "3" } },
  ],
  swap: [
    { tag: "polyline", attrs: { points: "16 3 21 8 16 13" } },
    { tag: "line", attrs: { x1: "4", y1: "8", x2: "21", y2: "8" } },
    { tag: "polyline", attrs: { points: "8 21 3 16 8 11" } },
    { tag: "line", attrs: { x1: "20", y1: "16", x2: "3", y2: "16" } },
  ],
  unwrap: [
    { tag: "path", attrs: { d: "M9 3H5a2 2 0 0 0-2 2v4m6 12H5a2 2 0 0 1-2-2v-4m18-6V5a2 2 0 0 0-2-2h-4m6 12v4a2 2 0 0 1-2 2h-4" } },
  ],
  square: [{ tag: "rect", attrs: { x: "4", y: "4", width: "16", height: "16", rx: "2" } }],
  search: [
    { tag: "circle", attrs: { cx: "11", cy: "11", r: "8" } },
    { tag: "line", attrs: { x1: "21", y1: "21", x2: "16.65", y2: "16.65" } },
  ],
  link: [
    { tag: "path", attrs: { d: "M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71" } },
    { tag: "path", attrs: { d: "M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71" } },
  ],
  "panel-left": [
    { tag: "rect", attrs: { x: "3", y: "3", width: "18", height: "18", rx: "2" } },
    { tag: "line", attrs: { x1: "9", y1: "3", x2: "9", y2: "21" } },
  ],
  "panel-right": [
    { tag: "rect", attrs: { x: "3", y: "3", width: "18", height: "18", rx: "2" } },
    { tag: "line", attrs: { x1: "15", y1: "3", x2: "15", y2: "21" } },
  ],
  code: [
    { tag: "polyline", attrs: { points: "16 18 22 12 16 6" } },
    { tag: "polyline", attrs: { points: "8 6 2 12 8 18" } },
  ],
  grid: [
    { tag: "rect", attrs: { x: "3", y: "3", width: "7", height: "7", rx: "1" } },
    { tag: "rect", attrs: { x: "14", y: "3", width: "7", height: "7", rx: "1" } },
    { tag: "rect", attrs: { x: "14", y: "14", width: "7", height: "7", rx: "1" } },
    { tag: "rect", attrs: { x: "3", y: "14", width: "7", height: "7", rx: "1" } },
  ],
  "rotate-ccw": [
    { tag: "path", attrs: { d: "M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8" } },
    { tag: "path", attrs: { d: "M3 3v5h5" } },
  ],
  clipboard: [
    { tag: "rect", attrs: { x: "8", y: "2", width: "8", height: "4", rx: "1", ry: "1" } },
    { tag: "path", attrs: { d: "M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2" } },
  ],
  paintbrush: [
    { tag: "path", attrs: { d: "M18.37 2.63 14 7l-1.59-1.59a2 2 0 0 0-2.82 0L8 7l9 9 1.59-1.59a2 2 0 0 0 0-2.82L17 10l4.37-4.37a2.12 2.12 0 1 0-3-3Z" } },
    { tag: "path", attrs: { d: "M9 8c-2 3-4 3.5-7 4l8 10c2-1 6-5 6-7" } },
  ],
  "arrow-right": [
    { tag: "line", attrs: { x1: "5", y1: "12", x2: "19", y2: "12" } },
    { tag: "polyline", attrs: { points: "12 5 19 12 12 19" } },
  ],
  wifi: [
    { tag: "path", attrs: { d: "M5 12.55a11 11 0 0 1 14.08 0" } },
    { tag: "path", attrs: { d: "M1.42 9a16 16 0 0 1 21.16 0" } },
    { tag: "path", attrs: { d: "M8.53 16.11a6 6 0 0 1 6.95 0" } },
    { tag: "line", attrs: { x1: "12", y1: "20", x2: "12.01", y2: "20" } },
  ],
  usb: [
    { tag: "circle", attrs: { cx: "10", cy: "7", r: "1" } },
    { tag: "circle", attrs: { cx: "4", cy: "20", r: "1" } },
    { tag: "path", attrs: { d: "M4.7 19.3 19 5" } },
    { tag: "path", attrs: { d: "m21 3-3 1 2 2Z" } },
    { tag: "path", attrs: { d: "M9.26 7.68 5 12l2 5" } },
    { tag: "path", attrs: { d: "m10 14 5 2 3.5-3.5" } },
  ],
  monitor: [
    { tag: "rect", attrs: { x: "2", y: "3", width: "20", height: "14", rx: "2" } },
    { tag: "line", attrs: { x1: "8", y1: "21", x2: "16", y2: "21" } },
    { tag: "line", attrs: { x1: "12", y1: "17", x2: "12", y2: "21" } },
  ],
};

export function createUiIcon(name: UiIconName, size = 14): SVGSVGElement {
  const svg = document.createElementNS(SVG_NS, "svg") as SVGSVGElement;
  svg.setAttribute("xmlns", SVG_NS);
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("width", String(size));
  svg.setAttribute("height", String(size));
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.9");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("focusable", "false");
  svg.classList.add("ui-icon");

  const geoms = UI_ICON_PATHS[name];
  for (const g of geoms) {
    const child = document.createElementNS(SVG_NS, g.tag);
    for (const [k, v] of Object.entries(g.attrs)) {
      child.setAttribute(k, v);
    }
    svg.appendChild(child);
  }
  return svg;
}

export function isEditableElement(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) {
    return false;
  }
  const tag = target.tagName.toLowerCase();
  if (tag === "input" || tag === "textarea" || tag === "select") {
    return true;
  }
  return target.isContentEditable;
}

// ============================================================================
// 2. Floating Toast Stack (Non-Blocking Bottom-Right)
// ============================================================================

export type ToastVariant = "info" | "ok" | "warn" | "error";

export interface ToastOptions {
  readonly variant: ToastVariant;
  readonly text: string;
  readonly durationMs?: number;
  readonly key?: string;
}

interface ActiveToast {
  readonly id: number;
  readonly key?: string;
  readonly el: HTMLDivElement;
  timer: number | null;
}

export class ToastManager {
  private readonly host: HTMLDivElement;
  private readonly active: ActiveToast[] = [];
  private nextId = 1;

  constructor() {
    this.host = el("div", "toast-stack");
    this.host.setAttribute("aria-live", "polite");
    this.host.setAttribute("aria-atomic", "false");
    document.body.appendChild(this.host);
  }

  show(opts: ToastOptions): void {
    // Deduplicate by key if provided (e.g., repeated background poll offline notices)
    if (opts.key) {
      const existingIdx = this.active.findIndex((t) => t.key === opts.key);
      if (existingIdx !== -1) {
        const existing = this.active[existingIdx];
        if (existing) {
          this.dismissById(existing.id);
        }
      }
    }

    const id = this.nextId++;
    const item = el("div", `toast-item toast-${opts.variant}`);
    item.setAttribute("role", opts.variant === "error" ? "alert" : "status");

    const iconName: UiIconName =
      opts.variant === "ok"
        ? "check-circle"
        : opts.variant === "warn" || opts.variant === "error"
          ? "alert-triangle"
          : "info";
    const iconWrap = el("span", "toast-icon");
    iconWrap.appendChild(createUiIcon(iconName, 15));

    const msg = el("span", "toast-text", opts.text);

    const closeBtn = el("button", "toast-close");
    closeBtn.type = "button";
    closeBtn.setAttribute("aria-label", "Dismiss notification");
    closeBtn.appendChild(createUiIcon("x", 13));
    closeBtn.addEventListener("click", () => this.dismissById(id));

    item.append(iconWrap, msg, closeBtn);
    this.host.appendChild(item);

    const defaultMs =
      opts.variant === "error" ? 9000 : opts.variant === "warn" ? 6000 : 4500;
    const duration = opts.durationMs ?? defaultMs;

    const record: ActiveToast = {
      id,
      key: opts.key,
      el: item,
      timer:
        duration > 0
          ? window.setTimeout(() => {
              this.dismissById(id);
            }, duration)
          : null,
    };

    this.active.push(record);
    // Keep stack tidy (max 5 visible)
    while (this.active.length > 5) {
      const oldest = this.active[0];
      if (oldest) {
        this.dismissById(oldest.id);
      } else {
        break;
      }
    }
  }

  dismissByKey(key: string): void {
    const match = this.active.find((t) => t.key === key);
    if (match) {
      this.dismissById(match.id);
    }
  }

  private dismissById(id: number): void {
    const idx = this.active.findIndex((t) => t.id === id);
    if (idx === -1) {
      return;
    }
    const rec = this.active[idx];
    this.active.splice(idx, 1);
    if (rec) {
      if (rec.timer !== null) {
        window.clearTimeout(rec.timer);
      }
      rec.el.classList.add("toast-leaving");
      window.setTimeout(() => {
        rec.el.remove();
      }, 160);
    }
  }
}

// ============================================================================
// 3. Viewport-Clamped Fixed Context Menu & Anchored Popovers (Escapes overflow:hidden)
// ============================================================================

export type ContextMenuItem =
  | {
      readonly separator: true;
    }
  | {
      readonly separator?: false;
      readonly label: string;
      readonly icon?: UiIconName;
      readonly shortcut?: string;
      readonly danger?: boolean;
      readonly disabled?: boolean;
      readonly submenu?: readonly ContextMenuItem[];
      readonly onSelect?: () => void;
    };

let activeOverlayDismiss: (() => void) | null = null;
let activeKeyRecorderStop: (() => void) | null = null;

export function stopActiveKeyRecorder(): void {
  if (activeKeyRecorderStop) {
    const fn = activeKeyRecorderStop;
    activeKeyRecorderStop = null;
    fn();
  }
}

export function closeActiveOverlay(): void {
  stopActiveKeyRecorder();
  if (activeOverlayDismiss) {
    activeOverlayDismiss();
    activeOverlayDismiss = null;
  }
}

export function openContextMenu(
  clientX: number,
  clientY: number,
  items: readonly ContextMenuItem[]
): void {
  closeActiveOverlay();

  const openMenus: HTMLDivElement[] = [];

  const closeSubmenusFrom = (level: number): void => {
    while (openMenus.length > level) {
      const m = openMenus.pop();
      m?.remove();
    }
  };

  const buildMenuEl = (menuItems: readonly ContextMenuItem[], level: number): HTMLDivElement => {
    const menu = el("div", `floating-menu${level > 0 ? " floating-submenu" : ""}`);
    menu.setAttribute("role", "menu");

    for (const item of menuItems) {
      if (item.separator) {
        menu.appendChild(el("div", "floating-menu-sep"));
        continue;
      }
      const hasSub = Array.isArray(item.submenu) && item.submenu.length > 0;
      const btn = el(
        "button",
        `floating-menu-item${item.danger ? " danger" : ""}${hasSub ? " has-submenu" : ""}`
      );
      btn.type = "button";
      btn.setAttribute("role", "menuitem");
      if (hasSub) {
        btn.setAttribute("aria-haspopup", "menu");
      }
      btn.disabled = item.disabled === true;

      const left = el("span", "floating-menu-left");
      if (item.icon) {
        left.appendChild(createUiIcon(item.icon, 13));
      }
      left.appendChild(el("span", undefined, item.label));
      btn.appendChild(left);

      if (hasSub) {
        const chev = el("span", "floating-menu-chev");
        chev.appendChild(createUiIcon("chevron-right", 12));
        btn.appendChild(chev);
      } else if (item.shortcut) {
        btn.appendChild(el("span", "floating-menu-kbd mono-val", item.shortcut));
      }

      const openSubmenu = (): void => {
        if (!hasSub || item.disabled || !item.submenu) return;
        closeSubmenusFrom(level + 1);
        const sub = buildMenuEl(item.submenu, level + 1);
        sub.style.visibility = "hidden";
        document.body.appendChild(sub);
        openMenus.push(sub);

        const parentRect = btn.getBoundingClientRect();
        const subRect = sub.getBoundingClientRect();
        const pad = 8;
        let sx = parentRect.right + 4;
        if (sx + subRect.width > window.innerWidth - pad) {
          sx = Math.max(pad, parentRect.left - subRect.width - 4);
        }
        const sy = Math.max(pad, Math.min(window.innerHeight - subRect.height - pad, parentRect.top - 4));
        sub.style.left = `${sx}px`;
        sub.style.top = `${sy}px`;
        sub.style.visibility = "visible";
      };

      btn.addEventListener("pointerenter", () => {
        if (hasSub && !item.disabled) {
          openSubmenu();
        } else {
          closeSubmenusFrom(level + 1);
        }
      });

      btn.addEventListener("click", (evt) => {
        evt.stopPropagation();
        if (hasSub) {
          openSubmenu();
          return;
        }
        closeActiveOverlay();
        if (!item.disabled && item.onSelect) {
          item.onSelect();
        }
      });
      menu.appendChild(btn);
    }

    return menu;
  };

  const rootMenu = buildMenuEl(items, 0);
  rootMenu.style.visibility = "hidden";
  document.body.appendChild(rootMenu);
  openMenus.push(rootMenu);

  const rect = rootMenu.getBoundingClientRect();
  const pad = 8;
  const x = Math.max(pad, Math.min(window.innerWidth - rect.width - pad, clientX));
  const y = Math.max(pad, Math.min(window.innerHeight - rect.height - pad, clientY));
  rootMenu.style.left = `${x}px`;
  rootMenu.style.top = `${y}px`;
  rootMenu.style.visibility = "visible";

  const isInsideAnyMenu = (target: EventTarget | null): boolean => {
    if (!(target instanceof Node)) return false;
    return openMenus.some((m) => m.contains(target));
  };

  const onPointerDown = (evt: PointerEvent): void => {
    if (isInsideAnyMenu(evt.target)) {
      return;
    }
    closeActiveOverlay();
  };
  const onKeyDown = (evt: KeyboardEvent): void => {
    if (evt.key === "Escape") {
      evt.preventDefault();
      evt.stopPropagation();
      closeActiveOverlay();
    }
  };
  const onScroll = (evt: Event): void => {
    if (isInsideAnyMenu(evt.target)) {
      return;
    }
    closeActiveOverlay();
  };
  const onResize = (): void => closeActiveOverlay();

  window.addEventListener("pointerdown", onPointerDown, true);
  window.addEventListener("keydown", onKeyDown, true);
  window.addEventListener("scroll", onScroll, true);
  window.addEventListener("resize", onResize);

  activeOverlayDismiss = () => {
    window.removeEventListener("pointerdown", onPointerDown, true);
    window.removeEventListener("keydown", onKeyDown, true);
    window.removeEventListener("scroll", onScroll, true);
    window.removeEventListener("resize", onResize);
    closeSubmenusFrom(0);
  };
}

// ============================================================================
// 3b. Collapsible Progressive-Disclosure Accordion Section
// ============================================================================

export interface CollapsibleSectionResult {
  readonly section: HTMLDivElement;
  readonly body: HTMLDivElement;
  readonly setOpen: (open: boolean) => void;
  readonly isOpen: () => boolean;
  readonly setSummaryBadge: (text: string | null) => void;
}

export function createCollapsibleSection(
  title: string,
  defaultOpen: boolean,
  summaryBadge?: string | null,
  opts?: {
    readonly stateKey?: string;
    readonly openStateMap?: Map<string, boolean>;
  }
): CollapsibleSectionResult {
  const initialOpen =
    opts?.stateKey && opts.openStateMap && opts.openStateMap.has(opts.stateKey)
      ? Boolean(opts.openStateMap.get(opts.stateKey))
      : defaultOpen;

  let open = initialOpen;
  const section = el("div", `accordion-section${open ? " open" : ""}`);

  const headBtn = el("button", "accordion-head");
  headBtn.type = "button";
  headBtn.setAttribute("aria-expanded", open ? "true" : "false");

  const headLeft = el("span", "accordion-head-left");
  const chevHost = el("span", "accordion-chev");
  const titleSpan = el("span", "accordion-title", title);
  headLeft.append(chevHost, titleSpan);

  const badgeEl = el("span", "tag accordion-summary-pill");

  const body = el("div", "accordion-body");

  const syncVisual = (): void => {
    section.classList.toggle("open", open);
    headBtn.setAttribute("aria-expanded", open ? "true" : "false");
    chevHost.replaceChildren(createUiIcon(open ? "chevron-down" : "chevron-right", 13));
    body.classList.toggle("view-hidden", !open);
  };

  const setSummaryBadge = (text: string | null): void => {
    if (text && text.trim().length > 0) {
      badgeEl.textContent = text;
      badgeEl.classList.remove("view-hidden");
    } else {
      badgeEl.textContent = "";
      badgeEl.classList.add("view-hidden");
    }
  };

  setSummaryBadge(summaryBadge ?? null);
  syncVisual();

  headBtn.addEventListener("click", () => {
    open = !open;
    if (opts?.stateKey && opts.openStateMap) {
      opts.openStateMap.set(opts.stateKey, open);
    }
    syncVisual();
  });

  headBtn.append(headLeft, badgeEl);
  section.append(headBtn, body);

  return {
    section,
    body,
    setOpen: (nextOpen: boolean) => {
      open = nextOpen;
      if (opts?.stateKey && opts.openStateMap) {
        opts.openStateMap.set(opts.stateKey, open);
      }
      syncVisual();
    },
    isOpen: () => open,
    setSummaryBadge,
  };
}

export function openAnchoredPopover(
  anchorEl: HTMLElement,
  contentEl: HTMLElement,
  opts?: { readonly align?: "left" | "right"; readonly widthPx?: number }
): void {
  closeActiveOverlay();

  const pop = el("div", "floating-popover studio-scroll-pane");
  if (opts?.widthPx) {
    pop.style.width = `${opts.widthPx}px`;
  }
  pop.appendChild(contentEl);
  pop.style.visibility = "hidden";
  document.body.appendChild(pop);

  const anchorRect = anchorEl.getBoundingClientRect();
  const popRect = pop.getBoundingClientRect();
  const pad = 8;

  let left =
    opts?.align === "right" ? anchorRect.right - popRect.width : anchorRect.left;
  left = Math.max(pad, Math.min(window.innerWidth - popRect.width - pad, left));

  let top = anchorRect.bottom + 6;
  if (top + popRect.height > window.innerHeight - pad) {
    top = Math.max(pad, anchorRect.top - popRect.height - 6);
  }

  pop.style.left = `${left}px`;
  pop.style.top = `${top}px`;
  pop.style.visibility = "visible";

  const onPointerDown = (evt: PointerEvent): void => {
    if (
      evt.target instanceof Node &&
      (pop.contains(evt.target) || anchorEl.contains(evt.target))
    ) {
      return;
    }
    closeActiveOverlay();
  };
  const onKeyDown = (evt: KeyboardEvent): void => {
    if (evt.key === "Escape") {
      evt.preventDefault();
      evt.stopPropagation();
      closeActiveOverlay();
    }
  };
  const onScroll = (evt: Event): void => {
    if (evt.target instanceof Node && pop.contains(evt.target)) {
      return;
    }
    closeActiveOverlay();
  };
  const onResize = (): void => closeActiveOverlay();

  window.addEventListener("pointerdown", onPointerDown, true);
  window.addEventListener("keydown", onKeyDown, true);
  window.addEventListener("scroll", onScroll, true);
  window.addEventListener("resize", onResize);

  activeOverlayDismiss = () => {
    window.removeEventListener("pointerdown", onPointerDown, true);
    window.removeEventListener("keydown", onKeyDown, true);
    window.removeEventListener("scroll", onScroll, true);
    window.removeEventListener("resize", onResize);
    pop.remove();
  };
}

// ============================================================================
// 4. 50-Step Undo / Redo History Stack
// ============================================================================

export class UndoStack<T> {
  private readonly maxDepth: number;
  private past: string[] = [];
  private future: string[] = [];
  private present: string;
  private lastPushAt = 0;

  constructor(initial: T, maxDepth = 50) {
    this.maxDepth = maxDepth;
    this.present = JSON.stringify(initial);
  }

  reset(initial: T): void {
    this.past = [];
    this.future = [];
    this.present = JSON.stringify(initial);
    this.lastPushAt = 0;
  }

  record(state: T, coalesce = false): void {
    const serialized = JSON.stringify(state);
    if (serialized === this.present) {
      return;
    }
    const now = Date.now();
    if (coalesce && this.past.length > 0 && now - this.lastPushAt < 500) {
      // Coalesce rapid keystrokes into the same undo step
      this.present = serialized;
      this.future = [];
      this.lastPushAt = now;
      return;
    }
    this.past.push(this.present);
    if (this.past.length > this.maxDepth) {
      this.past.shift();
    }
    this.present = serialized;
    this.future = [];
    this.lastPushAt = coalesce ? now : 0;
  }

  canUndo(): boolean {
    return this.past.length > 0;
  }

  canRedo(): boolean {
    return this.future.length > 0;
  }

  undo(): T | null {
    const prev = this.past.pop();
    if (prev === undefined) {
      return null;
    }
    this.future.push(this.present);
    this.present = prev;
    this.lastPushAt = 0;
    return JSON.parse(prev) as T;
  }

  redo(): T | null {
    const next = this.future.pop();
    if (next === undefined) {
      return null;
    }
    this.past.push(this.present);
    this.present = next;
    this.lastPushAt = 0;
    return JSON.parse(next) as T;
  }
}

// ============================================================================
// 5. Curated Dark-Theme Color Swatches, Recent Colors & WCAG Contrast Check
// ============================================================================

export const CURATED_COLOR_SWATCHES: ReadonlyArray<readonly [number, string]> = [
  [0x0009_0c10, "Obsidian"],
  [0x000f_172a, "Slate 900"],
  [0x001e_293b, "Slate 800"],
  [0x0033_4155, "Slate 700"],
  [0x0094_a3b8, "Slate 400"],
  [0x00f8_fafc, "Snow"],
  [0x0025_63eb, "Cobalt"],
  [0x0038_bdf8, "Sky"],
  [0x000f_766e, "Teal"],
  [0x0016_a34a, "Emerald"],
  [0x00d9_7706, "Amber"],
  [0x00dc_2626, "Crimson"],
  [0x007c_3aed, "Violet"],
  [0x00db_2777, "Rose"],
];

const recentColors: number[] = [];

export function recordRecentColor(rgb: number): void {
  const safe = Math.max(0, Math.min(MAX_RGB_COLOR, Math.round(rgb)));
  const existing = recentColors.indexOf(safe);
  if (existing !== -1) {
    recentColors.splice(existing, 1);
  }
  recentColors.unshift(safe);
  if (recentColors.length > 8) {
    recentColors.pop();
  }
}

export function getRecentColors(): readonly number[] {
  return recentColors;
}

function rgbToHexStr(rgb: number): string {
  const safe = Math.max(0, Math.min(MAX_RGB_COLOR, Math.round(rgb)));
  return `#${safe.toString(16).padStart(6, "0").toUpperCase()}`;
}

function hexStrToRgb(hex: string): number | null {
  const cleaned = hex.trim().replace(/^#/, "");
  if (!/^[0-9a-fA-F]{6}$/.test(cleaned)) {
    return null;
  }
  return Number.parseInt(cleaned, 16);
}

function relativeLuminance(rgb: number): number {
  const r = ((rgb >> 16) & 0xff) / 255;
  const g = ((rgb >> 8) & 0xff) / 255;
  const b = (rgb & 0xff) / 255;
  const toLinear = (c: number): number =>
    c <= 0.03928 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
  return 0.2126 * toLinear(r) + 0.7152 * toLinear(g) + 0.0722 * toLinear(b);
}

export function contrastRatioRgb(fgRgb: number, bgRgb: number): number {
  const l1 = relativeLuminance(fgRgb);
  const l2 = relativeLuminance(bgRgb);
  const lighter = Math.max(l1, l2);
  const darker = Math.min(l1, l2);
  return (lighter + 0.05) / (darker + 0.05);
}

export function createContrastBadge(fgRgb: number, bgRgb: number): HTMLSpanElement {
  const ratio = contrastRatioRgb(fgRgb, bgRgb);
  const rounded = ratio.toFixed(1);
  const cls = ratio >= 4.5 ? "tag ok" : ratio >= 3.0 ? "tag warn" : "tag danger";
  const label = ratio >= 4.5 ? `${rounded}:1 AA` : ratio >= 3.0 ? `${rounded}:1 Lg` : `${rounded}:1 Low`;
  const badge = el("span", `${cls} contrast-badge`, label);
  badge.title = `WCAG 2.1 text contrast ratio between FG (${rgbToHexStr(fgRgb)}) and BG (${rgbToHexStr(bgRgb)})`;
  return badge;
}

export interface ColorFieldWithSwatchesOptions {
  readonly label: string;
  readonly value: number | null | undefined;
  readonly fallback: number;
  readonly optional?: boolean;
  readonly onChange: (rgb: number | null) => void;
}

export function buildColorFieldWithSwatches(opts: ColorFieldWithSwatchesOptions): HTMLElement {
  const field = el("div", "field");
  const head = el("div", "studio-color-head");
  head.appendChild(el("label", undefined, opts.label));

  const headRight = el("div", "color-head-actions");
  const swatchBtn = el("button", "btn btn-ghost btn-xxs", "Swatches");
  swatchBtn.type = "button";
  swatchBtn.title = "Pick from curated hardware swatches or recent colors";
  headRight.appendChild(swatchBtn);

  let clearBtn: HTMLButtonElement | null = null;
  if (opts.optional) {
    clearBtn = el("button", "btn btn-ghost btn-xxs", "Auto");
    clearBtn.type = "button";
    clearBtn.title = "Clear explicit color (inherit default)";
    clearBtn.disabled = opts.value == null;
    headRight.appendChild(clearBtn);
  }
  head.appendChild(headRight);
  field.appendChild(head);

  const row = el("div", "color-input-row");
  const hexStr = rgbToHexStr(opts.value ?? opts.fallback);

  const picker = el("input", "color-picker-native");
  picker.type = "color";
  picker.value = hexStr;

  const hexInput = el("input", "color-hex-input");
  hexInput.type = "text";
  hexInput.maxLength = 7;
  hexInput.value = opts.value != null ? hexStr : opts.optional ? "" : hexStr;
  hexInput.placeholder = opts.optional ? "inherit" : "#1E293B";
  hexInput.spellcheck = false;

  const applyRgb = (rgb: number): void => {
    const h = rgbToHexStr(rgb);
    picker.value = h;
    hexInput.value = h;
    if (clearBtn) clearBtn.disabled = false;
    recordRecentColor(rgb);
    opts.onChange(rgb);
  };

  picker.addEventListener("input", () => {
    const rgb = hexStrToRgb(picker.value);
    if (rgb !== null) {
      applyRgb(rgb);
    }
  });

  hexInput.addEventListener("input", () => {
    const raw = hexInput.value.trim();
    if (opts.optional && raw === "") {
      if (clearBtn) clearBtn.disabled = true;
      opts.onChange(null);
      return;
    }
    const rgb = hexStrToRgb(raw);
    if (rgb !== null) {
      picker.value = rgbToHexStr(rgb);
      if (clearBtn) clearBtn.disabled = false;
      recordRecentColor(rgb);
      opts.onChange(rgb);
    }
  });

  if (clearBtn) {
    clearBtn.addEventListener("click", () => {
      hexInput.value = "";
      picker.value = rgbToHexStr(opts.fallback);
      clearBtn.disabled = true;
      opts.onChange(null);
    });
  }

  swatchBtn.addEventListener("click", (evt) => {
    evt.stopPropagation();
    const popContent = el("div", "swatch-popover");
    popContent.appendChild(el("div", "swatch-pop-title", "Curated Hardware Palette"));
    const grid = el("div", "swatch-grid");
    for (const [rgb, name] of CURATED_COLOR_SWATCHES) {
      const sw = el("button", "swatch-cell");
      sw.type = "button";
      sw.style.backgroundColor = rgbToHexStr(rgb);
      sw.title = `${name} (${rgbToHexStr(rgb)})`;
      sw.addEventListener("click", () => {
        applyRgb(rgb);
        closeActiveOverlay();
      });
      grid.appendChild(sw);
    }
    popContent.appendChild(grid);

    const recents = getRecentColors();
    if (recents.length > 0) {
      popContent.appendChild(el("div", "swatch-pop-title", "Recent"));
      const recGrid = el("div", "swatch-grid");
      for (const rgb of recents) {
        const sw = el("button", "swatch-cell");
        sw.type = "button";
        sw.style.backgroundColor = rgbToHexStr(rgb);
        sw.title = rgbToHexStr(rgb);
        sw.addEventListener("click", () => {
          applyRgb(rgb);
          closeActiveOverlay();
        });
        recGrid.appendChild(sw);
      }
      popContent.appendChild(recGrid);
    }

    openAnchoredPopover(swatchBtn, popContent, { align: "right", widthPx: 232 });
  });

  row.append(picker, hexInput);
  field.appendChild(row);
  return field;
}

export interface InlineColorSwatchesOptions {
  readonly label: string;
  readonly value: number | null | undefined;
  readonly fallback: number;
  readonly optional?: boolean;
  readonly swatches?: ReadonlyArray<readonly [number, string]>;
  readonly onChange: (rgb: number | null) => void;
}

const COMPACT_BG_SWATCHES: ReadonlyArray<readonly [number, string]> = [
  [0x000f_172a, "Slate"],
  [0x001e_293b, "Charcoal"],
  [0x0025_63eb, "Cobalt"],
  [0x000f_766e, "Teal"],
  [0x0016_a34a, "Emerald"],
  [0x00d9_7706, "Amber"],
  [0x00dc_2626, "Crimson"],
  [0x007c_3aed, "Violet"],
];

/**
 * Compact zero-jargon inline swatch row + native picker for the open Basics/Element section.
 * Raw hex inputs stay tucked away in the collapsed Advanced Style section.
 */
export function buildInlineColorSwatches(opts: InlineColorSwatchesOptions): HTMLElement {
  const field = el("div", "field");
  const head = el("div", "studio-color-head");
  head.appendChild(el("label", undefined, opts.label));

  let clearBtn: HTMLButtonElement | null = null;
  if (opts.optional) {
    clearBtn = el("button", "btn btn-ghost btn-xxs", "Auto");
    clearBtn.type = "button";
    clearBtn.title = "Use automatic default color";
    clearBtn.disabled = opts.value == null;
    head.appendChild(clearBtn);
  }
  field.appendChild(head);

  const bar = el("div", "inline-swatch-bar");
  const curRgb = opts.value ?? opts.fallback;
  const swatchButtons: Array<{ readonly btn: HTMLButtonElement; readonly rgb: number }> = [];

  const picker = el("input", "inline-swatch-picker");
  picker.type = "color";
  picker.title = `Custom ${opts.label.toLowerCase()}`;
  picker.value = rgbToHexStr(curRgb);

  const syncSelected = (nextRgb: number | null): void => {
    const eff = nextRgb ?? opts.fallback;
    picker.value = rgbToHexStr(eff);
    if (clearBtn) clearBtn.disabled = nextRgb == null;
    for (const s of swatchButtons) {
      s.btn.classList.toggle("active", nextRgb !== null && s.rgb === nextRgb);
    }
  };

  const palette = opts.swatches ?? COMPACT_BG_SWATCHES;
  for (const [rgb, name] of palette) {
    const sw = el("button", `inline-swatch-dot${opts.value === rgb ? " active" : ""}`);
    sw.type = "button";
    sw.style.backgroundColor = rgbToHexStr(rgb);
    sw.title = name;
    sw.setAttribute("aria-label", `${opts.label}: ${name}`);
    sw.addEventListener("click", () => {
      recordRecentColor(rgb);
      syncSelected(rgb);
      opts.onChange(rgb);
    });
    swatchButtons.push({ btn: sw, rgb });
    bar.appendChild(sw);
  }

  picker.addEventListener("input", () => {
    const rgb = hexStrToRgb(picker.value);
    if (rgb !== null) {
      recordRecentColor(rgb);
      syncSelected(rgb);
      opts.onChange(rgb);
    }
  });

  if (clearBtn) {
    clearBtn.addEventListener("click", () => {
      syncSelected(null);
      opts.onChange(null);
    });
  }

  bar.appendChild(picker);
  field.appendChild(bar);
  return field;
}

// ============================================================================
// 6. 1-Click Scene Theme Presets
// ============================================================================

export interface SceneThemePreset {
  readonly id: string;
  readonly name: string;
  readonly cardBg: number;
  readonly buttonBg: number;
  readonly accentBg: number;
  readonly dangerBg: number;
  readonly warnBg: number;
  readonly fg: number;
  readonly mutedFg: number;
  readonly accentFg: number;
  readonly borderRgb: number;
  readonly radiusPx: number;
}

export const SCENE_THEMES: readonly SceneThemePreset[] = [
  {
    id: "slate_dark",
    name: "Slate Dark",
    cardBg: 0x000f_172a,
    buttonBg: 0x001e_293b,
    accentBg: 0x0025_63eb,
    dangerBg: 0x0099_1b1b,
    warnBg: 0x00b4_5309,
    fg: 0x00f8_fafc,
    mutedFg: 0x0094_a3b8,
    accentFg: 0x0038_bdf8,
    borderRgb: 0x0033_4155,
    radiusPx: 10,
  },
  {
    id: "nord",
    name: "Nord",
    cardBg: 0x002e_3440,
    buttonBg: 0x003b_4252,
    accentBg: 0x005e_81ac,
    dangerBg: 0x00bf_616a,
    warnBg: 0x00d0_8770,
    fg: 0x00ec_eff4,
    mutedFg: 0x00d8_dee9,
    accentFg: 0x0088_c0d0,
    borderRgb: 0x004c_566a,
    radiusPx: 10,
  },
  {
    id: "catppuccin",
    name: "Catppuccin",
    cardBg: 0x001e_1e2e,
    buttonBg: 0x0031_3244,
    accentBg: 0x0089_b4fa,
    dangerBg: 0x00f3_8ba8,
    warnBg: 0x00fa_b387,
    fg: 0x00cd_d6f4,
    mutedFg: 0x00a6_adc8,
    accentFg: 0x0094_e2d5,
    borderRgb: 0x0045_475a,
    radiusPx: 12,
  },
  {
    id: "graphite_amber",
    name: "Graphite Amber",
    cardBg: 0x0014_1416,
    buttonBg: 0x0022_2327,
    accentBg: 0x00d9_7706,
    dangerBg: 0x00b9_1c1c,
    warnBg: 0x00b4_5309,
    fg: 0x00f5_f5f4,
    mutedFg: 0x00a8_a29e,
    accentFg: 0x00fb_bf24,
    borderRgb: 0x003f_3f46,
    radiusPx: 8,
  },
  {
    id: "crisp_light",
    name: "Crisp Light",
    cardBg: 0x00f1_f5f9,
    buttonBg: 0x00ff_ffff,
    accentBg: 0x0025_63eb,
    dangerBg: 0x00dc_2626,
    warnBg: 0x00d9_7706,
    fg: 0x000f_172a,
    mutedFg: 0x0047_5569,
    accentFg: 0x0002_84c7,
    borderRgb: 0x00cb_d5e1,
    radiusPx: 10,
  },
];

export function applySceneThemePreset(scene: SceneDocument, theme: SceneThemePreset): void {
  scene.theme = theme.id;
  const accentTextRgb =
    contrastRatioRgb(0x00ff_ffff, theme.accentBg) >= 4.5 ? 0x00ff_ffff : 0x000f_172a;

  const isLightTheme = theme.id === "crisp_light";

  for (const tab of scene.tabs) {
    for (const w of tab.widgets) {
      w.radius_px = theme.radiusPx;
      w.border_px = 1;
      w.border_rgb = theme.borderRgb;

      if (w.kind === "button") {
        const idLower = w.id.toLowerCase();
        if (idLower.includes("stop") || idLower.includes("del")) {
          w.bg_rgb = theme.dangerBg;
          w.fg_rgb = isLightTheme ? 0x00ff_ffff : theme.fg;
        } else if (idLower.includes("mute")) {
          w.bg_rgb = theme.warnBg;
          w.fg_rgb = isLightTheme ? 0x00ff_ffff : theme.fg;
        } else if (idLower.includes("play") || idLower.includes("primary")) {
          w.bg_rgb = theme.accentBg;
          w.fg_rgb = accentTextRgb;
        } else {
          w.bg_rgb = theme.buttonBg;
          w.fg_rgb = theme.fg;
        }
      } else if (w.kind === "slider" || w.kind === "gauge") {
        w.bg_rgb = theme.cardBg;
        w.fg_rgb = theme.accentFg;
      } else {
        w.bg_rgb = theme.cardBg;
        w.fg_rgb = theme.fg;
      }

      if (w.kind === "composite" && w.nodes) {
        w.nodes.forEach((n: CompositeNode, idx: number) => {
          if (idx === 0) return;
          if (n.kind === "button") {
            const nid = (n.id ?? "").toLowerCase();
            if (nid.includes("play")) {
              n.bg_rgb = theme.accentBg;
              n.fg_rgb = accentTextRgb;
            } else if (nid.includes("mute")) {
              n.bg_rgb = theme.warnBg;
              n.fg_rgb = isLightTheme ? 0x00ff_ffff : theme.fg;
            } else {
              n.bg_rgb = theme.buttonBg;
              n.fg_rgb = theme.fg;
            }
            n.radius_px = Math.max(4, theme.radiusPx - 2);
          } else if (n.kind === "slider" || n.kind === "bar") {
            n.bg_rgb = theme.buttonBg;
            n.fg_rgb = theme.accentFg;
          } else if (n.kind === "label") {
            n.fg_rgb = (n.font_size ?? 16) <= 14 ? theme.mutedFg : theme.fg;
          } else if (n.kind === "image") {
            n.bg_rgb = theme.buttonBg;
          }
        });
      }
    }
  }
}

// ============================================================================
// 7. Live Data Binding Catalog & Live State Value Resolver
// ============================================================================

export interface BindingCatalogEntry {
  readonly key: string;
  readonly group: "Media" | "Audio" | "System" | "Clock" | "Host & Deck" | "Rex Agents";
  readonly label: string;
  readonly sample: string;
  readonly sampleNumeric?: number;
  readonly sampleBool?: boolean;
}

export const BINDING_CATALOG: readonly BindingCatalogEntry[] = [
  { key: "media.card", group: "Media", label: "Now Playing · Full Card", sample: "Now Playing" },
  { key: "media.title", group: "Media", label: "Now Playing · Song Title", sample: "Midnight City" },
  { key: "media.artist", group: "Media", label: "Now Playing · Artist", sample: "M83" },
  { key: "media.album", group: "Media", label: "Now Playing · Album", sample: "Hurry Up, We're Dreaming" },
  { key: "media.art", group: "Media", label: "Now Playing · Album Cover", sample: "ART" },
  { key: "media.progress", group: "Media", label: "Now Playing · Progress Bar", sample: "42%", sampleNumeric: 420 },
  { key: "media.time_elapsed", group: "Media", label: "Now Playing · Elapsed Time", sample: "1:42" },
  { key: "media.time_total", group: "Media", label: "Now Playing · Song Length", sample: "4:03" },
  { key: "media.is_playing", group: "Media", label: "Now Playing · Playing Status", sample: "Playing", sampleBool: true },
  { key: "audio.volume_pct", group: "Audio", label: "Audio · Volume Percentage", sample: "68%" },
  { key: "audio.volume_level", group: "Audio", label: "Audio · Volume Level", sample: "680", sampleNumeric: 680 },
  { key: "audio.muted", group: "Audio", label: "Audio · Mute Status", sample: "Unmuted", sampleBool: false },
  { key: "sys.cpu_pct", group: "System", label: "System · CPU Percentage", sample: "24%" },
  { key: "sys.cpu_bar", group: "System", label: "System · CPU Usage Bar", sample: "240", sampleNumeric: 240 },
  { key: "sys.ram_pct", group: "System", label: "System · RAM Percentage", sample: "58%" },
  { key: "sys.ram_bar", group: "System", label: "System · RAM Usage Bar", sample: "580", sampleNumeric: 580 },
  { key: "sys.ram_used_gb", group: "System", label: "System · RAM Used (GB)", sample: "18.6 GB" },
  { key: "clock.time", group: "Clock", label: "Clock · Local Time", sample: "14:32" },
  { key: "clock.date", group: "Clock", label: "Clock · Today's Date", sample: "Thu, May 15" },
  { key: "host.active_target", group: "Host & Deck", label: "Host · Active Computer", sample: "workstation" },
  { key: "deck.battery_pct", group: "Host & Deck", label: "Deck · Battery Level", sample: "84%", sampleNumeric: 840 },
  { key: "deck.wifi_rssi", group: "Host & Deck", label: "Deck · Wi-Fi Signal", sample: "-56 dBm" },
  { key: "rex.waiting_count", group: "Rex Agents", label: "Rex · Waiting Count", sample: "2", sampleNumeric: 2 },
  { key: "rex.waiting_label", group: "Rex Agents", label: "Rex · Waiting Status", sample: "2 waiting" },
  { key: "rex.waiting_active", group: "Rex Agents", label: "Rex · Waiting Alert (Active)", sample: "Waiting", sampleBool: true },
  { key: "rex.summary", group: "Rex Agents", label: "Rex · Agent Summary", sample: "2 waiting · 3 working" },
];

export function describeBindingFriendly(bindKey: string | null | undefined): string {
  if (!bindKey || bindKey.trim().length === 0) return "";
  const key = bindKey.trim();
  const match = BINDING_CATALOG.find((c) => c.key === key);
  if (match) return match.label;
  if (key.startsWith("lua:")) return `Lua · ${key.slice(4)}`;
  return key;
}

export interface ResolvedBindingValue {
  readonly text?: string;
  readonly numeric?: number;
  readonly active?: boolean;
  readonly imgHash16?: string;
  readonly isLive: boolean;
}

export function resolveLiveBinding(
  bindKey: string | null | undefined,
  liveState: LiveStateSnapshot | null | undefined,
  useSampleFallback = false
): ResolvedBindingValue | null {
  if (!bindKey || bindKey.trim().length === 0) {
    return null;
  }
  const key = bindKey.trim();

  // 1. Check flat bindings map first if Hub provides it
  if (liveState?.bindings && Object.prototype.hasOwnProperty.call(liveState.bindings, key)) {
    const raw = liveState.bindings[key];
    if (typeof raw === "boolean") {
      return { active: raw, text: raw ? "ON" : "OFF", isLive: true };
    }
    if (typeof raw === "number") {
      return { numeric: raw, text: String(raw), isLive: true };
    }
    if (typeof raw === "string") {
      if (key === "media.art" && /^[0-9a-fA-F]{32}$/.test(raw)) {
        return { imgHash16: raw, text: raw.slice(0, 6), isLive: true };
      }
      return { text: raw, isLive: true };
    }
  }

  // 2. Check lua:<key> custom map
  if (key.startsWith("lua:")) {
    const luaKey = key.slice(4);
    const val = liveState?.lua?.[luaKey];
    if (val !== undefined && val !== null) {
      if (typeof val === "boolean") return { active: val, text: String(val), isLive: true };
      if (typeof val === "number") return { numeric: val, text: String(val), isLive: true };
      return { text: String(val), isLive: true };
    }
    return useSampleFallback ? { text: `lua:${luaKey}`, isLive: false } : null;
  }

  // 3. Structured LiveStateSnapshot fields (matching crates/cyd-hub/src/session.rs 1:1)
  const formatMs = (ms: number | null): string | null => {
    if (ms === null || !Number.isFinite(ms)) return null;
    const totalSecs = Math.max(0, Math.floor(ms / 1000));
    const mins = Math.floor(totalSecs / 60);
    const secs = totalSecs % 60;
    return `${mins}:${String(secs).padStart(2, "0")}`;
  };

  if (liveState) {
    switch (key) {
      case "media.title":
      case "media.card":
        if (liveState.media.title) return { text: liveState.media.title, isLive: true };
        break;
      case "media.artist":
        if (liveState.media.artist) return { text: liveState.media.artist, isLive: true };
        break;
      case "media.album":
        if (liveState.media.album) return { text: liveState.media.album, isLive: true };
        break;
      case "media.art":
        if (liveState.media.art_hash16_hex) {
          return {
            imgHash16: liveState.media.art_hash16_hex,
            text: liveState.media.art_hash16_hex.slice(0, 4),
            isLive: true,
          };
        }
        break;
      case "media.progress":
        return {
          numeric: liveState.media.progress_permille,
          text: `${Math.round(liveState.media.progress_permille / 10)}%`,
          isLive: true,
        };
      case "media.time_elapsed": {
        const formatted = formatMs(liveState.media.position_ms);
        if (formatted !== null) return { text: formatted, isLive: true };
        break;
      }
      case "media.time_total": {
        const formatted = formatMs(liveState.media.duration_ms);
        if (formatted !== null) return { text: formatted, isLive: true };
        break;
      }
      case "media.is_playing":
        return {
          active: liveState.media.is_playing,
          text: liveState.media.is_playing ? "Playing" : "Paused",
          isLive: true,
        };
      case "audio.volume_pct":
        if (typeof liveState.volume_pct === "number") {
          return { text: `${liveState.volume_pct}%`, numeric: liveState.volume_pct * 10, isLive: true };
        }
        break;
      case "audio.volume_level":
        if (typeof liveState.volume_pct === "number") {
          return {
            numeric: liveState.volume_pct * 10,
            text: `${liveState.volume_pct}%`,
            isLive: true,
          };
        }
        break;
      case "audio.muted":
        if (typeof liveState.muted === "boolean") {
          return {
            active: liveState.muted,
            text: liveState.muted ? "Muted" : "Unmuted",
            isLive: true,
          };
        }
        break;
      case "sys.cpu_pct":
        if (typeof liveState.cpu_pct === "number") {
          return {
            text: `${Math.round(liveState.cpu_pct)}%`,
            numeric: Math.round(liveState.cpu_pct * 10),
            isLive: true,
          };
        }
        break;
      case "sys.cpu_bar":
        if (typeof liveState.cpu_pct === "number") {
          return {
            numeric: Math.round(liveState.cpu_pct * 10),
            text: `${Math.round(liveState.cpu_pct)}%`,
            isLive: true,
          };
        }
        break;
      case "sys.ram_pct":
        if (typeof liveState.ram_pct === "number") {
          return { text: `${liveState.ram_pct}%`, numeric: liveState.ram_pct * 10, isLive: true };
        }
        break;
      case "sys.ram_bar":
        if (typeof liveState.ram_pct === "number") {
          return { numeric: liveState.ram_pct * 10, text: `${liveState.ram_pct}%`, isLive: true };
        }
        break;
      case "sys.ram_used_gb":
        if (typeof liveState.ram_used_gb === "number") {
          return { text: `${liveState.ram_used_gb.toFixed(1)} GB`, isLive: true };
        }
        break;
      case "clock.time":
        if (liveState.clock_time) return { text: liveState.clock_time, isLive: true };
        break;
      case "clock.date":
        if (liveState.clock_date) return { text: liveState.clock_date, isLive: true };
        break;
      case "host.active_target":
        if (liveState.active_target) return { text: liveState.active_target, isLive: true };
        break;
      case "rex.waiting_count":
        if (liveState.rex) {
          return {
            numeric: liveState.rex.blocked_count,
            text: String(liveState.rex.blocked_count),
            isLive: true,
          };
        }
        break;
      case "rex.waiting_label":
        if (liveState.rex) {
          return {
            text: liveState.rex.waiting_label,
            isLive: true,
          };
        }
        break;
      case "rex.waiting_active":
        if (liveState.rex) {
          const active = liveState.rex.blocked_count > 0;
          return {
            active,
            text: active ? liveState.rex.waiting_label || `${liveState.rex.blocked_count} waiting` : "Idle",
            isLive: true,
          };
        }
        break;
      case "rex.summary":
        if (liveState.rex) {
          return {
            text: liveState.rex.summary,
            isLive: true,
          };
        }
        break;
    }
  }

  // 4. Local clock live fallback even offline
  if (key === "clock.time") {
    const now = new Date();
    const hh = String(now.getHours()).padStart(2, "0");
    const mm = String(now.getMinutes()).padStart(2, "0");
    return { text: `${hh}:${mm}`, isLive: true };
  }
  if (key === "clock.date") {
    const now = new Date();
    const text = now.toLocaleDateString(undefined, { weekday: "short", month: "short", day: "numeric" });
    return { text, isLive: true };
  }

  if (useSampleFallback) {
    const cat = BINDING_CATALOG.find((c) => c.key === key);
    if (cat) {
      return {
        text: cat.sample,
        numeric: cat.sampleNumeric,
        active: cat.sampleBool,
        isLive: false,
      };
    }
  }
  return null;
}

export const BINDING_KEY_SET: ReadonlySet<string> = new Set(
  BINDING_CATALOG.map((entry) => entry.key)
);

const LUA_BIND_PATTERN = /^lua:[a-z0-9._:-]{1,64}$/;

/**
 * Validates a Live Data Binding key (`bind`) matching `cyd-hub`'s validation rules:
 * either a built-in catalog key or `lua:<key>` where `<key>` is 1..=64 `[a-z0-9._:-]`.
 */
export function isValidBindKey(bind: string): boolean {
  return BINDING_KEY_SET.has(bind) || LUA_BIND_PATTERN.test(bind);
}

export function buildBindingPicker(opts: {
  readonly value: string | null | undefined;
  readonly liveState: LiveStateSnapshot | null | undefined;
  readonly onChange: (nextBind: string | null) => void;
}): HTMLElement {
  const wrap = el("div", "field");
  const head = el("div", "studio-color-head");
  head.appendChild(el("label", undefined, "Live Data"));
  const curVal = opts.value ?? "";
  const resolved = curVal ? resolveLiveBinding(curVal, opts.liveState, false) : null;
  if (resolved) {
    const livePill = el(
      "span",
      "tag ok",
      resolved.text ? `Live: ${resolved.text.slice(0, 18)}` : "Live"
    );
    head.appendChild(livePill);
  }
  wrap.appendChild(head);

  const isLuaCustom = curVal.startsWith("lua:");
  const isKnown = BINDING_CATALOG.some((c) => c.key === curVal);

  const sel = el("select", "inspector-select");
  const noneOpt = el("option", undefined, "None (Static Text)");
  noneOpt.value = "";
  noneOpt.selected = curVal === "";
  sel.appendChild(noneOpt);

  const groups: ReadonlyArray<BindingCatalogEntry["group"]> = [
    "Media",
    "Audio",
    "System",
    "Clock",
    "Host & Deck",
    "Rex Agents",
  ];
  for (const grpName of groups) {
    const og = document.createElement("optgroup");
    og.label = grpName;
    for (const item of BINDING_CATALOG) {
      if (item.group !== grpName) continue;
      const liveVal = resolveLiveBinding(item.key, opts.liveState, false);
      const preview = liveVal?.text ? ` — "${liveVal.text.slice(0, 22)}"` : "";
      const opt = el("option", undefined, `${item.label}${preview}`);
      opt.value = item.key;
      opt.title = item.key;
      opt.selected = curVal === item.key;
      og.appendChild(opt);
    }
    sel.appendChild(og);
  }

  const luaOpt = el("option", undefined, "Custom Lua Variable (lua:…)");
  luaOpt.value = "__lua__";
  luaOpt.selected = isLuaCustom || (curVal !== "" && !isKnown);
  sel.appendChild(luaOpt);

  const luaInputRow = el("div", "lua-bind-row");
  luaInputRow.classList.toggle("view-hidden", !(isLuaCustom || (curVal !== "" && !isKnown)));
  const luaPrefix = el("span", "lua-bind-prefix mono-val", "lua:");
  const luaKeyInput = el("input");
  luaKeyInput.type = "text";
  luaKeyInput.maxLength = 64;
  luaKeyInput.placeholder = "my_state_key";
  luaKeyInput.spellcheck = false;
  luaKeyInput.value = isLuaCustom ? curVal.slice(4) : !isKnown ? curVal : "";
  luaKeyInput.addEventListener("input", () => {
    const clean = luaKeyInput.value.trim();
    opts.onChange(clean.length > 0 ? `lua:${clean}` : null);
  });
  luaInputRow.append(luaPrefix, luaKeyInput);

  sel.addEventListener("change", () => {
    const v = sel.value;
    if (v === "") {
      luaInputRow.classList.add("view-hidden");
      opts.onChange(null);
    } else if (v === "__lua__") {
      luaInputRow.classList.remove("view-hidden");
      const k = luaKeyInput.value.trim() || "custom";
      luaKeyInput.value = k;
      opts.onChange(`lua:${k}`);
      luaKeyInput.focus();
    } else {
      luaInputRow.classList.add("view-hidden");
      opts.onChange(v);
    }
  });

  wrap.append(sel, luaInputRow);
  return wrap;
}

// ============================================================================
// 8. Complete Shared Action Editor + Key-Capture Recorder (Deck Editor & Studio)
// ============================================================================

export type FullActionCategory =
  | "none"
  | "media"
  | "volume_slider"
  | "volume_step"
  | "volume_set"
  | "named_hotkey"
  | "hotkey"
  | "hold_key"
  | "type_text"
  | "launch_app"
  | "run_process"
  | "run_shell"
  | "telemetry"
  | "switch_target"
  | "cycle_target"
  | "switch_tab"
  | "focus_rex_waiting"
  | "release_all"
  | "custom";

export const MEDIA_CMD_OPTIONS: ReadonlyArray<readonly [MediaCmd, string]> = [
  ["play_pause", "Play / Pause"],
  ["play", "Play (Explicit)"],
  ["pause", "Pause (Explicit)"],
  ["stop", "Stop"],
  ["next", "Next Track"],
  ["previous", "Previous Track"],
  ["mute_toggle", "Mute Toggle"],
];

export const TELEMETRY_CMD_OPTIONS: ReadonlyArray<
  readonly ["get_stats" | "get_master_volume" | "get_idle_ms" | "get_foreground_app", string]
> = [
  ["get_stats", "Refresh Host CPU/RAM Stats"],
  ["get_master_volume", "Query Master Volume"],
  ["get_idle_ms", "Query User Idle Time"],
  ["get_foreground_app", "Query Foreground Window"],
];

export const MODIFIER_OPTIONS: ReadonlyArray<readonly [Modifier, string]> = [
  ["ctrl", "Ctrl"],
  ["shift", "Shift"],
  ["alt", "Alt"],
  ["meta", "Meta"],
  ["mod", "Mod (Ctrl/Cmd)"],
];

export const NAMED_HOTKEY_PRESETS: readonly string[] = [
  "edit.copy",
  "edit.paste",
  "edit.cut",
  "edit.undo",
  "edit.redo",
  "edit.save",
  "obs.toggle_mute",
  "obs.toggle_record",
];

export const FULL_PHYSICAL_KEY_OPTIONS: ReadonlyArray<readonly [NamedPhysicalKey, string]> = [
  ["f13", "F13"], ["f14", "F14"], ["f15", "F15"], ["f16", "F16"],
  ["f17", "F17"], ["f18", "F18"], ["f19", "F19"], ["f20", "F20"],
  ["f21", "F21"], ["f22", "F22"], ["f23", "F23"], ["f24", "F24"],
  ["f1", "F1"], ["f2", "F2"], ["f3", "F3"], ["f4", "F4"],
  ["f5", "F5"], ["f6", "F6"], ["f7", "F7"], ["f8", "F8"],
  ["f9", "F9"], ["f10", "F10"], ["f11", "F11"], ["f12", "F12"],
  ["key_a", "A"], ["key_b", "B"], ["key_c", "C"], ["key_d", "D"],
  ["key_e", "E"], ["key_f", "F"], ["key_g", "G"], ["key_h", "H"],
  ["key_i", "I"], ["key_j", "J"], ["key_k", "K"], ["key_l", "L"],
  ["key_m", "M"], ["key_n", "N"], ["key_o", "O"], ["key_p", "P"],
  ["key_q", "Q"], ["key_r", "R"], ["key_s", "S"], ["key_t", "T"],
  ["key_u", "U"], ["key_v", "V"], ["key_w", "W"], ["key_x", "X"],
  ["key_y", "Y"], ["key_z", "Z"],
  ["digit0", "0"], ["digit1", "1"], ["digit2", "2"], ["digit3", "3"],
  ["digit4", "4"], ["digit5", "5"], ["digit6", "6"], ["digit7", "7"],
  ["digit8", "8"], ["digit9", "9"],
  ["space", "Space"], ["enter", "Enter"], ["tab", "Tab"], ["escape", "Escape"],
  ["backspace", "Backspace"], ["delete", "Delete"], ["insert", "Insert"],
  ["home", "Home"], ["end", "End"], ["page_up", "Page Up"], ["page_down", "Page Down"],
  ["arrow_up", "Arrow Up"], ["arrow_down", "Arrow Down"],
  ["arrow_left", "Arrow Left"], ["arrow_right", "Arrow Right"],
  ["print_screen", "Print Screen"], ["scroll_lock", "Scroll Lock"], ["pause", "Pause"],
  ["minus", "Minus (-)"], ["equal", "Equal (=)"],
  ["bracket_left", "Bracket Left ([)"], ["bracket_right", "Bracket Right (])"],
  ["backslash", "Backslash (\\)"], ["semicolon", "Semicolon (;)"],
  ["quote", "Quote (')"], ["backquote", "Backquote (`)"],
  ["comma", "Comma (,)"], ["period", "Period (.)"], ["slash", "Slash (/)"],
  ["numpad0", "Numpad 0"], ["numpad1", "Numpad 1"], ["numpad2", "Numpad 2"],
  ["numpad3", "Numpad 3"], ["numpad4", "Numpad 4"], ["numpad5", "Numpad 5"],
  ["numpad6", "Numpad 6"], ["numpad7", "Numpad 7"], ["numpad8", "Numpad 8"],
  ["numpad9", "Numpad 9"], ["numpad_add", "Numpad +"], ["numpad_subtract", "Numpad -"],
  ["numpad_multiply", "Numpad *"], ["numpad_divide", "Numpad /"], ["numpad_enter", "Numpad Enter"],
  ["media_play_pause", "Media Play/Pause"], ["media_stop", "Media Stop"],
  ["media_next_track", "Media Next"], ["media_prev_track", "Media Prev"],
  ["audio_volume_mute", "Volume Mute"], ["audio_volume_down", "Volume Down"], ["audio_volume_up", "Volume Up"],
];

const BROWSER_CODE_TO_PHYSICAL: Readonly<Record<string, NamedPhysicalKey>> = {
  KeyA: "key_a", KeyB: "key_b", KeyC: "key_c", KeyD: "key_d", KeyE: "key_e",
  KeyF: "key_f", KeyG: "key_g", KeyH: "key_h", KeyI: "key_i", KeyJ: "key_j",
  KeyK: "key_k", KeyL: "key_l", KeyM: "key_m", KeyN: "key_n", KeyO: "key_o",
  KeyP: "key_p", KeyQ: "key_q", KeyR: "key_r", KeyS: "key_s", KeyT: "key_t",
  KeyU: "key_u", KeyV: "key_v", KeyW: "key_w", KeyX: "key_x", KeyY: "key_y", KeyZ: "key_z",
  Digit0: "digit0", Digit1: "digit1", Digit2: "digit2", Digit3: "digit3", Digit4: "digit4",
  Digit5: "digit5", Digit6: "digit6", Digit7: "digit7", Digit8: "digit8", Digit9: "digit9",
  F1: "f1", F2: "f2", F3: "f3", F4: "f4", F5: "f5", F6: "f6",
  F7: "f7", F8: "f8", F9: "f9", F10: "f10", F11: "f11", F12: "f12",
  F13: "f13", F14: "f14", F15: "f15", F16: "f16", F17: "f17", F18: "f18",
  F19: "f19", F20: "f20", F21: "f21", F22: "f22", F23: "f23", F24: "f24",
  Escape: "escape", Tab: "tab", CapsLock: "caps_lock", Space: "space",
  Enter: "enter", Backspace: "backspace", Insert: "insert", Delete: "delete",
  Home: "home", End: "end", PageUp: "page_up", PageDown: "page_down",
  ArrowUp: "arrow_up", ArrowDown: "arrow_down", ArrowLeft: "arrow_left", ArrowRight: "arrow_right",
  PrintScreen: "print_screen", ScrollLock: "scroll_lock", Pause: "pause",
  Minus: "minus", Equal: "equal", BracketLeft: "bracket_left", BracketRight: "bracket_right",
  Backslash: "backslash", Semicolon: "semicolon", Quote: "quote", Backquote: "backquote",
  Comma: "comma", Period: "period", Slash: "slash",
  Numpad0: "numpad0", Numpad1: "numpad1", Numpad2: "numpad2", Numpad3: "numpad3", Numpad4: "numpad4",
  Numpad5: "numpad5", Numpad6: "numpad6", Numpad7: "numpad7", Numpad8: "numpad8", Numpad9: "numpad9",
  NumpadDivide: "numpad_divide", NumpadMultiply: "numpad_multiply",
  NumpadSubtract: "numpad_subtract", NumpadAdd: "numpad_add",
  NumpadEnter: "numpad_enter", NumpadDecimal: "numpad_decimal",
};

const MODIFIER_CODES: ReadonlySet<string> = new Set([
  "ControlLeft", "ControlRight", "ShiftLeft", "ShiftRight",
  "AltLeft", "AltRight", "MetaLeft", "MetaRight",
]);

export function keyboardEventToNamedPhysicalKey(evt: KeyboardEvent): NamedPhysicalKey | null {
  if (MODIFIER_CODES.has(evt.code)) {
    return null;
  }
  return BROWSER_CODE_TO_PHYSICAL[evt.code] ?? null;
}

export function classifyFullAction(action: ButtonAction | undefined): FullActionCategory {
  if (!action) return "none";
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
    case "focus_rex_waiting":
      return "focus_rex_waiting";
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
        case "hotkey":
          return "hotkey";
        case "type_text":
          return "type_text";
        case "launch_app":
          return "launch_app";
        case "run_process":
          return "run_process";
        case "run_shell":
          return "run_shell";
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

export function actionCapabilityHint(action: ButtonAction | undefined): string {
  if (!action) return "No Hub action bound";
  switch (action.action) {
    case "volume_slider":
      return "Capability: volume_control";
    case "hold_key":
      return "Capability: arbitrary_keyboard (leased, stuck-key safe)";
    case "switch_target":
    case "cycle_target":
      return "Hub routing action (affects new interactions only)";
    case "switch_tab":
      return "Hub / deck navigation action";
    case "focus_rex_waiting":
      return "Focuses the next Rex agent waiting for input";
    case "agent":
      switch (action.type) {
        case "media":
          return "Capability: media_control";
        case "volume_step":
        case "volume_set":
          return "Capability: volume_control";
        case "named_hotkey":
          return "Capability: named_hotkeys (Agent allowlist)";
        case "hotkey":
        case "key_hold":
          return "Capability: arbitrary_keyboard";
        case "type_text":
          return "Capability: arbitrary_text";
        case "launch_app":
          return "Capability: approved_app_launch";
        case "run_process":
          return "Capability: arbitrary_process";
        case "run_shell":
          return "Capability: shell_execution (explicit Agent opt-in)";
        case "get_stats":
        case "get_master_volume":
        case "get_idle_ms":
          return "Capability: health_telemetry";
        case "get_foreground_app":
          return "Capability: window_metadata";
        case "release_all":
        case "key_release":
          return "Always permitted (stuck-key safety)";
      }
  }
}

function defaultActionForFullCategory(
  category: FullActionCategory,
  sceneTabs: readonly TabDef[],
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
      return { action: "agent", type: "volume_step", data: { target: "master", delta: 50 } };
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
    case "hotkey":
      return {
        action: "agent",
        type: "hotkey",
        data: {
          physical_or_logical: { physical: "key_c" },
          mods: ["ctrl"],
          press_or_tap: "tap",
        },
      };
    case "hold_key":
      return {
        action: "hold_key",
        keys: [{ physical: "f13" }],
        mods: ["shift"],
        ttl_ms: 15000,
      };
    case "type_text":
      return { action: "agent", type: "type_text", data: { text: "" } };
    case "launch_app":
      return { action: "agent", type: "launch_app", data: { id_or_name: "notepad" } };
    case "run_process":
      return { action: "agent", type: "run_process", data: { executable: "", args: [] } };
    case "run_shell":
      return { action: "agent", type: "run_shell", data: { command: "" } };
    case "telemetry":
      return { action: "agent", type: "get_stats" };
    case "switch_target":
      return { action: "switch_target", target_id: targets[0]?.target_id ?? "local" };
    case "cycle_target":
      return { action: "cycle_target" };
    case "switch_tab":
      return { action: "switch_tab", tab_id: sceneTabs[0]?.id ?? "main" };
    case "focus_rex_waiting":
      return { action: "focus_rex_waiting" };
    case "release_all":
      return { action: "agent", type: "release_all" };
    case "custom":
      return undefined;
  }
}

export interface SharedActionEditorOptions {
  readonly title?: string;
  readonly bare?: boolean;
  readonly keyBadgeText?: string;
  readonly currentAction: ButtonAction | undefined;
  readonly sceneTabs: readonly TabDef[];
  readonly targets: readonly TargetSummary[];
  readonly warnMissingAction?: string | null;
  readonly onSetAction: (next: ButtonAction | undefined, structural: boolean) => void;
}

export function buildSharedActionEditor(opts: SharedActionEditorOptions): HTMLElement {
  const { currentAction } = opts;
  const category = classifyFullAction(currentAction);

  const box = el("div", opts.bare ? "action-editor-bare" : "inspector-section");
  if (!opts.bare && opts.title) {
    const head = el("div", "inspector-section-head");
    head.appendChild(el("span", "inspector-section-title", opts.title));
    if (opts.keyBadgeText) {
      head.appendChild(el("span", "mono-val studio-act-key", opts.keyBadgeText));
    }
    box.appendChild(head);
  }

  if (opts.warnMissingAction) {
    const warn = el("div", "inline-warn-pill");
    warn.append(createUiIcon("alert-triangle", 13), el("span", undefined, opts.warnMissingAction));
    box.appendChild(warn);
  }

  const catField = el("div", "field");
  catField.appendChild(el("label", undefined, "When Pressed"));
  const catSel = el("select", "inspector-select");

  const catOptions: ReadonlyArray<readonly [FullActionCategory, string]> = [
    ["none", "None (Display Only)"],
    ["media", "Media Playback (Play / Pause / Next / Mute)"],
    ["volume_slider", "Volume Slider"],
    ["volume_step", "Volume Up / Down Step"],
    ["volume_set", "Set Specific Volume"],
    ["hotkey", "Keyboard Shortcut (Record Keys)"],
    ["named_hotkey", "Named Shortcut (Agent Preset)"],
    ["hold_key", "Hold Key (Push-to-Talk)"],
    ["type_text", "Type Text Snippet"],
    ["launch_app", "Launch App"],
    ["run_process", "Run Program (Path + Args)"],
    ["run_shell", "Run Shell Command"],
    ["telemetry", "Refresh Host Stats"],
    ["switch_target", "Switch Computer"],
    ["cycle_target", "Cycle Next Computer"],
    ["switch_tab", "Switch Deck Tab"],
    ["focus_rex_waiting", "Rex: Focus Waiting Agent"],
    ["release_all", "Release All Held Keys"],
  ];

  catOptions.forEach(([val, lbl]) => {
    const opt = el("option", undefined, lbl);
    opt.value = val;
    opt.selected = category === val;
    catSel.appendChild(opt);
  });

  if (category === "custom") {
    const customOpt = el("option", undefined, "Custom / Advanced Action (Preserved)");
    customOpt.value = "custom";
    customOpt.selected = true;
    catSel.appendChild(customOpt);
  }

  catSel.addEventListener("change", () => {
    const nextCat = catSel.value as FullActionCategory;
    if (nextCat === "custom") return;
    const nextAct = defaultActionForFullCategory(nextCat, opts.sceneTabs, opts.targets);
    opts.onSetAction(nextAct, true);
  });
  catField.appendChild(catSel);
  box.appendChild(catField);

  if (currentAction) {
    const details = el("div", "action-details");
    populateFullActionDetails(details, currentAction, opts.sceneTabs, opts.targets, opts.onSetAction);
    box.appendChild(details);
  }

  box.appendChild(el("p", "inspector-note", actionCapabilityHint(currentAction)));
  return box;
}

function buildKeyCaptureRecorder(
  currentKey: NamedPhysicalKey,
  currentMods: readonly Modifier[],
  onCaptured: (key: NamedPhysicalKey, mods: Modifier[]) => void
): HTMLElement {
  const row = el("div", "key-recorder-row");
  let recording = false;

  const formatCombo = (k: NamedPhysicalKey, mods: readonly Modifier[]): string => {
    const parts = mods.map((m) => m.toUpperCase());
    const match = FULL_PHYSICAL_KEY_OPTIONS.find(([pk]) => pk === k);
    parts.push(match ? match[1] : k);
    return parts.join(" + ");
  };

  const btn = el("button", "btn btn-sm key-recorder-btn");
  btn.type = "button";

  const syncLabel = (): void => {
    btn.replaceChildren();
    btn.append(
      createUiIcon("keyboard", 14),
      el(
        "span",
        undefined,
        recording
          ? "Press any key combo… (Esc to cancel)"
          : `Click & Press Key Combo (${formatCombo(currentKey, currentMods)})`
      )
    );
    btn.classList.toggle("recording", recording);
  };
  syncLabel();

  const stopRecording = (): void => {
    if (!recording) return;
    recording = false;
    if (activeKeyRecorderStop === stopRecording) {
      activeKeyRecorderStop = null;
    }
    window.removeEventListener("keydown", onKeyDown, true);
    window.removeEventListener("pointerdown", onOutsidePointerDown, true);
    window.removeEventListener("blur", stopRecording);
    if (btn.isConnected) {
      syncLabel();
    }
  };

  const onOutsidePointerDown = (evt: PointerEvent): void => {
    if (!recording) return;
    if (!btn.isConnected) {
      stopRecording();
      return;
    }
    if (evt.target instanceof Node && btn.contains(evt.target)) {
      return;
    }
    stopRecording();
  };

  const onKeyDown = (evt: KeyboardEvent): void => {
    if (!recording) return;
    if (!btn.isConnected) {
      stopRecording();
      return;
    }
    evt.preventDefault();
    evt.stopPropagation();
    evt.stopImmediatePropagation();

    if (evt.code === "Escape" && !evt.ctrlKey && !evt.shiftKey && !evt.altKey && !evt.metaKey) {
      stopRecording();
      return;
    }

    const mapped = keyboardEventToNamedPhysicalKey(evt);
    if (!mapped) {
      // Modifier key alone pressed — keep waiting for the primary key
      return;
    }

    const mods: Modifier[] = [];
    if (evt.ctrlKey) mods.push("ctrl");
    if (evt.shiftKey) mods.push("shift");
    if (evt.altKey) mods.push("alt");
    if (evt.metaKey) mods.push("meta");

    stopRecording();
    onCaptured(mapped, mods);
  };

  btn.addEventListener("click", () => {
    if (recording) {
      stopRecording();
      return;
    }
    stopActiveKeyRecorder();
    recording = true;
    activeKeyRecorderStop = stopRecording;
    syncLabel();
    window.addEventListener("keydown", onKeyDown, true);
    window.addEventListener("pointerdown", onOutsidePointerDown, true);
    window.addEventListener("blur", stopRecording);
  });

  row.appendChild(btn);
  return row;
}

function populateFullActionDetails(
  container: HTMLElement,
  action: ButtonAction,
  sceneTabs: readonly TabDef[],
  targets: readonly TargetSummary[],
  onSetAction: (next: ButtonAction | undefined, structural: boolean) => void
): void {
  const appendVolTarget = (
    target: VolumeTarget,
    onChange: (nextTarget: VolumeTarget, structural: boolean) => void
  ): void => {
    const kind = target === "master" ? "master" : "app";
    const appName = target === "master" ? "" : target.app;

    const f = el("div", "field");
    f.appendChild(el("label", undefined, "Audio Target"));
    const sel = el("select", "inspector-select");
    const mOpt = el("option", undefined, "System Master Volume");
    mOpt.value = "master";
    mOpt.selected = kind === "master";
    const aOpt = el("option", undefined, "Per-App Audio Session");
    aOpt.value = "app";
    aOpt.selected = kind === "app";
    sel.append(mOpt, aOpt);
    sel.addEventListener("change", () => {
      onChange(sel.value === "master" ? "master" : { app: appName || "Spotify" }, true);
    });
    f.appendChild(sel);
    container.appendChild(f);

    if (kind === "app") {
      const appF = el("div", "field");
      appF.appendChild(el("label", undefined, "Process / App Name"));
      const inp = el("input");
      inp.type = "text";
      inp.value = appName;
      inp.placeholder = "e.g. Spotify.exe or Discord";
      inp.spellcheck = false;
      inp.addEventListener("input", () => onChange({ app: inp.value }, false));
      appF.appendChild(inp);
      container.appendChild(appF);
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
      onSetAction({ action: "agent", type: "media", data: sel.value as MediaCmd }, false);
    });
    f.appendChild(sel);
    container.appendChild(f);
    return;
  }

  if (action.action === "volume_slider") {
    appendVolTarget(action.target, (t, s) => onSetAction({ action: "volume_slider", target: t }, s));
    return;
  }

  if (action.action === "agent" && action.type === "volume_step") {
    appendVolTarget(action.data.target, (t, s) =>
      onSetAction({ action: "agent", type: "volume_step", data: { target: t, delta: action.data.delta } }, s)
    );
    const df = el("div", "field");
    df.appendChild(el("label", undefined, "Step Delta (-1000..1000, 50 = 5%)"));
    const inp = el("input");
    inp.type = "number";
    inp.min = "-1000";
    inp.max = "1000";
    inp.step = "10";
    inp.value = String(action.data.delta);
    inp.addEventListener("input", () => {
      const parsed = Number.parseInt(inp.value, 10);
      if (Number.isInteger(parsed)) {
        action.data.delta = Math.max(-1000, Math.min(1000, parsed));
        onSetAction(action, false);
      }
    });
    df.appendChild(inp);
    container.appendChild(df);
    return;
  }

  if (action.action === "agent" && action.type === "volume_set") {
    appendVolTarget(action.data.target, (t, s) =>
      onSetAction(
        { action: "agent", type: "volume_set", data: { target: t, level_0_to_1000: action.data.level_0_to_1000 } },
        s
      )
    );
    const lf = el("div", "field");
    lf.appendChild(el("label", undefined, "Target Level (0..1000 per-mille)"));
    const inp = el("input");
    inp.type = "number";
    inp.min = "0";
    inp.max = "1000";
    inp.step = "10";
    inp.value = String(action.data.level_0_to_1000);
    inp.addEventListener("input", () => {
      const parsed = Number.parseInt(inp.value, 10);
      if (Number.isInteger(parsed)) {
        action.data.level_0_to_1000 = Math.max(0, Math.min(1000, parsed));
        onSetAction(action, false);
      }
    });
    lf.appendChild(inp);
    container.appendChild(lf);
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
      onSetAction(action, false);
    });
    f.appendChild(inp);

    const chips = el("div", "preset-chips");
    NAMED_HOTKEY_PRESETS.forEach((preset) => {
      const chip = el("button", "preset-chip", preset);
      chip.type = "button";
      chip.addEventListener("click", () => {
        action.data.id = preset;
        inp.value = preset;
        onSetAction(action, false);
      });
      chips.appendChild(chip);
    });
    container.append(f, chips);
    return;
  }

  if (action.action === "agent" && action.type === "hotkey") {
    const kc = action.data.physical_or_logical;
    const currentPhysical: NamedPhysicalKey =
      "physical" in kc && typeof kc.physical === "string" ? kc.physical : "key_c";
    const currentMods = action.data.mods ?? [];

    container.appendChild(
      buildKeyCaptureRecorder(currentPhysical, currentMods, (capturedKey, capturedMods) => {
        action.data.physical_or_logical = { physical: capturedKey };
        action.data.mods = capturedMods;
        onSetAction(action, true);
      })
    );

    const keyField = el("div", "field");
    keyField.appendChild(el("label", undefined, "Physical Key"));
    const keySel = el("select", "inspector-select");
    let matched = false;
    FULL_PHYSICAL_KEY_OPTIONS.forEach(([pk, lbl]) => {
      const opt = el("option", undefined, lbl);
      opt.value = pk;
      if (pk === currentPhysical) {
        opt.selected = true;
        matched = true;
      }
      keySel.appendChild(opt);
    });
    if (!matched) {
      const extra = el("option", undefined, currentPhysical);
      extra.value = currentPhysical;
      extra.selected = true;
      keySel.appendChild(extra);
    }
    keySel.addEventListener("change", () => {
      action.data.physical_or_logical = { physical: keySel.value as NamedPhysicalKey };
      onSetAction(action, true);
    });
    keyField.appendChild(keySel);

    const modsWrap = el("div", "field");
    modsWrap.appendChild(el("label", undefined, "Modifiers"));
    const modsRow = el("div", "mods-check-row");
    const activeMods = new Set<Modifier>(currentMods);
    MODIFIER_OPTIONS.forEach(([mod, lbl]) => {
      const modLabel = el("label", "mod-check");
      const cb = el("input");
      cb.type = "checkbox";
      cb.checked = activeMods.has(mod);
      cb.addEventListener("change", () => {
        if (cb.checked) activeMods.add(mod);
        else activeMods.delete(mod);
        action.data.mods = Array.from(activeMods);
        onSetAction(action, true);
      });
      modLabel.append(cb, document.createTextNode(lbl));
      modsRow.appendChild(modLabel);
    });
    modsWrap.appendChild(modsRow);

    const modeField = el("div", "field");
    modeField.appendChild(el("label", undefined, "Trigger Mode"));
    const modeSel = el("select", "inspector-select");
    const isTap = action.data.press_or_tap === "tap";
    const tapOpt = el("option", undefined, "Tap (Press + Release)");
    tapOpt.value = "tap";
    tapOpt.selected = isTap;
    const pressOpt = el("option", undefined, "Press (Leased Hold)");
    pressOpt.value = "press";
    pressOpt.selected = !isTap;
    modeSel.append(tapOpt, pressOpt);
    modeSel.addEventListener("change", () => {
      const nextMode: HotkeyMode =
        modeSel.value === "tap"
          ? "tap"
          : { press: { lease_id: "hk_lease", ttl_ms: 15000 } };
      action.data.press_or_tap = nextMode;
      onSetAction(action, false);
    });
    modeField.appendChild(modeSel);

    container.append(keyField, modsWrap, modeField);
    return;
  }

  if (action.action === "hold_key") {
    const firstKey = action.keys[0];
    const currentPhysical: NamedPhysicalKey =
      firstKey && "physical" in firstKey && typeof firstKey.physical === "string"
        ? firstKey.physical
        : "f13";
    const currentMods = action.mods ?? [];

    container.appendChild(
      buildKeyCaptureRecorder(currentPhysical, currentMods, (capturedKey, capturedMods) => {
        action.keys = [{ physical: capturedKey }];
        action.mods = capturedMods;
        onSetAction(action, true);
      })
    );

    const keyField = el("div", "field");
    keyField.appendChild(el("label", undefined, "Physical Scancode Key"));
    const keySel = el("select", "inspector-select");
    let matched = false;
    FULL_PHYSICAL_KEY_OPTIONS.forEach(([pk, lbl]) => {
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
      onSetAction(action, true);
    });
    keyField.appendChild(keySel);

    const modsWrap = el("div", "field");
    modsWrap.appendChild(el("label", undefined, "Modifiers"));
    const modsRow = el("div", "mods-check-row");
    const activeMods = new Set<Modifier>(currentMods);
    MODIFIER_OPTIONS.forEach(([mod, lbl]) => {
      const modLabel = el("label", "mod-check");
      const cb = el("input");
      cb.type = "checkbox";
      cb.checked = activeMods.has(mod);
      cb.addEventListener("change", () => {
        if (cb.checked) activeMods.add(mod);
        else activeMods.delete(mod);
        action.mods = Array.from(activeMods);
        onSetAction(action, true);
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
        onSetAction(action, false);
      }
    });
    ttlField.appendChild(ttlInp);

    container.append(keyField, modsWrap, ttlField);
    return;
  }

  if (action.action === "agent" && action.type === "type_text") {
    const f = el("div", "field");
    f.appendChild(el("label", undefined, "Text to Type"));
    const ta = document.createElement("textarea");
    ta.className = "inspector-textarea";
    ta.rows = 2;
    ta.value = action.data.text;
    ta.placeholder = "Enter text snippet to type on active target…";
    ta.addEventListener("input", () => {
      action.data.text = ta.value;
      onSetAction(action, false);
    });
    f.appendChild(ta);
    container.appendChild(f);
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
      onSetAction(action, false);
    });
    f.appendChild(inp);
    container.appendChild(f);
    return;
  }

  if (action.action === "agent" && action.type === "run_process") {
    const exeF = el("div", "field");
    exeF.appendChild(el("label", undefined, "Executable Path / Name"));
    const exeInp = el("input");
    exeInp.type = "text";
    exeInp.value = action.data.executable;
    exeInp.placeholder = "e.g. C:\\Program Files\\OBS\\obs64.exe";
    exeInp.spellcheck = false;
    exeInp.addEventListener("input", () => {
      action.data.executable = exeInp.value;
      onSetAction(action, false);
    });
    exeF.appendChild(exeInp);

    const argsF = el("div", "field");
    argsF.appendChild(el("label", undefined, "Arguments (one per line)"));
    const argsTa = document.createElement("textarea");
    argsTa.className = "inspector-textarea";
    argsTa.rows = 2;
    argsTa.spellcheck = false;
    argsTa.placeholder = "--minimize-to-tray";
    argsTa.value = (action.data.args ?? []).join("\n");
    argsTa.addEventListener("input", () => {
      const lines = argsTa.value
        .split(/\r?\n/)
        .map((l) => l.trim())
        .filter((l) => l.length > 0);
      action.data.args = lines;
      onSetAction(action, false);
    });
    argsF.appendChild(argsTa);

    container.append(exeF, argsF);
    return;
  }

  if (action.action === "agent" && action.type === "run_shell") {
    const f = el("div", "field");
    f.appendChild(el("label", undefined, "Shell Command"));
    const ta = document.createElement("textarea");
    ta.className = "inspector-textarea";
    ta.rows = 2;
    ta.spellcheck = false;
    ta.value = action.data.command;
    ta.placeholder = "e.g. pwsh -Command \"...\"";
    ta.addEventListener("input", () => {
      action.data.command = ta.value;
      onSetAction(action, false);
    });
    f.appendChild(ta);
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
      onSetAction({ action: "agent", type: nextCmd }, false);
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
      onSetAction(action, false);
    });
    f.appendChild(inp);
    if (targets.length > 0) {
      const chips = el("div", "preset-chips");
      targets.forEach((t) => {
        const chip = el("button", "preset-chip", t.target_id);
        chip.type = "button";
        chip.addEventListener("click", () => {
          action.target_id = t.target_id;
          inp.value = t.target_id;
          onSetAction(action, false);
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
    if (sceneTabs.length > 0) {
      const sel = el("select", "inspector-select");
      let matched = false;
      sceneTabs.forEach((t) => {
        const opt = el("option", undefined, `${t.title} (${t.id})`);
        opt.value = t.id;
        if (action.tab_id === t.id) {
          opt.selected = true;
          matched = true;
        }
        sel.appendChild(opt);
      });
      if (!matched && action.tab_id) {
        const extra = el("option", undefined, action.tab_id);
        extra.value = action.tab_id;
        extra.selected = true;
        sel.appendChild(extra);
      }
      sel.addEventListener("change", () => {
        action.tab_id = sel.value;
        onSetAction(action, false);
      });
      f.appendChild(sel);
    } else {
      const inp = el("input");
      inp.type = "text";
      inp.value = action.tab_id;
      inp.addEventListener("input", () => {
        action.tab_id = inp.value;
        onSetAction(action, false);
      });
      f.appendChild(inp);
    }
    container.appendChild(f);
    return;
  }

  if (
    action.action === "cycle_target" ||
    action.action === "focus_rex_waiting" ||
    (action.action === "agent" && action.type === "release_all")
  ) {
    return;
  }

  const pre = el("pre", "action-json-preview", JSON.stringify(action, null, 2));
  container.appendChild(pre);
}

// ============================================================================
// 9. Shared Custom Image Upload Control (64 / 96 / 128 / 192 / 256 px)
// ============================================================================

export const UPLOAD_DIM_OPTIONS: readonly number[] = [64, 96, 128, 192, 256];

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

export function inferAssetMime(file: File): string | null {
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

function formatByteSize(bytes: number): string {
  return bytes >= 1024 ? `${(bytes / 1024).toFixed(1)} KiB` : `${bytes} B`;
}

export function buildCustomAssetSection(opts: {
  readonly currentHash: string | null | undefined;
  readonly assets: readonly AssetMetadata[];
  readonly connected: boolean;
  readonly uploadBusy: boolean;
  readonly defaultDimPx?: number;
  readonly onSelectHash: (hash: string | null) => void;
  readonly onUploadAsset?: (req: UploadAssetRequest) => Promise<AssetMetadata>;
  readonly onError: (msg: string) => void;
}): HTMLElement {
  const box = el("div", "custom-asset-pane");
  const head = el("div", "inspector-section-head");
  head.appendChild(el("span", "active-state-title", "Custom LVGL Asset (img_hash16)"));
  if (opts.currentHash) {
    const clearBtn = el("button", "btn btn-ghost btn-xs", "Clear");
    clearBtn.type = "button";
    clearBtn.addEventListener("click", () => opts.onSelectHash(null));
    head.appendChild(clearBtn);
  }
  box.appendChild(head);

  if (opts.currentHash) {
    const activeMeta = opts.assets.find((a) => a.hash16 === opts.currentHash);
    const badgeText = activeMeta
      ? `${opts.currentHash.slice(0, 14)}… (${activeMeta.width}×${activeMeta.height} ${activeMeta.format}, ${formatByteSize(activeMeta.byte_len)})`
      : `${opts.currentHash.slice(0, 16)}…`;
    const pill = el("div", "asset-current-pill mono-val", badgeText);
    pill.title = `hash16: ${opts.currentHash}`;
    box.appendChild(pill);
  }

  const pickerField = el("div", "field");
  pickerField.appendChild(el("label", undefined, "Cached Hub Asset"));
  const assetSelect = el("select", "inspector-select");
  const noneOpt = el(
    "option",
    undefined,
    opts.assets.length > 0 ? "— Select uploaded asset —" : "— No assets cached on Hub —"
  );
  noneOpt.value = "";
  noneOpt.selected = !opts.currentHash;
  assetSelect.appendChild(noneOpt);

  opts.assets.forEach((asset) => {
    const opt = el(
      "option",
      undefined,
      `${asset.hash16.slice(0, 12)}… · ${asset.width}×${asset.height} ${asset.format} (${formatByteSize(asset.byte_len)})`
    );
    opt.value = asset.hash16;
    opt.selected = opts.currentHash === asset.hash16;
    assetSelect.appendChild(opt);
  });
  assetSelect.addEventListener("change", () => {
    opts.onSelectHash(assetSelect.value ? assetSelect.value : null);
  });
  pickerField.appendChild(assetSelect);
  box.appendChild(pickerField);

  if (opts.onUploadAsset) {
    const uploadFn = opts.onUploadAsset;
    const uploadRow = el("div", "asset-upload-row");

    const fmtSelect = el("select", "compact-select compact-select-xs");
    fmtSelect.setAttribute("aria-label", "LVGL pixel format");
    const fmtOpts: ReadonlyArray<readonly ["auto" | AssetFormat, string]> = [
      ["auto", "Auto"],
      ["rgb565a8", "RGB565A8"],
      ["rgb565", "RGB565"],
    ];
    fmtOpts.forEach(([val, lbl]) => {
      const opt = el("option", undefined, lbl);
      opt.value = val;
      fmtSelect.appendChild(opt);
    });

    const dimSelect = el("select", "compact-select compact-select-xs asset-dim-select");
    dimSelect.setAttribute("aria-label", "Target dimensions");
    const defDim = opts.defaultDimPx ?? 96;
    UPLOAD_DIM_OPTIONS.forEach((dim) => {
      const opt = el("option", undefined, `${dim}×${dim}`);
      opt.value = String(dim);
      opt.selected = dim === defDim;
      dimSelect.appendChild(opt);
    });

    const fileInput = el("input", "file-input-hidden");
    fileInput.type = "file";
    fileInput.accept = "image/png,image/jpeg,image/webp,image/svg+xml";
    fileInput.disabled = opts.uploadBusy || !opts.connected;

    const uploadBtn = el("button", "btn btn-sm");
    uploadBtn.type = "button";
    uploadBtn.disabled = opts.uploadBusy || !opts.connected;
    uploadBtn.append(
      createUiIcon("upload", 13),
      el("span", undefined, opts.uploadBusy ? "Transcoding…" : "Upload Image")
    );
    uploadBtn.title = opts.connected
      ? "Upload PNG/JPEG/WebP/SVG (max 1.4 MiB) -> POST /api/v1/assets"
      : "Connect to cyd-hub to upload images";
    uploadBtn.addEventListener("click", () => fileInput.click());

    fileInput.addEventListener("change", () => {
      const file = fileInput.files?.[0];
      fileInput.value = "";
      if (!file) return;
      if (file.size === 0) {
        opts.onError("Selected image file is empty.");
        return;
      }
      if (file.size > MAX_CLIENT_ASSET_BYTES) {
        opts.onError(
          `Image "${file.name}" is ${(file.size / (1024 * 1024)).toFixed(2)} MiB (max 1.40 MiB).`
        );
        return;
      }
      const inferredMime = inferAssetMime(file);
      if (!inferredMime) {
        opts.onError(`Unsupported file type for "${file.name}". Use PNG, JPEG, WebP, or SVG.`);
        return;
      }
      const targetDim = Number.parseInt(dimSelect.value, 10) || 96;
      const selectedFmt = fmtSelect.value;
      void (async () => {
        try {
          const buf = await file.arrayBuffer();
          const req: UploadAssetRequest = {
            data_base64: arrayBufferToBase64(buf),
            max_width: targetDim,
            max_height: targetDim,
            mime: inferredMime,
            ...(selectedFmt === "rgb565" || selectedFmt === "rgb565a8"
              ? { format: selectedFmt }
              : {}),
          };
          const meta = await uploadFn(req);
          opts.onSelectHash(meta.hash16);
        } catch {
          // Error surfaced by parent callback
        }
      })();
    });

    uploadRow.append(dimSelect, fmtSelect, uploadBtn, fileInput);
    box.append(uploadRow, el("div", "asset-upload-hint", "PNG, JPEG, WebP, or SVG · max 1.4 MiB"));
  }

  return box;
}
