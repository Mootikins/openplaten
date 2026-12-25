import { HubApiError, type HubApiClient } from "./api.ts";
import { createUiIcon } from "./ui.ts";
import {
  MAX_LABEL_LEN,
  MAX_RGB_COLOR,
  MAX_WIDGET_ID_LEN,
  type IconCatalogItem,
  type IconCatalogResponse,
  type IconSpec,
} from "./types.ts";

const SVG_NS = "http://www.w3.org/2000/svg";

const ALLOWED_SVG_TAGS: ReadonlySet<string> = new Set([
  "svg",
  "path",
  "circle",
  "rect",
  "line",
  "polyline",
  "polygon",
  "ellipse",
]);

const ALLOWED_ROOT_ATTRS: ReadonlySet<string> = new Set([
  "viewBox",
  "fill",
  "stroke-linecap",
  "stroke-linejoin",
]);

const ALLOWED_GEOM_ATTRS: ReadonlySet<string> = new Set([
  "d",
  "cx",
  "cy",
  "r",
  "rx",
  "ry",
  "x",
  "y",
  "x1",
  "y1",
  "x2",
  "y2",
  "width",
  "height",
  "points",
  "fill",
  "stroke",
  "stroke-width",
  "stroke-linecap",
  "stroke-linejoin",
  "opacity",
  "fill-opacity",
  "stroke-opacity",
  "fill-rule",
  "clip-rule",
]);

export const DEFAULT_ICON_SIZE_PX = 28;
export const MIN_ICON_SIZE_PX = 16;
export const MAX_ICON_SIZE_PX = 96;
export const DEFAULT_STROKE_WIDTH_X10 = 20;
export const MIN_STROKE_WIDTH_X10 = 10;
export const MAX_STROKE_WIDTH_X10 = 30;

export const ICON_SIZE_PRESETS: readonly number[] = [16, 20, 24, 28, 32, 40, 48, 64];

const PICKER_PAGE_SIZE = 60;
let iconReqCounter = 0;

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

function rgbToHex(rgb: number | null | undefined, fallback: number): string {
  const safe =
    typeof rgb === "number" && Number.isFinite(rgb)
      ? Math.max(0, Math.min(MAX_RGB_COLOR, Math.round(rgb)))
      : fallback;
  return `#${safe.toString(16).padStart(6, "0").toUpperCase()}`;
}

function hexToRgb(hex: string): number | null {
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

function isSafeAttrValue(name: string, value: string): boolean {
  const trimmed = value.trim();
  if (trimmed.length === 0 || trimmed.length > 8192) {
    return false;
  }
  const lower = trimmed.toLowerCase();
  if (lower.includes("url(") || lower.includes("javascript:") || lower.includes("expression(")) {
    return false;
  }
  if (name === "viewBox") {
    return /^-?\d+(?:\.\d+)?\s+-?\d+(?:\.\d+)?\s+\d+(?:\.\d+)?\s+\d+(?:\.\d+)?$/.test(trimmed);
  }
  if (name === "d") {
    return /^[MmZzLlHhVvCcSsQqTtAa0-9eE.,+\-\s]+$/.test(trimmed);
  }
  if (name === "points") {
    return /^[0-9eE.,+\-\s]+$/.test(trimmed);
  }
  if (
    name === "cx" ||
    name === "cy" ||
    name === "r" ||
    name === "rx" ||
    name === "ry" ||
    name === "x" ||
    name === "y" ||
    name === "x1" ||
    name === "y1" ||
    name === "x2" ||
    name === "y2" ||
    name === "width" ||
    name === "height" ||
    name === "stroke-width" ||
    name === "opacity" ||
    name === "fill-opacity" ||
    name === "stroke-opacity"
  ) {
    return /^-?\d+(?:\.\d+)?$/.test(trimmed);
  }
  if (name === "stroke-linecap") {
    return trimmed === "round" || trimmed === "butt" || trimmed === "square";
  }
  if (name === "stroke-linejoin") {
    return trimmed === "round" || trimmed === "miter" || trimmed === "bevel";
  }
  if (name === "fill-rule" || name === "clip-rule") {
    return trimmed === "nonzero" || trimmed === "evenodd";
  }
  if (name === "fill" || name === "stroke") {
    return (
      trimmed === "none" ||
      trimmed === "currentColor" ||
      /^#[0-9a-fA-F]{3,6}$/.test(trimmed)
    );
  }
  return false;
}

/**
 * Strictly parses an SVG string with `DOMParser("image/svg+xml")` and reconstructs ONLY
 * allowlisted geometric elements and attributes via `createElementNS`. Never uses `innerHTML`.
 */
export function parseSanitizedLucideSvg(svgText: string): SVGSVGElement | null {
  const parser = new DOMParser();
  const doc = parser.parseFromString(svgText, "image/svg+xml");
  if (doc.querySelector("parsererror")) {
    return null;
  }
  const srcRoot = doc.documentElement;
  if (!srcRoot || srcRoot.localName.toLowerCase() !== "svg") {
    return null;
  }

  const outRoot = document.createElementNS(SVG_NS, "svg") as SVGSVGElement;
  outRoot.setAttribute("xmlns", SVG_NS);
  outRoot.setAttribute("viewBox", "0 0 24 24");
  outRoot.setAttribute("fill", "none");
  outRoot.setAttribute("stroke", "currentColor");
  outRoot.setAttribute("stroke-width", "2");
  outRoot.setAttribute("stroke-linecap", "round");
  outRoot.setAttribute("stroke-linejoin", "round");
  outRoot.setAttribute("aria-hidden", "true");
  outRoot.setAttribute("focusable", "false");

  for (const attr of Array.from(srcRoot.attributes)) {
    const attrName = attr.name;
    if (ALLOWED_ROOT_ATTRS.has(attrName) && isSafeAttrValue(attrName, attr.value)) {
      outRoot.setAttribute(attrName, attr.value.trim());
    }
  }

  const appendSafeChildren = (srcParent: Element, dstParent: SVGElement): void => {
    for (const child of Array.from(srcParent.children)) {
      const tag = child.localName.toLowerCase();
      if (tag === "svg" || !ALLOWED_SVG_TAGS.has(tag)) {
        continue;
      }
      const geomEl = document.createElementNS(SVG_NS, tag);
      for (const attr of Array.from(child.attributes)) {
        const attrName = attr.name;
        if (!ALLOWED_GEOM_ATTRS.has(attrName)) {
          continue;
        }
        // Normalize stroke on children so dynamic color re-tinting on root <svg> works cleanly
        if (attrName === "stroke" && attr.value.trim() !== "none") {
          continue;
        }
        if (attrName === "stroke-width") {
          continue;
        }
        if (isSafeAttrValue(attrName, attr.value)) {
          geomEl.setAttribute(attrName, attr.value.trim());
        }
      }
      dstParent.appendChild(geomEl);
    }
  };

  appendSafeChildren(srcRoot, outRoot);
  return outRoot.childElementCount > 0 ? outRoot : null;
}

export function normalizeIconSpec(spec: IconSpec | null | undefined): IconSpec | undefined {
  if (!spec || typeof spec.name !== "string") {
    return undefined;
  }
  const name = spec.name.trim();
  if (name.length === 0) {
    return undefined;
  }
  const out: IconSpec = { name };
  if (
    typeof spec.color_rgb === "number" &&
    Number.isInteger(spec.color_rgb) &&
    spec.color_rgb >= 0 &&
    spec.color_rgb <= MAX_RGB_COLOR
  ) {
    out.color_rgb = spec.color_rgb;
  }
  if (typeof spec.size_px === "number" && Number.isInteger(spec.size_px)) {
    out.size_px = Math.max(MIN_ICON_SIZE_PX, Math.min(MAX_ICON_SIZE_PX, spec.size_px));
  }
  if (typeof spec.stroke_width_x10 === "number" && Number.isInteger(spec.stroke_width_x10)) {
    out.stroke_width_x10 = Math.max(
      MIN_STROKE_WIDTH_X10,
      Math.min(MAX_STROKE_WIDTH_X10, spec.stroke_width_x10)
    );
  }
  return out;
}

export function cloneIconSpec(spec: IconSpec): IconSpec {
  return {
    name: spec.name,
    ...(typeof spec.color_rgb === "number" ? { color_rgb: spec.color_rgb } : {}),
    ...(typeof spec.size_px === "number" ? { size_px: spec.size_px } : {}),
    ...(typeof spec.stroke_width_x10 === "number"
      ? { stroke_width_x10: spec.stroke_width_x10 }
      : {}),
  };
}

export function validateIconSpecClient(spec: IconSpec | undefined, label: string): string[] {
  if (!spec) {
    return [];
  }
  const errors: string[] = [];
  if (!spec.name || spec.name.length > MAX_WIDGET_ID_LEN || !/^[a-z0-9-]+$/.test(spec.name)) {
    errors.push(
      `${label} name "${spec.name}" must be 1..=${MAX_WIDGET_ID_LEN} lowercase kebab-case ASCII characters.`
    );
  }
  if (
    spec.color_rgb !== undefined &&
    (!Number.isInteger(spec.color_rgb) || spec.color_rgb < 0 || spec.color_rgb > MAX_RGB_COLOR)
  ) {
    errors.push(`${label} color_rgb out of 24-bit RGB range.`);
  }
  if (
    spec.size_px !== undefined &&
    (!Number.isInteger(spec.size_px) ||
      spec.size_px < MIN_ICON_SIZE_PX ||
      spec.size_px > MAX_ICON_SIZE_PX)
  ) {
    errors.push(`${label} size_px must be in ${MIN_ICON_SIZE_PX}..=${MAX_ICON_SIZE_PX}.`);
  }
  if (
    spec.stroke_width_x10 !== undefined &&
    (!Number.isInteger(spec.stroke_width_x10) ||
      spec.stroke_width_x10 < MIN_STROKE_WIDTH_X10 ||
      spec.stroke_width_x10 > MAX_STROKE_WIDTH_X10)
  ) {
    errors.push(
      `${label} stroke_width_x10 must be in ${MIN_STROKE_WIDTH_X10}..=${MAX_STROKE_WIDTH_X10}.`
    );
  }
  return errors;
}

export interface MountIconOptions {
  readonly scale?: number;
  readonly fallbackColorHex?: string;
  readonly minPx?: number;
  readonly maxPx?: number;
  readonly fixedPx?: number;
}

/**
 * In-memory cached Lucide catalog + sanitized SVG DOM cache backed by Hub's authenticated `/api/v1/icons`.
 */
export class IconService {
  private readonly api: HubApiClient;
  private catalog: IconCatalogResponse | null = null;
  private catalogPromise: Promise<IconCatalogResponse | null> | null = null;
  private catalogError: string | null = null;
  private readonly svgCache = new Map<string, SVGSVGElement>();
  private readonly svgInFlight = new Map<string, Promise<SVGSVGElement | null>>();
  private readonly failedIcons = new Set<string>();

  constructor(api: HubApiClient) {
    this.api = api;
  }

  reset(): void {
    this.catalog = null;
    this.catalogPromise = null;
    this.catalogError = null;
    this.svgCache.clear();
    this.svgInFlight.clear();
    this.failedIcons.clear();
  }

  clearFailedIcons(): void {
    this.failedIcons.clear();
  }

  getCatalogSync(): IconCatalogResponse | null {
    return this.catalog;
  }

  getCatalogError(): string | null {
    return this.catalogError;
  }

  async ensureCatalog(force = false): Promise<IconCatalogResponse | null> {
    if (!this.api.hasToken()) {
      this.catalogError = "Connect to cyd-hub to load Lucide icons.";
      return null;
    }
    if (!force && this.catalog) {
      return this.catalog;
    }
    if (!force && this.catalogPromise) {
      return this.catalogPromise;
    }
    this.catalogError = null;
    const req = this.api
      .listIcons({ limit: 2500, offset: 0 })
      .then((resp) => {
        this.catalog = resp;
        this.catalogError = null;
        this.failedIcons.clear();
        return resp;
      })
      .catch((err: unknown) => {
        this.catalogError = err instanceof Error ? err.message : String(err);
        return null;
      })
      .finally(() => {
        if (this.catalogPromise === req) {
          this.catalogPromise = null;
        }
      });

    this.catalogPromise = req;
    return req;
  }

  /**
   * Instant (<1ms) client-side search across cached icon names, tags, and categories.
   */
  searchCached(query: string, category: string): readonly IconCatalogItem[] {
    if (!this.catalog) {
      return [];
    }
    const q = query.trim().toLowerCase();
    const cat = category.trim().toLowerCase();
    const items = this.catalog.items;

    if (!q && !cat) {
      return items;
    }

    const terms = q.length > 0 ? q.split(/\s+/).filter(Boolean) : [];
    const exactMatches: IconCatalogItem[] = [];
    const prefixMatches: IconCatalogItem[] = [];
    const nameContains: IconCatalogItem[] = [];
    const tagMatches: IconCatalogItem[] = [];

    for (let i = 0; i < items.length; i++) {
      const item = items[i];
      if (!item) {
        continue;
      }
      if (cat && !item.categories.some((c) => c.toLowerCase() === cat)) {
        continue;
      }
      if (terms.length === 0) {
        exactMatches.push(item);
        continue;
      }

      const lowerName = item.name.toLowerCase();
      let allMatched = true;
      let matchedInNameOnly = true;

      for (const term of terms) {
        if (lowerName.includes(term)) {
          continue;
        }
        matchedInNameOnly = false;
        const inTags = item.tags.some((t) => t.toLowerCase().includes(term));
        const inCats = item.categories.some((c) => c.toLowerCase().includes(term));
        if (!inTags && !inCats) {
          allMatched = false;
          break;
        }
      }

      if (!allMatched) {
        continue;
      }

      if (lowerName === q) {
        exactMatches.push(item);
      } else if (lowerName.startsWith(q)) {
        prefixMatches.push(item);
      } else if (matchedInNameOnly) {
        nameContains.push(item);
      } else {
        tagMatches.push(item);
      }
    }

    return [...exactMatches, ...prefixMatches, ...nameContains, ...tagMatches];
  }

  getCachedSvgTemplate(name: string): SVGSVGElement | null {
    return this.svgCache.get(name) ?? null;
  }

  async getSvgTemplate(name: string): Promise<SVGSVGElement | null> {
    const clean = name.trim();
    if (!clean) {
      return null;
    }
    const cached = this.svgCache.get(clean);
    if (cached) {
      return cached;
    }
    if (this.failedIcons.has(clean) || !this.api.hasToken()) {
      return null;
    }
    const existing = this.svgInFlight.get(clean);
    if (existing) {
      return existing;
    }

    const req = this.api
      .getIconSvg(clean)
      .then((svgText) => {
        const sanitized = parseSanitizedLucideSvg(svgText);
        if (sanitized) {
          this.svgCache.set(clean, sanitized);
          return sanitized;
        }
        return null;
      })
      .catch((err: unknown) => {
        if (err instanceof HubApiError && err.status === 404) {
          this.failedIcons.add(clean);
        }
        return null;
      })
      .finally(() => {
        this.svgInFlight.delete(clean);
      });

    this.svgInFlight.set(clean, req);
    return req;
  }

  createStyledSvgFromTemplate(
    template: SVGSVGElement,
    spec: IconSpec,
    opts?: MountIconOptions
  ): SVGSVGElement {
    const clone = template.cloneNode(true) as SVGSVGElement;
    const rawSize = spec.size_px ?? DEFAULT_ICON_SIZE_PX;
    const scale = opts?.scale ?? 1;
    const minPx = opts?.minPx ?? 12;
    const maxPx = opts?.maxPx ?? 96;
    const computedPx =
      opts?.fixedPx !== undefined
        ? opts.fixedPx
        : Math.max(minPx, Math.min(maxPx, Math.round(rawSize * scale)));

    const strokeW = ((spec.stroke_width_x10 ?? DEFAULT_STROKE_WIDTH_X10) / 10).toFixed(1);
    const colorHex =
      typeof spec.color_rgb === "number"
        ? rgbToHex(spec.color_rgb, 0x00f8_fafc)
        : opts?.fallbackColorHex ?? "currentColor";

    clone.setAttribute("width", String(computedPx));
    clone.setAttribute("height", String(computedPx));
    clone.setAttribute("stroke", colorHex);
    clone.setAttribute("stroke-width", strokeW);
    clone.style.width = `${computedPx}px`;
    clone.style.height = `${computedPx}px`;
    clone.style.color = colorHex;
    clone.style.flexShrink = "0";
    clone.style.display = "block";
    return clone;
  }

  /**
   * Renders a sanitized Lucide SVG inside `host`, synchronously from cache if available
   * or asynchronously with staleness protection.
   */
  mountIcon(host: HTMLElement, spec: IconSpec, opts?: MountIconOptions): void {
    const cleanName = spec.name.trim();
    if (!cleanName) {
      host.replaceChildren();
      return;
    }

    const reqId = String(++iconReqCounter);
    host.setAttribute("data-icon-req", reqId);

    const cached = this.svgCache.get(cleanName);
    if (cached) {
      host.replaceChildren(this.createStyledSvgFromTemplate(cached, spec, opts));
      return;
    }

    // Lightweight inline placeholder while fetching
    const ph = el("span", "lucide-icon-placeholder", cleanName.slice(0, 2).toUpperCase());
    ph.title = cleanName;
    host.replaceChildren(ph);

    void this.getSvgTemplate(cleanName).then((tpl) => {
      if (!host.isConnected || host.getAttribute("data-icon-req") !== reqId) {
        return;
      }
      if (tpl) {
        host.replaceChildren(this.createStyledSvgFromTemplate(tpl, spec, opts));
      }
    });
  }
}

// --- Searchable Lucide Icon Picker Modal ---

export interface IconPickerModalOptions {
  readonly title: string;
  readonly initialSpec?: IconSpec;
  readonly fallbackColorRgb: number;
  readonly iconService: IconService;
  readonly onApply: (spec: IconSpec | undefined) => void;
}

let activeModalClose: (() => void) | null = null;

export function openLucideIconPickerModal(opts: IconPickerModalOptions): void {
  if (activeModalClose) {
    activeModalClose();
  }

  let draftSpec: IconSpec = opts.initialSpec
    ? cloneIconSpec(opts.initialSpec)
    : {
        name: "",
        size_px: DEFAULT_ICON_SIZE_PX,
        stroke_width_x10: DEFAULT_STROKE_WIDTH_X10,
      };
  let searchQuery = "";
  let selectedCategory = "";
  let currentPage = 0;

  const backdrop = el("div", "icon-modal-backdrop");
  backdrop.setAttribute("role", "dialog");
  backdrop.setAttribute("aria-modal", "true");
  backdrop.setAttribute("aria-label", opts.title);

  const modal = el("div", "icon-modal");

  const closeModal = (): void => {
    document.removeEventListener("keydown", handleKeyDown);
    if (activeModalClose === closeModal) {
      activeModalClose = null;
    }
    backdrop.remove();
  };
  activeModalClose = closeModal;

  const handleKeyDown = (evt: KeyboardEvent): void => {
    if (evt.key === "Escape") {
      evt.preventDefault();
      closeModal();
    }
  };
  document.addEventListener("keydown", handleKeyDown);

  backdrop.addEventListener("click", (evt) => {
    if (evt.target === backdrop) {
      closeModal();
    }
  });

  // Header
  const header = el("div", "icon-modal-header");
  const titleWrap = el("div", "icon-modal-title-wrap");
  const countBadge = el("span", "tag usb", "Loading…");
  titleWrap.append(el("h3", "icon-modal-title", opts.title), countBadge);

  const headerBtns = el("div", "icon-modal-header-btns");
  const clearBtn = el("button", "btn btn-sm btn-danger", "Clear Icon");
  clearBtn.type = "button";
  clearBtn.addEventListener("click", () => {
    opts.onApply(undefined);
    closeModal();
  });

  const applyBtn = el("button", "btn btn-sm btn-primary", "Apply Icon");
  applyBtn.type = "button";
  applyBtn.disabled = !draftSpec.name;
  applyBtn.addEventListener("click", () => {
    opts.onApply(normalizeIconSpec(draftSpec));
    closeModal();
  });

  const closeBtn = el("button", "btn btn-sm btn-ghost", "Close");
  closeBtn.type = "button";
  closeBtn.addEventListener("click", closeModal);

  headerBtns.append(clearBtn, applyBtn, closeBtn);
  header.append(titleWrap, headerBtns);

  // Live Preview & Style Controls Bar
  const styleBar = el("div", "icon-modal-style-bar");

  const previewBox = el("div", "icon-modal-preview-box");
  const previewSvgHost = el("div", "icon-modal-preview-svg");
  const previewNameEl = el("div", "icon-modal-preview-name mono-val", draftSpec.name || "Select an icon");
  previewBox.append(previewSvgHost, previewNameEl);

  const styleControls = el("div", "icon-modal-style-controls");

  // Color swatch + hex + inherit button
  const colorGroup = el("div", "icon-style-group");
  colorGroup.appendChild(el("span", "inline-field-label", "Color"));
  const colorRow = el("div", "color-input-row");
  const colorPicker = el("input", "color-picker-native icon-color-picker");
  colorPicker.type = "color";
  colorPicker.value = rgbToHex(draftSpec.color_rgb, opts.fallbackColorRgb);

  const colorHexInput = el("input", "color-hex-input icon-hex-input");
  colorHexInput.type = "text";
  colorHexInput.maxLength = 7;
  colorHexInput.value =
    draftSpec.color_rgb !== undefined ? rgbToHex(draftSpec.color_rgb, opts.fallbackColorRgb) : "";
  colorHexInput.placeholder = "inherit";
  colorHexInput.spellcheck = false;

  const colorResetBtn = el("button", "btn btn-ghost btn-xxs", "Auto");
  colorResetBtn.type = "button";
  colorResetBtn.title = "Inherit foreground color";
  colorResetBtn.disabled = draftSpec.color_rgb === undefined;

  colorRow.append(colorPicker, colorHexInput, colorResetBtn);
  colorGroup.appendChild(colorRow);

  // Size stepper (16..=96) + quick presets
  const sizeGroup = el("div", "icon-style-group");
  sizeGroup.appendChild(el("span", "inline-field-label", "Size (px)"));
  const sizeStepper = el("div", "num-stepper");
  const sizeMinus = el("button", "stepper-btn", "−");
  sizeMinus.type = "button";
  const sizeInput = el("input", "stepper-input");
  sizeInput.type = "number";
  sizeInput.min = String(MIN_ICON_SIZE_PX);
  sizeInput.max = String(MAX_ICON_SIZE_PX);
  sizeInput.step = "2";
  sizeInput.value = String(draftSpec.size_px ?? DEFAULT_ICON_SIZE_PX);
  const sizePlus = el("button", "stepper-btn", "+");
  sizePlus.type = "button";
  sizeStepper.append(sizeMinus, sizeInput, sizePlus);

  const sizePresetsRow = el("div", "icon-presets-row");
  const sizePresetBtns: HTMLButtonElement[] = [];
  ICON_SIZE_PRESETS.forEach((sz) => {
    const chip = el("button", "preset-chip", String(sz));
    chip.type = "button";
    chip.setAttribute("data-size-preset", String(sz));
    chip.addEventListener("click", () => {
      draftSpec.size_px = sz;
      sizeInput.value = String(sz);
      syncStylePreview();
    });
    sizePresetBtns.push(chip);
    sizePresetsRow.appendChild(chip);
  });
  sizeGroup.append(sizeStepper, sizePresetsRow);

  // Stroke Width (1.0..=3.0)
  const strokeGroup = el("div", "icon-style-group");
  strokeGroup.appendChild(el("span", "inline-field-label", "Stroke (1.0–3.0)"));
  const strokeStepper = el("div", "num-stepper");
  const strokeMinus = el("button", "stepper-btn", "−");
  strokeMinus.type = "button";
  const strokeInput = el("input", "stepper-input");
  strokeInput.type = "number";
  strokeInput.min = "1.0";
  strokeInput.max = "3.0";
  strokeInput.step = "0.1";
  strokeInput.value = ((draftSpec.stroke_width_x10 ?? DEFAULT_STROKE_WIDTH_X10) / 10).toFixed(1);
  const strokePlus = el("button", "stepper-btn", "+");
  strokePlus.type = "button";
  strokeStepper.append(strokeMinus, strokeInput, strokePlus);
  strokeGroup.appendChild(strokeStepper);

  const syncStylePreview = (): void => {
    const curSize = draftSpec.size_px ?? DEFAULT_ICON_SIZE_PX;
    sizePresetBtns.forEach((btn) => {
      const sz = Number.parseInt(btn.getAttribute("data-size-preset") ?? "0", 10);
      btn.classList.toggle("active", sz === curSize);
    });
    colorResetBtn.disabled = draftSpec.color_rgb === undefined;
    applyBtn.disabled = !draftSpec.name;
    previewNameEl.textContent = draftSpec.name || "Select an icon";
    if (draftSpec.name) {
      opts.iconService.mountIcon(previewSvgHost, draftSpec, {
        fallbackColorHex: rgbToHex(opts.fallbackColorRgb, 0x00f8_fafc),
        maxPx: 52,
      });
    } else {
      previewSvgHost.replaceChildren(el("span", "lucide-icon-placeholder", "—"));
    }
  };

  colorPicker.addEventListener("input", () => {
    const rgb = hexToRgb(colorPicker.value);
    if (rgb !== null) {
      draftSpec.color_rgb = rgb;
      colorHexInput.value = rgbToHex(rgb, opts.fallbackColorRgb);
      syncStylePreview();
    }
  });
  colorHexInput.addEventListener("input", () => {
    const raw = colorHexInput.value.trim();
    if (raw === "") {
      delete draftSpec.color_rgb;
      syncStylePreview();
      return;
    }
    const rgb = hexToRgb(raw);
    if (rgb !== null) {
      draftSpec.color_rgb = rgb;
      colorPicker.value = rgbToHex(rgb, opts.fallbackColorRgb);
      syncStylePreview();
    }
  });
  colorResetBtn.addEventListener("click", () => {
    delete draftSpec.color_rgb;
    colorHexInput.value = "";
    colorPicker.value = rgbToHex(opts.fallbackColorRgb, 0x00f8_fafc);
    syncStylePreview();
  });

  const setSizePx = (next: number): void => {
    const clamped = Math.max(MIN_ICON_SIZE_PX, Math.min(MAX_ICON_SIZE_PX, Math.round(next)));
    draftSpec.size_px = clamped;
    sizeInput.value = String(clamped);
    syncStylePreview();
  };
  sizeMinus.addEventListener("click", () => setSizePx((draftSpec.size_px ?? DEFAULT_ICON_SIZE_PX) - 2));
  sizePlus.addEventListener("click", () => setSizePx((draftSpec.size_px ?? DEFAULT_ICON_SIZE_PX) + 2));
  sizeInput.addEventListener("input", () => {
    const parsed = Number.parseInt(sizeInput.value, 10);
    if (Number.isInteger(parsed) && parsed >= MIN_ICON_SIZE_PX && parsed <= MAX_ICON_SIZE_PX) {
      draftSpec.size_px = parsed;
      syncStylePreview();
    }
  });

  const setStrokeX10 = (next: number): void => {
    const clamped = Math.max(
      MIN_STROKE_WIDTH_X10,
      Math.min(MAX_STROKE_WIDTH_X10, Math.round(next))
    );
    draftSpec.stroke_width_x10 = clamped;
    strokeInput.value = (clamped / 10).toFixed(1);
    syncStylePreview();
  };
  strokeMinus.addEventListener("click", () =>
    setStrokeX10((draftSpec.stroke_width_x10 ?? DEFAULT_STROKE_WIDTH_X10) - 2)
  );
  strokePlus.addEventListener("click", () =>
    setStrokeX10((draftSpec.stroke_width_x10 ?? DEFAULT_STROKE_WIDTH_X10) + 2)
  );
  strokeInput.addEventListener("input", () => {
    const parsed = Number.parseFloat(strokeInput.value);
    if (Number.isFinite(parsed) && parsed >= 1.0 && parsed <= 3.0) {
      draftSpec.stroke_width_x10 = Math.round(parsed * 10);
      syncStylePreview();
    }
  });

  styleControls.append(colorGroup, sizeGroup, strokeGroup);
  styleBar.append(previewBox, styleControls);

  // Search + Category Filter Chips
  const filterBar = el("div", "icon-modal-filter-bar");
  const searchInput = el("input", "icon-search-input");
  searchInput.type = "text";
  searchInput.placeholder = "Search Lucide icons by name, tag, or category (e.g. play, volume, mic, cpu)…";
  searchInput.spellcheck = false;
  searchInput.autocomplete = "off";

  const categoriesRow = el("div", "icon-categories-row studio-scroll-pane");
  filterBar.append(searchInput, categoriesRow);

  // Grid + Pagination
  const gridWrap = el("div", "icon-grid-wrap studio-scroll-pane");
  const grid = el("div", "icon-picker-grid");
  gridWrap.appendChild(grid);

  const footer = el("div", "icon-modal-footer");
  const pageInfo = el("span", "mono-label icon-page-info", "");
  const pageControls = el("div", "icon-page-controls");
  const prevBtn = el("button", "btn btn-xs btn-ghost");
  prevBtn.type = "button";
  prevBtn.append(createUiIcon("chevron-left", 13), el("span", undefined, "Prev"));
  const nextBtn = el("button", "btn btn-xs btn-ghost");
  nextBtn.type = "button";
  nextBtn.append(el("span", undefined, "Next"), createUiIcon("chevron-right", 13));
  pageControls.append(prevBtn, nextBtn);
  footer.append(pageInfo, pageControls);

  modal.append(header, styleBar, filterBar, gridWrap, footer);
  backdrop.appendChild(modal);
  document.body.appendChild(backdrop);

  const renderCategories = (categories: readonly string[]): void => {
    categoriesRow.replaceChildren();
    const allChip = el("button", `icon-cat-chip${selectedCategory === "" ? " active" : ""}`, "All");
    allChip.type = "button";
    allChip.addEventListener("click", () => {
      selectedCategory = "";
      currentPage = 0;
      renderCategories(categories);
      renderGrid();
    });
    categoriesRow.appendChild(allChip);

    categories.forEach((cat) => {
      const chip = el(
        "button",
        `icon-cat-chip${selectedCategory === cat ? " active" : ""}`,
        cat
      );
      chip.type = "button";
      chip.addEventListener("click", () => {
        selectedCategory = selectedCategory === cat ? "" : cat;
        currentPage = 0;
        renderCategories(categories);
        renderGrid();
      });
      categoriesRow.appendChild(chip);
    });
  };

  const renderGrid = (): void => {
    grid.replaceChildren();
    const catalog = opts.iconService.getCatalogSync();
    if (!catalog) {
      const err = opts.iconService.getCatalogError();
      const empty = el(
        "div",
        "icon-grid-empty",
        err ? `Could not load Lucide catalog: ${err}` : "Loading Lucide icon catalog…"
      );
      grid.appendChild(empty);
      pageInfo.textContent = "";
      prevBtn.disabled = true;
      nextBtn.disabled = true;
      return;
    }

    const filtered = opts.iconService.searchCached(searchQuery, selectedCategory);
    const totalPages = Math.max(1, Math.ceil(filtered.length / PICKER_PAGE_SIZE));
    currentPage = Math.max(0, Math.min(totalPages - 1, currentPage));

    const start = currentPage * PICKER_PAGE_SIZE;
    const end = Math.min(filtered.length, start + PICKER_PAGE_SIZE);
    const slice = filtered.slice(start, end);

    countBadge.textContent = `${filtered.length} / ${catalog.total} icons (v${catalog.version})`;
    pageInfo.textContent =
      filtered.length > 0
        ? `Showing ${start + 1}–${end} of ${filtered.length} · Page ${currentPage + 1}/${totalPages}`
        : "No icons match filter";
    prevBtn.disabled = currentPage <= 0;
    nextBtn.disabled = currentPage >= totalPages - 1;

    if (slice.length === 0) {
      grid.appendChild(el("div", "icon-grid-empty", "No matching Lucide icons found."));
      return;
    }

    const tileSpecColor =
      draftSpec.color_rgb !== undefined
        ? rgbToHex(draftSpec.color_rgb, opts.fallbackColorRgb)
        : rgbToHex(opts.fallbackColorRgb, 0x00f8_fafc);

    slice.forEach((item) => {
      const isSelected = draftSpec.name === item.name;
      const tile = el("button", `icon-tile${isSelected ? " selected" : ""}`);
      tile.type = "button";
      tile.title =
        item.tags.length > 0 ? `${item.name} (${item.tags.slice(0, 6).join(", ")})` : item.name;

      const svgHost = el("div", "icon-tile-svg");
      opts.iconService.mountIcon(
        svgHost,
        {
          name: item.name,
          stroke_width_x10: draftSpec.stroke_width_x10 ?? DEFAULT_STROKE_WIDTH_X10,
        },
        { fixedPx: 24, fallbackColorHex: tileSpecColor }
      );

      const lbl = el("span", "icon-tile-name", item.name);
      tile.append(svgHost, lbl);

      tile.addEventListener("click", () => {
        draftSpec.name = item.name;
        grid.querySelectorAll(".icon-tile.selected").forEach((n) => n.classList.remove("selected"));
        tile.classList.add("selected");
        syncStylePreview();
      });

      tile.addEventListener("dblclick", () => {
        draftSpec.name = item.name;
        opts.onApply(normalizeIconSpec(draftSpec));
        closeModal();
      });

      grid.appendChild(tile);
    });
  };

  prevBtn.addEventListener("click", () => {
    if (currentPage > 0) {
      currentPage--;
      renderGrid();
      gridWrap.scrollTop = 0;
    }
  });
  nextBtn.addEventListener("click", () => {
    currentPage++;
    renderGrid();
    gridWrap.scrollTop = 0;
  });

  searchInput.addEventListener("input", () => {
    searchQuery = searchInput.value;
    currentPage = 0;
    renderGrid();
  });

  syncStylePreview();
  searchInput.focus();

  const existingCatalog = opts.iconService.getCatalogSync();
  if (existingCatalog) {
    renderCategories(existingCatalog.categories);
    renderGrid();
  } else {
    renderGrid();
    void opts.iconService.ensureCatalog().then((cat) => {
      if (!backdrop.isConnected) {
        return;
      }
      if (cat) {
        renderCategories(cat.categories);
      }
      renderGrid();
    });
  }
}

// --- Shared Inspector Section: Lucide Icon + Custom Asset + Active State Styles ---

export interface IconAndStateTarget {
  icon?: IconSpec;
  active_icon?: IconSpec;
  active_label?: string;
  active_bg_rgb?: number;
  active_fg_rgb?: number;
}

export interface IconAndStateSectionOptions {
  readonly target: IconAndStateTarget;
  readonly defaultFgRgb: number;
  readonly defaultBgRgb: number;
  readonly iconService: IconService;
  readonly connected: boolean;
  /** Optional custom asset tab content (e.g. Hub asset dropdown + PNG/SVG upload). */
  readonly customAssetTabContent?: HTMLElement;
  /** True if custom asset is currently set on this widget/node (selects tab badge). */
  readonly hasCustomAsset?: boolean;
  /** Called on lightweight input changes (typing label / color / size) without rebuilding inspector. */
  readonly onLightChange: () => void;
  /** Called on structural icon set/clear changes that may rebuild inspector or refresh previews. */
  readonly onStructuralChange: () => void;
}

export interface DefaultIconFieldOptions {
  readonly target: IconAndStateTarget;
  readonly defaultFgRgb: number;
  readonly iconService: IconService;
  readonly connected: boolean;
  readonly label?: string;
  readonly onLightChange: () => void;
  readonly onStructuralChange: () => void;
}

export interface ActiveStateEditorOptions {
  readonly target: IconAndStateTarget;
  readonly defaultFgRgb: number;
  readonly defaultBgRgb: number;
  readonly iconService: IconService;
  readonly connected: boolean;
  readonly onLightChange: () => void;
  readonly onStructuralChange: () => void;
}

function buildSharedIconSlotCard(opts: {
  readonly slotTitle: string;
  readonly getSpec: () => IconSpec | undefined;
  readonly setSpec: (next: IconSpec | undefined) => void;
  readonly fallbackColorRgb: number;
  readonly iconService: IconService;
  readonly connected: boolean;
  readonly onLightChange: () => void;
  readonly onStructuralChange: () => void;
  readonly extraHeaderBtn?: HTMLButtonElement;
}): HTMLElement {
  const { iconService } = opts;
  const card = el("div", "icon-slot-card");
  const curSpec = opts.getSpec();

  const rowTop = el("div", "icon-slot-top");
  const swatch = el("div", "icon-slot-swatch");
  if (curSpec) {
    iconService.mountIcon(swatch, curSpec, {
      fixedPx: 22,
      fallbackColorHex: rgbToHex(opts.fallbackColorRgb, 0x00f8_fafc),
    });
  } else {
    swatch.appendChild(el("span", "lucide-icon-placeholder", "None"));
  }

  const meta = el("div", "icon-slot-meta");
  meta.append(
    el("span", "icon-slot-kicker", opts.slotTitle),
    el("span", "icon-slot-name mono-val", curSpec ? curSpec.name : "No icon")
  );

  const btns = el("div", "icon-slot-btns");
  if (opts.extraHeaderBtn) {
    btns.appendChild(opts.extraHeaderBtn);
  }
  const pickBtn = el("button", "btn btn-xs btn-primary", curSpec ? "Change" : "Pick Icon");
  pickBtn.type = "button";
  pickBtn.disabled = !opts.connected && iconService.getCatalogSync() === null;
  pickBtn.title = opts.connected
    ? `Browse searchable Lucide icons for ${opts.slotTitle}`
    : "Connect to cyd-hub to browse Lucide icons";
  pickBtn.addEventListener("click", () => {
    openLucideIconPickerModal({
      title: `Pick ${opts.slotTitle}`,
      initialSpec: opts.getSpec(),
      fallbackColorRgb: opts.fallbackColorRgb,
      iconService,
      onApply: (next) => {
        opts.setSpec(next);
        opts.onStructuralChange();
      },
    });
  });
  btns.appendChild(pickBtn);

  if (curSpec) {
    const clearBtn = el("button", "btn btn-xs btn-ghost btn-icon-only");
    clearBtn.type = "button";
    clearBtn.title = `Clear ${opts.slotTitle}`;
    clearBtn.setAttribute("aria-label", `Clear ${opts.slotTitle}`);
    clearBtn.appendChild(createUiIcon("x", 13));
    clearBtn.addEventListener("click", () => {
      opts.setSpec(undefined);
      opts.onStructuralChange();
    });
    btns.appendChild(clearBtn);
  }

  rowTop.append(swatch, meta, btns);
  card.appendChild(rowTop);

  if (curSpec) {
    const tuneRow = el("div", "icon-slot-tune");

    const cPicker = el("input", "color-picker-xs");
    cPicker.type = "color";
    cPicker.title = "Icon tint color";
    cPicker.value = rgbToHex(curSpec.color_rgb, opts.fallbackColorRgb);
    cPicker.addEventListener("input", () => {
      const rgb = hexToRgb(cPicker.value);
      if (rgb !== null) {
        curSpec.color_rgb = rgb;
        iconService.mountIcon(swatch, curSpec, {
          fixedPx: 22,
          fallbackColorHex: rgbToHex(opts.fallbackColorRgb, 0x00f8_fafc),
        });
        opts.onLightChange();
      }
    });

    const szWrap = el("div", "icon-mini-stepper");
    szWrap.title = "Icon size (16..96 px)";
    const szVal = el("input", "icon-mini-num");
    szVal.type = "number";
    szVal.min = String(MIN_ICON_SIZE_PX);
    szVal.max = String(MAX_ICON_SIZE_PX);
    szVal.step = "2";
    szVal.value = String(curSpec.size_px ?? DEFAULT_ICON_SIZE_PX);
    szVal.addEventListener("input", () => {
      const parsed = Number.parseInt(szVal.value, 10);
      if (Number.isInteger(parsed) && parsed >= MIN_ICON_SIZE_PX && parsed <= MAX_ICON_SIZE_PX) {
        curSpec.size_px = parsed;
        opts.onLightChange();
      }
    });
    szWrap.append(el("span", "icon-mini-lbl", "px"), szVal);

    const swWrap = el("div", "icon-mini-stepper");
    swWrap.title = "Stroke width (1.0..3.0)";
    const swVal = el("input", "icon-mini-num");
    swVal.type = "number";
    swVal.min = "1.0";
    swVal.max = "3.0";
    swVal.step = "0.1";
    swVal.value = ((curSpec.stroke_width_x10 ?? DEFAULT_STROKE_WIDTH_X10) / 10).toFixed(1);
    swVal.addEventListener("input", () => {
      const parsed = Number.parseFloat(swVal.value);
      if (Number.isFinite(parsed) && parsed >= 1.0 && parsed <= 3.0) {
        curSpec.stroke_width_x10 = Math.round(parsed * 10);
        iconService.mountIcon(swatch, curSpec, {
          fixedPx: 22,
          fallbackColorHex: rgbToHex(opts.fallbackColorRgb, 0x00f8_fafc),
        });
        opts.onLightChange();
      }
    });
    swWrap.append(el("span", "icon-mini-lbl", "sw"), swVal);

    tuneRow.append(cPicker, szWrap, swWrap);
    card.appendChild(tuneRow);
  }

  return card;
}

export function buildDefaultIconField(opts: DefaultIconFieldOptions): HTMLElement {
  return buildSharedIconSlotCard({
    slotTitle: opts.label ?? "Icon",
    getSpec: () => opts.target.icon,
    setSpec: (next) => {
      if (next) opts.target.icon = next;
      else delete opts.target.icon;
    },
    fallbackColorRgb: opts.defaultFgRgb,
    iconService: opts.iconService,
    connected: opts.connected,
    onLightChange: opts.onLightChange,
    onStructuralChange: opts.onStructuralChange,
  });
}

export function buildActiveStateEditor(opts: ActiveStateEditorOptions): HTMLElement {
  const { target } = opts;
  const activeBox = el("div", "active-state-editor");

  let copyDefaultBtn: HTMLButtonElement | undefined;
  if (target.icon && !target.active_icon) {
    copyDefaultBtn = el("button", "btn btn-xs btn-ghost", "Copy Default");
    copyDefaultBtn.type = "button";
    copyDefaultBtn.title = "Copy default icon to active icon";
    copyDefaultBtn.addEventListener("click", () => {
      if (target.icon) {
        target.active_icon = cloneIconSpec(target.icon);
        opts.onStructuralChange();
      }
    });
  }

  activeBox.appendChild(
    buildSharedIconSlotCard({
      slotTitle: "Active Icon",
      getSpec: () => target.active_icon,
      setSpec: (next) => {
        if (next) target.active_icon = next;
        else delete target.active_icon;
      },
      fallbackColorRgb: target.active_fg_rgb ?? opts.defaultFgRgb,
      iconService: opts.iconService,
      connected: opts.connected,
      onLightChange: opts.onLightChange,
      onStructuralChange: opts.onStructuralChange,
      extraHeaderBtn: copyDefaultBtn,
    })
  );

  const activeLblField = el("div", "field");
  activeLblField.appendChild(el("label", undefined, "Active Label (optional)"));
  const activeLblInput = el("input");
  activeLblInput.type = "text";
  activeLblInput.maxLength = MAX_LABEL_LEN;
  activeLblInput.value = target.active_label ?? "";
  activeLblInput.placeholder = "Same as default label";
  activeLblInput.addEventListener("input", () => {
    const val = activeLblInput.value;
    if (val.length > 0) target.active_label = val;
    else delete target.active_label;
    opts.onLightChange();
  });
  activeLblField.appendChild(activeLblInput);
  activeBox.appendChild(activeLblField);

  const buildOptRgbField = (
    lbl: string,
    getVal: () => number | undefined,
    setVal: (v: number | undefined) => void,
    fallback: number
  ): HTMLElement => {
    const f = el("div", "field");
    const fHead = el("div", "studio-color-head");
    fHead.appendChild(el("label", undefined, lbl));
    const clr = el("button", "btn btn-ghost btn-xxs", "Clear");
    clr.type = "button";
    clr.disabled = getVal() === undefined;
    fHead.appendChild(clr);
    f.appendChild(fHead);

    const row = el("div", "color-input-row");
    const cur = getVal();
    const picker = el("input", "color-picker-native");
    picker.type = "color";
    picker.value = rgbToHex(cur, fallback);

    const hexInp = el("input", "color-hex-input");
    hexInp.type = "text";
    hexInp.maxLength = 7;
    hexInp.value = cur !== undefined ? rgbToHex(cur, fallback) : "";
    hexInp.placeholder = "inherit";
    hexInp.spellcheck = false;

    picker.addEventListener("input", () => {
      const rgb = hexToRgb(picker.value);
      if (rgb !== null) {
        hexInp.value = rgbToHex(rgb, fallback);
        clr.disabled = false;
        setVal(rgb);
        opts.onLightChange();
      }
    });
    hexInp.addEventListener("input", () => {
      const raw = hexInp.value.trim();
      if (raw === "") {
        clr.disabled = true;
        setVal(undefined);
        opts.onLightChange();
        return;
      }
      const rgb = hexToRgb(raw);
      if (rgb !== null) {
        picker.value = rgbToHex(rgb, fallback);
        clr.disabled = false;
        setVal(rgb);
        opts.onLightChange();
      }
    });
    clr.addEventListener("click", () => {
      hexInp.value = "";
      picker.value = rgbToHex(fallback, fallback);
      clr.disabled = true;
      setVal(undefined);
      opts.onLightChange();
    });

    row.append(picker, hexInp);
    f.appendChild(row);
    return f;
  };

  const activeColorsRow = el("div", "field-pair");
  activeColorsRow.append(
    buildOptRgbField(
      "Active Background",
      () => target.active_bg_rgb,
      (v) => {
        if (v !== undefined) target.active_bg_rgb = v;
        else delete target.active_bg_rgb;
      },
      opts.defaultBgRgb
    ),
    buildOptRgbField(
      "Active Text / Icon",
      () => target.active_fg_rgb,
      (v) => {
        if (v !== undefined) target.active_fg_rgb = v;
        else delete target.active_fg_rgb;
      },
      opts.defaultFgRgb
    )
  );
  activeBox.appendChild(activeColorsRow);

  return activeBox;
}

/**
 * Reusable inspector section for BOTH Deck Editor Widget Inspector and Meta-Widget Studio Node Inspector.
 * Delivers:
 *  - Default Lucide Icon picker (inline preview + color/size/stroke + modal browser) + Custom Asset tab
 *  - Active State editor (`active_icon`, `active_label`, `active_bg_rgb`, `active_fg_rgb`)
 */
export function buildIconAndStateSection(opts: IconAndStateSectionOptions): HTMLElement {
  const { target, iconService } = opts;
  const section = el("div", "inspector-section icon-state-section");

  // Header + Tab Toggle (Lucide Icons | Custom Asset)
  const head = el("div", "inspector-section-head");
  head.appendChild(el("span", "inspector-section-title", "Icons & Active State"));

  let activeTab: "lucide" | "asset" =
    !target.icon && opts.hasCustomAsset && opts.customAssetTabContent ? "asset" : "lucide";

  const lucidePane = el("div", "icon-tab-pane");
  const assetPane = el("div", "icon-tab-pane");
  if (opts.customAssetTabContent) {
    assetPane.appendChild(opts.customAssetTabContent);
  }

  if (opts.customAssetTabContent) {
    const tabGroup = el("div", "segmented-group segmented-group-xs");
    const lucideTabBtn = el("button", "segmented-btn segmented-btn-xs", "Lucide");
    lucideTabBtn.type = "button";
    const assetTabBtn = el(
      "button",
      "segmented-btn segmented-btn-xs",
      opts.hasCustomAsset ? "Asset (Set)" : "Asset"
    );
    assetTabBtn.type = "button";

    const syncTabs = (): void => {
      lucideTabBtn.setAttribute("aria-pressed", activeTab === "lucide" ? "true" : "false");
      assetTabBtn.setAttribute("aria-pressed", activeTab === "asset" ? "true" : "false");
      lucidePane.classList.toggle("view-hidden", activeTab !== "lucide");
      assetPane.classList.toggle("view-hidden", activeTab !== "asset");
    };

    lucideTabBtn.addEventListener("click", () => {
      activeTab = "lucide";
      syncTabs();
    });
    assetTabBtn.addEventListener("click", () => {
      activeTab = "asset";
      syncTabs();
    });

    tabGroup.append(lucideTabBtn, assetTabBtn);
    head.appendChild(tabGroup);
    syncTabs();
  }

  section.appendChild(head);

  // Reusable sub-card builder for Default Icon or Active Icon
  const buildIconSlotCard = (
    slotTitle: string,
    getSpec: () => IconSpec | undefined,
    setSpec: (next: IconSpec | undefined) => void,
    fallbackColorRgb: number,
    extraHeaderBtn?: HTMLButtonElement
  ): HTMLElement => {
    const card = el("div", "icon-slot-card");
    const curSpec = getSpec();

    const rowTop = el("div", "icon-slot-top");
    const swatch = el("div", "icon-slot-swatch");
    if (curSpec) {
      iconService.mountIcon(swatch, curSpec, {
        fixedPx: 22,
        fallbackColorHex: rgbToHex(fallbackColorRgb, 0x00f8_fafc),
      });
    } else {
      swatch.appendChild(el("span", "lucide-icon-placeholder", "None"));
    }

    const meta = el("div", "icon-slot-meta");
    meta.append(
      el("span", "icon-slot-kicker", slotTitle),
      el("span", "icon-slot-name mono-val", curSpec ? curSpec.name : "None")
    );

    const btns = el("div", "icon-slot-btns");
    if (extraHeaderBtn) {
      btns.appendChild(extraHeaderBtn);
    }
    const pickBtn = el("button", "btn btn-xs btn-primary", curSpec ? "Change" : "Pick Icon");
    pickBtn.type = "button";
    pickBtn.disabled = !opts.connected && iconService.getCatalogSync() === null;
    pickBtn.title = opts.connected
      ? `Browse searchable Lucide icons for ${slotTitle}`
      : "Connect to cyd-hub to browse Lucide icons";
    pickBtn.addEventListener("click", () => {
      openLucideIconPickerModal({
        title: `Pick ${slotTitle}`,
        initialSpec: getSpec(),
        fallbackColorRgb,
        iconService,
        onApply: (next) => {
          setSpec(next);
          opts.onStructuralChange();
        },
      });
    });
    btns.appendChild(pickBtn);

    if (curSpec) {
      const clearBtn = el("button", "btn btn-xs btn-ghost btn-icon-only");
      clearBtn.type = "button";
      clearBtn.title = `Clear ${slotTitle}`;
      clearBtn.setAttribute("aria-label", `Clear ${slotTitle}`);
      clearBtn.appendChild(createUiIcon("x", 13));
      clearBtn.addEventListener("click", () => {
        setSpec(undefined);
        opts.onStructuralChange();
      });
      btns.appendChild(clearBtn);
    }

    rowTop.append(swatch, meta, btns);
    card.appendChild(rowTop);

    // Inline quick tuning row when an icon is assigned (color, size, stroke)
    if (curSpec) {
      const tuneRow = el("div", "icon-slot-tune");

      // Color
      const cPicker = el("input", "color-picker-xs");
      cPicker.type = "color";
      cPicker.title = "Icon tint color";
      cPicker.value = rgbToHex(curSpec.color_rgb, fallbackColorRgb);
      cPicker.addEventListener("input", () => {
        const rgb = hexToRgb(cPicker.value);
        if (rgb !== null) {
          curSpec.color_rgb = rgb;
          iconService.mountIcon(swatch, curSpec, {
            fixedPx: 22,
            fallbackColorHex: rgbToHex(fallbackColorRgb, 0x00f8_fafc),
          });
          opts.onLightChange();
        }
      });

      // Size stepper
      const szWrap = el("div", "icon-mini-stepper");
      szWrap.title = "Icon size (16..96 px)";
      const szVal = el("input", "icon-mini-num");
      szVal.type = "number";
      szVal.min = String(MIN_ICON_SIZE_PX);
      szVal.max = String(MAX_ICON_SIZE_PX);
      szVal.step = "2";
      szVal.value = String(curSpec.size_px ?? DEFAULT_ICON_SIZE_PX);
      szVal.addEventListener("input", () => {
        const parsed = Number.parseInt(szVal.value, 10);
        if (
          Number.isInteger(parsed) &&
          parsed >= MIN_ICON_SIZE_PX &&
          parsed <= MAX_ICON_SIZE_PX
        ) {
          curSpec.size_px = parsed;
          opts.onLightChange();
        }
      });
      szWrap.append(el("span", "icon-mini-lbl", "px"), szVal);

      // Stroke stepper
      const swWrap = el("div", "icon-mini-stepper");
      swWrap.title = "Stroke width (1.0..3.0)";
      const swVal = el("input", "icon-mini-num");
      swVal.type = "number";
      swVal.min = "1.0";
      swVal.max = "3.0";
      swVal.step = "0.1";
      swVal.value = ((curSpec.stroke_width_x10 ?? DEFAULT_STROKE_WIDTH_X10) / 10).toFixed(1);
      swVal.addEventListener("input", () => {
        const parsed = Number.parseFloat(swVal.value);
        if (Number.isFinite(parsed) && parsed >= 1.0 && parsed <= 3.0) {
          curSpec.stroke_width_x10 = Math.round(parsed * 10);
          iconService.mountIcon(swatch, curSpec, {
            fixedPx: 22,
            fallbackColorHex: rgbToHex(fallbackColorRgb, 0x00f8_fafc),
          });
          opts.onLightChange();
        }
      });
      swWrap.append(el("span", "icon-mini-lbl", "sw"), swVal);

      tuneRow.append(cPicker, szWrap, swWrap);
      card.appendChild(tuneRow);
    }

    return card;
  };

  // Default Lucide Icon card
  lucidePane.appendChild(
    buildIconSlotCard(
      "Default Icon",
      () => target.icon,
      (next) => {
        if (next) {
          target.icon = next;
        } else {
          delete target.icon;
        }
      },
      opts.defaultFgRgb
    )
  );

  // Active State sub-section
  const activeBox = el("div", "active-state-box");
  const activeHead = el("div", "active-state-head");
  const hasAnyActive =
    target.active_icon !== undefined ||
    (target.active_label !== undefined && target.active_label.length > 0) ||
    target.active_bg_rgb !== undefined ||
    target.active_fg_rgb !== undefined;
  activeHead.append(
    el("span", "active-state-title", "Active State Overrides"),
    el("span", hasAnyActive ? "tag ok" : "tag", hasAnyActive ? "Configured" : "Default")
  );
  activeBox.appendChild(activeHead);

  let copyDefaultBtn: HTMLButtonElement | undefined;
  if (target.icon && !target.active_icon) {
    copyDefaultBtn = el("button", "btn btn-xs btn-ghost", "Copy");
    copyDefaultBtn.type = "button";
    copyDefaultBtn.title = "Copy Default Icon to Active Icon";
    copyDefaultBtn.addEventListener("click", () => {
      if (target.icon) {
        target.active_icon = cloneIconSpec(target.icon);
        opts.onStructuralChange();
      }
    });
  }

  activeBox.appendChild(
    buildIconSlotCard(
      "Active Icon",
      () => target.active_icon,
      (next) => {
        if (next) {
          target.active_icon = next;
        } else {
          delete target.active_icon;
        }
      },
      target.active_fg_rgb ?? opts.defaultFgRgb,
      copyDefaultBtn
    )
  );

  // Active Label
  const activeLblField = el("div", "field");
  activeLblField.appendChild(el("label", undefined, "Active Label (optional)"));
  const activeLblInput = el("input");
  activeLblInput.type = "text";
  activeLblInput.maxLength = MAX_LABEL_LEN;
  activeLblInput.value = target.active_label ?? "";
  activeLblInput.placeholder = "Same as default label";
  activeLblInput.addEventListener("input", () => {
    const val = activeLblInput.value;
    if (val.length > 0) {
      target.active_label = val;
    } else {
      delete target.active_label;
    }
    opts.onLightChange();
  });
  activeLblField.appendChild(activeLblInput);
  activeBox.appendChild(activeLblField);

  // Active BG & Active FG optional colors
  const buildOptRgbField = (
    lbl: string,
    getVal: () => number | undefined,
    setVal: (v: number | undefined) => void,
    fallback: number
  ): HTMLElement => {
    const f = el("div", "field");
    const fHead = el("div", "studio-color-head");
    fHead.appendChild(el("label", undefined, lbl));
    const clr = el("button", "btn btn-ghost btn-xxs", "Clear");
    clr.type = "button";
    clr.disabled = getVal() === undefined;
    fHead.appendChild(clr);
    f.appendChild(fHead);

    const row = el("div", "color-input-row");
    const cur = getVal();
    const picker = el("input", "color-picker-native");
    picker.type = "color";
    picker.value = rgbToHex(cur, fallback);

    const hexInp = el("input", "color-hex-input");
    hexInp.type = "text";
    hexInp.maxLength = 7;
    hexInp.value = cur !== undefined ? rgbToHex(cur, fallback) : "";
    hexInp.placeholder = "inherit";
    hexInp.spellcheck = false;

    picker.addEventListener("input", () => {
      const rgb = hexToRgb(picker.value);
      if (rgb !== null) {
        hexInp.value = rgbToHex(rgb, fallback);
        clr.disabled = false;
        setVal(rgb);
        opts.onLightChange();
      }
    });
    hexInp.addEventListener("input", () => {
      const raw = hexInp.value.trim();
      if (raw === "") {
        clr.disabled = true;
        setVal(undefined);
        opts.onLightChange();
        return;
      }
      const rgb = hexToRgb(raw);
      if (rgb !== null) {
        picker.value = rgbToHex(rgb, fallback);
        clr.disabled = false;
        setVal(rgb);
        opts.onLightChange();
      }
    });
    clr.addEventListener("click", () => {
      hexInp.value = "";
      picker.value = rgbToHex(fallback, fallback);
      clr.disabled = true;
      setVal(undefined);
      opts.onLightChange();
    });

    row.append(picker, hexInp);
    f.appendChild(row);
    return f;
  };

  const activeColorsRow = el("div", "field-pair");
  activeColorsRow.append(
    buildOptRgbField(
      "Active BG",
      () => target.active_bg_rgb,
      (v) => {
        if (v !== undefined) target.active_bg_rgb = v;
        else delete target.active_bg_rgb;
      },
      opts.defaultBgRgb
    ),
    buildOptRgbField(
      "Active FG",
      () => target.active_fg_rgb,
      (v) => {
        if (v !== undefined) target.active_fg_rgb = v;
        else delete target.active_fg_rgb;
      },
      opts.defaultFgRgb
    )
  );
  activeBox.appendChild(activeColorsRow);

  lucidePane.appendChild(activeBox);

  section.append(lucidePane);
  if (opts.customAssetTabContent) {
    section.append(assetPane);
  }

  return section;
}
