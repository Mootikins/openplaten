import {
  buildIconAndStateSection,
  normalizeIconSpec,
  validateIconSpecClient,
  type IconService,
} from "./iconPicker.ts";
import {
  DEFAULT_BG_RGB,
  DEFAULT_FG_RGB,
  hexToRgbU32,
  parseDraggedPrimitiveKind,
  renderCompositeNodeTree,
  rgbU32ToHex,
} from "./scenePreview.ts";
import { createSplitHandle } from "./splitter.ts";
import {
  BUILTIN_META_WIDGET_IDS,
  MAX_COLS_PER_TAB,
  MAX_COMPOSITE_DEPTH,
  MAX_COMPOSITE_NODES_PER_TAB,
  MAX_LABEL_LEN,
  MAX_NODE_GAP_PX,
  MAX_NODE_GROW,
  MAX_NODE_H_PX,
  MAX_NODE_PAD_PX,
  MAX_NODE_W_PX,
  MAX_NODES_PER_COMPOSITE,
  MAX_RGB_COLOR,
  MAX_ROWS_PER_TAB,
  MAX_TEMPLATE_DESCRIPTION_LEN,
  MAX_WIDGET_ID_LEN,
  MAX_WIDGETS_PER_TAB,
  type AssetMetadata,
  type ButtonAction,
  type CompositeNode,
  type CompositeNodeKind,
  type IconSpec,
  type MediaCmd,
  type MetaWidgetTemplate,
  type SceneDocument,
  type TabDef,
  type VolumeTarget,
  type WidgetDef,
} from "./types.ts";

const utf8Encoder = new TextEncoder();
const MIN_I32 = -2_147_483_648;
const MAX_I32 = 2_147_483_647;
const ALLOWED_FONT_SIZES: ReadonlySet<number> = new Set([0, 14, 16, 20, 24, 32]);

function utf8ByteLen(value: string): number {
  return utf8Encoder.encode(value).length;
}

function containsNul(value: string): boolean {
  return value.includes("\0");
}

function hasControlChars(value: string): boolean {
  for (let i = 0; i < value.length; i++) {
    const code = value.charCodeAt(i);
    if (code <= 0x1f || (code >= 0x7f && code <= 0x9f)) {
      return true;
    }
  }
  return false;
}

function sanitizeLuaComment(raw: string): string {
  let out = "";
  for (let i = 0; i < raw.length; i++) {
    const code = raw.charCodeAt(i);
    if (code <= 0x1f || (code >= 0x7f && code <= 0x9f)) {
      out += " ";
    } else {
      out += raw[i] ?? "";
    }
  }
  return out.replace(/\s+/g, " ").trim();
}

function truncateUtf8Bytes(raw: string, maxBytes: number): string {
  if (maxBytes <= 0) {
    return "";
  }
  if (utf8ByteLen(raw) <= maxBytes) {
    return raw;
  }
  let out = "";
  let usedBytes = 0;
  for (const ch of raw) {
    const chBytes = utf8Encoder.encode(ch).length;
    if (usedBytes + chBytes > maxBytes) {
      break;
    }
    out += ch;
    usedBytes += chBytes;
  }
  return out;
}

function isAsciiIdValid(value: string): boolean {
  return /^[A-Za-z0-9_-]+$/.test(value);
}

function isValidI32(v: number): boolean {
  return Number.isInteger(v) && v >= MIN_I32 && v <= MAX_I32;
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

async function copyToClipboard(text: string): Promise<boolean> {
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

// --- Canonical Template Utilities & Serialization ---

export function isBuiltinMetaWidgetId(id: string): boolean {
  return BUILTIN_META_WIDGET_IDS.includes(id);
}

export function cloneMetaWidgetTemplate(tpl: MetaWidgetTemplate): MetaWidgetTemplate {
  return JSON.parse(JSON.stringify(tpl)) as MetaWidgetTemplate;
}

/**
 * Strips undefined/null optional properties from a CompositeNode before sending over JSON,
 * matching Rust `skip_serializing_if = "Option::is_none"` cleanly.
 */
export function normalizeCompositeNode(node: CompositeNode, isRoot: boolean): CompositeNode {
  const out: CompositeNode = {
    kind: node.kind,
  };
  if (!isRoot && typeof node.parent_idx === "number") {
    out.parent_idx = node.parent_idx;
  }
  if (typeof node.id === "string" && node.id.length > 0) {
    out.id = node.id;
  }
  if (typeof node.text === "string" && node.text.length > 0) {
    out.text = node.text;
  }
  if (typeof node.bg_rgb === "number" && Number.isInteger(node.bg_rgb)) {
    out.bg_rgb = node.bg_rgb;
  }
  if (typeof node.fg_rgb === "number" && Number.isInteger(node.fg_rgb)) {
    out.fg_rgb = node.fg_rgb;
  }
  if (typeof node.grow === "number" && Number.isInteger(node.grow)) {
    out.grow = node.grow;
  }
  if (typeof node.w_px === "number" && Number.isInteger(node.w_px)) {
    out.w_px = node.w_px;
  }
  if (typeof node.h_px === "number" && Number.isInteger(node.h_px)) {
    out.h_px = node.h_px;
  }
  if (typeof node.gap_px === "number" && Number.isInteger(node.gap_px)) {
    out.gap_px = node.gap_px;
  }
  if (typeof node.pad_px === "number" && Number.isInteger(node.pad_px)) {
    out.pad_px = node.pad_px;
  }
  if (typeof node.font_size === "number" && Number.isInteger(node.font_size) && node.font_size > 0) {
    out.font_size = node.font_size;
  }
  if (typeof node.vertical === "boolean" && node.vertical) {
    out.vertical = true;
  }
  if (typeof node.value === "number" && Number.isInteger(node.value)) {
    out.value = node.value;
  }
  if (typeof node.min_value === "number" && Number.isInteger(node.min_value)) {
    out.min_value = node.min_value;
  }
  if (typeof node.max_value === "number" && Number.isInteger(node.max_value)) {
    out.max_value = node.max_value;
  }
  if (typeof node.img_hash16 === "string" && node.img_hash16.length > 0) {
    out.img_hash16 = node.img_hash16;
  }
  const cleanIcon = normalizeIconSpec(node.icon);
  if (cleanIcon) {
    out.icon = cleanIcon;
  }
  const cleanActiveIcon = normalizeIconSpec(node.active_icon);
  if (cleanActiveIcon) {
    out.active_icon = cleanActiveIcon;
  }
  if (typeof node.active_label === "string" && node.active_label.length > 0) {
    out.active_label = node.active_label;
  }
  if (typeof node.active_bg_rgb === "number" && Number.isInteger(node.active_bg_rgb)) {
    out.active_bg_rgb = node.active_bg_rgb;
  }
  if (typeof node.active_fg_rgb === "number" && Number.isInteger(node.active_fg_rgb)) {
    out.active_fg_rgb = node.active_fg_rgb;
  }
  return out;
}

export function prepareTemplateForPut(tpl: MetaWidgetTemplate): MetaWidgetTemplate {
  const normalizedNodes = tpl.nodes.map((n, idx) => normalizeCompositeNode(n, idx === 0));
  const cleanActions: Record<string, ButtonAction> = {};
  if (tpl.default_actions) {
    for (const [k, act] of Object.entries(tpl.default_actions)) {
      if (k.length > 0) {
        cleanActions[k] = JSON.parse(JSON.stringify(act)) as ButtonAction;
      }
    }
  }
  const out: MetaWidgetTemplate = {
    id: tpl.id.trim(),
    name: tpl.name.trim(),
    description: tpl.description,
    default_col_span: tpl.default_col_span,
    default_row_span: tpl.default_row_span,
    ...(typeof tpl.bg_rgb === "number" ? { bg_rgb: tpl.bg_rgb } : {}),
    ...(typeof tpl.fg_rgb === "number" ? { fg_rgb: tpl.fg_rgb } : {}),
    nodes: normalizedNodes,
    ...(Object.keys(cleanActions).length > 0 ? { default_actions: cleanActions } : {}),
    source: "user",
  };
  out.lua_code = generateLuaCode(out);
  return out;
}

// --- Client-Side Validation Matching `crates/cyd-hub/src/scene.rs` & `meta_widgets.rs` ---

export function validateCompositeNodesClient(
  nodes: readonly CompositeNode[],
  seenIds: Set<string>,
  prefix = "Composite"
): string[] {
  const errors: string[] = [];
  if (nodes.length < 1 || nodes.length > MAX_NODES_PER_COMPOSITE) {
    errors.push(`${prefix} must contain between 1 and ${MAX_NODES_PER_COMPOSITE} nodes.`);
    return errors;
  }

  const depths: number[] = [];

  for (let idx = 0; idx < nodes.length; idx++) {
    const n = nodes[idx];
    if (!n) {
      continue;
    }
    let depth = 0;
    if (idx === 0) {
      if (n.parent_idx !== undefined && n.parent_idx !== null && n.parent_idx !== -1) {
        errors.push(`${prefix} root node parent_idx must be empty or -1.`);
      }
      depth = 0;
    } else {
      const p = n.parent_idx;
      if (typeof p !== "number" || !Number.isInteger(p) || p < 0 || p >= idx) {
        errors.push(`${prefix} node #${idx} has invalid parent_idx (${String(p)}).`);
        depth = 1;
      } else {
        const parentNode = nodes[p];
        if (!parentNode || (parentNode.kind !== "row" && parentNode.kind !== "col")) {
          errors.push(`${prefix} node #${idx} parent (#${p}) must be a row or col container.`);
        }
        depth = (depths[p] ?? 0) + 1;
        if (depth > MAX_COMPOSITE_DEPTH) {
          errors.push(
            `${prefix} node #${idx} exceeds maximum nesting depth (${MAX_COMPOSITE_DEPTH}).`
          );
        }
      }
    }
    depths.push(depth);

    if (n.id !== undefined && n.id !== null) {
      if (n.id.length === 0 || utf8ByteLen(n.id) > MAX_WIDGET_ID_LEN || containsNul(n.id)) {
        errors.push(`${prefix} node #${idx} id must be 1..=${MAX_WIDGET_ID_LEN} bytes without NUL.`);
      } else if (seenIds.has(n.id)) {
        errors.push(`Duplicate widget or composite sub-node ID "${n.id}".`);
      } else {
        seenIds.add(n.id);
      }
    }

    if (n.text !== undefined && n.text !== null) {
      if (utf8ByteLen(n.text) > MAX_LABEL_LEN || containsNul(n.text)) {
        errors.push(`${prefix} node #${idx} text exceeds ${MAX_LABEL_LEN} bytes or contains NUL.`);
      }
    }
    if (typeof n.bg_rgb === "number" && (n.bg_rgb < 0 || n.bg_rgb > MAX_RGB_COLOR)) {
      errors.push(`${prefix} node #${idx} bg_rgb exceeds 0x00FFFFFF.`);
    }
    if (typeof n.fg_rgb === "number" && (n.fg_rgb < 0 || n.fg_rgb > MAX_RGB_COLOR)) {
      errors.push(`${prefix} node #${idx} fg_rgb exceeds 0x00FFFFFF.`);
    }
    if (typeof n.grow === "number" && (!Number.isInteger(n.grow) || n.grow < 0 || n.grow > MAX_NODE_GROW)) {
      errors.push(`${prefix} node #${idx} grow must be in 0..=${MAX_NODE_GROW}.`);
    }
    if (typeof n.w_px === "number" && (!Number.isInteger(n.w_px) || n.w_px < 0 || n.w_px > MAX_NODE_W_PX)) {
      errors.push(`${prefix} node #${idx} w_px must be in 0..=${MAX_NODE_W_PX}.`);
    }
    if (typeof n.h_px === "number" && (!Number.isInteger(n.h_px) || n.h_px < 0 || n.h_px > MAX_NODE_H_PX)) {
      errors.push(`${prefix} node #${idx} h_px must be in 0..=${MAX_NODE_H_PX}.`);
    }
    if (typeof n.gap_px === "number" && (!Number.isInteger(n.gap_px) || n.gap_px < 0 || n.gap_px > MAX_NODE_GAP_PX)) {
      errors.push(`${prefix} node #${idx} gap_px must be in 0..=${MAX_NODE_GAP_PX}.`);
    }
    if (typeof n.pad_px === "number" && (!Number.isInteger(n.pad_px) || n.pad_px < 0 || n.pad_px > MAX_NODE_PAD_PX)) {
      errors.push(`${prefix} node #${idx} pad_px must be in 0..=${MAX_NODE_PAD_PX}.`);
    }
    if (typeof n.font_size === "number" && !ALLOWED_FONT_SIZES.has(n.font_size)) {
      errors.push(`${prefix} node #${idx} font_size must be one of 0, 14, 16, 20, 24, 32.`);
    }
    if (typeof n.value === "number" && !isValidI32(n.value)) {
      errors.push(`${prefix} node #${idx} value out of i32 range.`);
    }
    if (typeof n.min_value === "number" && !isValidI32(n.min_value)) {
      errors.push(`${prefix} node #${idx} min_value out of i32 range.`);
    }
    if (typeof n.max_value === "number" && !isValidI32(n.max_value)) {
      errors.push(`${prefix} node #${idx} max_value out of i32 range.`);
    }
    if (
      typeof n.min_value === "number" &&
      typeof n.max_value === "number" &&
      n.min_value > n.max_value
    ) {
      errors.push(`${prefix} node #${idx} min_value (${n.min_value}) > max_value (${n.max_value}).`);
    }
    if (
      typeof n.img_hash16 === "string" &&
      n.img_hash16.length > 0 &&
      !/^[0-9a-fA-F]{32}$/.test(n.img_hash16)
    ) {
      errors.push(`${prefix} node #${idx} img_hash16 must be 32 hex characters.`);
    }
    errors.push(...validateIconSpecClient(n.icon, `${prefix} node #${idx} icon`));
    errors.push(...validateIconSpecClient(n.active_icon, `${prefix} node #${idx} active_icon`));
    if (typeof n.active_label === "string") {
      if (utf8ByteLen(n.active_label) > MAX_LABEL_LEN || containsNul(n.active_label)) {
        errors.push(
          `${prefix} node #${idx} active_label exceeds ${MAX_LABEL_LEN} bytes or contains NUL.`
        );
      }
    }
    if (
      typeof n.active_bg_rgb === "number" &&
      (n.active_bg_rgb < 0 || n.active_bg_rgb > MAX_RGB_COLOR)
    ) {
      errors.push(`${prefix} node #${idx} active_bg_rgb exceeds 0x00FFFFFF.`);
    }
    if (
      typeof n.active_fg_rgb === "number" &&
      (n.active_fg_rgb < 0 || n.active_fg_rgb > MAX_RGB_COLOR)
    ) {
      errors.push(`${prefix} node #${idx} active_fg_rgb exceeds 0x00FFFFFF.`);
    }
  }

  return errors;
}

export function validateMetaWidgetTemplateClient(tpl: MetaWidgetTemplate): string[] {
  const errors: string[] = [];
  const trimmedId = tpl.id.trim();

  if (!trimmedId || utf8ByteLen(trimmedId) > MAX_WIDGET_ID_LEN) {
    errors.push(`Template ID must be 1..=${MAX_WIDGET_ID_LEN} bytes.`);
  } else if (!isAsciiIdValid(trimmedId)) {
    errors.push("Template ID must contain only ASCII letters, digits, `_`, or `-`.");
  }

  if (!tpl.name.trim() || utf8ByteLen(tpl.name) > MAX_LABEL_LEN || hasControlChars(tpl.name)) {
    errors.push(
      `Template name must be 1..=${MAX_LABEL_LEN} bytes without control characters.`
    );
  }
  if (utf8ByteLen(tpl.description) > MAX_TEMPLATE_DESCRIPTION_LEN || containsNul(tpl.description)) {
    errors.push(`Description must be <= ${MAX_TEMPLATE_DESCRIPTION_LEN} bytes without NUL.`);
  }
  if (
    !Number.isInteger(tpl.default_col_span) ||
    tpl.default_col_span < 1 ||
    tpl.default_col_span > MAX_COLS_PER_TAB
  ) {
    errors.push(`default_col_span must be in 1..=${MAX_COLS_PER_TAB}.`);
  }
  if (
    !Number.isInteger(tpl.default_row_span) ||
    tpl.default_row_span < 1 ||
    tpl.default_row_span > MAX_ROWS_PER_TAB
  ) {
    errors.push(`default_row_span must be in 1..=${MAX_ROWS_PER_TAB}.`);
  }
  if (typeof tpl.bg_rgb === "number" && (tpl.bg_rgb < 0 || tpl.bg_rgb > MAX_RGB_COLOR)) {
    errors.push("Template bg_rgb exceeds 0x00FFFFFF.");
  }
  if (typeof tpl.fg_rgb === "number" && (tpl.fg_rgb < 0 || tpl.fg_rgb > MAX_RGB_COLOR)) {
    errors.push("Template fg_rgb exceeds 0x00FFFFFF.");
  }

  const seenIds = new Set<string>();
  errors.push(...validateCompositeNodesClient(tpl.nodes, seenIds, "Template"));

  if (tpl.default_actions) {
    for (const key of Object.keys(tpl.default_actions)) {
      if (!key || utf8ByteLen(key) > MAX_WIDGET_ID_LEN || containsNul(key)) {
        errors.push(`default_actions key "${key}" is invalid or out of bounds.`);
      } else if (!seenIds.has(key)) {
        errors.push(
          `default_actions key "${key}" does not match any node ID in this template.`
        );
      }
    }
  }

  return errors;
}

// --- Lua 5.4 Code Generator (matching `crates/cyd-hub/src/meta_widgets.rs` 100% verbatim) ---

function luaQuote(raw: string): string {
  let out = '"';
  for (let i = 0; i < raw.length; i++) {
    const ch = raw[i] ?? "";
    const code = raw.charCodeAt(i);
    if (ch === "\\") {
      out += "\\\\";
    } else if (ch === '"') {
      out += '\\"';
    } else if (ch === "\n") {
      out += "\\n";
    } else if (ch === "\r") {
      out += "\\r";
    } else if (ch === "\t") {
      out += "\\t";
    } else if (code < 0x20 || code === 0x7f) {
      out += `\\${String(code).padStart(3, "0")}`;
    } else {
      out += ch;
    }
  }
  out += '"';
  return out;
}

function hexRgbLua(rgb: number): string {
  const safe = Math.max(0, Math.min(MAX_RGB_COLOR, Math.round(rgb)));
  return `0x${safe.toString(16).toUpperCase().padStart(6, "0")}`;
}

function formatIconSpecLua(spec: IconSpec): string {
  const parts: string[] = [`name = ${luaQuote(spec.name)}`];
  if (typeof spec.color_rgb === "number") {
    parts.push(`color_rgb = ${hexRgbLua(spec.color_rgb)}`);
  }
  if (typeof spec.size_px === "number") {
    parts.push(`size_px = ${spec.size_px}`);
  }
  if (typeof spec.stroke_width_x10 === "number") {
    parts.push(`stroke_width_x10 = ${spec.stroke_width_x10}`);
  }
  return `{ ${parts.join(", ")} }`;
}

function formatNodeOptsLua(node: CompositeNode): string {
  const fields: string[] = [];
  if (typeof node.id === "string" && node.id.length > 0) {
    fields.push(`id = ${luaQuote(node.id)}`);
  }
  if (typeof node.text === "string" && node.text.length > 0) {
    fields.push(`text = ${luaQuote(node.text)}`);
  }
  if (typeof node.grow === "number") {
    fields.push(`grow = ${node.grow}`);
  }
  if (typeof node.w_px === "number") {
    fields.push(`w_px = ${node.w_px}`);
  }
  if (typeof node.h_px === "number") {
    fields.push(`h_px = ${node.h_px}`);
  }
  if (typeof node.gap_px === "number") {
    fields.push(`gap_px = ${node.gap_px}`);
  }
  if (typeof node.pad_px === "number") {
    fields.push(`pad_px = ${node.pad_px}`);
  }
  if (typeof node.font_size === "number" && node.font_size > 0) {
    fields.push(`font_size = ${node.font_size}`);
  }
  if (typeof node.vertical === "boolean") {
    fields.push(`vertical = ${node.vertical ? "true" : "false"}`);
  }
  if (typeof node.bg_rgb === "number") {
    fields.push(`bg_rgb = ${hexRgbLua(node.bg_rgb)}`);
  }
  if (typeof node.fg_rgb === "number") {
    fields.push(`fg_rgb = ${hexRgbLua(node.fg_rgb)}`);
  }
  if (typeof node.value === "number") {
    fields.push(`value = ${node.value}`);
  }
  if (typeof node.min_value === "number") {
    fields.push(`min_value = ${node.min_value}`);
  }
  if (typeof node.max_value === "number") {
    fields.push(`max_value = ${node.max_value}`);
  }
  if (typeof node.img_hash16 === "string" && node.img_hash16.length > 0) {
    fields.push(`img_hash16 = ${luaQuote(node.img_hash16)}`);
  }
  if (node.icon && node.icon.name) {
    fields.push(`icon = ${formatIconSpecLua(node.icon)}`);
  }
  if (node.active_icon && node.active_icon.name) {
    fields.push(`active_icon = ${formatIconSpecLua(node.active_icon)}`);
  }
  if (typeof node.active_label === "string" && node.active_label.length > 0) {
    fields.push(`active_label = ${luaQuote(node.active_label)}`);
  }
  if (typeof node.active_bg_rgb === "number") {
    fields.push(`active_bg_rgb = ${hexRgbLua(node.active_bg_rgb)}`);
  }
  if (typeof node.active_fg_rgb === "number") {
    fields.push(`active_fg_rgb = ${hexRgbLua(node.active_fg_rgb)}`);
  }

  return fields.length === 0 ? "{}" : `{ ${fields.join(", ")} }`;
}

function luaCtorForKind(kind: CompositeNodeKind): string {
  switch (kind) {
    case "row":
      return "ui.row";
    case "col":
      return "ui.col";
    case "button":
      return "ui.button";
    case "slider":
      return "ui.slider";
    case "label":
      return "ui.label";
    case "image":
      return "ui.image";
    case "bar":
      return "ui.bar";
    case "spacer":
      return "ui.spacer";
  }
}

export function generateLuaCode(tpl: MetaWidgetTemplate): string {
  const lines: string[] = [];
  lines.push(`-- cyd-deck meta-widget: ${sanitizeLuaComment(tpl.name)}`);
  lines.push(`deck:define_widget(${luaQuote(tpl.id)}, {`);
  lines.push(`  name = ${luaQuote(tpl.name)},`);
  if (tpl.description.length > 0) {
    lines.push(`  description = ${luaQuote(tpl.description)},`);
  }
  lines.push(`  col_span = ${tpl.default_col_span},`);
  lines.push(`  row_span = ${tpl.default_row_span},`);
  if (typeof tpl.bg_rgb === "number") {
    lines.push(`  bg_rgb = ${hexRgbLua(tpl.bg_rgb)},`);
  }
  if (typeof tpl.fg_rgb === "number") {
    lines.push(`  fg_rgb = ${hexRgbLua(tpl.fg_rgb)},`);
  }
  lines.push("}, function(props)");

  if (tpl.nodes.length === 0) {
    lines.push("  return ui.col({})");
  } else {
    const children: number[][] = Array.from({ length: tpl.nodes.length }, () => []);
    for (let idx = 1; idx < tpl.nodes.length; idx++) {
      const p = tpl.nodes[idx]?.parent_idx;
      if (typeof p === "number" && Number.isInteger(p) && p >= 0 && p < idx) {
        children[p]?.push(idx);
      }
    }

    const renderNode = (idx: number, indent: number): string => {
      const node = tpl.nodes[idx];
      if (!node) {
        return "ui.spacer({})";
      }
      const ctor = luaCtorForKind(node.kind);
      const opts = formatNodeOptsLua(node);
      const kids = children[idx] ?? [];
      if ((node.kind === "row" || node.kind === "col") && kids.length > 0) {
        const innerPad = "  ".repeat(indent + 1);
        const closePad = "  ".repeat(indent);
        const kidLines = kids.map((cIdx) => `${innerPad}${renderNode(cIdx, indent + 1)},`);
        return `${ctor}(${opts}, {\n${kidLines.join("\n")}\n${closePad}})`;
      }
      return `${ctor}(${opts})`;
    };

    lines.push(`  return ${renderNode(0, 1)}`);
  }

  lines.push("end)");
  return `${lines.join("\n")}\n`;
}

// --- Offline Built-in Fallback Templates (mirroring `meta_widgets.rs`) ---

export function createBuiltinMetaWidgetTemplates(): MetaWidgetTemplate[] {
  const mediaPlayer: MetaWidgetTemplate = {
    id: "media_player",
    name: "Media Player",
    description: "Now Playing album art, track info, progress bar, and transport controls",
    default_col_span: 2,
    default_row_span: 2,
    bg_rgb: 0x000f_172a,
    fg_rgb: 0x00f8_fafc,
    source: "builtin",
    nodes: [
      { kind: "col", gap_px: 8, pad_px: 10 },
      { kind: "row", parent_idx: 0, gap_px: 10, grow: 1 },
      { kind: "image", parent_idx: 1, id: "media_art", w_px: 96, h_px: 96, bg_rgb: 0x001e_293b },
      { kind: "col", parent_idx: 1, gap_px: 4, grow: 1 },
      { kind: "label", parent_idx: 3, id: "media_title", text: "Nothing Playing", font_size: 20, fg_rgb: 0x00f8_fafc },
      { kind: "label", parent_idx: 3, id: "media_artist", text: "Windows Media", font_size: 14, fg_rgb: 0x0094_a3b8 },
      { kind: "spacer", parent_idx: 3, grow: 1 },
      { kind: "bar", parent_idx: 3, id: "media_prog", h_px: 8, bg_rgb: 0x001e_293b, fg_rgb: 0x0038_bdf8, value: 0, min_value: 0, max_value: 1000 },
      { kind: "row", parent_idx: 0, gap_px: 8, h_px: 44 },
      { kind: "button", parent_idx: 8, id: "btn_prev", text: "<<", grow: 1, bg_rgb: 0x001e_293b, fg_rgb: 0x00f8_fafc, font_size: 16 },
      { kind: "button", parent_idx: 8, id: "btn_play_pause", text: "Play / Pause", grow: 2, bg_rgb: 0x0025_63eb, fg_rgb: 0x00f8_fafc, font_size: 16 },
      { kind: "button", parent_idx: 8, id: "btn_next", text: ">>", grow: 1, bg_rgb: 0x001e_293b, fg_rgb: 0x00f8_fafc, font_size: 16 },
    ],
    default_actions: {
      btn_prev: { action: "agent", type: "media", data: "previous" },
      btn_play_pause: { action: "agent", type: "media", data: "play_pause" },
      btn_next: { action: "agent", type: "media", data: "next" },
    },
  };
  mediaPlayer.lua_code = generateLuaCode(mediaPlayer);

  const sysMonitor: MetaWidgetTemplate = {
    id: "sys_monitor",
    name: "System Monitor",
    description: "Compact local clock paired with live CPU and RAM utilization bars",
    default_col_span: 2,
    default_row_span: 1,
    bg_rgb: 0x000f_172a,
    fg_rgb: 0x00f8_fafc,
    source: "builtin",
    nodes: [
      { kind: "row", gap_px: 12, pad_px: 10 },
      { kind: "col", parent_idx: 0, gap_px: 2, grow: 1 },
      { kind: "label", parent_idx: 1, id: "clock_time", text: "00:00", font_size: 32, fg_rgb: 0x00f8_fafc },
      { kind: "label", parent_idx: 1, id: "clock_date", text: "--- · --- --", font_size: 14, fg_rgb: 0x0094_a3b8 },
      { kind: "col", parent_idx: 0, gap_px: 6, grow: 1 },
      { kind: "row", parent_idx: 4, gap_px: 4 },
      { kind: "label", parent_idx: 5, text: "CPU", font_size: 14, fg_rgb: 0x0094_a3b8, grow: 1 },
      { kind: "label", parent_idx: 5, id: "lbl_cpu", text: "0%", font_size: 14, fg_rgb: 0x0022_c55e },
      { kind: "bar", parent_idx: 4, id: "bar_cpu", h_px: 10, bg_rgb: 0x001e_293b, fg_rgb: 0x0022_c55e, value: 0, min_value: 0, max_value: 1000 },
      { kind: "row", parent_idx: 4, gap_px: 4 },
      { kind: "label", parent_idx: 9, text: "RAM", font_size: 14, fg_rgb: 0x0094_a3b8, grow: 1 },
      { kind: "label", parent_idx: 9, id: "lbl_ram", text: "0%", font_size: 14, fg_rgb: 0x00a8_55f7 },
      { kind: "bar", parent_idx: 4, id: "bar_ram", h_px: 10, bg_rgb: 0x001e_293b, fg_rgb: 0x00a8_55f7, value: 0, min_value: 0, max_value: 1000 },
    ],
    default_actions: {},
  };
  sysMonitor.lua_code = generateLuaCode(sysMonitor);

  const volumeStrip: MetaWidgetTemplate = {
    id: "volume_strip",
    name: "Volume Strip",
    description: "Vertical master volume slider with +/- step buttons and mute toggle",
    default_col_span: 1,
    default_row_span: 2,
    bg_rgb: 0x000f_172a,
    fg_rgb: 0x00f8_fafc,
    source: "builtin",
    nodes: [
      { kind: "col", gap_px: 6, pad_px: 8 },
      { kind: "row", parent_idx: 0, gap_px: 4 },
      { kind: "label", parent_idx: 1, id: "vol_title", text: "MASTER", font_size: 14, fg_rgb: 0x0094_a3b8, grow: 1 },
      { kind: "label", parent_idx: 1, id: "vol_pct", text: "50%", font_size: 14, fg_rgb: 0x0038_bdf8 },
      { kind: "slider", parent_idx: 0, id: "slider_master", vertical: true, grow: 1, bg_rgb: 0x001e_293b, fg_rgb: 0x0038_bdf8, value: 500, min_value: 0, max_value: 1000 },
      { kind: "row", parent_idx: 0, gap_px: 6, h_px: 36 },
      { kind: "button", parent_idx: 5, id: "btn_vol_down", text: "-", grow: 1, bg_rgb: 0x001e_293b, fg_rgb: 0x00f8_fafc, font_size: 20 },
      { kind: "button", parent_idx: 5, id: "btn_vol_up", text: "+", grow: 1, bg_rgb: 0x001e_293b, fg_rgb: 0x00f8_fafc, font_size: 20 },
      { kind: "button", parent_idx: 0, id: "btn_mute", text: "MUTE", h_px: 34, bg_rgb: 0x00b4_5309, fg_rgb: 0x00f8_fafc, font_size: 14 },
    ],
    default_actions: {
      slider_master: { action: "volume_slider", target: "master" },
      btn_vol_up: { action: "agent", type: "volume_step", data: { target: "master", delta: 50 } },
      btn_vol_down: { action: "agent", type: "volume_step", data: { target: "master", delta: -50 } },
      btn_mute: { action: "agent", type: "media", data: "mute_toggle" },
    },
  };
  volumeStrip.lua_code = generateLuaCode(volumeStrip);

  return [mediaPlayer, sysMonitor, volumeStrip];
}

export function createBlankMetaWidgetTemplate(existingIds: ReadonlySet<string>): MetaWidgetTemplate {
  let id = "custom_widget";
  if (existingIds.has(id) || isBuiltinMetaWidgetId(id)) {
    for (let i = 2; i < 1000; i++) {
      const candidate = `custom_widget_${i}`;
      if (!existingIds.has(candidate) && !isBuiltinMetaWidgetId(candidate)) {
        id = candidate;
        break;
      }
    }
  }
  const tpl: MetaWidgetTemplate = {
    id,
    name: "Custom Meta-Widget",
    description: "Composable flexbox card built in Meta-Widget Studio",
    default_col_span: 2,
    default_row_span: 1,
    bg_rgb: 0x000f_172a,
    fg_rgb: 0x00f8_fafc,
    source: "user",
    nodes: [
      { kind: "col", gap_px: 8, pad_px: 10 },
      { kind: "label", parent_idx: 0, id: "title_lbl", text: "Custom Card", font_size: 16, fg_rgb: 0x00f8_fafc },
      { kind: "row", parent_idx: 0, gap_px: 8, grow: 1 },
      { kind: "button", parent_idx: 2, id: "btn_action_1", text: "Action 1", grow: 1, bg_rgb: 0x0025_63eb, fg_rgb: 0x00f8_fafc, font_size: 16 },
      { kind: "button", parent_idx: 2, id: "btn_action_2", text: "Action 2", grow: 1, bg_rgb: 0x001e_293b, fg_rgb: 0x00f8_fafc, font_size: 16 },
    ],
    default_actions: {},
  };
  tpl.lua_code = generateLuaCode(tpl);
  return tpl;
}

export function cloneTemplateAsCustom(
  sourceTpl: MetaWidgetTemplate,
  existingIds: ReadonlySet<string>
): MetaWidgetTemplate {
  const base = sourceTpl.id.replace(/[^A-Za-z0-9_-]/g, "_").slice(0, 48) || "custom";
  let nextId = `${base}_custom`;
  if (existingIds.has(nextId) || isBuiltinMetaWidgetId(nextId)) {
    for (let n = 2; n < 1000; n++) {
      const cand = `${base}_custom_${n}`.slice(0, MAX_WIDGET_ID_LEN);
      if (!existingIds.has(cand) && !isBuiltinMetaWidgetId(cand)) {
        nextId = cand;
        break;
      }
    }
  }
  const cloned = cloneMetaWidgetTemplate(sourceTpl);
  cloned.id = nextId;
  cloned.name = truncateUtf8Bytes(`${sanitizeLuaComment(sourceTpl.name)} (Custom)`, MAX_LABEL_LEN);
  cloned.source = "user";
  cloned.lua_code = generateLuaCode(cloned);
  return cloned;
}

export function templateFromCompositeWidget(
  widget: WidgetDef,
  sceneActions: Readonly<Record<string, ButtonAction>>,
  existingIds: ReadonlySet<string>
): MetaWidgetTemplate {
  const baseRaw = (widget.template_id || widget.id || "composite_edit").replace(/[^A-Za-z0-9_-]/g, "_");
  const isBuiltin = isBuiltinMetaWidgetId(baseRaw);
  let targetId = isBuiltin ? `${baseRaw}_custom` : baseRaw;
  if (isBuiltin && (existingIds.has(targetId) || isBuiltinMetaWidgetId(targetId))) {
    for (let n = 2; n < 1000; n++) {
      const cand = `${baseRaw}_custom_${n}`.slice(0, MAX_WIDGET_ID_LEN);
      if (!existingIds.has(cand) && !isBuiltinMetaWidgetId(cand)) {
        targetId = cand;
        break;
      }
    }
  }
  const nodes: CompositeNode[] =
    widget.nodes && widget.nodes.length > 0
      ? (JSON.parse(JSON.stringify(widget.nodes)) as CompositeNode[])
      : [{ kind: "col", gap_px: 8, pad_px: 10 }];

  const defaultActions: Record<string, ButtonAction> = {};
  for (const n of nodes) {
    if (n.id && Object.prototype.hasOwnProperty.call(sceneActions, n.id)) {
      const act = sceneActions[n.id];
      if (act) {
        defaultActions[n.id] = JSON.parse(JSON.stringify(act)) as ButtonAction;
      }
    }
  }

  const tpl: MetaWidgetTemplate = {
    id: truncateUtf8Bytes(targetId, MAX_WIDGET_ID_LEN),
    name: truncateUtf8Bytes(sanitizeLuaComment(widget.label || targetId) || targetId, MAX_LABEL_LEN),
    description: `Edited from deck widget "${widget.id}"`,
    default_col_span: Math.max(1, Math.min(MAX_COLS_PER_TAB, widget.col_span)),
    default_row_span: Math.max(1, Math.min(MAX_ROWS_PER_TAB, widget.row_span)),
    bg_rgb: widget.bg_rgb ?? 0x000f_172a,
    fg_rgb: widget.fg_rgb ?? 0x00f8_fafc,
    nodes,
    default_actions: defaultActions,
    source: "user",
  };
  tpl.lua_code = generateLuaCode(tpl);
  return tpl;
}

// --- Instantiating a Meta-Widget Template onto a Deck Tab ---

function collectAllSceneWidgetIds(scene: SceneDocument): Set<string> {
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
  return used;
}

function makeUniqueSuffixedId(base: string, used: Set<string>): string {
  const clean = truncateUtf8Bytes(base.trim() || "node", MAX_WIDGET_ID_LEN) || "node";
  if (!used.has(clean)) {
    used.add(clean);
    return clean;
  }
  for (let n = 2; n < 10000; n++) {
    const suffix = `_${n}`;
    const maxBaseBytes = Math.max(1, MAX_WIDGET_ID_LEN - utf8ByteLen(suffix));
    const trimmedBase = truncateUtf8Bytes(clean, maxBaseBytes) || "n";
    const candidate = `${trimmedBase}${suffix}`;
    if (utf8ByteLen(candidate) <= MAX_WIDGET_ID_LEN && !used.has(candidate)) {
      used.add(candidate);
      return candidate;
    }
  }
  const tsSuffix = `_${Date.now()}`;
  const maxFallbackBytes = Math.max(1, MAX_WIDGET_ID_LEN - utf8ByteLen(tsSuffix));
  const fallback = `${truncateUtf8Bytes(clean, maxFallbackBytes) || "n"}${tsSuffix}`;
  used.add(fallback);
  return fallback;
}

export function findFirstFreeRect(
  tab: TabDef,
  rowSpan: number,
  colSpan: number
): { row: number; col: number } {
  const rows = Math.max(1, tab.rows);
  const cols = Math.max(1, tab.cols);
  const occupied: boolean[][] = Array.from({ length: rows }, () =>
    Array.from({ length: cols }, () => false)
  );
  for (const w of tab.widgets) {
    for (let r = w.row; r < w.row + w.row_span; r++) {
      const rowArr = occupied[r];
      if (!rowArr) continue;
      for (let c = w.col; c < w.col + w.col_span; c++) {
        if (c >= 0 && c < cols) {
          rowArr[c] = true;
        }
      }
    }
  }

  for (let r = 0; r <= rows - rowSpan; r++) {
    for (let c = 0; c <= cols - colSpan; c++) {
      let fits = true;
      for (let dr = 0; dr < rowSpan && fits; dr++) {
        const rowArr = occupied[r + dr];
        for (let dc = 0; dc < colSpan; dc++) {
          if (rowArr?.[c + dc]) {
            fits = false;
            break;
          }
        }
      }
      if (fits) {
        return { row: r, col: c };
      }
    }
  }
  return { row: 0, col: 0 };
}

export function instantiateMetaWidgetForScene(
  scene: SceneDocument,
  activeTab: TabDef,
  tpl: MetaWidgetTemplate,
  targetCell?: { readonly row: number; readonly col: number }
): { readonly ok: true; readonly widget: WidgetDef } | { readonly ok: false; readonly error: string } {
  if (activeTab.widgets.length >= MAX_WIDGETS_PER_TAB) {
    return {
      ok: false,
      error: `Tab "${activeTab.id}" already has ${MAX_WIDGETS_PER_TAB} widgets (maximum).`,
    };
  }
  if (tpl.nodes.length < 1 || tpl.nodes.length > MAX_NODES_PER_COMPOSITE) {
    return {
      ok: false,
      error: `Meta-widget "${tpl.id}" must have 1..=${MAX_NODES_PER_COMPOSITE} nodes.`,
    };
  }

  let existingCompositeNodes = 0;
  for (const w of activeTab.widgets) {
    if (w.kind === "composite" && w.nodes) {
      existingCompositeNodes += w.nodes.length;
    }
  }
  if (existingCompositeNodes + tpl.nodes.length > MAX_COMPOSITE_NODES_PER_TAB) {
    return {
      ok: false,
      error: `Adding "${tpl.name}" (${tpl.nodes.length} nodes) would exceed the tab limit of ${MAX_COMPOSITE_NODES_PER_TAB} composite nodes (currently ${existingCompositeNodes}).`,
    };
  }

  const colSpan = Math.max(1, Math.min(activeTab.cols, tpl.default_col_span));
  const rowSpan = Math.max(1, Math.min(activeTab.rows, tpl.default_row_span));
  const cell = targetCell
    ? {
        row: Math.max(0, Math.min(activeTab.rows - rowSpan, targetCell.row)),
        col: Math.max(0, Math.min(activeTab.cols - colSpan, targetCell.col)),
      }
    : findFirstFreeRect(activeTab, rowSpan, colSpan);

  const usedIds = collectAllSceneWidgetIds(scene);
  const widgetId = makeUniqueSuffixedId(tpl.id, usedIds);

  const idRemap = new Map<string, string>();
  const clonedNodes: CompositeNode[] = tpl.nodes.map((rawNode, idx) => {
    const clean = normalizeCompositeNode(rawNode, idx === 0);
    if (clean.id) {
      const origId = clean.id;
      const uniqueSubId = makeUniqueSuffixedId(origId, usedIds);
      clean.id = uniqueSubId;
      idRemap.set(origId, uniqueSubId);
    }
    return clean;
  });

  if (tpl.default_actions) {
    const validTabIds = new Set(scene.tabs.map((t) => t.id));
    for (const [origKey, act] of Object.entries(tpl.default_actions)) {
      const mappedKey = idRemap.get(origKey);
      if (!mappedKey) {
        continue;
      }
      const clonedAct = JSON.parse(JSON.stringify(act)) as ButtonAction;
      if (clonedAct.action === "switch_tab" && !validTabIds.has(clonedAct.tab_id)) {
        clonedAct.tab_id = scene.tabs[0]?.id ?? activeTab.id;
      }
      scene.actions[mappedKey] = clonedAct;
    }
  }

  const widget: WidgetDef = {
    id: widgetId,
    kind: "composite",
    label: tpl.name || tpl.id,
    sublabel: null,
    row: cell.row,
    col: cell.col,
    row_span: rowSpan,
    col_span: colSpan,
    bg_rgb: tpl.bg_rgb ?? 0x000f_172a,
    fg_rgb: tpl.fg_rgb ?? 0x00f8_fafc,
    min_value: null,
    max_value: null,
    value: null,
    long_press_ms: null,
    nodes: clonedNodes,
    template_id: tpl.id,
  };

  activeTab.widgets.push(widget);
  return { ok: true, widget };
}

// --- Tree Unflatten / Re-Flatten Engine (Guarantees Valid Flat Pre-Order Invariants) ---

interface TreeEntry {
  readonly node: CompositeNode;
  readonly origIdx: number;
  readonly children: TreeEntry[];
}

function unflattenNodes(nodes: readonly CompositeNode[]): TreeEntry | null {
  if (nodes.length === 0) {
    return null;
  }
  const entries: TreeEntry[] = nodes.map((n, idx) => ({
    node: n,
    origIdx: idx,
    children: [],
  }));
  const root = entries[0];
  if (!root) {
    return null;
  }
  for (let i = 1; i < entries.length; i++) {
    const entry = entries[i];
    if (!entry) continue;
    const p = entry.node.parent_idx;
    if (typeof p === "number" && p >= 0 && p < i) {
      entries[p]?.children.push(entry);
    } else {
      root.children.push(entry);
    }
  }
  return root;
}

function flattenTree(
  root: TreeEntry,
  trackedEntry: TreeEntry | null
): { readonly nodes: CompositeNode[]; readonly trackedNewIdx: number } {
  const out: CompositeNode[] = [];
  let trackedNewIdx = 0;

  const visit = (entry: TreeEntry, parentFlatIdx: number | null): void => {
    const myIdx = out.length;
    if (entry === trackedEntry) {
      trackedNewIdx = myIdx;
    }
    const copy: CompositeNode = { ...entry.node };
    if (parentFlatIdx === null) {
      delete copy.parent_idx;
    } else {
      copy.parent_idx = parentFlatIdx;
    }
    out.push(copy);
    for (const child of entry.children) {
      visit(child, myIdx);
    }
  };

  visit(root, null);
  return { nodes: out, trackedNewIdx };
}

function computeDepths(nodes: readonly CompositeNode[]): number[] {
  const depths: number[] = [];
  for (let i = 0; i < nodes.length; i++) {
    if (i === 0) {
      depths.push(0);
    } else {
      const p = nodes[i]?.parent_idx;
      if (typeof p === "number" && p >= 0 && p < i) {
        depths.push((depths[p] ?? 0) + 1);
      } else {
        depths.push(1);
      }
    }
  }
  return depths;
}

function subtreeMaxHeight(entry: TreeEntry): number {
  if (entry.children.length === 0) {
    return 0;
  }
  let best = 0;
  for (const child of entry.children) {
    best = Math.max(best, 1 + subtreeMaxHeight(child));
  }
  return best;
}

function findEntryByOrigIdx(root: TreeEntry, origIdx: number): TreeEntry | null {
  if (root.origIdx === origIdx) {
    return root;
  }
  for (const c of root.children) {
    const found = findEntryByOrigIdx(c, origIdx);
    if (found) return found;
  }
  return null;
}

function findParentOfEntry(root: TreeEntry, target: TreeEntry): TreeEntry | null {
  for (const c of root.children) {
    if (c === target) {
      return root;
    }
    const nested = findParentOfEntry(c, target);
    if (nested) return nested;
  }
  return null;
}

function isDescendantOrSelf(ancestor: TreeEntry, candidate: TreeEntry): boolean {
  if (ancestor === candidate) return true;
  for (const c of ancestor.children) {
    if (isDescendantOrSelf(c, candidate)) return true;
  }
  return false;
}

function collectSubtreeIds(entry: TreeEntry, out: Set<string>): void {
  if (entry.node.id) {
    out.add(entry.node.id);
  }
  for (const c of entry.children) {
    collectSubtreeIds(c, out);
  }
}

function defaultNodeForKind(kind: CompositeNodeKind, usedIds: ReadonlySet<string>): CompositeNode {
  const nextUnique = (prefix: string): string => {
    for (let i = 1; i < 1000; i++) {
      const cand = `${prefix}_${i}`;
      if (!usedIds.has(cand)) return cand;
    }
    return `${prefix}_${Date.now()}`;
  };

  switch (kind) {
    case "row":
      return { kind: "row", gap_px: 6, grow: 1 };
    case "col":
      return { kind: "col", gap_px: 6, grow: 1 };
    case "button":
      return {
        kind: "button",
        id: nextUnique("btn"),
        text: "Button",
        grow: 1,
        bg_rgb: 0x0025_63eb,
        fg_rgb: 0x00f8_fafc,
        font_size: 16,
      };
    case "slider":
      return {
        kind: "slider",
        id: nextUnique("slider"),
        grow: 1,
        vertical: false,
        bg_rgb: 0x001e_293b,
        fg_rgb: 0x0038_bdf8,
        value: 500,
        min_value: 0,
        max_value: 1000,
      };
    case "label":
      return {
        kind: "label",
        id: nextUnique("lbl"),
        text: "Label",
        font_size: 16,
        fg_rgb: 0x00f8_fafc,
      };
    case "image":
      return {
        kind: "image",
        id: nextUnique("img"),
        w_px: 64,
        h_px: 64,
        bg_rgb: 0x001e_293b,
      };
    case "bar":
      return {
        kind: "bar",
        id: nextUnique("bar"),
        h_px: 10,
        bg_rgb: 0x001e_293b,
        fg_rgb: 0x0022_c55e,
        value: 650,
        min_value: 0,
        max_value: 1000,
      };
    case "spacer":
      return { kind: "spacer", grow: 1 };
  }
}

// --- Primitive Palette & Action Metadata ---

interface PaletteSpec {
  readonly kind: CompositeNodeKind;
  readonly label: string;
  readonly badge: string;
  readonly category: "Container" | "Interactive" | "Display" | "Layout";
}

const PRIMITIVE_PALETTE: readonly PaletteSpec[] = [
  { kind: "row", label: "Row", badge: "ROW", category: "Container" },
  { kind: "col", label: "Column", badge: "COL", category: "Container" },
  { kind: "button", label: "Button", badge: "BTN", category: "Interactive" },
  { kind: "slider", label: "Slider", badge: "SLD", category: "Interactive" },
  { kind: "label", label: "Label", badge: "LBL", category: "Display" },
  { kind: "image", label: "Image", badge: "IMG", category: "Display" },
  { kind: "bar", label: "Progress Bar", badge: "BAR", category: "Display" },
  { kind: "spacer", label: "Spacer", badge: "SPC", category: "Layout" },
];

const SPAN_PRESETS: ReadonlyArray<readonly [number, number, string]> = [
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

type StudioActionKind =
  | "none"
  | "media"
  | "volume_slider"
  | "volume_step"
  | "volume_set"
  | "volume_mute_toggle"
  | "named_hotkey"
  | "switch_tab"
  | "cycle_target"
  | "release_all"
  | "custom";

const STUDIO_MEDIA_OPTIONS: ReadonlyArray<readonly [MediaCmd, string]> = [
  ["play_pause", "Play / Pause"],
  ["play", "Play"],
  ["pause", "Pause"],
  ["stop", "Stop"],
  ["next", "Next Track"],
  ["previous", "Previous Track"],
  ["mute_toggle", "Mute Toggle"],
];

const STUDIO_HOTKEY_PRESETS: readonly string[] = [
  "edit.copy",
  "edit.paste",
  "edit.undo",
  "edit.save",
  "obs.toggle_mute",
  "obs.toggle_record",
];

function classifyStudioAction(action: ButtonAction | undefined): StudioActionKind {
  if (!action) return "none";
  switch (action.action) {
    case "volume_slider":
      return "volume_slider";
    case "switch_tab":
      return "switch_tab";
    case "cycle_target":
      return "cycle_target";
    case "agent":
      switch (action.type) {
        case "media":
          return action.data === "mute_toggle" ? "volume_mute_toggle" : "media";
        case "volume_step":
          return "volume_step";
        case "volume_set":
          return "volume_set";
        case "named_hotkey":
          return "named_hotkey";
        case "release_all":
          return "release_all";
        default:
          return "custom";
      }
    default:
      return "custom";
  }
}

function defaultStudioAction(
  kind: StudioActionKind,
  sceneTabs: readonly TabDef[]
): ButtonAction | undefined {
  switch (kind) {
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
    case "volume_mute_toggle":
      return { action: "agent", type: "media", data: "mute_toggle" };
    case "named_hotkey":
      return {
        action: "agent",
        type: "named_hotkey",
        data: { id: "edit.copy", press_or_tap: "tap" },
      };
    case "switch_tab":
      return { action: "switch_tab", tab_id: sceneTabs[0]?.id ?? "main" };
    case "cycle_target":
      return { action: "cycle_target" };
    case "release_all":
      return { action: "agent", type: "release_all" };
    case "custom":
      return undefined;
  }
}

function volumeTargetKind(t: VolumeTarget): "master" | "app" {
  return t === "master" ? "master" : "app";
}

function volumeTargetApp(t: VolumeTarget): string {
  return t === "master" ? "" : t.app;
}

// --- Meta-Widget Studio View ---

export interface MetaWidgetStudioCallbacks {
  readonly onSaveMetaWidget: (id: string, template: MetaWidgetTemplate) => Promise<MetaWidgetTemplate>;
  readonly onDeleteMetaWidget: (id: string) => Promise<void>;
  readonly onAddToActiveDeckTab: (template: MetaWidgetTemplate) => void;
  readonly onDirtyStateChanged?: (dirty: boolean) => void;
}

export interface MetaWidgetStudioProps {
  readonly templates: readonly MetaWidgetTemplate[];
  readonly assets: readonly AssetMetadata[];
  readonly sceneTabs: readonly TabDef[];
  readonly connected: boolean;
  readonly saveBusy: boolean;
  readonly deleteBusyId: string | null;
  readonly iconService: IconService;
}

const CELL_STAGE_W = 148;
const CELL_STAGE_H = 114;

export class MetaWidgetStudioView {
  private readonly callbacks: MetaWidgetStudioCallbacks;
  private props: MetaWidgetStudioProps;

  private draft: MetaWidgetTemplate;
  private baselineJson: string;
  private draftGen = 0;
  private selectedNodeIdx = 0;
  private previewActiveState = false;
  private studioError: string | null = null;
  private studioNotice: string | null = null;

  // Split pane sizes (px)
  private leftPaneW = 248;
  private rightPaneW = 356;
  private treePaneH = 210;
  private luaPaneH = 190;

  // Persistent DOM mounts
  private readonly layoutEl: HTMLDivElement;
  private readonly leftPane: HTMLElement;
  private readonly paletteMount: HTMLDivElement;
  private readonly libraryMount: HTMLDivElement;
  private readonly topbarMount: HTMLDivElement;
  private readonly errorMount: HTMLDivElement;
  private readonly stageMount: HTMLDivElement;
  private readonly activePreviewBtn: HTMLButtonElement;
  private readonly treePanelEl: HTMLElement;
  private readonly treeMount: HTMLDivElement;
  private readonly inspectorMount: HTMLElement;
  private readonly luaCardEl: HTMLElement;
  private readonly luaCodeEl: HTMLElement;
  private readonly luaCopyBtn: HTMLButtonElement;

  // Live-updated header badges (updated on keystroke without losing input focus)
  private nodeCountBadge: HTMLSpanElement | null = null;
  private saveBtnEl: HTMLButtonElement | null = null;

  constructor(
    container: HTMLElement,
    initialProps: MetaWidgetStudioProps,
    callbacks: MetaWidgetStudioCallbacks
  ) {
    this.props = initialProps;
    this.callbacks = callbacks;

    const initialTpl = initialProps.templates[0] ?? createBuiltinMetaWidgetTemplates()[0];
    this.draft = initialTpl
      ? cloneMetaWidgetTemplate(initialTpl)
      : createBlankMetaWidgetTemplate(new Set());
    if (!this.draft.default_actions) {
      this.draft.default_actions = {};
    }
    this.baselineJson = JSON.stringify(this.draft);

    const root = el("div", "studio-root");
    const layout = el("div", "studio-layout");
    this.layoutEl = layout;

    const applyHorizontalColumns = (): void => {
      layout.style.setProperty("--studio-left-w", `${this.leftPaneW}px`);
      layout.style.setProperty("--studio-right-w", `${this.rightPaneW}px`);
    };
    applyHorizontalColumns();

    // --- Left Pane (scrollable: Primitive Palette + Meta-Widget Library) ---
    this.leftPane = el("aside", "studio-left-pane studio-scroll-pane");
    this.leftPane.setAttribute("aria-label", "Primitive Palette and Meta-Widget Library");

    const paletteCard = el("section", "studio-card");
    const palHead = el("div", "studio-card-head");
    palHead.append(
      el("span", "inspector-section-title", "Primitive Palette"),
      el("span", "studio-hint-pill", "Drag / Click")
    );
    this.paletteMount = el("div", "studio-palette-grid");
    paletteCard.append(palHead, this.paletteMount);

    const libCard = el("section", "studio-card");
    const libHead = el("div", "studio-card-head");
    libHead.appendChild(el("span", "inspector-section-title", "Library"));
    const newBtn = el("button", "btn btn-xs btn-primary", "+ New");
    newBtn.type = "button";
    newBtn.addEventListener("click", () => {
      const existingIds = new Set(this.props.templates.map((t) => t.id));
      this.loadTemplateIntoDraft(createBlankMetaWidgetTemplate(existingIds), false);
    });
    libHead.appendChild(newBtn);
    this.libraryMount = el("div", "studio-library-list");
    libCard.append(libHead, this.libraryMount);

    this.leftPane.append(paletteCard, libCard);

    // --- Center Column (Topbar + Live Interactive Flexbox Preview Stage + Splitter + Scrollable Node Tree) ---
    const centerPane = el("div", "studio-center-pane");

    this.topbarMount = el("div", "studio-topbar");
    this.errorMount = el("div", "studio-error-mount");

    const centerSplitBody = el("div", "studio-center-split");

    const stagePanel = el("section", "studio-stage-panel");
    const stageHead = el("div", "studio-subpanel-head");
    const stageHeadLeft = el("div", "studio-subpanel-head-left");
    stageHeadLeft.append(
      el("span", "inspector-section-title", "Live Flexbox Stage"),
      el("span", "mono-label studio-stage-hint", "Drag nodes to reorder · Drop primitives onto containers")
    );
    this.activePreviewBtn = el("button", "btn btn-xs btn-ghost active-state-toggle", "Preview Active State");
    this.activePreviewBtn.type = "button";
    this.activePreviewBtn.setAttribute("aria-pressed", "false");
    this.activePreviewBtn.title = "Toggle preview between Default and Active icons/labels/colors";
    this.activePreviewBtn.addEventListener("click", () => {
      this.previewActiveState = !this.previewActiveState;
      this.activePreviewBtn.setAttribute("aria-pressed", this.previewActiveState ? "true" : "false");
      this.activePreviewBtn.classList.toggle("active", this.previewActiveState);
      this.activePreviewBtn.textContent = this.previewActiveState
        ? "Active State: ON"
        : "Preview Active State";
      this.renderStage();
    });
    stageHead.append(stageHeadLeft, this.activePreviewBtn);
    this.stageMount = el("div", "studio-stage-wrap studio-scroll-pane");
    stagePanel.append(stageHead, this.stageMount);

    this.treePanelEl = el("section", "studio-tree-card");
    this.treePanelEl.style.height = `${this.treePaneH}px`;
    const treeHead = el("div", "studio-subpanel-head");
    treeHead.append(
      el("span", "inspector-section-title", "Composite Node Tree"),
      el("span", "mono-label studio-stage-hint", "Drag to reorder/reparent · max 24 nodes · depth 4")
    );
    this.treeMount = el("div", "studio-tree-panel studio-scroll-pane");
    this.treePanelEl.append(treeHead, this.treeMount);

    const centerHSplit = createSplitHandle({
      orientation: "horizontal",
      direction: -1,
      minPx: 110,
      maxPx: () => Math.max(110, centerSplitBody.clientHeight - 248),
      defaultPx: 210,
      getSize: () => this.treePaneH,
      setSize: (px) => {
        this.treePaneH = px;
        this.treePanelEl.style.height = `${px}px`;
      },
      ariaLabel: "Resize Studio Stage and Node Tree",
    });

    centerSplitBody.append(stagePanel, centerHSplit, this.treePanelEl);
    centerPane.append(this.topbarMount, this.errorMount, centerSplitBody);

    // --- Right Pane (Selected Primitive Inspector + Splitter + Generated Lua 5.4 Preview) ---
    const rightPane = el("aside", "studio-right-pane");
    rightPane.setAttribute("aria-label", "Primitive Inspector and Lua 5.4 Code Generator");

    this.inspectorMount = el("section", "studio-card studio-inspector-card studio-scroll-pane");

    this.luaCardEl = el("section", "studio-card studio-lua-card");
    this.luaCardEl.style.height = `${this.luaPaneH}px`;
    const luaHead = el("div", "studio-card-head");
    luaHead.appendChild(el("span", "inspector-section-title", "Generated Lua 5.4 Preview"));
    this.luaCopyBtn = el("button", "btn btn-xs btn-ghost", "Copy Lua");
    this.luaCopyBtn.type = "button";
    this.luaCopyBtn.addEventListener("click", () => {
      void copyToClipboard(generateLuaCode(this.draft)).then((ok) => {
        this.luaCopyBtn.textContent = ok ? "Copied!" : "Copy failed";
        window.setTimeout(() => {
          this.luaCopyBtn.textContent = "Copy Lua";
        }, 1600);
      });
    });
    luaHead.appendChild(this.luaCopyBtn);

    const luaPre = el("pre", "studio-lua-pre studio-scroll-pane");
    this.luaCodeEl = el("code", "studio-lua-code");
    luaPre.appendChild(this.luaCodeEl);
    this.luaCardEl.append(luaHead, luaPre);

    const rightHSplit = createSplitHandle({
      orientation: "horizontal",
      direction: -1,
      minPx: 120,
      maxPx: () => Math.max(120, rightPane.clientHeight - 168),
      defaultPx: 190,
      getSize: () => this.luaPaneH,
      setSize: (px) => {
        this.luaPaneH = px;
        this.luaCardEl.style.height = `${px}px`;
      },
      ariaLabel: "Resize Studio Inspector and Lua Preview",
    });

    rightPane.append(this.inspectorMount, rightHSplit, this.luaCardEl);

    const leftVSplit = createSplitHandle({
      orientation: "vertical",
      direction: 1,
      minPx: 190,
      maxPx: () => Math.max(190, this.layoutEl.clientWidth - this.rightPaneW - 360 - 16),
      defaultPx: 248,
      getSize: () => this.leftPaneW,
      setSize: (px) => {
        this.leftPaneW = px;
        applyHorizontalColumns();
      },
      ariaLabel: "Resize Studio Left Sidebar",
    });

    const rightVSplit = createSplitHandle({
      orientation: "vertical",
      direction: -1,
      minPx: 280,
      maxPx: () => Math.max(280, this.layoutEl.clientWidth - this.leftPaneW - 360 - 16),
      defaultPx: 356,
      getSize: () => this.rightPaneW,
      setSize: (px) => {
        this.rightPaneW = px;
        applyHorizontalColumns();
      },
      ariaLabel: "Resize Studio Right Inspector",
    });

    layout.append(this.leftPane, leftVSplit, centerPane, rightVSplit, rightPane);
    root.appendChild(layout);
    container.replaceChildren(root);

    if (typeof ResizeObserver !== "undefined") {
      const clampOnResize = (): void => {
        const w = this.layoutEl.clientWidth;
        if (w > 0) {
          const maxLeft = Math.max(190, w - this.rightPaneW - 360 - 16);
          if (this.leftPaneW > maxLeft) {
            this.leftPaneW = maxLeft;
          }
          const maxRight = Math.max(280, w - this.leftPaneW - 360 - 16);
          if (this.rightPaneW > maxRight) {
            this.rightPaneW = maxRight;
          }
          applyHorizontalColumns();
        }
        const centerH = centerSplitBody.clientHeight;
        if (centerH > 0) {
          const maxTree = Math.max(110, centerH - 248);
          if (this.treePaneH > maxTree) {
            this.treePaneH = maxTree;
            this.treePanelEl.style.height = `${this.treePaneH}px`;
          }
        }
        const rightH = rightPane.clientHeight;
        if (rightH > 0) {
          const maxLua = Math.max(120, rightH - 168);
          if (this.luaPaneH > maxLua) {
            this.luaPaneH = maxLua;
            this.luaCardEl.style.height = `${this.luaPaneH}px`;
          }
        }
      };
      const ro = new ResizeObserver(clampOnResize);
      ro.observe(this.layoutEl);
      ro.observe(centerSplitBody);
      ro.observe(rightPane);
    }

    this.renderPalette();
    this.renderAll();
  }

  isDirty(): boolean {
    return JSON.stringify(this.draft) !== this.baselineJson;
  }

  /**
   * Updates props from HubConsoleApp (library list, cached assets, scene tabs, busy flags)
   * without overwriting the user's unsaved studio draft.
   */
  updateProps(nextProps: MetaWidgetStudioProps): void {
    const prevTemplates = this.props.templates;
    const prevConnected = this.props.connected;
    const connectedChanged = prevConnected !== nextProps.connected;
    const templatesChanged = prevTemplates !== nextProps.templates;
    const assetsChanged = this.props.assets !== nextProps.assets;
    const tabsChanged = this.props.sceneTabs !== nextProps.sceneTabs;
    this.props = nextProps;
    let draftReplaced = false;
    // If studio was clean and Hub templates arrived/changed (even if count stays 3), sync matching template
    if (!this.isDirty() && (templatesChanged || (connectedChanged && nextProps.connected))) {
      const match = nextProps.templates.find((t) => t.id === this.draft.id);
      if (match && JSON.stringify(match) !== JSON.stringify(this.draft)) {
        this.draftGen++;
        this.draft = cloneMetaWidgetTemplate(match);
        if (!this.draft.default_actions) this.draft.default_actions = {};
        this.baselineJson = JSON.stringify(this.draft);
        this.selectedNodeIdx = Math.min(
          this.selectedNodeIdx,
          Math.max(0, this.draft.nodes.length - 1)
        );
        draftReplaced = true;
      }
    }
    this.renderLibrary();
    if (draftReplaced) {
      this.renderAll();
    } else {
      this.updateTopbarBadgesOnly();
      this.renderErrorBanner();
      if (connectedChanged && nextProps.connected) {
        this.props.iconService.clearFailedIcons();
        this.renderStage();
        this.renderInspector();
      } else if (assetsChanged || tabsChanged || connectedChanged) {
        this.renderInspector();
      }
    }
  }

  /**
   * Loads an arbitrary MetaWidgetTemplate into the Studio editor (e.g. from "Edit in Studio"
   * in the Deck Editor or cloning a library item).
   */
  loadTemplateIntoDraft(tpl: MetaWidgetTemplate, markAsSavedBaseline: boolean): void {
    this.draftGen++;
    this.draft = cloneMetaWidgetTemplate(tpl);
    if (!this.draft.default_actions) {
      this.draft.default_actions = {};
    }
    if (this.draft.nodes.length === 0) {
      this.draft.nodes = [{ kind: "col", gap_px: 8, pad_px: 10 }];
    }
    this.selectedNodeIdx = 0;
    this.studioError = null;
    this.studioNotice = null;
    this.baselineJson = markAsSavedBaseline ? JSON.stringify(this.draft) : "";
    this.callbacks.onDirtyStateChanged?.(this.isDirty());
    this.renderAll();
  }

  private renderAll(): void {
    this.renderLibrary();
    this.renderTopbar();
    this.renderErrorBanner();
    this.renderStage();
    this.renderTree();
    this.renderInspector();
    this.renderLuaPreview();
  }

  /**
   * Lightweight update while typing inside inspector or topbar inputs so keyboard focus stays intact.
   */
  private notifyLightEdit(): void {
    this.draftGen++;
    this.studioNotice = null;
    this.callbacks.onDirtyStateChanged?.(this.isDirty());
    this.updateTopbarBadgesOnly();
    this.renderErrorBanner();
    this.renderStage();
    this.renderTree();
    this.renderLuaPreview();
  }

  private updateTopbarBadgesOnly(): void {
    if (this.nodeCountBadge) {
      const count = this.draft.nodes.length;
      this.nodeCountBadge.textContent = `${count} / ${MAX_NODES_PER_COMPOSITE} nodes`;
      this.nodeCountBadge.className =
        count > MAX_NODES_PER_COMPOSITE
          ? "tag danger"
          : count >= 20
            ? "tag warn"
            : "tag usb";
    }
    if (this.saveBtnEl) {
      const isBuiltin = isBuiltinMetaWidgetId(this.draft.id.trim());
      this.saveBtnEl.disabled = this.props.saveBusy || !this.props.connected || isBuiltin;
      this.saveBtnEl.textContent = this.props.saveBusy
        ? "Saving…"
        : isBuiltin
          ? "Built-in (Clone to Save)"
          : "Save Meta-Widget";
    }
  }

  // --- Left Pane: Primitive Palette ---

  private renderPalette(): void {
    this.paletteMount.replaceChildren();

    PRIMITIVE_PALETTE.forEach((spec) => {
      const btn = el("button", `studio-palette-item cat-${spec.category.toLowerCase()}`);
      btn.type = "button";
      btn.draggable = true;
      btn.title = `Click to add ${spec.label} into selected container, or drag onto a Row/Col container`;

      const badge = el("span", "studio-prim-badge", spec.badge);
      const textWrap = el("div", "studio-prim-meta");
      textWrap.append(
        el("span", "studio-prim-name", spec.label),
        el("span", "studio-prim-cat", spec.category)
      );
      btn.append(badge, textWrap);

      btn.addEventListener("dragstart", (evt) => {
        if (evt.dataTransfer) {
          evt.dataTransfer.effectAllowed = "copy";
          evt.dataTransfer.setData("application/x-cyd-primitive", spec.kind);
          evt.dataTransfer.setData("text/plain", spec.kind);
        }
        btn.classList.add("dragging");
      });
      btn.addEventListener("dragend", () => {
        btn.classList.remove("dragging");
      });

      btn.addEventListener("click", () => {
        const targetContainer = this.resolveTargetContainerIdx();
        this.insertPrimitiveIntoContainer(targetContainer, spec.kind);
      });

      this.paletteMount.appendChild(btn);
    });
  }

  private resolveTargetContainerIdx(): number {
    const selected = this.draft.nodes[this.selectedNodeIdx];
    if (selected && (selected.kind === "row" || selected.kind === "col")) {
      return this.selectedNodeIdx;
    }
    if (selected && typeof selected.parent_idx === "number" && selected.parent_idx >= 0) {
      const parent = this.draft.nodes[selected.parent_idx];
      if (parent && (parent.kind === "row" || parent.kind === "col")) {
        return selected.parent_idx;
      }
    }
    return 0;
  }

  // --- Left Pane: Meta-Widget Library ---

  private renderLibrary(): void {
    this.libraryMount.replaceChildren();

    if (this.props.templates.length === 0) {
      this.libraryMount.appendChild(
        el("div", "empty-state", "No meta-widget templates loaded yet.")
      );
      return;
    }

    const existingIds = new Set(this.props.templates.map((t) => t.id));

    this.props.templates.forEach((tpl) => {
      const isActive = tpl.id === this.draft.id;
      const item = el("div", `studio-lib-item${isActive ? " active" : ""}`);

      const mainBtn = el("button", "studio-lib-select-btn");
      mainBtn.type = "button";
      mainBtn.addEventListener("click", () => {
        this.loadTemplateIntoDraft(tpl, true);
      });

      const headRow = el("div", "studio-lib-head");
      headRow.appendChild(el("span", "studio-lib-name", tpl.name));

      const pills = el("div", "studio-lib-pills");
      const srcClass =
        tpl.source === "builtin" ? "usb" : tpl.source === "lua" ? "wifi" : "ok";
      const srcLabel =
        tpl.source === "builtin" ? "BUILTIN" : tpl.source === "lua" ? "LUA" : "USER";
      pills.append(
        el("span", `tag ${srcClass}`, srcLabel),
        el("span", "tag", `${tpl.default_col_span}×${tpl.default_row_span}`)
      );
      headRow.appendChild(pills);

      const idLine = el("div", "studio-lib-id mono-val", `${tpl.id} · ${tpl.nodes.length} nodes`);
      mainBtn.append(headRow, idLine);
      if (tpl.description) {
        mainBtn.appendChild(el("div", "studio-lib-desc", tpl.description));
      }

      const actionsRow = el("div", "studio-lib-actions");

      const cloneBtn = el("button", "btn btn-xs btn-ghost", "Clone as Custom");
      cloneBtn.type = "button";
      cloneBtn.title = `Fork "${tpl.name}" into an editable custom template`;
      cloneBtn.addEventListener("click", (evt) => {
        evt.stopPropagation();
        const forked = cloneTemplateAsCustom(tpl, existingIds);
        this.loadTemplateIntoDraft(forked, false);
        this.studioNotice = `Cloned "${tpl.id}" as editable custom template "${forked.id}".`;
        this.renderErrorBanner();
      });
      actionsRow.appendChild(cloneBtn);

      if (tpl.source === "user") {
        const isDeleting = this.props.deleteBusyId === tpl.id;
        const delBtn = el(
          "button",
          "btn btn-xs btn-danger",
          isDeleting ? "Deleting…" : "Delete"
        );
        delBtn.type = "button";
        delBtn.disabled = isDeleting || !this.props.connected;
        delBtn.title = `DELETE /api/v1/meta-widgets/${tpl.id}`;
        delBtn.addEventListener("click", (evt) => {
          evt.stopPropagation();
          void this.callbacks.onDeleteMetaWidget(tpl.id);
        });
        actionsRow.appendChild(delBtn);
      }

      item.append(mainBtn, actionsRow);
      this.libraryMount.appendChild(item);
    });
  }

  // --- Center Top Bar ---

  private renderTopbar(): void {
    this.topbarMount.replaceChildren();
    const isBuiltin = isBuiltinMetaWidgetId(this.draft.id.trim());

    const row1 = el("div", "studio-topbar-row");

    // Template ID
    const idWrap = el("label", "inline-field");
    idWrap.appendChild(el("span", "inline-field-label", "ID"));
    const idInput = el("input", "studio-id-input");
    idInput.type = "text";
    idInput.maxLength = MAX_WIDGET_ID_LEN;
    idInput.value = this.draft.id;
    idInput.placeholder = "my_widget_id";
    idInput.spellcheck = false;
    idInput.addEventListener("input", () => {
      this.draft.id = idInput.value;
      this.notifyLightEdit();
    });
    idWrap.appendChild(idInput);

    // Template Name
    const nameWrap = el("label", "inline-field");
    nameWrap.appendChild(el("span", "inline-field-label", "Name"));
    const nameInput = el("input", "studio-name-input");
    nameInput.type = "text";
    nameInput.maxLength = MAX_LABEL_LEN;
    nameInput.value = this.draft.name;
    nameInput.placeholder = "Widget display name";
    nameInput.addEventListener("input", () => {
      this.draft.name = nameInput.value;
      this.notifyLightEdit();
    });
    nameWrap.appendChild(nameInput);

    // Node count badge
    const count = this.draft.nodes.length;
    const countBadge = el(
      "span",
      count > MAX_NODES_PER_COMPOSITE ? "tag danger" : count >= 20 ? "tag warn" : "tag usb",
      `${count} / ${MAX_NODES_PER_COMPOSITE} nodes`
    );
    this.nodeCountBadge = countBadge;

    // Granular span steppers (1..=MAX_COLS_PER_TAB × 1..=MAX_ROWS_PER_TAB) + rich quick presets
    const spanBar = el("div", "studio-span-bar");

    const makeSpanStepper = (
      label: string,
      val: number,
      maxVal: number,
      onApply: (n: number) => void
    ): HTMLElement => {
      const wrap = el("div", "inline-field");
      wrap.appendChild(el("span", "inline-field-label", label));
      const st = el("div", "num-stepper num-stepper-xs");
      const minus = el("button", "stepper-btn", "−");
      minus.type = "button";
      minus.disabled = val <= 1;
      const inp = el("input", "stepper-input");
      inp.type = "number";
      inp.min = "1";
      inp.max = String(maxVal);
      inp.value = String(val);
      const plus = el("button", "stepper-btn", "+");
      plus.type = "button";
      plus.disabled = val >= maxVal;

      const readCurrent = (): number => {
        const parsed = Number.parseInt(inp.value, 10);
        return Number.isInteger(parsed) ? parsed : val;
      };
      minus.addEventListener("click", () => onApply(Math.max(1, readCurrent() - 1)));
      plus.addEventListener("click", () => onApply(Math.min(maxVal, readCurrent() + 1)));
      inp.addEventListener("input", () => {
        const parsed = Number.parseInt(inp.value, 10);
        if (Number.isInteger(parsed) && parsed >= 1 && parsed <= maxVal) {
          minus.disabled = parsed <= 1;
          plus.disabled = parsed >= maxVal;
          this.draftGen++;
          if (label === "C") this.draft.default_col_span = parsed;
          else this.draft.default_row_span = parsed;
          this.callbacks.onDirtyStateChanged?.(this.isDirty());
          this.renderStage();
          this.renderLuaPreview();
        }
      });
      st.append(minus, inp, plus);
      wrap.appendChild(st);
      return wrap;
    };

    spanBar.append(
      makeSpanStepper("C", this.draft.default_col_span, MAX_COLS_PER_TAB, (n) => {
        this.draftGen++;
        this.draft.default_col_span = n;
        this.callbacks.onDirtyStateChanged?.(this.isDirty());
        this.renderTopbar();
        this.renderStage();
        this.renderLuaPreview();
      }),
      makeSpanStepper("R", this.draft.default_row_span, MAX_ROWS_PER_TAB, (n) => {
        this.draftGen++;
        this.draft.default_row_span = n;
        this.callbacks.onDirtyStateChanged?.(this.isDirty());
        this.renderTopbar();
        this.renderStage();
        this.renderLuaPreview();
      })
    );

    const spanGroup = el("div", "preset-chips studio-span-presets");
    spanGroup.setAttribute("role", "group");
    spanGroup.setAttribute("aria-label", "Meta-widget span presets");
    SPAN_PRESETS.forEach(([c, r, lbl]) => {
      const active = this.draft.default_col_span === c && this.draft.default_row_span === r;
      const btn = el("button", `preset-chip${active ? " active" : ""}`, lbl);
      btn.type = "button";
      btn.setAttribute("aria-pressed", active ? "true" : "false");
      btn.addEventListener("click", () => {
        this.draftGen++;
        this.draft.default_col_span = c;
        this.draft.default_row_span = r;
        this.callbacks.onDirtyStateChanged?.(this.isDirty());
        this.renderTopbar();
        this.renderStage();
        this.renderLuaPreview();
      });
      spanGroup.appendChild(btn);
    });
    spanBar.appendChild(spanGroup);

    row1.append(idWrap, nameWrap, countBadge, spanBar);

    // Row 2: Description + Card Colors + Primary Actions
    const row2 = el("div", "studio-topbar-row");

    const descWrap = el("label", "inline-field studio-desc-field");
    descWrap.appendChild(el("span", "inline-field-label", "Desc"));
    const descInput = el("input", "studio-desc-input");
    descInput.type = "text";
    descInput.maxLength = MAX_TEMPLATE_DESCRIPTION_LEN;
    descInput.value = this.draft.description;
    descInput.placeholder = "Short template description…";
    descInput.addEventListener("input", () => {
      this.draft.description = descInput.value;
      this.notifyLightEdit();
    });
    descWrap.appendChild(descInput);

    // Compact Card BG / FG color pickers
    const cardBgWrap = el("label", "inline-field");
    cardBgWrap.appendChild(el("span", "inline-field-label", "Card BG"));
    const cardBgPicker = el("input", "color-picker-xs");
    cardBgPicker.type = "color";
    cardBgPicker.value = rgbU32ToHex(this.draft.bg_rgb, 0x000f_172a);
    cardBgPicker.addEventListener("input", () => {
      const rgb = hexToRgbU32(cardBgPicker.value);
      if (rgb !== null) {
        this.draft.bg_rgb = rgb;
        this.notifyLightEdit();
      }
    });
    cardBgWrap.appendChild(cardBgPicker);

    const cardFgWrap = el("label", "inline-field");
    cardFgWrap.appendChild(el("span", "inline-field-label", "Card FG"));
    const cardFgPicker = el("input", "color-picker-xs");
    cardFgPicker.type = "color";
    cardFgPicker.value = rgbU32ToHex(this.draft.fg_rgb, DEFAULT_FG_RGB);
    cardFgPicker.addEventListener("input", () => {
      const rgb = hexToRgbU32(cardFgPicker.value);
      if (rgb !== null) {
        this.draft.fg_rgb = rgb;
        this.notifyLightEdit();
      }
    });
    cardFgWrap.appendChild(cardFgPicker);

    const actionBtns = el("div", "studio-topbar-actions");

    if (isBuiltin) {
      const forkBtn = el("button", "btn btn-sm btn-warn", "Clone as Custom");
      forkBtn.type = "button";
      forkBtn.title = "Built-in templates are immutable; clone to save your changes";
      forkBtn.addEventListener("click", () => {
        const existingIds = new Set(this.props.templates.map((t) => t.id));
        const forked = cloneTemplateAsCustom(this.draft, existingIds);
        this.loadTemplateIntoDraft(forked, false);
        this.studioNotice = `Forked built-in as "${forked.id}" — ready to save.`;
        this.renderErrorBanner();
      });
      actionBtns.appendChild(forkBtn);
    }

    const saveBtn = el(
      "button",
      "btn btn-sm btn-primary",
      this.props.saveBusy
        ? "Saving…"
        : isBuiltin
          ? "Built-in (Clone to Save)"
          : "Save Meta-Widget"
    );
    saveBtn.type = "button";
    saveBtn.disabled = this.props.saveBusy || !this.props.connected || isBuiltin;
    saveBtn.title = isBuiltin
      ? "Built-in template IDs cannot be overwritten; change ID or click Clone as Custom"
      : !this.props.connected
        ? "Connect to cyd-hub to save meta-widgets"
        : `PUT /api/v1/meta-widgets/${this.draft.id.trim()}`;
    saveBtn.addEventListener("click", () => {
      void this.handleSaveDraft();
    });
    this.saveBtnEl = saveBtn;

    const addToDeckBtn = el("button", "btn btn-sm btn-success", "Add to Active Deck Tab");
    addToDeckBtn.type = "button";
    addToDeckBtn.title = "Place this meta-widget onto the active Deck Editor tab";
    addToDeckBtn.addEventListener("click", () => {
      const errs = validateMetaWidgetTemplateClient(this.draft);
      if (errs.length > 0) {
        this.studioError = errs.join(" · ");
        this.renderErrorBanner();
        return;
      }
      this.studioError = null;
      this.callbacks.onAddToActiveDeckTab(prepareTemplateForPut(this.draft));
    });

    const copyLuaTopBtn = el("button", "btn btn-sm btn-ghost", "Copy Lua");
    copyLuaTopBtn.type = "button";
    copyLuaTopBtn.addEventListener("click", () => {
      void copyToClipboard(generateLuaCode(this.draft)).then((ok) => {
        copyLuaTopBtn.textContent = ok ? "Copied!" : "Copy failed";
        window.setTimeout(() => {
          copyLuaTopBtn.textContent = "Copy Lua";
        }, 1600);
      });
    });

    actionBtns.append(saveBtn, addToDeckBtn, copyLuaTopBtn);
    row2.append(descWrap, cardBgWrap, cardFgWrap, actionBtns);

    this.topbarMount.append(row1, row2);
  }

  private async handleSaveDraft(): Promise<void> {
    const trimmedId = this.draft.id.trim();
    if (isBuiltinMetaWidgetId(trimmedId)) {
      this.studioError = `Cannot overwrite built-in template "${trimmedId}". Click "Clone as Custom" or pick a custom ID.`;
      this.renderErrorBanner();
      return;
    }
    const errs = validateMetaWidgetTemplateClient(this.draft);
    if (errs.length > 0) {
      this.studioError = errs.join(" · ");
      this.renderErrorBanner();
      return;
    }
    this.studioError = null;
    this.studioNotice = null;
    const savedGen = this.draftGen;
    try {
      const payload = prepareTemplateForPut(this.draft);
      const saved = await this.callbacks.onSaveMetaWidget(payload.id, payload);
      if (this.draftGen === savedGen) {
        this.draft = cloneMetaWidgetTemplate(saved);
        if (!this.draft.default_actions) this.draft.default_actions = {};
        this.baselineJson = JSON.stringify(this.draft);
        this.studioNotice = `Saved meta-widget "${saved.id}" to cyd-hub.`;
        this.callbacks.onDirtyStateChanged?.(false);
        this.renderAll();
      } else {
        this.baselineJson = JSON.stringify(saved);
        this.studioNotice = `Saved "${saved.id}" to cyd-hub. Newer local edits were preserved — click "Save Meta-Widget" again to save them.`;
        this.callbacks.onDirtyStateChanged?.(this.isDirty());
        this.renderLibrary();
        this.renderErrorBanner();
        this.updateTopbarBadgesOnly();
      }
    } catch (err) {
      this.studioError = err instanceof Error ? err.message : String(err);
      this.renderErrorBanner();
    }
  }

  private renderErrorBanner(): void {
    this.errorMount.replaceChildren();
    const clientErrors = validateMetaWidgetTemplateClient(this.draft);

    if (this.studioError || clientErrors.length > 0) {
      const box = el("div", "editor-validation-banner");
      box.setAttribute("role", "alert");
      if (this.studioError) {
        const line = el("div", "editor-validation-line");
        line.append(el("strong", undefined, "Studio error: "), el("span", undefined, this.studioError));
        box.appendChild(line);
      }
      if (clientErrors.length > 0) {
        const line = el("div", "editor-validation-line");
        line.append(
          el("strong", undefined, "Template checks: "),
          el("span", undefined, clientErrors.join(" · "))
        );
        box.appendChild(line);
      }
      this.errorMount.appendChild(box);
    }

    if (this.studioNotice) {
      const note = el("div", "studio-notice-banner", this.studioNotice);
      note.setAttribute("role", "status");
      this.errorMount.appendChild(note);
    }
  }

  // --- Center Stage: Live Interactive Flexbox Preview ---

  private renderStage(): void {
    this.stageMount.replaceChildren();

    const widthPx = Math.max(1, this.draft.default_col_span) * CELL_STAGE_W;
    const heightPx = Math.max(1, this.draft.default_row_span) * CELL_STAGE_H;

    const frame = el("div", "studio-preview-frame");
    const sizeLabel = el(
      "div",
      "studio-preview-dims mono-val",
      `${this.draft.default_col_span}×${this.draft.default_row_span} cells · ${widthPx}×${heightPx} px preview`
    );

    const card = el("div", "studio-preview-card");
    card.style.width = `${widthPx}px`;
    card.style.height = `${heightPx}px`;
    card.style.backgroundColor = rgbU32ToHex(this.draft.bg_rgb, 0x000f_172a);
    card.style.color = rgbU32ToHex(this.draft.fg_rgb, DEFAULT_FG_RGB);

    // Allow dropping onto the card background as fallback to root container (0)
    card.addEventListener("dragover", (evt) => {
      const types = evt.dataTransfer?.types;
      if (!types) return;
      if (
        Array.from(types).includes("application/x-cyd-primitive") ||
        Array.from(types).includes("text/plain")
      ) {
        evt.preventDefault();
        if (evt.dataTransfer) evt.dataTransfer.dropEffect = "copy";
        card.classList.add("drop-hover");
      }
    });
    card.addEventListener("dragleave", (evt) => {
      if (evt.relatedTarget instanceof Node && card.contains(evt.relatedTarget)) {
        return;
      }
      card.classList.remove("drop-hover");
    });
    card.addEventListener("drop", (evt) => {
      evt.preventDefault();
      card.classList.remove("drop-hover");
      const kind = parseDraggedPrimitiveKind(evt.dataTransfer);
      if (kind) {
        this.insertPrimitiveIntoContainer(0, kind);
      }
    });

    const host = el("div", "studio-composite-host");
    renderCompositeNodeTree(host, this.draft.nodes, {
      scale: 0.9,
      interactive: true,
      selectedNodeIdx: this.selectedNodeIdx,
      defaultFgRgb: this.draft.fg_rgb,
      actions: this.draft.default_actions,
      iconService: this.props.iconService,
      previewActiveState: this.previewActiveState,
      onSelectNode: (idx) => {
        this.selectedNodeIdx = idx;
        this.renderStage();
        this.renderTree();
        this.renderInspector();
      },
      onDropPrimitive: (containerIdx, kind) => {
        this.insertPrimitiveIntoContainer(containerIdx, kind);
      },
      onDropPrimitiveRelative: (targetIdx, position, kind) => {
        this.insertPrimitiveRelative(targetIdx, position, kind);
      },
      onMoveNodeInto: (fromIdx, containerIdx) => {
        this.reparentNode(fromIdx, containerIdx);
      },
      onMoveNodeRelative: (fromIdx, targetIdx, position) => {
        this.reorderNodeRelative(fromIdx, targetIdx, position);
      },
    });

    card.appendChild(host);
    frame.append(sizeLabel, card);
    this.stageMount.appendChild(frame);
  }

  // --- Center Bottom: Scrollable Node Tree Panel ---

  private renderTree(): void {
    this.treeMount.replaceChildren();
    const nodes = this.draft.nodes;
    const depths = computeDepths(nodes);

    // Precompute sibling lists per parent so we know up/down eligibility
    const siblingsByParent = new Map<number, number[]>();
    for (let i = 1; i < nodes.length; i++) {
      const p = nodes[i]?.parent_idx;
      if (typeof p === "number" && p >= 0) {
        const list = siblingsByParent.get(p);
        if (list) {
          list.push(i);
        } else {
          siblingsByParent.set(p, [i]);
        }
      }
    }

    nodes.forEach((node, idx) => {
      const depth = depths[idx] ?? 0;
      const isRoot = idx === 0;
      const isContainer = node.kind === "row" || node.kind === "col";
      const isSelected = idx === this.selectedNodeIdx;
      const hasAction =
        Boolean(node.id) &&
        this.draft.default_actions !== undefined &&
        Object.prototype.hasOwnProperty.call(this.draft.default_actions, node.id as string);

      const row = el("div", `studio-tree-row${isSelected ? " selected" : ""}`);
      row.style.paddingLeft = `${8 + depth * 18}px`;
      row.draggable = !isRoot;

      if (!isRoot) {
        row.addEventListener("dragstart", (evt) => {
          if (evt.dataTransfer) {
            evt.dataTransfer.effectAllowed = "move";
            evt.dataTransfer.setData("application/x-cyd-tree-node", String(idx));
          }
          row.classList.add("dragging");
        });
        row.addEventListener("dragend", () => {
          row.classList.remove("dragging");
        });
      }

      // Accept palette drops OR tree-node drags with 3-zone intent (before / into / after)
      const clearTreeDropClasses = (): void => {
        row.classList.remove("tree-drop-target", "tree-drop-before", "tree-drop-after");
      };
      const computeTreeDropZone = (evt: DragEvent): "before" | "into" | "after" => {
        if (isRoot) return "into";
        const rect = row.getBoundingClientRect();
        const ratio = (evt.clientY - rect.top) / Math.max(1, rect.height);
        if (isContainer) {
          if (ratio < 0.25) return "before";
          if (ratio > 0.75) return "after";
          return "into";
        }
        return ratio < 0.5 ? "before" : "after";
      };

      row.addEventListener("dragover", (evt) => {
        const types = Array.from(evt.dataTransfer?.types ?? []);
        const isPalette =
          types.includes("application/x-cyd-primitive") || types.includes("text/plain");
        const isTreeMove = types.includes("application/x-cyd-tree-node");
        if (!isPalette && !isTreeMove) {
          return;
        }
        evt.preventDefault();
        evt.stopPropagation();
        if (evt.dataTransfer) {
          evt.dataTransfer.dropEffect = isTreeMove ? "move" : "copy";
        }
        clearTreeDropClasses();
        const zone = computeTreeDropZone(evt);
        if (zone === "into") row.classList.add("tree-drop-target");
        else if (zone === "before") row.classList.add("tree-drop-before");
        else row.classList.add("tree-drop-after");
      });
      row.addEventListener("dragleave", (evt) => {
        if (evt.relatedTarget instanceof Node && row.contains(evt.relatedTarget)) {
          return;
        }
        clearTreeDropClasses();
      });
      row.addEventListener("drop", (evt) => {
        evt.preventDefault();
        evt.stopPropagation();
        const zone = computeTreeDropZone(evt);
        clearTreeDropClasses();

        const draggedTreeRaw = evt.dataTransfer?.getData("application/x-cyd-tree-node");
        if (draggedTreeRaw) {
          const fromIdx = Number.parseInt(draggedTreeRaw, 10);
          if (Number.isInteger(fromIdx) && fromIdx > 0 && fromIdx !== idx) {
            if (zone === "into" && isContainer) {
              this.reparentNode(fromIdx, idx);
            } else if (!isRoot) {
              this.reorderNodeRelative(fromIdx, idx, zone === "after" ? "after" : "before");
            }
          }
          return;
        }

        const droppedKind = parseDraggedPrimitiveKind(evt.dataTransfer);
        if (droppedKind) {
          if (zone === "into" && isContainer) {
            this.insertPrimitiveIntoContainer(idx, droppedKind);
          } else if (!isRoot) {
            this.insertPrimitiveRelative(idx, zone === "after" ? "after" : "before", droppedKind);
          } else if (isContainer) {
            this.insertPrimitiveIntoContainer(idx, droppedKind);
          }
        }
      });

      const selectBtn = el("button", "studio-tree-select");
      selectBtn.type = "button";
      selectBtn.addEventListener("click", () => {
        this.selectedNodeIdx = idx;
        this.renderStage();
        this.renderTree();
        this.renderInspector();
      });

      const idxLabel = el("span", "studio-tree-idx mono-val", `#${idx}`);
      const kindPill = el("span", `studio-kind-pill kind-${node.kind}`, node.kind.toUpperCase());

      const summaryParts: string[] = [];
      if (node.id) summaryParts.push(`#${node.id}`);
      if (node.text) summaryParts.push(`"${node.text}"`);
      if (node.grow && node.grow > 0) summaryParts.push(`grow:${node.grow}`);
      if (node.vertical) summaryParts.push("vert");
      const summaryText = summaryParts.length > 0 ? summaryParts.join(" · ") : isRoot ? "(root)" : "";
      const summaryEl = el("span", "studio-tree-summary", summaryText);

      selectBtn.append(idxLabel, kindPill, summaryEl);
      if (hasAction) {
        const actTag = el("span", "studio-tree-act-badge", "ACT");
        actTag.title = `Bound action on ${node.id ?? ""}`;
        selectBtn.appendChild(actTag);
      }

      const controls = el("div", "studio-tree-controls");

      if (!isRoot && typeof node.parent_idx === "number") {
        const sibs = siblingsByParent.get(node.parent_idx) ?? [];
        const pos = sibs.indexOf(idx);

        const upBtn = el("button", "tree-ctrl-btn", "↑");
        upBtn.type = "button";
        upBtn.title = "Move up within parent";
        upBtn.disabled = pos <= 0;
        upBtn.addEventListener("click", (evt) => {
          evt.stopPropagation();
          this.moveNodeWithinParent(idx, -1);
        });

        const downBtn = el("button", "tree-ctrl-btn", "↓");
        downBtn.type = "button";
        downBtn.title = "Move down within parent";
        downBtn.disabled = pos === -1 || pos >= sibs.length - 1;
        downBtn.addEventListener("click", (evt) => {
          evt.stopPropagation();
          this.moveNodeWithinParent(idx, 1);
        });

        controls.append(upBtn, downBtn);
      }

      if (isContainer) {
        const addBtn = el("button", "tree-ctrl-btn add", "+");
        addBtn.type = "button";
        addBtn.title = `Add child Button into ${node.kind.toUpperCase()} #${idx}`;
        addBtn.disabled =
          nodes.length >= MAX_NODES_PER_COMPOSITE || depth >= MAX_COMPOSITE_DEPTH;
        addBtn.addEventListener("click", (evt) => {
          evt.stopPropagation();
          this.insertPrimitiveIntoContainer(idx, "button");
        });
        controls.appendChild(addBtn);
      }

      if (!isRoot) {
        const delBtn = el("button", "tree-ctrl-btn del", "×");
        delBtn.type = "button";
        delBtn.title = isContainer
          ? `Delete ${node.kind.toUpperCase()} #${idx} and its subtree`
          : `Delete node #${idx}`;
        delBtn.addEventListener("click", (evt) => {
          evt.stopPropagation();
          this.deleteNodeSubtree(idx);
        });
        controls.appendChild(delBtn);
      }

      row.append(selectBtn, controls);
      this.treeMount.appendChild(row);
    });
  }

  // --- Node Tree Mutations (Pre-Order Safe) ---

  private insertPrimitiveIntoContainer(containerIdx: number, kind: CompositeNodeKind): void {
    if (this.draft.nodes.length >= MAX_NODES_PER_COMPOSITE) {
      this.studioError = `Cannot add node: maximum ${MAX_NODES_PER_COMPOSITE} nodes per composite reached.`;
      this.renderErrorBanner();
      return;
    }

    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;

    const targetEntry = findEntryByOrigIdx(root, containerIdx);
    if (
      !targetEntry ||
      (targetEntry.node.kind !== "row" && targetEntry.node.kind !== "col")
    ) {
      this.studioError = "Target must be a Row or Column container.";
      this.renderErrorBanner();
      return;
    }

    const depths = computeDepths(this.draft.nodes);
    const targetDepth = depths[containerIdx] ?? 0;
    if (targetDepth + 1 > MAX_COMPOSITE_DEPTH) {
      this.studioError = `Cannot nest deeper than depth ${MAX_COMPOSITE_DEPTH}.`;
      this.renderErrorBanner();
      return;
    }

    const usedIds = new Set<string>();
    for (const n of this.draft.nodes) {
      if (n.id) usedIds.add(n.id);
    }

    const newNode = defaultNodeForKind(kind, usedIds);
    const newEntry: TreeEntry = { node: newNode, origIdx: -1, children: [] };
    targetEntry.children.push(newEntry);

    const flat = flattenTree(root, newEntry);
    this.draftGen++;
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.studioError = null;
    this.studioNotice = null;
    this.callbacks.onDirtyStateChanged?.(this.isDirty());
    this.renderAll();
  }

  private deleteNodeSubtree(targetIdx: number): void {
    if (targetIdx <= 0 || targetIdx >= this.draft.nodes.length) {
      return;
    }
    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;

    const targetEntry = findEntryByOrigIdx(root, targetIdx);
    if (!targetEntry) return;

    const parent = findParentOfEntry(root, targetEntry);
    if (!parent) return;

    // Collect deleted sub-node IDs so we clean up orphaned default_actions cleanly
    const removedIds = new Set<string>();
    collectSubtreeIds(targetEntry, removedIds);

    const pos = parent.children.indexOf(targetEntry);
    if (pos !== -1) {
      parent.children.splice(pos, 1);
    }

    if (this.draft.default_actions) {
      for (const id of removedIds) {
        delete this.draft.default_actions[id];
      }
    }

    // Track either the previous sibling or parent as the new selection
    const nextSelectedEntry = parent.children[Math.max(0, pos - 1)] ?? parent;
    const flat = flattenTree(root, nextSelectedEntry);
    this.draftGen++;
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.studioError = null;
    this.studioNotice = null;
    this.callbacks.onDirtyStateChanged?.(this.isDirty());
    this.renderAll();
  }

  private moveNodeWithinParent(targetIdx: number, delta: -1 | 1): void {
    if (targetIdx <= 0) return;
    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;

    const targetEntry = findEntryByOrigIdx(root, targetIdx);
    if (!targetEntry) return;
    const parent = findParentOfEntry(root, targetEntry);
    if (!parent) return;

    const pos = parent.children.indexOf(targetEntry);
    const nextPos = pos + delta;
    if (pos < 0 || nextPos < 0 || nextPos >= parent.children.length) {
      return;
    }

    const other = parent.children[nextPos];
    if (!other) return;
    parent.children[nextPos] = targetEntry;
    parent.children[pos] = other;

    const selectedEntry = findEntryByOrigIdx(root, this.selectedNodeIdx) ?? targetEntry;
    const flat = flattenTree(root, selectedEntry);
    this.draftGen++;
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.studioError = null;
    this.callbacks.onDirtyStateChanged?.(this.isDirty());
    this.renderAll();
  }

  private reparentNode(fromIdx: number, newParentIdx: number): void {
    if (fromIdx <= 0 || fromIdx === newParentIdx) return;
    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;

    const moving = findEntryByOrigIdx(root, fromIdx);
    const dest = findEntryByOrigIdx(root, newParentIdx);
    if (!moving || !dest) return;
    if (dest.node.kind !== "row" && dest.node.kind !== "col") return;
    if (isDescendantOrSelf(moving, dest)) return;

    const depths = computeDepths(this.draft.nodes);
    const destDepth = depths[newParentIdx] ?? 0;
    const movingHeight = subtreeMaxHeight(moving);
    if (destDepth + 1 + movingHeight > MAX_COMPOSITE_DEPTH) {
      this.studioError = `Cannot move subtree into #${newParentIdx}: would exceed max depth ${MAX_COMPOSITE_DEPTH}.`;
      this.renderErrorBanner();
      return;
    }

    const oldParent = findParentOfEntry(root, moving);
    if (!oldParent) return;
    const oldPos = oldParent.children.indexOf(moving);
    if (oldPos !== -1) {
      oldParent.children.splice(oldPos, 1);
    }
    dest.children.push(moving);

    const flat = flattenTree(root, moving);
    this.draftGen++;
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.studioError = null;
    this.callbacks.onDirtyStateChanged?.(this.isDirty());
    this.renderAll();
  }

  private insertPrimitiveRelative(
    targetIdx: number,
    position: "before" | "after",
    kind: CompositeNodeKind
  ): void {
    if (this.draft.nodes.length >= MAX_NODES_PER_COMPOSITE) {
      this.studioError = `Cannot add node: maximum ${MAX_NODES_PER_COMPOSITE} nodes per composite reached.`;
      this.renderErrorBanner();
      return;
    }
    if (targetIdx <= 0) {
      this.insertPrimitiveIntoContainer(0, kind);
      return;
    }
    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;

    const targetEntry = findEntryByOrigIdx(root, targetIdx);
    if (!targetEntry) return;
    const parent = findParentOfEntry(root, targetEntry);
    if (!parent) return;

    const depths = computeDepths(this.draft.nodes);
    const parentDepth = depths[parent.origIdx] ?? 0;
    if (parentDepth + 1 > MAX_COMPOSITE_DEPTH) {
      this.studioError = `Cannot nest deeper than depth ${MAX_COMPOSITE_DEPTH}.`;
      this.renderErrorBanner();
      return;
    }

    const usedIds = new Set<string>();
    for (const n of this.draft.nodes) {
      if (n.id) usedIds.add(n.id);
    }

    const newNode = defaultNodeForKind(kind, usedIds);
    const newEntry: TreeEntry = { node: newNode, origIdx: -1, children: [] };
    const pos = parent.children.indexOf(targetEntry);
    if (pos === -1) {
      parent.children.push(newEntry);
    } else {
      parent.children.splice(position === "after" ? pos + 1 : pos, 0, newEntry);
    }

    const flat = flattenTree(root, newEntry);
    this.draftGen++;
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.studioError = null;
    this.studioNotice = null;
    this.callbacks.onDirtyStateChanged?.(this.isDirty());
    this.renderAll();
  }

  private reorderNodeRelative(
    fromIdx: number,
    targetIdx: number,
    position: "before" | "after"
  ): void {
    if (fromIdx <= 0 || targetIdx <= 0 || fromIdx === targetIdx) return;
    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;

    const moving = findEntryByOrigIdx(root, fromIdx);
    const target = findEntryByOrigIdx(root, targetIdx);
    if (!moving || !target) return;
    if (isDescendantOrSelf(moving, target)) return;

    const oldParent = findParentOfEntry(root, moving);
    const destParent = findParentOfEntry(root, target);
    if (!oldParent || !destParent) return;

    const depths = computeDepths(this.draft.nodes);
    const destParentDepth = depths[destParent.origIdx] ?? 0;
    const movingHeight = subtreeMaxHeight(moving);
    if (destParentDepth + 1 + movingHeight > MAX_COMPOSITE_DEPTH) {
      this.studioError = `Cannot move subtree here: would exceed max depth ${MAX_COMPOSITE_DEPTH}.`;
      this.renderErrorBanner();
      return;
    }

    const oldPos = oldParent.children.indexOf(moving);
    if (oldPos !== -1) {
      oldParent.children.splice(oldPos, 1);
    }
    const targetPos = destParent.children.indexOf(target);
    if (targetPos === -1) {
      destParent.children.push(moving);
    } else {
      destParent.children.splice(position === "after" ? targetPos + 1 : targetPos, 0, moving);
    }

    const flat = flattenTree(root, moving);
    this.draftGen++;
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.studioError = null;
    this.callbacks.onDirtyStateChanged?.(this.isDirty());
    this.renderAll();
  }

  // --- Right Pane: Selected Primitive Inspector ---

  private renderInspector(): void {
    this.inspectorMount.replaceChildren();
    const node = this.draft.nodes[this.selectedNodeIdx];
    const depths = computeDepths(this.draft.nodes);
    const depth = depths[this.selectedNodeIdx] ?? 0;

    const head = el("div", "studio-card-head");
    const headLeft = el("div", "studio-insp-head-left");
    headLeft.appendChild(el("span", "inspector-section-title", "Selected Primitive"));
    if (node) {
      headLeft.appendChild(
        el(
          "span",
          `studio-kind-pill kind-${node.kind}`,
          `#${this.selectedNodeIdx} ${node.kind.toUpperCase()}`
        )
      );
      headLeft.appendChild(el("span", "tag", `depth ${depth}/${MAX_COMPOSITE_DEPTH}`));
    }
    head.appendChild(headLeft);

    if (node && this.selectedNodeIdx > 0) {
      const delBtn = el("button", "btn btn-xs btn-danger", "Delete Node");
      delBtn.type = "button";
      delBtn.addEventListener("click", () => this.deleteNodeSubtree(this.selectedNodeIdx));
      head.appendChild(delBtn);
    }
    this.inspectorMount.appendChild(head);

    if (!node) {
      this.inspectorMount.appendChild(
        el("p", "inspector-empty", "Select a node from the Live Stage or Node Tree to inspect its properties.")
      );
      return;
    }

    // Track this node's owned action key for safe live renaming
    let ownedActionKey: string | null = node.id && node.id.length > 0 ? node.id : null;
    const isIdUsedElsewhere = (candidate: string): boolean =>
      this.draft.nodes.some((other, i) => i !== this.selectedNodeIdx && other.id === candidate);

    const form = el("div", "inspector-form");

    // Root container orientation quick-switch (row <-> col)
    if (node.kind === "row" || node.kind === "col") {
      const dirField = el("div", "field");
      dirField.appendChild(el("label", undefined, "Flex Direction"));
      const dirSel = el("select", "inspector-select");
      const opts: ReadonlyArray<readonly ["row" | "col", string]> = [
        ["row", "Row (Horizontal)"],
        ["col", "Column (Vertical)"],
      ];
      opts.forEach(([k, lbl]) => {
        const opt = el("option", undefined, lbl);
        opt.value = k;
        opt.selected = node.kind === k;
        dirSel.appendChild(opt);
      });
      dirSel.addEventListener("change", () => {
        this.draftGen++;
        node.kind = dirSel.value === "row" ? "row" : "col";
        this.callbacks.onDirtyStateChanged?.(this.isDirty());
        this.renderAll();
      });
      dirField.appendChild(dirSel);
      form.appendChild(dirField);
    }

    // Sub-node ID + Text
    const actionSectionMount = el("div");
    let refreshActionSection = (): void => {};

    const idField = el("div", "field");
    idField.appendChild(el("label", undefined, "Node ID (for Events / Patch)"));
    const idInput = el("input");
    idInput.type = "text";
    idInput.maxLength = MAX_WIDGET_ID_LEN;
    idInput.value = node.id ?? "";
    idInput.placeholder = "Optional (e.g. btn_play)";
    idInput.spellcheck = false;
    idInput.addEventListener("input", () => {
      const nextId = idInput.value.trim();
      node.id = nextId.length > 0 ? nextId : null;

      if (
        nextId.length > 0 &&
        nextId !== ownedActionKey &&
        !isIdUsedElsewhere(nextId) &&
        this.draft.default_actions
      ) {
        if (
          ownedActionKey !== null &&
          Object.prototype.hasOwnProperty.call(this.draft.default_actions, ownedActionKey) &&
          !Object.prototype.hasOwnProperty.call(this.draft.default_actions, nextId)
        ) {
          const existing = this.draft.default_actions[ownedActionKey];
          if (existing) {
            this.draft.default_actions[nextId] = existing;
          }
          delete this.draft.default_actions[ownedActionKey];
        }
        ownedActionKey = nextId;
        refreshActionSection();
      } else if (nextId.length === 0) {
        if (
          ownedActionKey !== null &&
          this.draft.default_actions &&
          !isIdUsedElsewhere(ownedActionKey)
        ) {
          delete this.draft.default_actions[ownedActionKey];
        }
        ownedActionKey = null;
        refreshActionSection();
      }

      this.notifyLightEdit();
    });
    idField.appendChild(idInput);

    if (node.kind === "button" || node.kind === "label") {
      const textField = el("div", "field");
      textField.appendChild(el("label", undefined, "Text"));
      const textInput = el("input");
      textInput.type = "text";
      textInput.maxLength = MAX_LABEL_LEN;
      textInput.value = node.text ?? "";
      textInput.placeholder = node.kind === "button" ? "Button text" : "Label text";
      textInput.addEventListener("input", () => {
        node.text = textInput.value.length > 0 ? textInput.value : null;
        this.notifyLightEdit();
      });
      textField.appendChild(textInput);

      const pair = el("div", "field-pair");
      pair.append(idField, textField);
      form.appendChild(pair);
    } else {
      form.appendChild(idField);
    }

    // Granular Numeric Stepper Helper (-/+ buttons + number input, Shift for fine 1px step)
    const addGranularStepper = (
      parent: HTMLElement,
      label: string,
      value: number | null | undefined,
      min: number,
      max: number,
      step: number,
      zeroMeansAuto: boolean,
      onChange: (n: number | null) => void,
      quickPresets?: readonly number[]
    ): void => {
      const f = el("div", "field");
      f.appendChild(el("label", undefined, label));

      const stepper = el("div", "num-stepper");
      const minusBtn = el("button", "stepper-btn", "−");
      minusBtn.type = "button";
      const inp = el("input", "stepper-input");
      inp.type = "number";
      inp.min = String(min);
      inp.max = String(max);
      inp.step = "1";
      inp.value = typeof value === "number" ? String(value) : "";
      inp.placeholder = zeroMeansAuto ? "auto" : "0";
      const plusBtn = el("button", "stepper-btn", "+");
      plusBtn.type = "button";

      const applyVal = (next: number | null): void => {
        if (next === null || (zeroMeansAuto && next <= 0)) {
          inp.value = "";
          onChange(null);
        } else {
          const clamped = Math.max(min, Math.min(max, Math.round(next)));
          inp.value = String(clamped);
          onChange(clamped);
        }
        this.notifyLightEdit();
      };

      minusBtn.addEventListener("click", (evt) => {
        const delta = evt.shiftKey ? 1 : step;
        const cur = typeof Number.parseInt(inp.value, 10) === "number" && !Number.isNaN(Number.parseInt(inp.value, 10))
          ? Number.parseInt(inp.value, 10)
          : 0;
        applyVal(Math.max(min, cur - delta));
      });
      plusBtn.addEventListener("click", (evt) => {
        const delta = evt.shiftKey ? 1 : step;
        const parsed = Number.parseInt(inp.value, 10);
        const cur = Number.isInteger(parsed) ? parsed : 0;
        applyVal(Math.min(max, cur + delta));
      });
      inp.addEventListener("input", () => {
        const raw = inp.value.trim();
        if (raw === "") {
          onChange(null);
        } else {
          const parsed = Number.parseInt(raw, 10);
          if (Number.isInteger(parsed)) {
            const clamped = Math.max(min, Math.min(max, parsed));
            onChange(zeroMeansAuto && clamped === 0 ? null : clamped);
          }
        }
        this.notifyLightEdit();
      });

      stepper.append(minusBtn, inp, plusBtn);
      f.appendChild(stepper);

      if (quickPresets && quickPresets.length > 0) {
        const chips = el("div", "preset-chips preset-chips-tight");
        quickPresets.forEach((pv) => {
          const chip = el("button", "preset-chip", pv === 0 ? "Auto" : String(pv));
          chip.type = "button";
          chip.addEventListener("click", () => applyVal(pv === 0 ? null : pv));
          chips.appendChild(chip);
        });
        f.appendChild(chips);
      }

      parent.appendChild(f);
    };

    // Flex Grow (0..=16) + Width (0..=1024) + Height (0..=600)
    const growRow = el("div", "field-triple");
    addGranularStepper(growRow, `Grow (0..${MAX_NODE_GROW})`, node.grow, 0, MAX_NODE_GROW, 1, false, (v) => {
      node.grow = v;
    });
    addGranularStepper(
      growRow,
      "Width (px)",
      node.w_px,
      0,
      MAX_NODE_W_PX,
      4,
      true,
      (v) => {
        node.w_px = v;
      }
    );
    addGranularStepper(
      growRow,
      "Height (px)",
      node.h_px,
      0,
      MAX_NODE_H_PX,
      4,
      true,
      (v) => {
        node.h_px = v;
      }
    );
    form.appendChild(growRow);

    // Container gap_px (0..=64) & pad_px (0..=64)
    if (node.kind === "row" || node.kind === "col") {
      const boxRow = el("div", "field-pair");
      addGranularStepper(boxRow, `Gap (0..${MAX_NODE_GAP_PX})`, node.gap_px, 0, MAX_NODE_GAP_PX, 2, false, (v) => {
        node.gap_px = v;
      });
      addGranularStepper(boxRow, `Pad (0..${MAX_NODE_PAD_PX})`, node.pad_px, 0, MAX_NODE_PAD_PX, 2, false, (v) => {
        node.pad_px = v;
      });
      form.appendChild(boxRow);
    }

    // Font Size (for label / button) — 1-click segmented pills
    if (node.kind === "label" || node.kind === "button") {
      const fsField = el("div", "field");
      fsField.appendChild(el("label", undefined, "Font Size (px)"));
      const fsPills = el("div", "segmented-group segmented-group-xs");
      const fsOpts: ReadonlyArray<readonly [number, string]> = [
        [0, "Auto"],
        [14, "14"],
        [16, "16"],
        [20, "20"],
        [24, "24"],
        [32, "32"],
      ];
      const curFs = node.font_size ?? 0;
      fsOpts.forEach(([sz, lbl]) => {
        const btn = el("button", "segmented-btn segmented-btn-xs", lbl);
        btn.type = "button";
        btn.setAttribute("aria-pressed", curFs === sz ? "true" : "false");
        btn.addEventListener("click", () => {
          node.font_size = sz > 0 ? sz : null;
          fsPills.querySelectorAll<HTMLButtonElement>(".segmented-btn").forEach((b) => {
            b.setAttribute("aria-pressed", b === btn ? "true" : "false");
          });
          this.notifyLightEdit();
        });
        fsPills.appendChild(btn);
      });
      fsField.appendChild(fsPills);
      form.appendChild(fsField);
    }

    // Slider / Bar value controls + vertical checkbox
    if (node.kind === "slider" || node.kind === "bar") {
      const vertWrap = el("label", "mod-check");
      const vertCheck = el("input");
      vertCheck.type = "checkbox";
      vertCheck.checked = node.vertical === true;
      vertCheck.addEventListener("change", () => {
        node.vertical = vertCheck.checked ? true : null;
        this.notifyLightEdit();
      });
      vertWrap.append(vertCheck, document.createTextNode("Vertical orientation"));
      form.appendChild(vertWrap);

      const valRow = el("div", "field-triple");
      addGranularStepper(valRow, "Value", node.value, MIN_I32, MAX_I32, 50, false, (v) => {
        node.value = v;
      });
      addGranularStepper(valRow, "Min", node.min_value, MIN_I32, MAX_I32, 50, false, (v) => {
        node.min_value = v;
      });
      addGranularStepper(valRow, "Max", node.max_value, MIN_I32, MAX_I32, 50, false, (v) => {
        node.max_value = v;
      });
      form.appendChild(valRow);
    }

    // bg_rgb & fg_rgb Color Pickers (with Clear/Inherit reset)
    const colorPair = el("div", "field-pair");
    colorPair.append(
      this.buildOptionalColorField("BG Color (bg_rgb)", node.bg_rgb, DEFAULT_BG_RGB, (rgb) => {
        node.bg_rgb = rgb;
        this.notifyLightEdit();
      }),
      this.buildOptionalColorField("FG Color (fg_rgb)", node.fg_rgb, DEFAULT_FG_RGB, (rgb) => {
        node.fg_rgb = rgb;
        this.notifyLightEdit();
      })
    );
    form.appendChild(colorPair);

    this.inspectorMount.appendChild(form);

    // --- Icons & Active State Section (Lucide Picker + Optional Asset Tab + Active State Overrides) ---
    if (node.kind !== "spacer") {
      let customAssetTab: HTMLElement | undefined;
      if (node.kind === "image" || node.kind === "button") {
        const imgField = el("div", "field");
        imgField.appendChild(el("label", undefined, "Cached Hub LVGL Asset (img_hash16)"));
        const imgSel = el("select", "inspector-select");
        const noneOpt = el(
          "option",
          undefined,
          this.props.assets.length > 0 ? "— None —" : "— No cached assets on Hub —"
        );
        noneOpt.value = "";
        noneOpt.selected = !node.img_hash16;
        imgSel.appendChild(noneOpt);

        this.props.assets.forEach((asset) => {
          const opt = el(
            "option",
            undefined,
            `${asset.hash16.slice(0, 12)}… · ${asset.width}×${asset.height} ${asset.format}`
          );
          opt.value = asset.hash16;
          opt.selected = node.img_hash16 === asset.hash16;
          imgSel.appendChild(opt);
        });
        imgSel.addEventListener("change", () => {
          node.img_hash16 = imgSel.value ? imgSel.value : null;
          this.notifyLightEdit();
        });
        imgField.appendChild(imgSel);
        customAssetTab = imgField;
      }

      this.inspectorMount.appendChild(
        buildIconAndStateSection({
          target: node,
          defaultFgRgb: node.fg_rgb ?? this.draft.fg_rgb ?? DEFAULT_FG_RGB,
          defaultBgRgb: node.bg_rgb ?? this.draft.bg_rgb ?? DEFAULT_BG_RGB,
          iconService: this.props.iconService,
          connected: this.props.connected,
          customAssetTabContent: customAssetTab,
          hasCustomAsset: Boolean(node.img_hash16),
          onLightChange: () => this.notifyLightEdit(),
          onStructuralChange: () => {
            this.draftGen++;
            this.callbacks.onDirtyStateChanged?.(this.isDirty());
            this.renderStage();
            this.renderTree();
            this.renderInspector();
            this.renderLuaPreview();
          },
        })
      );
    }

    // --- Action Binding Section (`default_actions[node.id]`) ---
    const ensureActionKey = (): string => {
      if (ownedActionKey && ownedActionKey.length > 0) {
        return ownedActionKey;
      }
      const usedIds = new Set<string>();
      for (const n of this.draft.nodes) {
        if (n.id) usedIds.add(n.id);
      }
      const prefix = node.kind === "slider" ? "slider" : node.kind === "button" ? "btn" : "node";
      let generated = `${prefix}_1`;
      for (let i = 1; i < 1000; i++) {
        const cand = `${prefix}_${i}`;
        if (!usedIds.has(cand)) {
          generated = cand;
          break;
        }
      }
      node.id = generated;
      ownedActionKey = generated;
      idInput.value = generated;
      return generated;
    };

    refreshActionSection = (): void => {
      actionSectionMount.replaceChildren(
        this.buildStudioActionSection(() => ownedActionKey, ensureActionKey)
      );
    };
    refreshActionSection();
    this.inspectorMount.appendChild(actionSectionMount);
  }

  private buildOptionalColorField(
    labelText: string,
    currentRgb: number | null | undefined,
    fallbackRgb: number,
    onChange: (rgb: number | null) => void
  ): HTMLElement {
    const field = el("div", "field");
    const head = el("div", "studio-color-head");
    head.appendChild(el("label", undefined, labelText));
    const clearBtn = el("button", "btn btn-ghost btn-xxs", "Clear");
    clearBtn.type = "button";
    clearBtn.title = "Clear explicit color (inherit default)";
    clearBtn.disabled = currentRgb == null;
    head.appendChild(clearBtn);
    field.appendChild(head);

    const row = el("div", "color-input-row");
    const hexStr = rgbU32ToHex(currentRgb, fallbackRgb);

    const picker = el("input", "color-picker-native");
    picker.type = "color";
    picker.value = hexStr;

    const hexInput = el("input", "color-hex-input");
    hexInput.type = "text";
    hexInput.maxLength = 7;
    hexInput.value = currentRgb != null ? hexStr : "";
    hexInput.placeholder = "inherit";
    hexInput.spellcheck = false;

    picker.addEventListener("input", () => {
      const rgb = hexToRgbU32(picker.value);
      if (rgb !== null) {
        hexInput.value = rgbU32ToHex(rgb, fallbackRgb);
        clearBtn.disabled = false;
        onChange(rgb);
      }
    });

    hexInput.addEventListener("input", () => {
      const raw = hexInput.value.trim();
      if (raw === "") {
        clearBtn.disabled = true;
        onChange(null);
        return;
      }
      const rgb = hexToRgbU32(raw);
      if (rgb !== null) {
        picker.value = rgbU32ToHex(rgb, fallbackRgb);
        clearBtn.disabled = false;
        onChange(rgb);
      }
    });

    clearBtn.addEventListener("click", () => {
      hexInput.value = "";
      picker.value = rgbU32ToHex(null, fallbackRgb);
      clearBtn.disabled = true;
      onChange(null);
    });

    row.append(picker, hexInput);
    field.appendChild(row);
    return field;
  }

  private buildStudioActionSection(
    getActionKey: () => string | null,
    ensureActionKey: () => string
  ): HTMLElement {
    const actionsMap = this.draft.default_actions ?? (this.draft.default_actions = {});
    const initialKey = getActionKey();
    const currentAction = initialKey ? actionsMap[initialKey] : undefined;
    const currentKind = classifyStudioAction(currentAction);

    const box = el("div", "inspector-section");
    const head = el("div", "inspector-section-head");
    head.appendChild(el("span", "inspector-section-title", "Default Action Binding"));
    if (initialKey) {
      head.appendChild(el("span", "mono-val studio-act-key", `default_actions["${initialKey}"]`));
    }
    box.appendChild(head);

    const catField = el("div", "field");
    catField.appendChild(el("label", undefined, "Action Binding"));
    const catSel = el("select", "inspector-select");
    const catOpts: ReadonlyArray<readonly [StudioActionKind, string]> = [
      ["none", "None"],
      ["media", "MediaControl (Play/Pause/Next/Prev/Stop)"],
      ["volume_slider", "VolumeSlider (0..1000)"],
      ["volume_step", "VolumeStep (+/- Delta)"],
      ["volume_set", "VolumeSet (Absolute 0..1000)"],
      ["volume_mute_toggle", "VolumeMuteToggle"],
      ["named_hotkey", "NamedHotkey"],
      ["switch_tab", "SwitchTab"],
      ["cycle_target", "CycleTarget"],
      ["release_all", "ReleaseAll"],
    ];
    catOpts.forEach(([k, lbl]) => {
      const opt = el("option", undefined, lbl);
      opt.value = k;
      opt.selected = currentKind === k;
      catSel.appendChild(opt);
    });
    if (currentKind === "custom") {
      const cOpt = el("option", undefined, "Custom Action (Preserved)");
      cOpt.value = "custom";
      cOpt.selected = true;
      catSel.appendChild(cOpt);
    }

    catSel.addEventListener("change", () => {
      const nextKind = catSel.value as StudioActionKind;
      if (nextKind === "custom") return;

      this.draftGen++;
      if (nextKind === "none") {
        const key = getActionKey();
        if (key) {
          delete actionsMap[key];
        }
      } else {
        const key = ensureActionKey();
        const nextAct = defaultStudioAction(nextKind, this.props.sceneTabs);
        if (nextAct) {
          actionsMap[key] = nextAct;
        }
      }
      this.callbacks.onDirtyStateChanged?.(this.isDirty());
      this.renderStage();
      this.renderTree();
      this.renderInspector();
      this.renderLuaPreview();
    });

    catField.appendChild(catSel);
    box.appendChild(catField);

    if (currentAction) {
      const details = el("div", "action-details");
      this.populateStudioActionDetails(details, ensureActionKey, currentAction);
      box.appendChild(details);
    }

    return box;
  }

  private populateStudioActionDetails(
    container: HTMLElement,
    ensureActionKey: () => string,
    action: ButtonAction
  ): void {
    const actionsMap = this.draft.default_actions ?? (this.draft.default_actions = {});

    const setAction = (next: ButtonAction, rebuildInspector = false): void => {
      const key = ensureActionKey();
      actionsMap[key] = next;
      if (rebuildInspector) {
        this.draftGen++;
        this.callbacks.onDirtyStateChanged?.(this.isDirty());
        this.renderInspector();
        this.renderStage();
        this.renderTree();
      } else {
        this.notifyLightEdit();
      }
    };

    const appendVolTarget = (
      target: VolumeTarget,
      onTarget: (t: VolumeTarget, rebuild: boolean) => void
    ): void => {
      const kind = volumeTargetKind(target);
      const f = el("div", "field");
      f.appendChild(el("label", undefined, "Audio Target"));
      const sel = el("select", "inspector-select");
      const mOpt = el("option", undefined, "Master Volume");
      mOpt.value = "master";
      mOpt.selected = kind === "master";
      const aOpt = el("option", undefined, "Per-App Volume");
      aOpt.value = "app";
      aOpt.selected = kind === "app";
      sel.append(mOpt, aOpt);
      sel.addEventListener("change", () => {
        onTarget(sel.value === "master" ? "master" : { app: volumeTargetApp(target) || "Spotify" }, true);
      });
      f.appendChild(sel);
      container.appendChild(f);

      if (kind === "app") {
        const appF = el("div", "field");
        appF.appendChild(el("label", undefined, "App Name"));
        const inp = el("input");
        inp.type = "text";
        inp.value = volumeTargetApp(target);
        inp.placeholder = "e.g. Spotify.exe";
        inp.addEventListener("input", () => onTarget({ app: inp.value }, false));
        appF.appendChild(inp);
        container.appendChild(appF);
      }
    };

    if (action.action === "agent" && action.type === "media") {
      if (action.data === "mute_toggle") {
        container.appendChild(el("p", "inspector-note", "Toggles system audio mute (media.mute_toggle)."));
        return;
      }
      const f = el("div", "field");
      f.appendChild(el("label", undefined, "Media Command"));
      const sel = el("select", "inspector-select");
      STUDIO_MEDIA_OPTIONS.forEach(([cmd, lbl]) => {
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
      appendVolTarget(action.target, (nextTarget, rebuild) => {
        setAction({ action: "volume_slider", target: nextTarget }, rebuild);
      });
      return;
    }

    if (action.action === "agent" && action.type === "volume_step") {
      appendVolTarget(action.data.target, (nextTarget, rebuild) => {
        setAction(
          { action: "agent", type: "volume_step", data: { target: nextTarget, delta: action.data.delta } },
          rebuild
        );
      });
      const df = el("div", "field");
      df.appendChild(el("label", undefined, "Step Delta (-1000..1000)"));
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
          this.notifyLightEdit();
        }
      });
      df.appendChild(inp);
      container.appendChild(df);
      return;
    }

    if (action.action === "agent" && action.type === "volume_set") {
      appendVolTarget(action.data.target, (nextTarget, rebuild) => {
        setAction(
          {
            action: "agent",
            type: "volume_set",
            data: { target: nextTarget, level_0_to_1000: action.data.level_0_to_1000 },
          },
          rebuild
        );
      });
      const lf = el("div", "field");
      lf.appendChild(el("label", undefined, "Level (0..1000)"));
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
          this.notifyLightEdit();
        }
      });
      lf.appendChild(inp);
      container.appendChild(lf);
      return;
    }

    if (action.action === "agent" && action.type === "named_hotkey") {
      const hf = el("div", "field");
      hf.appendChild(el("label", undefined, "Allowlisted Hotkey ID"));
      const inp = el("input");
      inp.type = "text";
      inp.value = action.data.id;
      inp.placeholder = "e.g. edit.copy";
      inp.spellcheck = false;
      inp.addEventListener("input", () => {
        action.data.id = inp.value;
        this.notifyLightEdit();
      });
      hf.appendChild(inp);

      const chips = el("div", "preset-chips");
      STUDIO_HOTKEY_PRESETS.forEach((preset) => {
        const chip = el("button", "preset-chip", preset);
        chip.type = "button";
        chip.addEventListener("click", () => {
          action.data.id = preset;
          inp.value = preset;
          this.notifyLightEdit();
        });
        chips.appendChild(chip);
      });
      container.append(hf, chips);
      return;
    }

    if (action.action === "switch_tab") {
      const tf = el("div", "field");
      tf.appendChild(el("label", undefined, "Destination Tab ID"));
      if (this.props.sceneTabs.length > 0) {
        const sel = el("select", "inspector-select");
        let matched = false;
        this.props.sceneTabs.forEach((t) => {
          const opt = el("option", undefined, `${t.title} (${t.id})`);
          opt.value = t.id;
          if (t.id === action.tab_id) {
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
          this.notifyLightEdit();
        });
        tf.appendChild(sel);
      } else {
        const inp = el("input");
        inp.type = "text";
        inp.value = action.tab_id;
        inp.addEventListener("input", () => {
          action.tab_id = inp.value;
          this.notifyLightEdit();
        });
        tf.appendChild(inp);
      }
      container.appendChild(tf);
      return;
    }

    if (action.action === "cycle_target") {
      container.appendChild(el("p", "inspector-note", "Cycles active_target to the next registered computer."));
      return;
    }

    if (action.action === "agent" && action.type === "release_all") {
      container.appendChild(el("p", "inspector-note", "Immediately releases all held keyboard leases (stuck-key safety)."));
      return;
    }

    const pre = el("pre", "action-json-preview", JSON.stringify(action, null, 2));
    container.appendChild(pre);
  }

  // --- Right Pane Bottom: Generated Lua 5.4 Preview ---

  private renderLuaPreview(): void {
    this.luaCodeEl.textContent = generateLuaCode(this.draft);
  }
}
