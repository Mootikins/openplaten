import {
  buildActiveStateEditor,
  buildDefaultIconField,
  normalizeIconSpec,
  validateIconSpecClient,
  type IconService,
} from "./iconPicker.ts";
import {
  analyzeCompositeOverflow,
  computeHardwareCardPixels,
  DEFAULT_BG_RGB,
  DEFAULT_FG_RGB,
  DND_MIME_PRIMITIVE,
  DND_MIME_STUDIO_NODE,
  getActiveStudioDrag,
  hexToRgbU32,
  hideStudioDropIntentPill,
  isGridRectFree,
  parseDraggedPrimitiveKind,
  renderCompositeNodeTree,
  rgbU32ToHex,
  setActiveStudioDrag,
  type DropValidationResult,
  type StudioDragPayload,
} from "./scenePreview.ts";
import { createSplitHandle } from "./splitter.ts";
import {
  buildBindingPicker,
  buildColorFieldWithSwatches,
  buildCustomAssetSection,
  buildInlineColorSwatches,
  buildSharedActionEditor,
  createCollapsibleSection,
  createContrastBadge,
  createUiIcon,
  isEditableElement,
  isValidBindKey,
  openContextMenu,
  UndoStack,
  type ContextMenuItem,
} from "./ui.ts";
import {
  BUILTIN_META_WIDGET_IDS,
  DEFAULT_SCREEN_H,
  DEFAULT_SCREEN_W,
  MAX_COLS_PER_TAB,
  MAX_COMPOSITE_DEPTH,
  MAX_COMPOSITE_NODES_PER_TAB,
  MAX_LABEL_LEN,
  MAX_NODE_BORDER_PX,
  MAX_NODE_GAP_PX,
  MAX_NODE_GROW,
  MAX_NODE_H_PX,
  MAX_NODE_MAX_LINES,
  MAX_NODE_PAD_PX,
  MAX_NODE_RADIUS_PX,
  MAX_NODE_W_PX,
  MAX_NODES_PER_COMPOSITE,
  MAX_RGB_COLOR,
  MAX_ROWS_PER_TAB,
  MAX_TEMPLATE_DESCRIPTION_LEN,
  MAX_WIDGET_ID_LEN,
  MAX_WIDGETS_PER_TAB,
  type AlignCross,
  type AlignMain,
  type AssetMetadata,
  type ButtonAction,
  type CompositeNode,
  type CompositeNodeKind,
  type EvalLuaResponse,
  type IconPos,
  type IconSpec,
  type ImageFit,
  type LiveStateSnapshot,
  type MetaWidgetDeleteResponse,
  type MetaWidgetTemplate,
  type SceneDocument,
  type SyncMetaWidgetInstancesRequest,
  type TabDef,
  type TargetSummary,
  type TextAlign,
  type UploadAssetRequest,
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
    out += code <= 0x1f || (code >= 0x7f && code <= 0x9f) ? " " : (raw[i] ?? "");
  }
  return out.replace(/\s+/g, " ").trim();
}

function truncateUtf8Bytes(raw: string, maxBytes: number): string {
  if (maxBytes <= 0) return "";
  if (utf8ByteLen(raw) <= maxBytes) return raw;
  let out = "";
  let usedBytes = 0;
  for (const ch of raw) {
    const chBytes = utf8Encoder.encode(ch).length;
    if (usedBytes + chBytes > maxBytes) break;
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
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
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

export function normalizeCompositeNode(node: CompositeNode, isRoot: boolean): CompositeNode {
  const out: CompositeNode = { kind: node.kind };
  if (!isRoot && typeof node.parent_idx === "number") out.parent_idx = node.parent_idx;
  if (typeof node.id === "string" && node.id.length > 0) out.id = node.id;
  if (typeof node.text === "string" && node.text.length > 0) out.text = node.text;
  if (typeof node.bind === "string" && node.bind.trim().length > 0) out.bind = node.bind.trim();
  if (typeof node.bg_rgb === "number" && Number.isInteger(node.bg_rgb)) out.bg_rgb = node.bg_rgb;
  if (typeof node.fg_rgb === "number" && Number.isInteger(node.fg_rgb)) out.fg_rgb = node.fg_rgb;
  if (typeof node.grow === "number" && Number.isInteger(node.grow)) out.grow = node.grow;
  if (typeof node.w_px === "number" && Number.isInteger(node.w_px)) out.w_px = node.w_px;
  if (typeof node.h_px === "number" && Number.isInteger(node.h_px)) out.h_px = node.h_px;
  if (typeof node.gap_px === "number" && Number.isInteger(node.gap_px)) out.gap_px = node.gap_px;
  if (typeof node.pad_px === "number" && Number.isInteger(node.pad_px)) out.pad_px = node.pad_px;
  if (typeof node.pad_x_px === "number" && Number.isInteger(node.pad_x_px)) out.pad_x_px = node.pad_x_px;
  if (typeof node.pad_y_px === "number" && Number.isInteger(node.pad_y_px)) out.pad_y_px = node.pad_y_px;
  if (node.align_main) out.align_main = node.align_main;
  if (node.align_cross) out.align_cross = node.align_cross;
  if (node.text_align) out.text_align = node.text_align;
  if (node.image_fit && node.image_fit !== "auto") out.image_fit = node.image_fit;
  if (typeof node.radius_px === "number" && Number.isInteger(node.radius_px)) out.radius_px = node.radius_px;
  if (typeof node.border_px === "number" && Number.isInteger(node.border_px) && node.border_px > 0) {
    out.border_px = node.border_px;
    if (typeof node.border_rgb === "number" && Number.isInteger(node.border_rgb)) {
      out.border_rgb = node.border_rgb;
    }
  }
  if (node.square === true) out.square = true;
  if (node.scroll_text === true) out.scroll_text = true;
  if (typeof node.max_lines === "number" && Number.isInteger(node.max_lines) && node.max_lines >= 1) {
    out.max_lines = node.max_lines;
  }
  if (node.icon_pos && node.icon_pos !== "left") out.icon_pos = node.icon_pos;
  if (typeof node.font_size === "number" && Number.isInteger(node.font_size) && node.font_size > 0) {
    out.font_size = node.font_size;
  }
  if (node.vertical === true) out.vertical = true;
  if (typeof node.value === "number" && Number.isInteger(node.value)) out.value = node.value;
  if (typeof node.min_value === "number" && Number.isInteger(node.min_value)) out.min_value = node.min_value;
  if (typeof node.max_value === "number" && Number.isInteger(node.max_value)) out.max_value = node.max_value;
  if (typeof node.img_hash16 === "string" && node.img_hash16.length > 0) out.img_hash16 = node.img_hash16;
  const cleanIcon = normalizeIconSpec(node.icon);
  if (cleanIcon) out.icon = cleanIcon;
  const cleanActiveIcon = normalizeIconSpec(node.active_icon);
  if (cleanActiveIcon) out.active_icon = cleanActiveIcon;
  if (typeof node.active_label === "string" && node.active_label.length > 0) out.active_label = node.active_label;
  if (typeof node.active_bg_rgb === "number" && Number.isInteger(node.active_bg_rgb)) {
    out.active_bg_rgb = node.active_bg_rgb;
  }
  if (typeof node.active_fg_rgb === "number" && Number.isInteger(node.active_fg_rgb)) {
    out.active_fg_rgb = node.active_fg_rgb;
  }
  return out;
}

export function hasBuiltinDefaultTemplate(tpl: MetaWidgetTemplate): boolean {
  return tpl.has_builtin_default === true || isBuiltinMetaWidgetId(tpl.id);
}

export function prepareTemplateForPut(tpl: MetaWidgetTemplate): MetaWidgetTemplate {
  const normalizedNodes = tpl.nodes.map((n, idx) => normalizeCompositeNode(n, idx === 0));
  const validNodeIds = new Set<string>();
  for (const n of normalizedNodes) {
    if (n.id) validNodeIds.add(n.id);
  }
  const cleanActions: Record<string, ButtonAction> = {};
  if (tpl.default_actions) {
    for (const [k, act] of Object.entries(tpl.default_actions)) {
      if (k.length > 0 && validNodeIds.has(k)) {
        cleanActions[k] = JSON.parse(JSON.stringify(act)) as ButtonAction;
      }
    }
  }
  const hasBuiltin = hasBuiltinDefaultTemplate(tpl);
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
    ...(hasBuiltin ? { has_builtin_default: true } : {}),
    ...(typeof tpl.revision === "number" ? { revision: tpl.revision } : {}),
  };
  out.lua_code = generateLuaCode(out);
  return out;
}

// --- Client-Side Validation ---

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
    if (!n) continue;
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

    if (n.bind !== undefined && n.bind !== null && n.bind.length > 0) {
      if (!isValidBindKey(n.bind)) {
        errors.push(
          `${prefix} node #${idx} bind "${n.bind}" must be a built-in binding key or lua:<key> (1..=64 [a-z0-9._:-]).`
        );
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
    if (typeof n.border_rgb === "number" && (n.border_rgb < 0 || n.border_rgb > MAX_RGB_COLOR)) {
      errors.push(`${prefix} node #${idx} border_rgb exceeds 0x00FFFFFF.`);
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
    if (typeof n.pad_x_px === "number" && (!Number.isInteger(n.pad_x_px) || n.pad_x_px < 0 || n.pad_x_px > MAX_NODE_PAD_PX)) {
      errors.push(`${prefix} node #${idx} pad_x_px must be in 0..=${MAX_NODE_PAD_PX}.`);
    }
    if (typeof n.pad_y_px === "number" && (!Number.isInteger(n.pad_y_px) || n.pad_y_px < 0 || n.pad_y_px > MAX_NODE_PAD_PX)) {
      errors.push(`${prefix} node #${idx} pad_y_px must be in 0..=${MAX_NODE_PAD_PX}.`);
    }
    if (typeof n.radius_px === "number" && (!Number.isInteger(n.radius_px) || n.radius_px < 0 || n.radius_px > MAX_NODE_RADIUS_PX)) {
      errors.push(`${prefix} node #${idx} radius_px must be in 0..=${MAX_NODE_RADIUS_PX}.`);
    }
    if (typeof n.border_px === "number" && (!Number.isInteger(n.border_px) || n.border_px < 0 || n.border_px > MAX_NODE_BORDER_PX)) {
      errors.push(`${prefix} node #${idx} border_px must be in 0..=${MAX_NODE_BORDER_PX}.`);
    }
    if (typeof n.max_lines === "number" && (!Number.isInteger(n.max_lines) || n.max_lines < 1 || n.max_lines > MAX_NODE_MAX_LINES)) {
      errors.push(`${prefix} node #${idx} max_lines must be in 1..=${MAX_NODE_MAX_LINES}.`);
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
    if (typeof n.min_value === "number" && typeof n.max_value === "number" && n.min_value > n.max_value) {
      errors.push(`${prefix} node #${idx} min_value (${n.min_value}) > max_value (${n.max_value}).`);
    }
    if (typeof n.img_hash16 === "string" && n.img_hash16.length > 0 && !/^[0-9a-fA-F]{32}$/.test(n.img_hash16)) {
      errors.push(`${prefix} node #${idx} img_hash16 must be 32 hex characters.`);
    }
    errors.push(...validateIconSpecClient(n.icon, `${prefix} node #${idx} icon`));
    errors.push(...validateIconSpecClient(n.active_icon, `${prefix} node #${idx} active_icon`));
    if (typeof n.active_label === "string" && (utf8ByteLen(n.active_label) > MAX_LABEL_LEN || containsNul(n.active_label))) {
      errors.push(`${prefix} node #${idx} active_label exceeds ${MAX_LABEL_LEN} bytes or contains NUL.`);
    }
    if (typeof n.active_bg_rgb === "number" && (n.active_bg_rgb < 0 || n.active_bg_rgb > MAX_RGB_COLOR)) {
      errors.push(`${prefix} node #${idx} active_bg_rgb exceeds 0x00FFFFFF.`);
    }
    if (typeof n.active_fg_rgb === "number" && (n.active_fg_rgb < 0 || n.active_fg_rgb > MAX_RGB_COLOR)) {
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
    errors.push(`Template name must be 1..=${MAX_LABEL_LEN} bytes without control characters.`);
  }
  if (utf8ByteLen(tpl.description) > MAX_TEMPLATE_DESCRIPTION_LEN || containsNul(tpl.description)) {
    errors.push(`Description must be <= ${MAX_TEMPLATE_DESCRIPTION_LEN} bytes without NUL.`);
  }
  if (!Number.isInteger(tpl.default_col_span) || tpl.default_col_span < 1 || tpl.default_col_span > MAX_COLS_PER_TAB) {
    errors.push(`default_col_span must be in 1..=${MAX_COLS_PER_TAB}.`);
  }
  if (!Number.isInteger(tpl.default_row_span) || tpl.default_row_span < 1 || tpl.default_row_span > MAX_ROWS_PER_TAB) {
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
        errors.push(`default_actions key "${key}" does not match any node ID in this template.`);
      }
    }
  }

  return errors;
}

// --- Lua 5.4 Code Generator ---

function luaQuote(raw: string): string {
  let out = '"';
  for (let i = 0; i < raw.length; i++) {
    const ch = raw[i] ?? "";
    const code = raw.charCodeAt(i);
    if (ch === "\\") out += "\\\\";
    else if (ch === '"') out += '\\"';
    else if (ch === "\n") out += "\\n";
    else if (ch === "\r") out += "\\r";
    else if (ch === "\t") out += "\\t";
    else if (code < 0x20 || code === 0x7f) out += `\\${String(code).padStart(3, "0")}`;
    else out += ch;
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
  if (typeof spec.color_rgb === "number") parts.push(`color_rgb = ${hexRgbLua(spec.color_rgb)}`);
  if (typeof spec.size_px === "number") parts.push(`size_px = ${spec.size_px}`);
  if (typeof spec.stroke_width_x10 === "number") parts.push(`stroke_width_x10 = ${spec.stroke_width_x10}`);
  return `{ ${parts.join(", ")} }`;
}

function formatNodeOptsLua(node: CompositeNode): string {
  const fields: string[] = [];
  if (typeof node.id === "string" && node.id.length > 0) fields.push(`id = ${luaQuote(node.id)}`);
  if (typeof node.text === "string" && node.text.length > 0) fields.push(`text = ${luaQuote(node.text)}`);
  if (typeof node.bind === "string" && node.bind.length > 0) fields.push(`bind = ${luaQuote(node.bind)}`);
  if (typeof node.grow === "number") fields.push(`grow = ${node.grow}`);
  if (typeof node.w_px === "number") fields.push(`w_px = ${node.w_px}`);
  if (typeof node.h_px === "number") fields.push(`h_px = ${node.h_px}`);
  if (typeof node.gap_px === "number") fields.push(`gap_px = ${node.gap_px}`);
  if (typeof node.pad_px === "number") fields.push(`pad_px = ${node.pad_px}`);
  if (typeof node.pad_x_px === "number") fields.push(`pad_x_px = ${node.pad_x_px}`);
  if (typeof node.pad_y_px === "number") fields.push(`pad_y_px = ${node.pad_y_px}`);
  if (node.align_main) fields.push(`align_main = ${luaQuote(node.align_main)}`);
  if (node.align_cross) fields.push(`align_cross = ${luaQuote(node.align_cross)}`);
  if (node.text_align) fields.push(`text_align = ${luaQuote(node.text_align)}`);
  if (node.image_fit && node.image_fit !== "auto") fields.push(`image_fit = ${luaQuote(node.image_fit)}`);
  if (typeof node.radius_px === "number") fields.push(`radius_px = ${node.radius_px}`);
  if (typeof node.border_px === "number" && node.border_px > 0) {
    fields.push(`border_px = ${node.border_px}`);
    if (typeof node.border_rgb === "number") fields.push(`border_rgb = ${hexRgbLua(node.border_rgb)}`);
  }
  if (node.square === true) fields.push("square = true");
  if (node.scroll_text === true) fields.push("scroll_text = true");
  if (typeof node.max_lines === "number" && node.max_lines >= 1) fields.push(`max_lines = ${node.max_lines}`);
  if (node.icon_pos && node.icon_pos !== "left") fields.push(`icon_pos = ${luaQuote(node.icon_pos)}`);
  if (typeof node.font_size === "number" && node.font_size > 0) fields.push(`font_size = ${node.font_size}`);
  if (node.vertical === true) fields.push("vertical = true");
  if (typeof node.bg_rgb === "number") fields.push(`bg_rgb = ${hexRgbLua(node.bg_rgb)}`);
  if (typeof node.fg_rgb === "number") fields.push(`fg_rgb = ${hexRgbLua(node.fg_rgb)}`);
  if (typeof node.value === "number") fields.push(`value = ${node.value}`);
  if (typeof node.min_value === "number") fields.push(`min_value = ${node.min_value}`);
  if (typeof node.max_value === "number") fields.push(`max_value = ${node.max_value}`);
  if (typeof node.img_hash16 === "string" && node.img_hash16.length > 0) {
    fields.push(`img_hash16 = ${luaQuote(node.img_hash16)}`);
  }
  if (node.icon?.name) fields.push(`icon = ${formatIconSpecLua(node.icon)}`);
  if (node.active_icon?.name) fields.push(`active_icon = ${formatIconSpecLua(node.active_icon)}`);
  if (typeof node.active_label === "string" && node.active_label.length > 0) {
    fields.push(`active_label = ${luaQuote(node.active_label)}`);
  }
  if (typeof node.active_bg_rgb === "number") fields.push(`active_bg_rgb = ${hexRgbLua(node.active_bg_rgb)}`);
  if (typeof node.active_fg_rgb === "number") fields.push(`active_fg_rgb = ${hexRgbLua(node.active_fg_rgb)}`);

  return fields.length === 0 ? "{}" : `{ ${fields.join(", ")} }`;
}

function luaCtorForKind(kind: CompositeNodeKind): string {
  switch (kind) {
    case "row": return "ui.row";
    case "col": return "ui.col";
    case "button": return "ui.button";
    case "slider": return "ui.slider";
    case "label": return "ui.label";
    case "image": return "ui.image";
    case "bar": return "ui.bar";
    case "spacer": return "ui.spacer";
  }
}

export function generateLuaCode(tpl: MetaWidgetTemplate): string {
  const lines: string[] = [];
  lines.push(`-- cyd-deck meta-widget: ${sanitizeLuaComment(tpl.name)}`);
  lines.push(`deck:define_widget(${luaQuote(tpl.id)}, {`);
  lines.push(`  name = ${luaQuote(tpl.name)},`);
  if (tpl.description.length > 0) lines.push(`  description = ${luaQuote(tpl.description)},`);
  lines.push(`  col_span = ${tpl.default_col_span},`);
  lines.push(`  row_span = ${tpl.default_row_span},`);
  if (typeof tpl.bg_rgb === "number") lines.push(`  bg_rgb = ${hexRgbLua(tpl.bg_rgb)},`);
  if (typeof tpl.fg_rgb === "number") lines.push(`  fg_rgb = ${hexRgbLua(tpl.fg_rgb)},`);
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
      if (!node) return "ui.spacer({})";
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

// --- Offline Built-in Fallback Templates (matching `crates/cyd-hub/src/meta_widgets.rs` with Lucide icons & `bind`!) ---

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
    has_builtin_default: true,
    revision: 1,
    nodes: [
      { kind: "col", gap_px: 8, pad_px: 10 },
      { kind: "row", parent_idx: 0, gap_px: 10, grow: 1 },
      {
        kind: "image",
        parent_idx: 1,
        id: "media_art",
        bind: "media.art",
        w_px: 96,
        h_px: 96,
        square: true,
        image_fit: "cover",
        bg_rgb: 0x001e_293b,
        icon: { name: "music", color_rgb: 0x0094_a3b8, size_px: 36 },
      },
      { kind: "col", parent_idx: 1, gap_px: 4, grow: 1, align_cross: "stretch" },
      {
        kind: "label",
        parent_idx: 3,
        id: "media_title",
        bind: "media.title",
        text: "Nothing Playing",
        font_size: 20,
        fg_rgb: 0x00f8_fafc,
        scroll_text: true,
      },
      {
        kind: "label",
        parent_idx: 3,
        id: "media_artist",
        bind: "media.artist",
        text: "Windows Media",
        font_size: 14,
        fg_rgb: 0x0094_a3b8,
      },
      { kind: "spacer", parent_idx: 3, grow: 1 },
      {
        kind: "bar",
        parent_idx: 3,
        id: "media_prog",
        bind: "media.progress",
        h_px: 8,
        bg_rgb: 0x001e_293b,
        fg_rgb: 0x0038_bdf8,
        value: 0,
        min_value: 0,
        max_value: 1000,
      },
      { kind: "row", parent_idx: 0, gap_px: 8, h_px: 44, align_cross: "stretch" },
      {
        kind: "button",
        parent_idx: 8,
        id: "btn_prev",
        grow: 1,
        bg_rgb: 0x001e_293b,
        fg_rgb: 0x00f8_fafc,
        font_size: 16,
        icon: { name: "skip-back", color_rgb: 0x00e2_e8f0, size_px: 24 },
      },
      {
        kind: "button",
        parent_idx: 8,
        id: "btn_play_pause",
        bind: "media.is_playing",
        grow: 2,
        bg_rgb: 0x0025_63eb,
        fg_rgb: 0x00f8_fafc,
        font_size: 16,
        icon: { name: "play", color_rgb: 0x00f8_fafc, size_px: 26 },
        active_icon: { name: "pause", color_rgb: 0x00f8_fafc, size_px: 26 },
      },
      {
        kind: "button",
        parent_idx: 8,
        id: "btn_next",
        grow: 1,
        bg_rgb: 0x001e_293b,
        fg_rgb: 0x00f8_fafc,
        font_size: 16,
        icon: { name: "skip-forward", color_rgb: 0x00e2_e8f0, size_px: 24 },
      },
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
    has_builtin_default: true,
    revision: 1,
    nodes: [
      { kind: "row", gap_px: 12, pad_px: 10 },
      { kind: "col", parent_idx: 0, gap_px: 2, grow: 1, align_cross: "start" },
      {
        kind: "label",
        parent_idx: 1,
        id: "clock_time",
        bind: "clock.time",
        text: "00:00",
        font_size: 32,
        fg_rgb: 0x00f8_fafc,
      },
      {
        kind: "label",
        parent_idx: 1,
        id: "clock_date",
        bind: "clock.date",
        text: "---, --- --",
        font_size: 14,
        fg_rgb: 0x0094_a3b8,
      },
      { kind: "col", parent_idx: 0, gap_px: 6, grow: 1, align_cross: "stretch" },
      { kind: "row", parent_idx: 4, gap_px: 4 },
      {
        kind: "image",
        parent_idx: 5,
        w_px: 20,
        h_px: 20,
        icon: { name: "cpu", color_rgb: 0x0038_bdf8, size_px: 20 },
      },
      { kind: "label", parent_idx: 5, text: "CPU", font_size: 14, fg_rgb: 0x0094_a3b8, grow: 1 },
      {
        kind: "label",
        parent_idx: 5,
        id: "lbl_cpu",
        bind: "sys.cpu_pct",
        text: "0%",
        font_size: 14,
        fg_rgb: 0x0022_c55e,
      },
      {
        kind: "bar",
        parent_idx: 4,
        id: "bar_cpu",
        bind: "sys.cpu_bar",
        h_px: 10,
        bg_rgb: 0x001e_293b,
        fg_rgb: 0x0022_c55e,
        value: 0,
        min_value: 0,
        max_value: 1000,
      },
      { kind: "row", parent_idx: 4, gap_px: 4 },
      {
        kind: "image",
        parent_idx: 10,
        w_px: 20,
        h_px: 20,
        icon: { name: "memory-stick", color_rgb: 0x00a8_55f7, size_px: 20 },
      },
      { kind: "label", parent_idx: 10, text: "RAM", font_size: 14, fg_rgb: 0x0094_a3b8, grow: 1 },
      {
        kind: "label",
        parent_idx: 10,
        id: "lbl_ram",
        bind: "sys.ram_pct",
        text: "0%",
        font_size: 14,
        fg_rgb: 0x00a8_55f7,
      },
      {
        kind: "bar",
        parent_idx: 4,
        id: "bar_ram",
        bind: "sys.ram_bar",
        h_px: 10,
        bg_rgb: 0x001e_293b,
        fg_rgb: 0x00a8_55f7,
        value: 0,
        min_value: 0,
        max_value: 1000,
      },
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
    has_builtin_default: true,
    revision: 1,
    nodes: [
      { kind: "col", gap_px: 6, pad_px: 8, align_cross: "stretch" },
      { kind: "row", parent_idx: 0, gap_px: 4 },
      { kind: "label", parent_idx: 1, id: "vol_title", text: "MASTER", font_size: 14, fg_rgb: 0x0094_a3b8, grow: 1 },
      { kind: "label", parent_idx: 1, id: "vol_pct", bind: "audio.volume_pct", text: "50%", font_size: 14, fg_rgb: 0x0038_bdf8 },
      {
        kind: "slider",
        parent_idx: 0,
        id: "slider_master",
        bind: "audio.volume_level",
        vertical: true,
        grow: 1,
        bg_rgb: 0x001e_293b,
        fg_rgb: 0x0038_bdf8,
        value: 500,
        min_value: 0,
        max_value: 1000,
      },
      { kind: "row", parent_idx: 0, gap_px: 6, h_px: 36, align_cross: "stretch" },
      {
        kind: "button",
        parent_idx: 5,
        id: "btn_vol_down",
        grow: 1,
        bg_rgb: 0x001e_293b,
        fg_rgb: 0x00f8_fafc,
        font_size: 20,
        icon: { name: "minus", color_rgb: 0x00e2_e8f0, size_px: 22 },
      },
      {
        kind: "button",
        parent_idx: 5,
        id: "btn_vol_up",
        grow: 1,
        bg_rgb: 0x001e_293b,
        fg_rgb: 0x00f8_fafc,
        font_size: 20,
        icon: { name: "plus", color_rgb: 0x00e2_e8f0, size_px: 22 },
      },
      {
        kind: "button",
        parent_idx: 0,
        id: "btn_mute",
        bind: "audio.muted",
        h_px: 34,
        bg_rgb: 0x00b4_5309,
        fg_rgb: 0x00f8_fafc,
        font_size: 14,
        icon: { name: "volume-2", color_rgb: 0x00e2_e8f0, size_px: 22 },
        active_icon: { name: "volume-x", color_rgb: 0x00f8_fafc, size_px: 22 },
        active_bg_rgb: 0x0099_1b1b,
      },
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
      { kind: "col", gap_px: 8, pad_px: 10, align_cross: "stretch" },
      { kind: "label", parent_idx: 0, id: "title_lbl", text: "Custom Card", font_size: 16, fg_rgb: 0x00f8_fafc },
      { kind: "row", parent_idx: 0, gap_px: 8, grow: 1, align_cross: "stretch" },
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
  let nextId = `${base}_copy`;
  if (existingIds.has(nextId) || isBuiltinMetaWidgetId(nextId)) {
    for (let n = 2; n < 1000; n++) {
      const cand = `${base}_copy_${n}`.slice(0, MAX_WIDGET_ID_LEN);
      if (!existingIds.has(cand) && !isBuiltinMetaWidgetId(cand)) {
        nextId = cand;
        break;
      }
    }
  }
  const cloned = cloneMetaWidgetTemplate(sourceTpl);
  cloned.id = nextId;
  cloned.name = truncateUtf8Bytes(`${sanitizeLuaComment(sourceTpl.name)} (Copy)`, MAX_LABEL_LEN);
  cloned.source = "user";
  delete cloned.has_builtin_default;
  delete cloned.revision;
  cloned.lua_code = generateLuaCode(cloned);
  return cloned;
}

export function templateFromCompositeWidget(
  widget: WidgetDef,
  sceneActions: Readonly<Record<string, ButtonAction>>,
  existingIds: ReadonlySet<string>
): MetaWidgetTemplate {
  const baseRaw = (widget.template_id || widget.id || "composite_edit").replace(/[^A-Za-z0-9_-]/g, "_");
  const isStarter = isBuiltinMetaWidgetId(baseRaw);
  let targetId = baseRaw;
  if (!widget.template_id && existingIds.has(targetId) && !isStarter) {
    for (let n = 2; n < 1000; n++) {
      const cand = `${baseRaw}_${n}`.slice(0, MAX_WIDGET_ID_LEN);
      if (!existingIds.has(cand)) {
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
    description: `Edited from deck tile "${widget.id}"`,
    default_col_span: Math.max(1, Math.min(MAX_COLS_PER_TAB, widget.col_span)),
    default_row_span: Math.max(1, Math.min(MAX_ROWS_PER_TAB, widget.row_span)),
    bg_rgb: widget.bg_rgb ?? 0x000f_172a,
    fg_rgb: widget.fg_rgb ?? 0x00f8_fafc,
    nodes,
    default_actions: defaultActions,
    source: "user",
    ...(isStarter ? { has_builtin_default: true } : {}),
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
          if (n.id) used.add(n.id);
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

/**
 * Finds the first free rectangle of `(rowSpan × colSpan)` cells on `tab`, or returns `null` if no free space fits.
 */
export function findFirstFreeRect(
  tab: TabDef,
  rowSpan: number,
  colSpan: number
): { row: number; col: number } | null {
  const rows = Math.max(1, tab.rows);
  const cols = Math.max(1, tab.cols);
  if (rowSpan > rows || colSpan > cols) {
    return null;
  }
  const occupied: boolean[][] = Array.from({ length: rows }, () =>
    Array.from({ length: cols }, () => false)
  );
  for (const w of tab.widgets) {
    for (let r = w.row; r < w.row + w.row_span; r++) {
      const rowArr = occupied[r];
      if (!rowArr) continue;
      for (let c = w.col; c < w.col + w.col_span; c++) {
        if (c >= 0 && c < cols) rowArr[c] = true;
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
  return null;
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

  if (!cell) {
    return {
      ok: false,
      error: "No free space on this tab — resize or free cells first.",
    };
  }
  if (targetCell && !isGridRectFree(activeTab, cell.col, cell.row, colSpan, rowSpan)) {
    return {
      ok: false,
      error: `Cell c${cell.col},r${cell.row} (${colSpan}×${rowSpan}) is occupied — free space or drop on an empty area.`,
    };
  }

  const usedIds = collectAllSceneWidgetIds(scene);
  const widgetId = makeUniqueSuffixedId(tpl.id, usedIds);

  const idRemap = new Map<string, string>();
  const templateNodeIds: Record<string, string> = {};
  const clonedNodes: CompositeNode[] = tpl.nodes.map((rawNode, idx) => {
    const clean = normalizeCompositeNode(rawNode, idx === 0);
    if (clean.id) {
      const origId = clean.id;
      const uniqueSubId = makeUniqueSuffixedId(origId, usedIds);
      clean.id = uniqueSubId;
      idRemap.set(origId, uniqueSubId);
      templateNodeIds[origId] = uniqueSubId;
    }
    return clean;
  });

  if (tpl.default_actions) {
    const validTabIds = new Set(scene.tabs.map((t) => t.id));
    for (const [origKey, act] of Object.entries(tpl.default_actions)) {
      const mappedKey = idRemap.get(origKey);
      if (!mappedKey) continue;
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
    template_revision: tpl.revision ?? 1,
    ...(Object.keys(templateNodeIds).length > 0 ? { template_node_ids: templateNodeIds } : {}),
  };

  activeTab.widgets.push(widget);
  return { ok: true, widget };
}

// --- Tree Unflatten / Re-Flatten Engine (Preserves Node Object Identity for Action Map!) ---

interface TreeEntry {
  readonly node: CompositeNode;
  readonly origIdx: number;
  readonly children: TreeEntry[];
}

function unflattenNodes(nodes: readonly CompositeNode[]): TreeEntry | null {
  if (nodes.length === 0) return null;
  const entries: TreeEntry[] = nodes.map((n, idx) => ({
    node: n,
    origIdx: idx,
    children: [],
  }));
  const root = entries[0];
  if (!root) return null;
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
    if (entry === trackedEntry) trackedNewIdx = myIdx;
    // Mutate parent_idx in place so WeakMap<CompositeNode, ButtonAction> identity survives!
    if (parentFlatIdx === null) {
      delete entry.node.parent_idx;
    } else {
      entry.node.parent_idx = parentFlatIdx;
    }
    out.push(entry.node);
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
  if (entry.children.length === 0) return 0;
  let best = 0;
  for (const child of entry.children) {
    best = Math.max(best, 1 + subtreeMaxHeight(child));
  }
  return best;
}

function countSubtreeNodes(entry: TreeEntry): number {
  let total = 1;
  for (const child of entry.children) {
    total += countSubtreeNodes(child);
  }
  return total;
}

function findEntryByOrigIdx(root: TreeEntry, origIdx: number): TreeEntry | null {
  if (root.origIdx === origIdx) return root;
  for (const c of root.children) {
    const found = findEntryByOrigIdx(c, origIdx);
    if (found) return found;
  }
  return null;
}

function findParentOfEntry(root: TreeEntry, target: TreeEntry): TreeEntry | null {
  for (const c of root.children) {
    if (c === target) return root;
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

interface PaletteSpec {
  readonly kind: CompositeNodeKind;
  readonly label: string;
  readonly badge: string;
  readonly category: "Container" | "Interactive" | "Display" | "Layout";
}

const PRIMITIVE_PALETTE: readonly PaletteSpec[] = [
  { kind: "row", label: "Horizontal Row", badge: "ROW", category: "Container" },
  { kind: "col", label: "Vertical Col", badge: "COL", category: "Container" },
  { kind: "button", label: "Button", badge: "BTN", category: "Interactive" },
  { kind: "slider", label: "Slider", badge: "SLD", category: "Interactive" },
  { kind: "label", label: "Text Label", badge: "LBL", category: "Display" },
  { kind: "image", label: "Image / Icon", badge: "IMG", category: "Display" },
  { kind: "bar", label: "Progress Bar", badge: "BAR", category: "Display" },
  { kind: "spacer", label: "Flex Spacer", badge: "SPC", category: "Layout" },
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
  [4, 2, "4×2"],
];

interface StudioSnapshot {
  readonly template: MetaWidgetTemplate;
  readonly nodeActionsByIndex: ReadonlyArray<readonly [number, ButtonAction]>;
  readonly selectedNodeIdx: number;
}

interface CopiedSubtree {
  readonly nodes: CompositeNode[];
  readonly actionsByIndex: ReadonlyArray<readonly [number, ButtonAction]>;
}

export interface EditingDeckWidgetRef {
  readonly tabId: string;
  readonly widgetId: string;
  readonly templateId: string | null;
}

export interface MetaWidgetStudioCallbacks {
  readonly onSaveMetaWidget: (id: string, template: MetaWidgetTemplate) => Promise<MetaWidgetTemplate>;
  readonly onDeleteMetaWidget: (id: string) => Promise<MetaWidgetDeleteResponse | null>;
  readonly onEvalLua: (luaCode: string) => Promise<EvalLuaResponse>;
  readonly onAddToActiveDeckTab: (template: MetaWidgetTemplate) => void;
  readonly onSyncInstances: (id: string, req: SyncMetaWidgetInstancesRequest) => Promise<void>;
  readonly onUploadAsset: (req: UploadAssetRequest) => Promise<AssetMetadata>;
  readonly onNotify: (variant: "info" | "ok" | "warn" | "error", text: string) => void;
  readonly onDirtyStateChanged?: (dirty: boolean) => void;
  readonly onBackToDeck?: () => void;
}

export interface MetaWidgetStudioProps {
  readonly isActivePage: boolean;
  readonly templates: readonly MetaWidgetTemplate[];
  readonly assets: readonly AssetMetadata[];
  readonly sceneTabs: readonly TabDef[];
  readonly activeTab: TabDef;
  readonly screenW: number;
  readonly screenH: number;
  readonly targets: readonly TargetSummary[];
  readonly liveState: LiveStateSnapshot | null;
  readonly connected: boolean;
  readonly saveBusy: boolean;
  readonly syncBusy: boolean;
  readonly uploadBusy: boolean;
  readonly deleteBusyId: string | null;
  readonly editingDeckWidgetRef: EditingDeckWidgetRef | null;
  readonly iconService: IconService;
}

type StageZoomMode = "fit" | "100" | "75";

export class MetaWidgetStudioView {
  private readonly callbacks: MetaWidgetStudioCallbacks;
  private props: MetaWidgetStudioProps;

  private draft: MetaWidgetTemplate;
  /** Tracks each node's bound action by CompositeNode object identity — NEVER deleted mid-keystroke! */
  private nodeActions = new WeakMap<CompositeNode, ButtonAction>();
  private baselineJson: string;
  private draftGen = 0;
  private selectedNodeIdx = 0;
  private previewActiveState = false;
  private previewLiveData = false;
  private stageZoomMode: StageZoomMode = "fit";
  private studioError: string | null = null;
  private justSavedTemplateId: string | null = null;
  private copiedSubtree: CopiedSubtree | null = null;
  private readonly history: UndoStack<StudioSnapshot>;

  // Split pane sizes (px) & Progressive-Disclosure Visibility
  private leftPaneW = 248;
  private rightPaneW = 368;
  private treePaneH = 205;
  private luaPaneH = 250;
  private leftVisible = true;
  private inspectorVisible = true;
  private luaDrawerOpen = false;
  private readonly inspectorSectionStates = new Map<string, boolean>();

  // Interactive Lua 5.4 editor state
  private luaDebounceTimer: number | null = null;
  private luaEvalSeq = 0;
  private luaHasInvalidSyntax = false;
  private luaEvalBusy = false;

  // Persistent DOM mounts
  private readonly layoutEl: HTMLDivElement;
  private readonly leftPane: HTMLElement;
  private readonly rightPane: HTMLElement;
  private readonly leftVSplitHandle: HTMLElement;
  private readonly rightVSplitHandle: HTMLElement;
  private readonly rightHSplitHandle: HTMLElement;
  private readonly paletteMount: HTMLDivElement;
  private readonly libraryMount: HTMLDivElement;
  private readonly topbarMount: HTMLDivElement;
  private readonly syncBannerMount: HTMLDivElement;
  private readonly errorMount: HTMLDivElement;
  private readonly breadcrumbMount: HTMLDivElement;
  private readonly stageMount: HTMLDivElement;
  private readonly activePreviewBtn: HTMLButtonElement;
  private readonly liveDataBtn: HTMLButtonElement;
  private readonly zoomSelect: HTMLSelectElement;
  private readonly treePanelEl: HTMLElement;
  private readonly treeMount: HTMLDivElement;
  private readonly inspectorMount: HTMLElement;
  private readonly luaCardEl: HTMLElement;
  private readonly luaTextareaEl: HTMLTextAreaElement;
  private readonly luaLineCountEl: HTMLSpanElement;
  private readonly luaErrorBannerEl: HTMLDivElement;
  private readonly luaApplyBtn: HTMLButtonElement;
  private readonly luaResetBtn: HTMLButtonElement;
  private readonly luaCopyBtn: HTMLButtonElement;

  private nodeCountBadge: HTMLSpanElement | null = null;
  private saveBtnEl: HTMLButtonElement | null = null;
  private undoBtnEl: HTMLButtonElement | null = null;
  private redoBtnEl: HTMLButtonElement | null = null;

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
    this.hydrateNodeActionsFromTemplate(this.draft);
    this.projectNodeActionsToDraft();
    this.baselineJson = this.serializeCanonicalDraft();
    this.history = new UndoStack<StudioSnapshot>(this.captureSnapshot(), 50);

    const root = el("div", "studio-root");
    const layout = el("div", "studio-layout");
    this.layoutEl = layout;

    const applyHorizontalColumns = (): void => {
      layout.style.setProperty("--studio-left-w", `${this.leftPaneW}px`);
      layout.style.setProperty("--studio-right-w", `${this.rightPaneW}px`);
    };
    applyHorizontalColumns();

    // --- Left Pane ---
    this.leftPane = el("aside", "studio-left-pane studio-scroll-pane");
    this.leftPane.setAttribute("aria-label", "Primitive Palette and Meta-Widget Library");

    const paletteCard = el("section", "studio-card");
    const palHead = el("div", "studio-card-head");
    palHead.append(
      el("span", "inspector-section-title", "Primitives"),
      el("span", "studio-hint-pill", "Drag / Click")
    );
    this.paletteMount = el("div", "studio-palette-grid");
    paletteCard.append(palHead, this.paletteMount);

    const libCard = el("section", "studio-card");
    const libHead = el("div", "studio-card-head");
    libHead.appendChild(el("span", "inspector-section-title", "Library"));
    const newBtn = el("button", "btn btn-xs btn-primary");
    newBtn.type = "button";
    newBtn.append(createUiIcon("plus", 12), el("span", undefined, "New"));
    newBtn.addEventListener("click", () => {
      if (!this.confirmDiscardIfDirty("create a new blank template")) return;
      const existingIds = new Set(this.props.templates.map((t) => t.id));
      this.loadTemplateIntoDraft(createBlankMetaWidgetTemplate(existingIds), false);
    });
    libHead.appendChild(newBtn);
    this.libraryMount = el("div", "studio-library-list");
    libCard.append(libHead, this.libraryMount);

    this.leftPane.append(paletteCard, libCard);

    // --- Center Pane ---
    const centerPane = el("div", "studio-center-pane");
    this.topbarMount = el("div", "studio-topbar");
    this.syncBannerMount = el("div", "studio-sync-mount");
    this.errorMount = el("div", "studio-error-mount");

    const centerSplitBody = el("div", "studio-center-split");

    const stagePanel = el("section", "studio-stage-panel");
    const stageHead = el("div", "studio-subpanel-head");
    const stageHeadLeft = el("div", "studio-subpanel-head-left");
    stageHeadLeft.appendChild(el("span", "inspector-section-title", "Hardware Stage"));

    const stageHeadRight = el("div", "studio-subpanel-head-right");

    this.zoomSelect = el("select", "compact-select compact-select-xs studio-zoom-select");
    this.zoomSelect.setAttribute("aria-label", "Stage zoom");
    const zoomOpts: ReadonlyArray<readonly [StageZoomMode, string]> = [
      ["fit", "Zoom: Fit"],
      ["100", "Zoom: 100%"],
      ["75", "Zoom: 75%"],
    ];
    zoomOpts.forEach(([v, l]) => {
      const o = el("option", undefined, l);
      o.value = v;
      o.selected = this.stageZoomMode === v;
      this.zoomSelect.appendChild(o);
    });
    this.zoomSelect.addEventListener("change", () => {
      this.stageZoomMode = this.zoomSelect.value as StageZoomMode;
      this.renderStage();
    });

    this.liveDataBtn = el("button", "btn btn-xs btn-ghost active-state-toggle");
    this.liveDataBtn.type = "button";
    this.liveDataBtn.setAttribute("aria-pressed", "false");
    this.liveDataBtn.append(createUiIcon("radio", 12), el("span", undefined, "Live Data"));
    this.liveDataBtn.title = "Preview live bound values from cyd-hub (/api/v1/live-state)";
    this.liveDataBtn.addEventListener("click", () => {
      this.previewLiveData = !this.previewLiveData;
      this.liveDataBtn.setAttribute("aria-pressed", this.previewLiveData ? "true" : "false");
      this.liveDataBtn.classList.toggle("active", this.previewLiveData);
      this.renderStage();
    });

    this.activePreviewBtn = el("button", "btn btn-xs btn-ghost active-state-toggle");
    this.activePreviewBtn.type = "button";
    this.activePreviewBtn.setAttribute("aria-pressed", "false");
    this.activePreviewBtn.append(createUiIcon("eye", 12), el("span", undefined, "Active State"));
    this.activePreviewBtn.title = "Preview active_icon / active_label / active_bg_rgb overrides";
    this.activePreviewBtn.addEventListener("click", () => {
      this.previewActiveState = !this.previewActiveState;
      this.activePreviewBtn.setAttribute("aria-pressed", this.previewActiveState ? "true" : "false");
      this.activePreviewBtn.classList.toggle("active", this.previewActiveState);
      this.renderStage();
    });

    stageHeadRight.append(this.zoomSelect, this.liveDataBtn, this.activePreviewBtn);
    stageHead.append(stageHeadLeft, stageHeadRight);

    this.breadcrumbMount = el("div", "studio-breadcrumb-bar");
    this.stageMount = el("div", "studio-stage-wrap studio-scroll-pane");
    stagePanel.append(stageHead, this.breadcrumbMount, this.stageMount);

    this.treePanelEl = el("section", "studio-tree-card");
    this.treePanelEl.style.height = `${this.treePaneH}px`;
    const treeHead = el("div", "studio-subpanel-head");
    treeHead.append(
      el("span", "inspector-section-title", "Composite Tree"),
      el(
        "span",
        "mono-label studio-stage-hint",
        `Drag Canvas <-> Tree · max ${MAX_NODES_PER_COMPOSITE} nodes · depth ${MAX_COMPOSITE_DEPTH}`
      )
    );
    this.treeMount = el("div", "studio-tree-panel studio-scroll-pane");
    this.treePanelEl.append(treeHead, this.treeMount);

    const centerHSplit = createSplitHandle({
      orientation: "horizontal",
      direction: -1,
      minPx: 110,
      maxPx: () => Math.max(110, centerSplitBody.clientHeight - 230),
      defaultPx: 205,
      getSize: () => this.treePaneH,
      setSize: (px) => {
        this.treePaneH = px;
        this.treePanelEl.style.height = `${px}px`;
        this.renderStage();
      },
      ariaLabel: "Resize Studio Stage and Node Tree",
    });

    centerSplitBody.append(stagePanel, centerHSplit, this.treePanelEl);
    centerPane.append(this.topbarMount, this.syncBannerMount, this.errorMount, centerSplitBody);

    // --- Right Pane (Inspector + Collapsible Interactive Lua 5.4 Script Editor) ---
    const rightPane = el("aside", "studio-right-pane");
    this.rightPane = rightPane;
    rightPane.setAttribute("aria-label", "Element Inspector and Lua 5.4 Script Editor");

    this.inspectorMount = el("section", "studio-card studio-inspector-card studio-scroll-pane");

    this.luaCardEl = el("section", "studio-card studio-lua-card");
    this.luaCardEl.style.height = `${this.luaPaneH}px`;

    const luaHead = el("div", "studio-card-head studio-lua-head");
    const luaTitleGroup = el("div", "studio-lua-title-group");
    luaTitleGroup.appendChild(el("span", "inspector-section-title", "Lua 5.4 Script"));
    this.luaLineCountEl = el("span", "tag mono-val", "0 lines");
    luaTitleGroup.appendChild(this.luaLineCountEl);

    const luaBtns = el("div", "studio-lua-actions");
    this.luaCopyBtn = el("button", "btn btn-xs btn-ghost");
    this.luaCopyBtn.type = "button";
    this.luaCopyBtn.title = "Copy Lua 5.4 script to clipboard";
    this.luaCopyBtn.append(createUiIcon("copy", 12), el("span", undefined, "Copy Lua"));
    this.luaCopyBtn.addEventListener("click", () => {
      void copyToClipboard(this.luaTextareaEl.value).then((ok) => {
        this.callbacks.onNotify(
          ok ? "ok" : "error",
          ok ? "Copied Lua to clipboard" : "Copy to clipboard failed."
        );
      });
    });

    this.luaResetBtn = el("button", "btn btn-xs btn-ghost");
    this.luaResetBtn.type = "button";
    this.luaResetBtn.title = "Regenerate Lua script from the current visual canvas";
    this.luaResetBtn.append(createUiIcon("rotate-ccw", 12), el("span", undefined, "Reset from Visual"));
    this.luaResetBtn.addEventListener("click", () => {
      this.cancelPendingLuaEval();
      this.luaHasInvalidSyntax = false;
      this.setLuaErrorBanner(null);
      this.renderLuaPreview(true);
      this.callbacks.onNotify("info", "Lua editor reset from visual layout.");
    });

    this.luaApplyBtn = el("button", "btn btn-xs btn-primary");
    this.luaApplyBtn.type = "button";
    this.luaApplyBtn.title = "Evaluate and apply Lua script to visual preview immediately";
    this.luaApplyBtn.append(createUiIcon("check", 12), el("span", undefined, "Apply Lua"));
    this.luaApplyBtn.addEventListener("click", () => {
      this.cancelPendingLuaEval();
      void this.evaluateLuaFromEditor(true);
    });

    luaBtns.append(this.luaCopyBtn, this.luaResetBtn, this.luaApplyBtn);
    luaHead.append(luaTitleGroup, luaBtns);

    this.luaErrorBannerEl = el("div", "studio-lua-error-banner view-hidden");
    this.luaErrorBannerEl.setAttribute("role", "alert");

    this.luaTextareaEl = document.createElement("textarea");
    this.luaTextareaEl.className = "studio-lua-editor studio-scroll-pane";
    this.luaTextareaEl.spellcheck = false;
    this.luaTextareaEl.autocomplete = "off";
    this.luaTextareaEl.setAttribute("aria-label", "Lua 5.4 meta-widget script editor");
    this.luaTextareaEl.addEventListener("keydown", (evt) => {
      if (evt.key === "Tab") {
        evt.preventDefault();
        const ta = this.luaTextareaEl;
        const start = ta.selectionStart;
        const end = ta.selectionEnd;
        const val = ta.value;
        if (evt.shiftKey) {
          // Outdent 2 spaces if present right before caret
          const lineStart = val.lastIndexOf("\n", Math.max(0, start - 1)) + 1;
          if (val.slice(lineStart, lineStart + 2) === "  ") {
            ta.value = val.slice(0, lineStart) + val.slice(lineStart + 2);
            ta.selectionStart = Math.max(lineStart, start - 2);
            ta.selectionEnd = Math.max(lineStart, end - 2);
            this.handleLuaEditorInput();
          }
        } else {
          ta.value = `${val.slice(0, start)}  ${val.slice(end)}`;
          ta.selectionStart = start + 2;
          ta.selectionEnd = start + 2;
          this.handleLuaEditorInput();
        }
      }
    });
    this.luaTextareaEl.addEventListener("input", () => this.handleLuaEditorInput());

    this.luaCardEl.append(luaHead, this.luaErrorBannerEl, this.luaTextareaEl);

    const rightHSplit = createSplitHandle({
      orientation: "horizontal",
      direction: -1,
      minPx: 140,
      maxPx: () => Math.max(140, rightPane.clientHeight - 168),
      defaultPx: 250,
      getSize: () => this.luaPaneH,
      setSize: (px) => {
        this.luaPaneH = px;
        this.luaCardEl.style.height = `${px}px`;
      },
      ariaLabel: "Resize Studio Inspector and Lua Code Drawer",
    });
    this.rightHSplitHandle = rightHSplit;

    rightPane.append(this.inspectorMount, rightHSplit, this.luaCardEl);

    const leftVSplit = createSplitHandle({
      orientation: "vertical",
      direction: 1,
      minPx: 190,
      maxPx: () => Math.max(190, this.layoutEl.clientWidth - (this.hasRightPaneVisible() ? this.rightPaneW : 0) - 360 - 16),
      defaultPx: 248,
      getSize: () => this.leftPaneW,
      setSize: (px) => {
        this.leftPaneW = px;
        applyHorizontalColumns();
      },
      ariaLabel: "Resize Studio Left Sidebar",
    });
    this.leftVSplitHandle = leftVSplit;

    const rightVSplit = createSplitHandle({
      orientation: "vertical",
      direction: -1,
      minPx: 300,
      maxPx: () => Math.max(300, this.layoutEl.clientWidth - (this.leftVisible ? this.leftPaneW : 0) - 360 - 16),
      defaultPx: 368,
      getSize: () => this.rightPaneW,
      setSize: (px) => {
        this.rightPaneW = px;
        applyHorizontalColumns();
      },
      ariaLabel: "Resize Studio Right Inspector",
    });
    this.rightVSplitHandle = rightVSplit;

    layout.append(this.leftPane, leftVSplit, centerPane, rightVSplit, rightPane);
    root.appendChild(layout);
    container.replaceChildren(root);

    this.applyPanelVisibility();

    if (typeof ResizeObserver !== "undefined") {
      const ro = new ResizeObserver(() => {
        const w = this.layoutEl.clientWidth;
        if (w > 0) {
          const maxLeft = Math.max(190, w - (this.hasRightPaneVisible() ? this.rightPaneW : 0) - 360 - 16);
          if (this.leftPaneW > maxLeft) this.leftPaneW = maxLeft;
          const maxRight = Math.max(300, w - (this.leftVisible ? this.leftPaneW : 0) - 360 - 16);
          if (this.rightPaneW > maxRight) this.rightPaneW = maxRight;
          applyHorizontalColumns();
        }
        const centerH = centerSplitBody.clientHeight;
        if (centerH > 0) {
          const maxTree = Math.max(110, centerH - 230);
          if (this.treePaneH > maxTree) {
            this.treePaneH = maxTree;
            this.treePanelEl.style.height = `${this.treePaneH}px`;
          }
        }
        const rightH = rightPane.clientHeight;
        if (rightH > 0 && this.inspectorVisible && this.luaDrawerOpen) {
          const maxLua = Math.max(140, rightH - 168);
          if (this.luaPaneH > maxLua) {
            this.luaPaneH = maxLua;
            this.luaCardEl.style.height = `${this.luaPaneH}px`;
          }
        }
        if (this.stageZoomMode === "fit" && this.props.isActivePage) {
          this.renderStage();
        }
      });
      ro.observe(this.layoutEl);
      ro.observe(centerSplitBody);
      ro.observe(rightPane);
      ro.observe(this.stageMount);
    }

    // Keyboard shortcuts for Studio
    document.addEventListener("keydown", (evt) => this.handleKeyDown(evt));

    this.renderPalette();
    this.renderAll();
  }

  // --- Object-Identity Node Action Management (Zero Data Loss Mid-Keystroke!) ---

  private hydrateNodeActionsFromTemplate(tpl: MetaWidgetTemplate): void {
    this.nodeActions = new WeakMap<CompositeNode, ButtonAction>();
    if (!tpl.default_actions) return;
    for (const node of tpl.nodes) {
      if (node.id && Object.prototype.hasOwnProperty.call(tpl.default_actions, node.id)) {
        const act = tpl.default_actions[node.id];
        if (act) {
          this.nodeActions.set(node, JSON.parse(JSON.stringify(act)) as ButtonAction);
        }
      }
    }
  }

  private projectNodeActionsToDraft(): void {
    const out: Record<string, ButtonAction> = {};
    for (const node of this.draft.nodes) {
      const act = this.nodeActions.get(node);
      if (act && node.id && node.id.trim().length > 0) {
        out[node.id.trim()] = JSON.parse(JSON.stringify(act)) as ButtonAction;
      }
    }
    this.draft.default_actions = out;
  }

  private getNodeAction(node: CompositeNode): ButtonAction | undefined {
    return this.nodeActions.get(node);
  }

  private setNodeAction(node: CompositeNode, action: ButtonAction | undefined): void {
    if (action) {
      this.nodeActions.set(node, action);
    } else {
      this.nodeActions.delete(node);
    }
    this.projectNodeActionsToDraft();
  }

  private captureSnapshot(): StudioSnapshot {
    const actionsByIndex: Array<readonly [number, ButtonAction]> = [];
    this.draft.nodes.forEach((n, idx) => {
      const act = this.nodeActions.get(n);
      if (act) {
        actionsByIndex.push([idx, JSON.parse(JSON.stringify(act)) as ButtonAction]);
      }
    });
    this.projectNodeActionsToDraft();
    return {
      template: cloneMetaWidgetTemplate(this.draft),
      nodeActionsByIndex: actionsByIndex,
      selectedNodeIdx: this.selectedNodeIdx,
    };
  }

  private restoreSnapshot(snap: StudioSnapshot): void {
    this.draftGen++;
    this.draft = cloneMetaWidgetTemplate(snap.template);
    this.nodeActions = new WeakMap<CompositeNode, ButtonAction>();
    for (const [idx, act] of snap.nodeActionsByIndex) {
      const node = this.draft.nodes[idx];
      if (node) {
        this.nodeActions.set(node, JSON.parse(JSON.stringify(act)) as ButtonAction);
      }
    }
    this.projectNodeActionsToDraft();
    this.selectedNodeIdx = Math.max(0, Math.min(this.draft.nodes.length - 1, snap.selectedNodeIdx));
    this.callbacks.onDirtyStateChanged?.(this.isDirty());
    this.renderAll();
  }

  private recordHistory(coalesce = false): void {
    this.history.record(this.captureSnapshot(), coalesce);
    this.syncUndoRedoButtons();
  }

  private serializeCanonicalDraft(): string {
    this.projectNodeActionsToDraft();
    const actions: Array<readonly [number, ButtonAction]> = [];
    this.draft.nodes.forEach((n, i) => {
      const act = this.nodeActions.get(n);
      if (act) actions.push([i, act]);
    });
    return JSON.stringify({ d: this.draft, a: actions });
  }

  isDirty(): boolean {
    return this.serializeCanonicalDraft() !== this.baselineJson;
  }

  private confirmDiscardIfDirty(actionDesc: string): boolean {
    if (!this.isDirty()) return true;
    return window.confirm(
      `You have unsaved changes to "${this.draft.name || this.draft.id}". Discard them and ${actionDesc}?`
    );
  }

  private hasRightPaneVisible(): boolean {
    return this.inspectorVisible || this.luaDrawerOpen;
  }

  private applyPanelVisibility(): void {
    const rightVisible = this.hasRightPaneVisible();
    this.layoutEl.classList.toggle("hide-left", !this.leftVisible);
    this.layoutEl.classList.toggle("hide-right", !rightVisible);

    this.leftPane.classList.toggle("view-hidden", !this.leftVisible);
    this.leftVSplitHandle.classList.toggle("view-hidden", !this.leftVisible);

    this.rightPane.classList.toggle("view-hidden", !rightVisible);
    this.rightVSplitHandle.classList.toggle("view-hidden", !rightVisible);

    this.inspectorMount.classList.toggle("view-hidden", !this.inspectorVisible);
    this.luaCardEl.classList.toggle("view-hidden", !this.luaDrawerOpen);
    this.rightHSplitHandle.classList.toggle(
      "view-hidden",
      !(this.inspectorVisible && this.luaDrawerOpen)
    );

    if (this.luaDrawerOpen && !this.inspectorVisible) {
      this.luaCardEl.style.height = "100%";
      this.luaCardEl.style.flex = "1 1 auto";
    } else if (this.luaDrawerOpen) {
      this.luaCardEl.style.height = `${this.luaPaneH}px`;
      this.luaCardEl.style.flex = "0 0 auto";
    }
  }

  private cancelPendingLuaEval(): void {
    if (this.luaDebounceTimer !== null) {
      window.clearTimeout(this.luaDebounceTimer);
      this.luaDebounceTimer = null;
    }
    this.luaEvalSeq++;
  }

  private updateLuaLineCount(): void {
    const text = this.luaTextareaEl.value;
    const count = text.length === 0 ? 0 : text.split("\n").length;
    this.luaLineCountEl.textContent = `${count} ${count === 1 ? "line" : "lines"}`;
  }

  private setLuaErrorBanner(errorMsg: string | null): void {
    if (errorMsg && errorMsg.trim().length > 0) {
      this.luaErrorBannerEl.textContent = `Lua error: ${errorMsg}`;
      this.luaErrorBannerEl.classList.remove("view-hidden");
    } else {
      this.luaErrorBannerEl.textContent = "";
      this.luaErrorBannerEl.classList.add("view-hidden");
    }
  }

  private handleLuaEditorInput(): void {
    this.updateLuaLineCount();
    if (this.luaDebounceTimer !== null) {
      window.clearTimeout(this.luaDebounceTimer);
    }
    this.luaDebounceTimer = window.setTimeout(() => {
      this.luaDebounceTimer = null;
      void this.evaluateLuaFromEditor(false);
    }, 450);
  }

  private async evaluateLuaFromEditor(explicitClick: boolean): Promise<void> {
    if (!this.props.connected) {
      if (explicitClick) {
        this.setLuaErrorBanner("Connect to cyd-hub to evaluate Lua 5.4 scripts.");
      }
      return;
    }
    const code = this.luaTextareaEl.value;
    const mySeq = ++this.luaEvalSeq;
    this.luaEvalBusy = true;
    this.luaApplyBtn.disabled = true;

    try {
      const res = await this.callbacks.onEvalLua(code);
      if (mySeq !== this.luaEvalSeq) {
        return;
      }
      if (res.ok && res.template) {
        const prevHasBuiltin = hasBuiltinDefaultTemplate(this.draft);
        const evaluated = cloneMetaWidgetTemplate(res.template);
        if (evaluated.nodes.length === 0) {
          evaluated.nodes = [{ kind: "col", gap_px: 8, pad_px: 10 }];
        }
        if (prevHasBuiltin && isBuiltinMetaWidgetId(evaluated.id)) {
          evaluated.has_builtin_default = true;
        }
        this.luaHasInvalidSyntax = false;
        this.setLuaErrorBanner(null);

        this.draftGen++;
        this.draft = evaluated;
        this.hydrateNodeActionsFromTemplate(this.draft);
        this.projectNodeActionsToDraft();
        this.selectedNodeIdx = Math.max(
          0,
          Math.min(this.draft.nodes.length - 1, this.selectedNodeIdx)
        );
        this.recordHistory(false);
        this.callbacks.onDirtyStateChanged?.(this.isDirty());

        // Live-update visual panels without clobbering the user's Lua textarea cursor!
        this.renderLibrary();
        this.renderTopbar();
        this.renderSyncBanner();
        this.renderErrorBanner();
        this.renderBreadcrumb();
        this.renderStage();
        this.renderTree();
        this.renderInspector();
        if (explicitClick) {
          this.callbacks.onNotify("ok", "Applied Lua script to live preview.");
        }
      } else {
        this.luaHasInvalidSyntax = true;
        this.setLuaErrorBanner(res.error || "Invalid Lua 5.4 meta-widget script.");
      }
    } catch (err) {
      if (mySeq !== this.luaEvalSeq) {
        return;
      }
      this.luaHasInvalidSyntax = true;
      this.setLuaErrorBanner(err instanceof Error ? err.message : String(err));
    } finally {
      if (mySeq === this.luaEvalSeq) {
        this.luaEvalBusy = false;
        this.luaApplyBtn.disabled = false;
      }
    }
  }

  private handleKeyDown(evt: KeyboardEvent): void {
    if (!this.props.isActivePage) return;
    if (document.querySelector(".icon-modal-backdrop")) return;

    const mod = evt.ctrlKey || evt.metaKey;

    if (mod && evt.key.toLowerCase() === "s") {
      evt.preventDefault();
      if (this.props.connected && !this.props.saveBusy) {
        const placed = this.findPlacedInstancesForTemplate(this.draft.id.trim());
        void this.handleSaveDraft(placed.length > 0);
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
    if (mod && evt.key.toLowerCase() === "d") {
      evt.preventDefault();
      if (this.selectedNodeIdx > 0) this.duplicateNode(this.selectedNodeIdx);
      return;
    }
    if (mod && evt.key.toLowerCase() === "c") {
      const sel = window.getSelection();
      if (sel && !sel.isCollapsed) return;
      if (this.selectedNodeIdx > 0) {
        evt.preventDefault();
        this.copyNodeSubtree(this.selectedNodeIdx);
      }
      return;
    }
    if (mod && evt.key.toLowerCase() === "v") {
      if (this.copiedSubtree) {
        evt.preventDefault();
        this.pasteCopiedSubtree();
      }
      return;
    }
    if (evt.key === "Delete" || evt.key === "Backspace") {
      if (this.selectedNodeIdx > 0) {
        evt.preventDefault();
        this.deleteNodeSubtree(this.selectedNodeIdx);
      }
      return;
    }
    if (evt.key === "Escape") {
      const cur = this.draft.nodes[this.selectedNodeIdx];
      if (cur && typeof cur.parent_idx === "number" && cur.parent_idx >= 0) {
        evt.preventDefault();
        this.selectedNodeIdx = cur.parent_idx;
        this.renderBreadcrumb();
        this.renderStage();
        this.renderTree();
        this.renderInspector();
      }
    }
  }

  private performUndo(): void {
    const prev = this.history.undo();
    if (prev) {
      this.restoreSnapshot(prev);
      this.callbacks.onNotify("info", "Undid last Studio change.");
    }
  }

  private performRedo(): void {
    const next = this.history.redo();
    if (next) {
      this.restoreSnapshot(next);
      this.callbacks.onNotify("info", "Redid Studio change.");
    }
  }

  updateProps(nextProps: MetaWidgetStudioProps): void {
    const prevTemplates = this.props.templates;
    const prevConnected = this.props.connected;
    const prevLive = this.props.liveState;
    const prevActivePage = this.props.isActivePage;
    const prevTab = this.props.activeTab;
    const connectedChanged = prevConnected !== nextProps.connected;
    const templatesChanged = prevTemplates !== nextProps.templates;
    const assetsChanged = this.props.assets !== nextProps.assets;
    const tabsChanged = this.props.sceneTabs !== nextProps.sceneTabs;
    const uploadChanged = this.props.uploadBusy !== nextProps.uploadBusy;
    const syncChanged = this.props.syncBusy !== nextProps.syncBusy;
    this.props = nextProps;

    let draftReplaced = false;
    if (!this.isDirty() && (templatesChanged || (connectedChanged && nextProps.connected))) {
      const match = nextProps.templates.find((t) => t.id === this.draft.id);
      if (match && JSON.stringify(match) !== JSON.stringify(this.draft)) {
        this.draftGen++;
        this.draft = cloneMetaWidgetTemplate(match);
        this.hydrateNodeActionsFromTemplate(this.draft);
        this.projectNodeActionsToDraft();
        this.baselineJson = this.serializeCanonicalDraft();
        this.selectedNodeIdx = Math.min(this.selectedNodeIdx, Math.max(0, this.draft.nodes.length - 1));
        this.history.reset(this.captureSnapshot());
        draftReplaced = true;
      }
    }

    this.renderLibrary();
    if (draftReplaced) {
      this.renderAll();
    } else {
      this.updateTopbarBadgesOnly();
      this.renderSyncBanner();
      this.renderErrorBanner();
      if (
        (!prevActivePage && nextProps.isActivePage) ||
        prevTab.cols !== nextProps.activeTab.cols ||
        prevTab.rows !== nextProps.activeTab.rows ||
        (this.previewLiveData && prevLive !== nextProps.liveState)
      ) {
        this.renderStage();
      }
      if (connectedChanged && nextProps.connected) {
        this.props.iconService.clearFailedIcons();
        this.renderStage();
        this.renderInspector();
      } else if (assetsChanged || tabsChanged || connectedChanged || uploadChanged || syncChanged) {
        this.renderInspector();
      }
    }
  }

  loadTemplateIntoDraft(tpl: MetaWidgetTemplate, markAsSavedBaseline: boolean): void {
    this.cancelPendingLuaEval();
    this.luaHasInvalidSyntax = false;
    this.setLuaErrorBanner(null);
    this.draftGen++;
    this.draft = cloneMetaWidgetTemplate(tpl);
    if (this.draft.nodes.length === 0) {
      this.draft.nodes = [{ kind: "col", gap_px: 8, pad_px: 10 }];
    }
    this.hydrateNodeActionsFromTemplate(this.draft);
    this.projectNodeActionsToDraft();
    this.selectedNodeIdx = 0;
    this.studioError = null;
    this.justSavedTemplateId = null;
    this.baselineJson = markAsSavedBaseline ? this.serializeCanonicalDraft() : "";
    this.history.reset(this.captureSnapshot());
    this.callbacks.onDirtyStateChanged?.(this.isDirty());
    this.renderAll();
    this.renderLuaPreview(true);
  }

  private renderAll(): void {
    this.renderLibrary();
    this.renderTopbar();
    this.renderSyncBanner();
    this.renderErrorBanner();
    this.renderBreadcrumb();
    this.renderStage();
    this.renderTree();
    this.renderInspector();
    this.renderLuaPreview();
  }

  private notifyLightEdit(): void {
    this.draftGen++;
    this.projectNodeActionsToDraft();
    this.recordHistory(true);
    this.callbacks.onDirtyStateChanged?.(this.isDirty());
    this.updateTopbarBadgesOnly();
    this.renderErrorBanner();
    this.renderBreadcrumb();
    this.renderStage();
    this.renderTree();
    this.renderLuaPreview();
  }

  private notifyStructuralEdit(): void {
    this.draftGen++;
    this.projectNodeActionsToDraft();
    this.recordHistory(false);
    this.callbacks.onDirtyStateChanged?.(this.isDirty());
    this.renderAll();
  }

  private syncUndoRedoButtons(): void {
    if (this.undoBtnEl) this.undoBtnEl.disabled = !this.history.canUndo();
    if (this.redoBtnEl) this.redoBtnEl.disabled = !this.history.canRedo();
  }

  private updateTopbarBadgesOnly(): void {
    this.syncUndoRedoButtons();
    if (this.nodeCountBadge) {
      const count = this.draft.nodes.length;
      this.nodeCountBadge.textContent = `${count} / ${MAX_NODES_PER_COMPOSITE} items`;
      this.nodeCountBadge.className =
        count > MAX_NODES_PER_COMPOSITE
          ? "tag danger"
          : count >= 20
            ? "tag warn"
            : "tag usb";
    }
    if (this.saveBtnEl) {
      const placed = this.findPlacedInstancesForTemplate(this.draft.id.trim());
      this.saveBtnEl.disabled = this.props.saveBusy || this.props.syncBusy || !this.props.connected;
      this.saveBtnEl.textContent = this.props.saveBusy
        ? "Saving…"
        : placed.length > 0
          ? "Save & Apply to Deck"
          : "Save Template";
    }
    this.luaApplyBtn.disabled = this.luaEvalBusy || !this.props.connected;
  }

  // --- Placed Instance Counting & Sync Banner ---

  private findPlacedInstancesForTemplate(templateId: string): WidgetDef[] {
    const out: WidgetDef[] = [];
    for (const tab of this.props.sceneTabs) {
      for (const w of tab.widgets) {
        if (w.kind === "composite" && w.template_id === templateId) {
          out.push(w);
        }
      }
    }
    return out;
  }

  private renderSyncBanner(): void {
    this.syncBannerMount.replaceChildren();
    const tid = this.draft.id.trim();
    const placed = tid ? this.findPlacedInstancesForTemplate(tid) : [];
    const savedTpl = this.props.templates.find((t) => t.id === tid);
    const savedRev = savedTpl?.revision ?? 0;
    const outdatedCount = placed.filter((w) => (w.template_revision ?? 0) < savedRev).length;
    const showSync =
      (this.justSavedTemplateId === tid && placed.length > 0) ||
      (outdatedCount > 0 && !this.isDirty());
    const fromDeckRef = this.props.editingDeckWidgetRef;

    if (!showSync && !fromDeckRef) {
      return;
    }

    const bar = el("div", `studio-sync-banner${showSync ? " highlight" : ""}`);
    const left = el("div", "studio-sync-left");

    if (showSync) {
      left.append(
        createUiIcon("refresh", 14),
        el(
          "span",
          undefined,
          `${placed.length} placed instance${placed.length === 1 ? "" : "s"} of "${tid}" on Deck${outdatedCount > 0 ? ` (${outdatedCount} behind rev ${savedRev})` : ""}.`
        )
      );
    } else if (fromDeckRef) {
      left.append(
        createUiIcon("layers", 14),
        el("span", undefined, `Editing from Deck widget "${fromDeckRef.widgetId}"`)
      );
    }

    const actions = el("div", "studio-sync-actions");
    if (showSync && placed.length > 0) {
      const syncBtn = el(
        "button",
        "btn btn-xs btn-primary",
        this.props.syncBusy
          ? "Syncing…"
          : `Sync ${placed.length} Placed Instance${placed.length === 1 ? "" : "s"}`
      );
      syncBtn.type = "button";
      syncBtn.disabled = this.props.syncBusy || !this.props.connected;
      syncBtn.addEventListener("click", () => {
        void this.callbacks
          .onSyncInstances(tid, { preserve_span: true, preserve_custom_actions: true })
          .then(() => {
            this.justSavedTemplateId = null;
            this.renderSyncBanner();
          });
      });
      actions.appendChild(syncBtn);
    }

    if (fromDeckRef && this.callbacks.onBackToDeck) {
      const backBtn = el("button", "btn btn-xs btn-ghost");
      backBtn.type = "button";
      backBtn.append(createUiIcon("chevron-left", 12), el("span", undefined, "Back to Deck"));
      backBtn.addEventListener("click", () => this.callbacks.onBackToDeck?.());
      actions.appendChild(backBtn);
    }

    bar.append(left, actions);
    this.syncBannerMount.appendChild(bar);
  }

  // --- Left Pane: Primitive Palette ---

  private renderPalette(): void {
    this.paletteMount.replaceChildren();

    PRIMITIVE_PALETTE.forEach((spec) => {
      const btn = el("button", `studio-palette-item cat-${spec.category.toLowerCase()}`);
      btn.type = "button";
      btn.draggable = true;
      btn.title = `Click to add ${spec.label} into selected container, or drag onto Stage/Tree`;

      const badge = el("span", "studio-prim-badge", spec.badge);
      const textWrap = el("div", "studio-prim-meta");
      textWrap.append(
        el("span", "studio-prim-name", spec.label),
        el("span", "studio-prim-cat", spec.category)
      );
      btn.append(badge, textWrap);

      btn.addEventListener("dragstart", (evt) => {
        setActiveStudioDrag({ type: "primitive", kind: spec.kind });
        if (evt.dataTransfer) {
          evt.dataTransfer.effectAllowed = "copy";
          evt.dataTransfer.setData(DND_MIME_PRIMITIVE, spec.kind);
          evt.dataTransfer.setData("text/plain", spec.kind);
        }
        btn.classList.add("dragging");
      });
      btn.addEventListener("dragend", () => {
        setActiveStudioDrag(null);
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
    if (selected && (selected.kind === "row" || selected.kind === "col")) return this.selectedNodeIdx;
    if (selected && typeof selected.parent_idx === "number" && selected.parent_idx >= 0) {
      const parent = this.draft.nodes[selected.parent_idx];
      if (parent && (parent.kind === "row" || parent.kind === "col")) return selected.parent_idx;
    }
    return 0;
  }

  // --- Left Pane: Meta-Widget Library ---

  private renderLibrary(): void {
    this.libraryMount.replaceChildren();
    if (this.props.templates.length === 0) {
      this.libraryMount.appendChild(el("div", "empty-state", "No meta-widget templates loaded yet."));
      return;
    }

    const existingIds = new Set(this.props.templates.map((t) => t.id));

    this.props.templates.forEach((tpl) => {
      const isActive = tpl.id === this.draft.id;
      const hasBuiltin = hasBuiltinDefaultTemplate(tpl);
      const isCustomizedStarter = tpl.source === "user" && hasBuiltin;
      const item = el("div", `studio-lib-item${isActive ? " active" : ""}`);

      const mainBtn = el("button", "studio-lib-select-btn");
      mainBtn.type = "button";
      mainBtn.addEventListener("click", () => {
        if (tpl.id === this.draft.id && !this.isDirty()) return;
        if (!this.confirmDiscardIfDirty(`open "${tpl.name}"`)) return;
        this.loadTemplateIntoDraft(tpl, true);
      });

      const headRow = el("div", "studio-lib-head");
      headRow.appendChild(el("span", "studio-lib-name", tpl.name));

      const pills = el("div", "studio-lib-pills");
      const srcClass =
        tpl.source === "builtin"
          ? "usb"
          : tpl.source === "lua"
            ? "wifi"
            : isCustomizedStarter
              ? "warn"
              : "ok";
      const srcLabel =
        tpl.source === "builtin"
          ? "Starter"
          : tpl.source === "lua"
            ? "Lua"
            : isCustomizedStarter
              ? "Customized"
              : "Custom";
      pills.append(
        el("span", `tag ${srcClass}`, srcLabel),
        el("span", "tag", `${tpl.default_col_span}×${tpl.default_row_span}`)
      );
      headRow.appendChild(pills);

      if (tpl.description) {
        mainBtn.appendChild(el("div", "studio-lib-desc", tpl.description));
      } else {
        mainBtn.appendChild(
          el("div", "studio-lib-id mono-val", `${tpl.nodes.length} elements`)
        );
      }
      mainBtn.prepend(headRow);

      const actionsRow = el("div", "studio-lib-actions");

      const dupBtn = el("button", "btn btn-xs btn-ghost");
      dupBtn.type = "button";
      dupBtn.append(createUiIcon("copy", 11), el("span", undefined, "Duplicate"));
      dupBtn.title = `Create a separate copy of "${tpl.name}"`;
      dupBtn.addEventListener("click", (evt) => {
        evt.stopPropagation();
        if (!this.confirmDiscardIfDirty(`duplicate "${tpl.name}"`)) return;
        const copy = cloneTemplateAsCustom(tpl, existingIds);
        this.loadTemplateIntoDraft(copy, false);
        this.callbacks.onNotify("ok", `Duplicated "${tpl.name}" as "${copy.name}".`);
      });
      actionsRow.appendChild(dupBtn);

      if (isCustomizedStarter) {
        const isResetting = this.props.deleteBusyId === tpl.id;
        const resetBtn = el("button", "btn btn-xs btn-warn");
        resetBtn.type = "button";
        resetBtn.disabled = isResetting || !this.props.connected;
        resetBtn.append(
          createUiIcon("rotate-ccw", 11),
          el("span", undefined, isResetting ? "Resetting…" : "Reset Default")
        );
        resetBtn.title = `Restore "${tpl.name}" to factory Starter default`;
        resetBtn.addEventListener("click", (evt) => {
          evt.stopPropagation();
          if (!window.confirm(`Reset "${tpl.name}" back to its factory starter layout?`)) return;
          void this.handleResetOrDeleteTemplate(tpl.id, true);
        });
        actionsRow.appendChild(resetBtn);
      } else if (tpl.source === "user") {
        const isDeleting = this.props.deleteBusyId === tpl.id;
        const delBtn = el("button", "btn btn-xs btn-danger");
        delBtn.type = "button";
        delBtn.disabled = isDeleting || !this.props.connected;
        delBtn.append(createUiIcon("trash", 11), el("span", undefined, isDeleting ? "Deleting…" : "Delete"));
        delBtn.title = `Delete custom template "${tpl.name}"`;
        delBtn.addEventListener("click", (evt) => {
          evt.stopPropagation();
          if (!window.confirm(`Delete custom template "${tpl.name}"?`)) return;
          void this.handleResetOrDeleteTemplate(tpl.id, false);
        });
        actionsRow.appendChild(delBtn);
      }

      item.append(mainBtn, actionsRow);
      this.libraryMount.appendChild(item);
    });
  }

  private async handleResetOrDeleteTemplate(id: string, isReset: boolean): Promise<void> {
    const res = await this.callbacks.onDeleteMetaWidget(id);
    if (!res) return;
    if (res.reset_to_default && res.template && this.draft.id === id) {
      this.loadTemplateIntoDraft(res.template, true);
    } else if (!isReset && res.deleted && this.draft.id === id) {
      const nextTpl =
        this.props.templates.find((t) => t.id !== id) ?? createBuiltinMetaWidgetTemplates()[0];
      if (nextTpl) {
        this.loadTemplateIntoDraft(nextTpl, true);
      }
    }
  }

  // --- Center Top Bar ---

  private renderTopbar(): void {
    this.topbarMount.replaceChildren();
    const tid = this.draft.id.trim();
    const savedMatch = this.props.templates.find((t) => t.id === tid);
    const hasBuiltin = hasBuiltinDefaultTemplate(savedMatch ?? this.draft);
    const isCustomizedStarter = (savedMatch?.source ?? this.draft.source) === "user" && hasBuiltin;
    const isUnmodifiedStarter = (savedMatch?.source ?? this.draft.source) === "builtin" && hasBuiltin;
    const placedInstances = tid ? this.findPlacedInstancesForTemplate(tid) : [];

    const row1 = el("div", "studio-topbar-row");

    // Workspace panel toggles (Library, Inspector, </> Lua Code)
    const panelGroup = el("div", "btn-icon-group");
    const libToggle = el("button", `btn btn-xs btn-ghost panel-toggle-btn${this.leftVisible ? " active" : ""}`);
    libToggle.type = "button";
    libToggle.setAttribute("aria-pressed", this.leftVisible ? "true" : "false");
    libToggle.title = this.leftVisible ? "Hide Library & Primitives sidebar" : "Show Library & Primitives sidebar";
    libToggle.append(createUiIcon("panel-left", 13), el("span", undefined, "Library"));
    libToggle.addEventListener("click", () => {
      this.leftVisible = !this.leftVisible;
      this.applyPanelVisibility();
      this.renderTopbar();
      this.renderStage();
    });

    const inspToggle = el("button", `btn btn-xs btn-ghost panel-toggle-btn${this.inspectorVisible ? " active" : ""}`);
    inspToggle.type = "button";
    inspToggle.setAttribute("aria-pressed", this.inspectorVisible ? "true" : "false");
    inspToggle.title = this.inspectorVisible ? "Hide Inspector panel" : "Show Inspector panel";
    inspToggle.append(createUiIcon("panel-right", 13), el("span", undefined, "Inspector"));
    inspToggle.addEventListener("click", () => {
      this.inspectorVisible = !this.inspectorVisible;
      this.applyPanelVisibility();
      this.renderTopbar();
      this.renderStage();
    });

    const luaToggle = el("button", `btn btn-xs btn-ghost panel-toggle-btn${this.luaDrawerOpen ? " active" : ""}`);
    luaToggle.type = "button";
    luaToggle.setAttribute("aria-pressed", this.luaDrawerOpen ? "true" : "false");
    luaToggle.title = this.luaDrawerOpen ? "Hide Lua 5.4 Script Editor" : "Open interactive Lua 5.4 Script Editor";
    luaToggle.append(createUiIcon("code", 13), el("span", undefined, "Lua Code"));
    luaToggle.addEventListener("click", () => {
      this.luaDrawerOpen = !this.luaDrawerOpen;
      this.applyPanelVisibility();
      if (this.luaDrawerOpen) {
        this.renderLuaPreview(false);
      }
      this.renderTopbar();
      this.renderStage();
    });

    panelGroup.append(libToggle, inspToggle, luaToggle);

    // Undo / Redo cluster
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

    // Friendly Name input (Template ID & Description tucked cleanly in Technical & IDs!)
    const nameWrap = el("label", "inline-field");
    nameWrap.appendChild(el("span", "inline-field-label", "Name"));
    const nameInput = el("input", "studio-name-input");
    nameInput.type = "text";
    nameInput.maxLength = MAX_LABEL_LEN;
    nameInput.value = this.draft.name;
    nameInput.placeholder = "Card name";
    nameInput.addEventListener("input", () => {
      this.draft.name = nameInput.value;
      this.notifyLightEdit();
    });
    nameWrap.appendChild(nameInput);

    // Subtle Starter / Customized badge (never read-only locked!)
    if (isCustomizedStarter) {
      row1.append(panelGroup, histGroup, nameWrap, el("span", "tag warn", "Customized"));
    } else if (isUnmodifiedStarter) {
      row1.append(panelGroup, histGroup, nameWrap, el("span", "tag usb", "Starter"));
    } else {
      row1.append(panelGroup, histGroup, nameWrap);
    }

    const count = this.draft.nodes.length;
    const countBadge = el(
      "span",
      count > MAX_NODES_PER_COMPOSITE ? "tag danger" : count >= 20 ? "tag warn" : "tag usb",
      `${count} / ${MAX_NODES_PER_COMPOSITE} items`
    );
    this.nodeCountBadge = countBadge;
    row1.appendChild(countBadge);

    // Row 2: Card Size (W×H) + Card BG/FG + Primary Save / Reset / Duplicate / Add to Deck Actions
    const row2 = el("div", "studio-topbar-row");

    const spanBar = el("div", "studio-span-bar");
    const makeSpanStepper = (label: string, val: number, maxVal: number, onApply: (n: number) => void): HTMLElement => {
      const wrap = el("div", "inline-field");
      wrap.appendChild(el("span", "inline-field-label", label));
      const st = el("div", "num-stepper num-stepper-xs");
      const minus = el("button", "stepper-btn");
      minus.type = "button";
      minus.appendChild(createUiIcon("minus", 11));
      minus.disabled = val <= 1;
      const inp = el("input", "stepper-input");
      inp.type = "number";
      inp.min = "1";
      inp.max = String(maxVal);
      inp.value = String(val);
      const plus = el("button", "stepper-btn");
      plus.type = "button";
      plus.appendChild(createUiIcon("plus", 11));
      plus.disabled = val >= maxVal;

      const readCur = (): number => {
        const p = Number.parseInt(inp.value, 10);
        return Number.isInteger(p) ? p : val;
      };
      minus.addEventListener("click", () => onApply(Math.max(1, readCur() - 1)));
      plus.addEventListener("click", () => onApply(Math.min(maxVal, readCur() + 1)));
      inp.addEventListener("input", () => {
        const p = Number.parseInt(inp.value, 10);
        if (Number.isInteger(p) && p >= 1 && p <= maxVal) {
          minus.disabled = p <= 1;
          plus.disabled = p >= maxVal;
          if (label === "W") this.draft.default_col_span = p;
          else this.draft.default_row_span = p;
          this.notifyLightEdit();
        }
      });
      st.append(minus, inp, plus);
      wrap.appendChild(st);
      return wrap;
    };

    spanBar.append(
      makeSpanStepper("W", this.draft.default_col_span, MAX_COLS_PER_TAB, (n) => {
        this.draft.default_col_span = n;
        this.notifyStructuralEdit();
      }),
      makeSpanStepper("H", this.draft.default_row_span, MAX_ROWS_PER_TAB, (n) => {
        this.draft.default_row_span = n;
        this.notifyStructuralEdit();
      })
    );

    const spanGroup = el("div", "preset-chips studio-span-presets");
    SPAN_PRESETS.slice(0, 6).forEach(([c, r, lbl]) => {
      const active = this.draft.default_col_span === c && this.draft.default_row_span === r;
      const btn = el("button", `preset-chip${active ? " active" : ""}`, lbl);
      btn.type = "button";
      btn.addEventListener("click", () => {
        this.draft.default_col_span = c;
        this.draft.default_row_span = r;
        this.notifyStructuralEdit();
      });
      spanGroup.appendChild(btn);
    });
    spanBar.appendChild(spanGroup);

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
    cardFgWrap.appendChild(el("span", "inline-field-label", "Text"));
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

    // Duplicate button (always available if user wants a second copy)
    const dupBtn = el("button", "btn btn-xs btn-ghost");
    dupBtn.type = "button";
    dupBtn.append(createUiIcon("copy", 12), el("span", undefined, "Duplicate"));
    dupBtn.title = "Save a separate copy with a new ID";
    dupBtn.addEventListener("click", () => {
      const existingIds = new Set(this.props.templates.map((t) => t.id));
      const copy = cloneTemplateAsCustom(this.draft, existingIds);
      this.loadTemplateIntoDraft(copy, false);
      this.callbacks.onNotify("ok", `Duplicated as "${copy.name}" (${copy.id}).`);
    });
    actionBtns.appendChild(dupBtn);

    // Reset Default button when editing a customized starter template
    if (isCustomizedStarter) {
      const isResetting = this.props.deleteBusyId === tid;
      const resetBtn = el("button", "btn btn-xs btn-warn");
      resetBtn.type = "button";
      resetBtn.disabled = isResetting || !this.props.connected;
      resetBtn.append(
        createUiIcon("rotate-ccw", 12),
        el("span", undefined, isResetting ? "Resetting…" : "Reset Default")
      );
      resetBtn.title = "Restore this starter template to its factory default";
      resetBtn.addEventListener("click", () => {
        if (!window.confirm(`Reset "${this.draft.name}" back to its factory starter default?`)) return;
        void this.handleResetOrDeleteTemplate(tid, true);
      });
      actionBtns.appendChild(resetBtn);
    }

    // Direct in-place Save (works for starters AND custom templates!)
    const saveBtn = el(
      "button",
      "btn btn-sm btn-primary",
      this.props.saveBusy
        ? "Saving…"
        : placedInstances.length > 0
          ? "Save & Apply to Deck"
          : "Save Template"
    );
    saveBtn.type = "button";
    saveBtn.disabled = this.props.saveBusy || this.props.syncBusy || !this.props.connected;
    saveBtn.title = this.props.connected
      ? placedInstances.length > 0
        ? `Save changes and update ${placedInstances.length} placed tile(s) on your deck (Ctrl+S)`
        : `Save changes to "${tid}" (Ctrl+S)`
      : "Connect to cyd-hub to save templates";
    saveBtn.addEventListener("click", () => void this.handleSaveDraft(placedInstances.length > 0));
    this.saveBtnEl = saveBtn;
    actionBtns.appendChild(saveBtn);

    const addToDeckBtn = el("button", "btn btn-sm btn-success", "Add to Deck");
    addToDeckBtn.type = "button";
    addToDeckBtn.title = "Place this card onto the active Deck Editor tab";
    addToDeckBtn.addEventListener("click", () => {
      this.projectNodeActionsToDraft();
      const errs = validateMetaWidgetTemplateClient(this.draft);
      if (errs.length > 0) {
        this.studioError = errs.join(" · ");
        this.renderErrorBanner();
        return;
      }
      this.studioError = null;
      const prepared = prepareTemplateForPut(this.draft);
      this.callbacks.onAddToActiveDeckTab(prepared);
    });

    actionBtns.append(addToDeckBtn);
    row2.append(spanBar, cardBgWrap, cardFgWrap, actionBtns);

    this.topbarMount.append(row1, row2);
  }

  private async handleSaveDraft(syncPlacedInstances = false): Promise<void> {
    if (this.luaDebounceTimer !== null) {
      this.cancelPendingLuaEval();
      await this.evaluateLuaFromEditor(false);
    }
    if (this.luaHasInvalidSyntax) {
      this.callbacks.onNotify("warn", "Fix the Lua syntax error (or click Reset from Visual) before saving.");
      return;
    }
    this.projectNodeActionsToDraft();
    const errs = validateMetaWidgetTemplateClient(this.draft);
    if (errs.length > 0) {
      this.studioError = errs.join(" · ");
      this.renderErrorBanner();
      return;
    }
    this.studioError = null;
    const savedGen = this.draftGen;
    try {
      const payload = prepareTemplateForPut(this.draft);
      const saved = await this.callbacks.onSaveMetaWidget(payload.id, payload);
      this.justSavedTemplateId = saved.id;
      if (this.draftGen === savedGen) {
        this.draft = cloneMetaWidgetTemplate(saved);
        this.hydrateNodeActionsFromTemplate(this.draft);
        this.projectNodeActionsToDraft();
        this.baselineJson = this.serializeCanonicalDraft();
        this.callbacks.onDirtyStateChanged?.(false);
        this.renderAll();
      } else {
        this.baselineJson = JSON.stringify({ d: saved, a: [] });
        this.callbacks.onDirtyStateChanged?.(this.isDirty());
        this.renderLibrary();
        this.renderSyncBanner();
        this.updateTopbarBadgesOnly();
      }

      if (syncPlacedInstances) {
        const placed = this.findPlacedInstancesForTemplate(saved.id);
        if (placed.length > 0) {
          await this.callbacks.onSyncInstances(saved.id, {
            preserve_span: true,
            preserve_custom_actions: true,
          });
          this.justSavedTemplateId = null;
          this.renderSyncBanner();
        }
      }
    } catch (err) {
      this.studioError = err instanceof Error ? err.message : String(err);
      this.renderErrorBanner();
    }
  }

  private renderErrorBanner(): void {
    this.errorMount.replaceChildren();
    this.projectNodeActionsToDraft();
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
        line.append(el("strong", undefined, "Template checks: "), el("span", undefined, clientErrors.join(" · ")));
        box.appendChild(line);
      }
      this.errorMount.appendChild(box);
    }
  }

  // --- Clickable Node Breadcrumb Bar ---

  private renderBreadcrumb(): void {
    this.breadcrumbMount.replaceChildren();
    const nodes = this.draft.nodes;
    if (nodes.length === 0) return;

    const chain: number[] = [];
    let cursor: number | null | undefined = this.selectedNodeIdx;
    let guard = 0;
    while (typeof cursor === "number" && cursor >= 0 && cursor < nodes.length && guard < 16) {
      chain.unshift(cursor);
      cursor = cursor === 0 ? null : nodes[cursor]?.parent_idx;
      guard++;
    }

    chain.forEach((nIdx, i) => {
      if (i > 0) {
        const sep = el("span", "breadcrumb-sep");
        sep.appendChild(createUiIcon("chevron-right", 11));
        this.breadcrumbMount.appendChild(sep);
      }
      const node = nodes[nIdx];
      const label = node
        ? `#${nIdx} ${node.kind.toUpperCase()}${node.id ? ` (${node.id})` : ""}`
        : `#${nIdx}`;
      const isCurrent = nIdx === this.selectedNodeIdx;
      const btn = el("button", `breadcrumb-btn mono-val${isCurrent ? " active" : ""}`, label);
      btn.type = "button";
      btn.addEventListener("click", () => {
        this.selectedNodeIdx = nIdx;
        this.renderBreadcrumb();
        this.renderStage();
        this.renderTree();
        this.renderInspector();
      });
      this.breadcrumbMount.appendChild(btn);
    });
  }

  // --- Unified Drag Validation (Canvas <-> Tree, Zero False Green!) ---

  private validateStudioDrop(
    source: StudioDragPayload,
    targetIdx: number,
    mode: "into" | "before" | "after"
  ): DropValidationResult {
    const targetNode = this.draft.nodes[targetIdx];
    if (!targetNode) {
      return { valid: false, label: "Invalid target" };
    }
    const isContainer = targetNode.kind === "row" || targetNode.kind === "col";
    const depths = computeDepths(this.draft.nodes);

    if (source.type === "primitive") {
      if (this.draft.nodes.length >= MAX_NODES_PER_COMPOSITE) {
        return { valid: false, label: `Max ${MAX_NODES_PER_COMPOSITE} nodes` };
      }
      const parentIdx = mode === "into" && isContainer ? targetIdx : (targetNode.parent_idx ?? 0);
      const newDepth = (depths[parentIdx] ?? 0) + 1;
      if (newDepth > MAX_COMPOSITE_DEPTH) {
        return { valid: false, label: `Max depth ${MAX_COMPOSITE_DEPTH}` };
      }
      const verb =
        mode === "into" && isContainer
          ? `Drop ${source.kind.toUpperCase()} into #${targetIdx} ${targetNode.kind.toUpperCase()}`
          : `Insert ${source.kind.toUpperCase()} ${mode} #${targetIdx}`;
      return { valid: true, label: verb };
    }

    // Moving existing node
    const fromIdx = source.idx;
    if (fromIdx <= 0 || fromIdx === targetIdx) {
      return { valid: false, label: "Cannot move here" };
    }
    const root = unflattenNodes(this.draft.nodes);
    if (!root) return { valid: false, label: "Invalid tree" };
    const moving = findEntryByOrigIdx(root, fromIdx);
    const target = findEntryByOrigIdx(root, targetIdx);
    if (!moving || !target) return { valid: false, label: "Node not found" };
    if (isDescendantOrSelf(moving, target)) {
      return { valid: false, label: "Cannot drop into descendant" };
    }

    const destParentIdx =
      mode === "into" && isContainer ? targetIdx : (targetNode.parent_idx ?? 0);
    const destParentNode = this.draft.nodes[destParentIdx];
    if (!destParentNode || (destParentNode.kind !== "row" && destParentNode.kind !== "col")) {
      return { valid: false, label: "Target must be Row or Col" };
    }
    const destDepth = depths[destParentIdx] ?? 0;
    const movingHeight = subtreeMaxHeight(moving);
    if (destDepth + 1 + movingHeight > MAX_COMPOSITE_DEPTH) {
      return { valid: false, label: `Max depth ${MAX_COMPOSITE_DEPTH}` };
    }

    const label =
      mode === "into" && isContainer
        ? `Drop #${fromIdx} into #${targetIdx} ${targetNode.kind.toUpperCase()}`
        : `Move #${fromIdx} ${mode} #${targetIdx}`;
    return { valid: true, label };
  }

  // --- Center Stage: Real Active-Tab Hardware 1:1 Canvas + Overflow Analyzer ---

  private renderStage(): void {
    this.stageMount.replaceChildren();

    const tab = this.props.activeTab;
    const hw = computeHardwareCardPixels(
      this.props.screenW || DEFAULT_SCREEN_W,
      this.props.screenH || DEFAULT_SCREEN_H,
      tab.cols,
      tab.rows,
      this.draft.default_col_span,
      this.draft.default_row_span
    );
    const overflowIssues = analyzeCompositeOverflow(this.draft.nodes, hw.cardW, hw.cardH);

    // Compute clean viewport fit scale while rendering internals at true 1:1 logical pixels!
    const availStageW = Math.max(220, this.stageMount.clientWidth - 40);
    const availStageH = Math.max(160, this.stageMount.clientHeight - 56);
    const fitZoom = Math.min(1.0, availStageW / hw.cardW, availStageH / hw.cardH);
    const appliedZoom =
      this.stageZoomMode === "100"
        ? 1.0
        : this.stageZoomMode === "75"
          ? 0.75
          : Math.max(0.35, Math.min(1.0, fitZoom));

    const frame = el("div", "studio-preview-frame");

    const metaRow = el("div", "studio-preview-meta-row");
    const sizeLabel = el(
      "span",
      "studio-preview-dims mono-val",
      `${hw.cardW}×${hw.cardH} px on ${tab.title || tab.id} ${tab.cols}×${tab.rows} · ${Math.round(appliedZoom * 100)}%`
    );
    metaRow.appendChild(sizeLabel);

    if (overflowIssues.length > 0) {
      const severity = overflowIssues.some((i) => i.requiredPx > i.availablePx + 16) ? "danger" : "warn";
      const warnBadge = el("span", `tag ${severity} studio-overflow-badge`);
      warnBadge.append(
        createUiIcon("alert-triangle", 11),
        el("span", undefined, `Overflow (${overflowIssues.length})`)
      );
      warnBadge.title = overflowIssues.map((i) => i.message).join("\n");
      metaRow.appendChild(warnBadge);
    }

    const zoomBox = el("div", "studio-zoom-box");
    zoomBox.style.width = `${Math.round(hw.cardW * appliedZoom)}px`;
    zoomBox.style.height = `${Math.round(hw.cardH * appliedZoom)}px`;

    const card = el("div", "studio-preview-card");
    card.style.width = `${hw.cardW}px`;
    card.style.height = `${hw.cardH}px`;
    card.style.transform = `scale(${appliedZoom})`;
    card.style.transformOrigin = "top left";
    card.style.backgroundColor = rgbU32ToHex(this.draft.bg_rgb, 0x000f_172a);
    card.style.color = rgbU32ToHex(this.draft.fg_rgb, DEFAULT_FG_RGB);

    card.addEventListener("dragover", (evt) => {
      const drag = getActiveStudioDrag();
      if (!drag) return;
      const val = this.validateStudioDrop(drag, 0, "into");
      evt.preventDefault();
      if (evt.dataTransfer) {
        evt.dataTransfer.dropEffect = val.valid ? (drag.type === "node" ? "move" : "copy") : "none";
      }
      card.classList.toggle("drop-hover", val.valid);
      card.classList.toggle("drop-invalid", !val.valid);
    });
    card.addEventListener("dragleave", (evt) => {
      if (evt.relatedTarget instanceof Node && card.contains(evt.relatedTarget)) return;
      card.classList.remove("drop-hover", "drop-invalid");
      hideStudioDropIntentPill();
    });
    card.addEventListener("drop", (evt) => {
      evt.preventDefault();
      card.classList.remove("drop-hover", "drop-invalid");
      const drag = getActiveStudioDrag();
      setActiveStudioDrag(null);
      if (drag?.type === "node") {
        if (this.validateStudioDrop(drag, 0, "into").valid) {
          this.reparentNode(drag.idx, 0);
        }
        return;
      }
      const kind = drag?.type === "primitive" ? drag.kind : parseDraggedPrimitiveKind(evt.dataTransfer);
      if (kind && this.validateStudioDrop({ type: "primitive", kind }, 0, "into").valid) {
        this.insertPrimitiveIntoContainer(0, kind);
      }
    });

    const host = el("div", "studio-composite-host");
    renderCompositeNodeTree(host, this.draft.nodes, {
      scale: 1.0,
      interactive: true,
      selectedNodeIdx: this.selectedNodeIdx,
      defaultFgRgb: this.draft.fg_rgb,
      hasNodeAction: (node) => this.nodeActions.has(node),
      iconService: this.props.iconService,
      liveState: this.props.liveState,
      previewLiveData: this.previewLiveData,
      previewActiveState: this.previewActiveState,
      validateDrop: (src, targetIdx, mode) => this.validateStudioDrop(src, targetIdx, mode),
      onSelectNode: (idx) => {
        this.selectedNodeIdx = idx;
        this.renderBreadcrumb();
        this.renderStage();
        this.renderTree();
        this.renderInspector();
      },
      onContextMenuNode: (idx, evt) => this.openNodeContextMenu(idx, evt),
      onDropPrimitive: (containerIdx, kind) => this.insertPrimitiveIntoContainer(containerIdx, kind),
      onDropPrimitiveRelative: (targetIdx, pos, kind) => this.insertPrimitiveRelative(targetIdx, pos, kind),
      onMoveNodeInto: (fromIdx, containerIdx) => this.reparentNode(fromIdx, containerIdx),
      onMoveNodeRelative: (fromIdx, targetIdx, pos) => this.reorderNodeRelative(fromIdx, targetIdx, pos),
    });

    card.appendChild(host);
    zoomBox.appendChild(card);
    frame.append(metaRow, zoomBox);
    this.stageMount.appendChild(frame);
  }

  // --- Right-Click Context Menu for Studio Nodes (Stage & Tree) ---

  private resetNodeStyling(idx: number): void {
    const node = this.draft.nodes[idx];
    if (!node) return;
    delete node.bg_rgb;
    delete node.fg_rgb;
    delete node.radius_px;
    delete node.border_px;
    delete node.border_rgb;
    delete node.pad_px;
    delete node.pad_x_px;
    delete node.pad_y_px;
    delete node.active_bg_rgb;
    delete node.active_fg_rgb;
    delete node.text_align;
    delete node.scroll_text;
    delete node.max_lines;
    delete node.icon_pos;
    delete node.image_fit;
    this.notifyStructuralEdit();
    this.callbacks.onNotify("info", `Reset styling on #${idx} ${node.kind.toUpperCase()}.`);
  }

  private openNodeContextMenu(idx: number, evt: MouseEvent): void {
    const node = this.draft.nodes[idx];
    if (!node) return;
    this.selectedNodeIdx = idx;
    this.renderBreadcrumb();
    this.renderStage();
    this.renderTree();
    this.renderInspector();

    const isRoot = idx === 0;
    const isContainer = node.kind === "row" || node.kind === "col";
    const atNodeCap = this.draft.nodes.length >= MAX_NODES_PER_COMPOSITE;
    const depths = computeDepths(this.draft.nodes);
    const canAddChild = isContainer && !atNodeCap && (depths[idx] ?? 0) < MAX_COMPOSITE_DEPTH;
    const items: ContextMenuItem[] = [];

    if (!isRoot) {
      items.push(
        {
          label: "Duplicate",
          icon: "copy",
          shortcut: "Ctrl+D",
          disabled: atNodeCap,
          onSelect: () => this.duplicateNode(idx),
        },
        {
          label: "Wrap in Row",
          icon: "columns",
          disabled: atNodeCap,
          onSelect: () => this.wrapNodeInContainer(idx, "row"),
        },
        {
          label: "Wrap in Column",
          icon: "rows",
          disabled: atNodeCap,
          onSelect: () => this.wrapNodeInContainer(idx, "col"),
        }
      );
    }

    if (isContainer) {
      items.push({
        label: node.kind === "row" ? "Flip Row -> Col" : "Flip Col -> Row",
        icon: "swap",
        onSelect: () => {
          node.kind = node.kind === "row" ? "col" : "row";
          this.notifyStructuralEdit();
        },
      });
    }

    if (!isRoot && isContainer) {
      items.push({
        label: "Unwrap Container",
        icon: "unwrap",
        onSelect: () => this.unwrapContainerNode(idx),
      });
    }

    const childOptions: ReadonlyArray<readonly [CompositeNodeKind, string]> = [
      ["button", "Button"],
      ["label", "Text Label"],
      ["image", "Image / Icon"],
      ["slider", "Slider"],
      ["bar", "Progress Bar"],
      ["row", "Stack Horizontally (Row)"],
      ["col", "Stack Vertically (Col)"],
      ["spacer", "Flex Spacer"],
    ];

    if (isContainer) {
      items.push({
        label: "Add Child",
        icon: "plus",
        disabled: !canAddChild,
        submenu: childOptions.map(([k, lbl]) => ({
          label: lbl,
          onSelect: () => this.insertPrimitiveIntoContainer(idx, k),
        })),
      });
    }

    items.push({ separator: true });

    if (!isRoot) {
      items.push({
        label: "Copy",
        icon: "copy",
        shortcut: "Ctrl+C",
        onSelect: () => this.copyNodeSubtree(idx),
      });
    }
    items.push({
      label: isContainer ? "Paste Inside" : "Paste After",
      icon: "clipboard",
      shortcut: "Ctrl+V",
      disabled: !this.copiedSubtree || atNodeCap,
      onSelect: () => this.pasteCopiedSubtree(),
    });
    items.push({
      label: "Reset Styling",
      icon: "rotate-ccw",
      onSelect: () => this.resetNodeStyling(idx),
    });

    if (!isRoot) {
      items.push(
        { separator: true },
        {
          label: isContainer ? "Delete Container & Children" : "Delete",
          icon: "trash",
          shortcut: "Del",
          danger: true,
          onSelect: () => this.deleteNodeSubtree(idx),
        }
      );
    }

    if (items.length > 0) {
      openContextMenu(evt.clientX, evt.clientY, items);
    }
  }

  // --- Center Bottom: Unified Scrollable Node Tree ---

  private renderTree(): void {
    this.treeMount.replaceChildren();
    const nodes = this.draft.nodes;
    const depths = computeDepths(nodes);

    const siblingsByParent = new Map<number, number[]>();
    for (let i = 1; i < nodes.length; i++) {
      const p = nodes[i]?.parent_idx;
      if (typeof p === "number" && p >= 0) {
        const list = siblingsByParent.get(p);
        if (list) list.push(i);
        else siblingsByParent.set(p, [i]);
      }
    }

    nodes.forEach((node, idx) => {
      const depth = depths[idx] ?? 0;
      const isRoot = idx === 0;
      const isContainer = node.kind === "row" || node.kind === "col";
      const isSelected = idx === this.selectedNodeIdx;
      const isInteractive = node.kind === "button" || node.kind === "slider";
      const hasAction = this.nodeActions.has(node);
      const missingIdOrAction = isInteractive && (!node.id || !hasAction);

      const row = el("div", `studio-tree-row${isSelected ? " selected" : ""}`);
      row.style.paddingLeft = `${8 + depth * 16}px`;
      row.draggable = !isRoot;

      row.addEventListener("contextmenu", (evt) => {
        evt.preventDefault();
        evt.stopPropagation();
        this.openNodeContextMenu(idx, evt);
      });

      if (!isRoot) {
        row.addEventListener("dragstart", (evt) => {
          setActiveStudioDrag({ type: "node", idx });
          if (evt.dataTransfer) {
            evt.dataTransfer.effectAllowed = "move";
            evt.dataTransfer.setData(DND_MIME_STUDIO_NODE, String(idx));
          }
          row.classList.add("dragging");
        });
        row.addEventListener("dragend", () => {
          setActiveStudioDrag(null);
          row.classList.remove("dragging");
        });
      }

      const clearTreeDropClasses = (): void => {
        row.classList.remove("tree-drop-target", "tree-drop-before", "tree-drop-after", "tree-drop-invalid");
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
        const drag = getActiveStudioDrag();
        if (!drag) return;
        if (drag.type === "node" && drag.idx === idx) return;

        evt.preventDefault();
        evt.stopPropagation();
        const zone = computeTreeDropZone(evt);
        const val = this.validateStudioDrop(drag, idx, zone);
        if (evt.dataTransfer) {
          evt.dataTransfer.dropEffect = !val.valid
            ? "none"
            : drag.type === "node"
              ? "move"
              : "copy";
        }
        clearTreeDropClasses();
        if (!val.valid) {
          row.classList.add("tree-drop-invalid");
        } else if (zone === "into") {
          row.classList.add("tree-drop-target");
        } else if (zone === "before") {
          row.classList.add("tree-drop-before");
        } else {
          row.classList.add("tree-drop-after");
        }
      });

      row.addEventListener("dragleave", (evt) => {
        if (evt.relatedTarget instanceof Node && row.contains(evt.relatedTarget)) return;
        clearTreeDropClasses();
      });

      row.addEventListener("drop", (evt) => {
        evt.preventDefault();
        evt.stopPropagation();
        const zone = computeTreeDropZone(evt);
        clearTreeDropClasses();

        const drag = getActiveStudioDrag();
        const rawIdx = evt.dataTransfer?.getData(DND_MIME_STUDIO_NODE);
        const fromIdx =
          drag?.type === "node"
            ? drag.idx
            : rawIdx && /^\d+$/.test(rawIdx)
              ? Number.parseInt(rawIdx, 10)
              : null;
        const droppedKind =
          drag?.type === "primitive" ? drag.kind : parseDraggedPrimitiveKind(evt.dataTransfer);
        setActiveStudioDrag(null);

        if (fromIdx !== null && fromIdx > 0 && fromIdx !== idx) {
          if (!this.validateStudioDrop({ type: "node", idx: fromIdx }, idx, zone).valid) return;
          if (zone === "into" && isContainer) this.reparentNode(fromIdx, idx);
          else if (!isRoot) this.reorderNodeRelative(fromIdx, idx, zone === "after" ? "after" : "before");
          return;
        }
        if (droppedKind) {
          if (!this.validateStudioDrop({ type: "primitive", kind: droppedKind }, idx, zone).valid) return;
          if (zone === "into" && isContainer) this.insertPrimitiveIntoContainer(idx, droppedKind);
          else if (!isRoot) this.insertPrimitiveRelative(idx, zone === "after" ? "after" : "before", droppedKind);
          else if (isContainer) this.insertPrimitiveIntoContainer(idx, droppedKind);
        }
      });

      const selectBtn = el("button", "studio-tree-select");
      selectBtn.type = "button";
      selectBtn.addEventListener("click", () => {
        this.selectedNodeIdx = idx;
        this.renderBreadcrumb();
        this.renderStage();
        this.renderTree();
        this.renderInspector();
      });

      const idxLabel = el("span", "studio-tree-idx mono-val", `#${idx}`);
      const kindPill = el("span", `studio-kind-pill kind-${node.kind}`, node.kind.toUpperCase());

      const summaryParts: string[] = [];
      if (node.id) summaryParts.push(`#${node.id}`);
      if (node.text) summaryParts.push(`"${node.text}"`);
      if (node.bind) summaryParts.push(`bind:${node.bind}`);
      if (node.grow && node.grow > 0) summaryParts.push(`fill:${node.grow}`);
      if (node.vertical) summaryParts.push("vert");
      const summaryText = summaryParts.length > 0 ? summaryParts.join(" · ") : isRoot ? "(root)" : "";
      const summaryEl = el("span", "studio-tree-summary", summaryText);

      selectBtn.append(idxLabel, kindPill, summaryEl);

      if (hasAction && node.id) {
        const actTag = el("span", "studio-tree-act-badge", "ACT");
        actTag.title = `Bound action on ${node.id}`;
        selectBtn.appendChild(actTag);
      } else if (missingIdOrAction) {
        const warnTag = el("span", "studio-tree-warn-badge");
        warnTag.appendChild(createUiIcon("alert-triangle", 10));
        warnTag.appendChild(el("span", undefined, !node.id ? "NO ID" : "NO ACT"));
        warnTag.title = !node.id
          ? "Interactive node needs a Node ID to receive events"
          : "Interactive node has no bound action";
        selectBtn.appendChild(warnTag);
      }

      const controls = el("div", "studio-tree-controls");
      if (!isRoot && typeof node.parent_idx === "number") {
        const sibs = siblingsByParent.get(node.parent_idx) ?? [];
        const pos = sibs.indexOf(idx);

        const upBtn = el("button", "tree-ctrl-btn");
        upBtn.type = "button";
        upBtn.title = "Move up within parent";
        upBtn.disabled = pos <= 0;
        upBtn.appendChild(createUiIcon("arrow-up", 11));
        upBtn.addEventListener("click", (evt) => {
          evt.stopPropagation();
          this.moveNodeWithinParent(idx, -1);
        });

        const downBtn = el("button", "tree-ctrl-btn");
        downBtn.type = "button";
        downBtn.title = "Move down within parent";
        downBtn.disabled = pos === -1 || pos >= sibs.length - 1;
        downBtn.appendChild(createUiIcon("arrow-down", 11));
        downBtn.addEventListener("click", (evt) => {
          evt.stopPropagation();
          this.moveNodeWithinParent(idx, 1);
        });
        controls.append(upBtn, downBtn);
      }

      if (isContainer) {
        const addBtn = el("button", "tree-ctrl-btn add");
        addBtn.type = "button";
        addBtn.title = `Add child Button into ${node.kind.toUpperCase()} #${idx}`;
        addBtn.disabled = nodes.length >= MAX_NODES_PER_COMPOSITE || depth >= MAX_COMPOSITE_DEPTH;
        addBtn.appendChild(createUiIcon("plus", 11));
        addBtn.addEventListener("click", (evt) => {
          evt.stopPropagation();
          this.insertPrimitiveIntoContainer(idx, "button");
        });
        controls.appendChild(addBtn);
      }

      if (!isRoot) {
        const delBtn = el("button", "tree-ctrl-btn del");
        delBtn.type = "button";
        delBtn.title = isContainer ? `Delete ${node.kind.toUpperCase()} #${idx} and children` : `Delete node #${idx}`;
        delBtn.appendChild(createUiIcon("x", 11));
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

  // --- Tree Mutations (Pre-Order Safe + Preserves Node Object Identity) ---

  private insertPrimitiveIntoContainer(containerIdx: number, kind: CompositeNodeKind): void {
    if (this.draft.nodes.length >= MAX_NODES_PER_COMPOSITE) {
      this.callbacks.onNotify("warn", `Maximum ${MAX_NODES_PER_COMPOSITE} nodes per composite reached.`);
      return;
    }
    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;
    const targetEntry = findEntryByOrigIdx(root, containerIdx);
    if (!targetEntry || (targetEntry.node.kind !== "row" && targetEntry.node.kind !== "col")) return;

    const depths = computeDepths(this.draft.nodes);
    if ((depths[containerIdx] ?? 0) + 1 > MAX_COMPOSITE_DEPTH) {
      this.callbacks.onNotify("warn", `Cannot nest deeper than depth ${MAX_COMPOSITE_DEPTH}.`);
      return;
    }

    const usedIds = new Set<string>();
    for (const n of this.draft.nodes) if (n.id) usedIds.add(n.id);
    const newNode = defaultNodeForKind(kind, usedIds);
    const newEntry: TreeEntry = { node: newNode, origIdx: -1, children: [] };
    targetEntry.children.push(newEntry);

    const flat = flattenTree(root, newEntry);
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.studioError = null;
    this.notifyStructuralEdit();
  }

  private insertPrimitiveRelative(
    targetIdx: number,
    position: "before" | "after",
    kind: CompositeNodeKind
  ): void {
    if (this.draft.nodes.length >= MAX_NODES_PER_COMPOSITE) {
      this.callbacks.onNotify("warn", `Maximum ${MAX_NODES_PER_COMPOSITE} nodes per composite reached.`);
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
    if ((depths[parent.origIdx] ?? 0) + 1 > MAX_COMPOSITE_DEPTH) {
      this.callbacks.onNotify("warn", `Cannot nest deeper than depth ${MAX_COMPOSITE_DEPTH}.`);
      return;
    }

    const usedIds = new Set<string>();
    for (const n of this.draft.nodes) if (n.id) usedIds.add(n.id);
    const newNode = defaultNodeForKind(kind, usedIds);
    const newEntry: TreeEntry = { node: newNode, origIdx: -1, children: [] };
    const pos = parent.children.indexOf(targetEntry);
    if (pos === -1) parent.children.push(newEntry);
    else parent.children.splice(position === "after" ? pos + 1 : pos, 0, newEntry);

    const flat = flattenTree(root, newEntry);
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.studioError = null;
    this.notifyStructuralEdit();
  }

  private deleteNodeSubtree(targetIdx: number): void {
    if (targetIdx <= 0 || targetIdx >= this.draft.nodes.length) return;
    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;
    const targetEntry = findEntryByOrigIdx(root, targetIdx);
    if (!targetEntry) return;
    const parent = findParentOfEntry(root, targetEntry);
    if (!parent) return;

    const pos = parent.children.indexOf(targetEntry);
    if (pos !== -1) parent.children.splice(pos, 1);

    const nextSelected = parent.children[Math.max(0, pos - 1)] ?? parent;
    const flat = flattenTree(root, nextSelected);
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.studioError = null;
    this.notifyStructuralEdit();
  }

  private duplicateNode(targetIdx: number): void {
    if (targetIdx <= 0) return;
    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;
    const targetEntry = findEntryByOrigIdx(root, targetIdx);
    if (!targetEntry) return;
    const parent = findParentOfEntry(root, targetEntry);
    if (!parent) return;

    const subtreeSize = countSubtreeNodes(targetEntry);
    if (this.draft.nodes.length + subtreeSize > MAX_NODES_PER_COMPOSITE) {
      this.callbacks.onNotify("warn", `Cannot duplicate: exceeds ${MAX_NODES_PER_COMPOSITE} node limit.`);
      return;
    }

    const usedIds = new Set<string>();
    for (const n of this.draft.nodes) if (n.id) usedIds.add(n.id);

    const cloneEntry = (src: TreeEntry): TreeEntry => {
      const clonedNode = JSON.parse(JSON.stringify(src.node)) as CompositeNode;
      if (clonedNode.id) {
        clonedNode.id = makeUniqueSuffixedId(clonedNode.id, usedIds);
      }
      const existingAct = this.nodeActions.get(src.node);
      if (existingAct) {
        this.nodeActions.set(clonedNode, JSON.parse(JSON.stringify(existingAct)) as ButtonAction);
      }
      return {
        node: clonedNode,
        origIdx: -1,
        children: src.children.map(cloneEntry),
      };
    };

    const duplicated = cloneEntry(targetEntry);
    const pos = parent.children.indexOf(targetEntry);
    parent.children.splice(pos + 1, 0, duplicated);

    const flat = flattenTree(root, duplicated);
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.notifyStructuralEdit();
  }

  private wrapNodeInContainer(targetIdx: number, containerKind: "row" | "col"): void {
    if (targetIdx <= 0) return;
    if (this.draft.nodes.length >= MAX_NODES_PER_COMPOSITE) {
      this.callbacks.onNotify("warn", `Cannot wrap: maximum ${MAX_NODES_PER_COMPOSITE} nodes reached.`);
      return;
    }
    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;
    const targetEntry = findEntryByOrigIdx(root, targetIdx);
    if (!targetEntry) return;
    const parent = findParentOfEntry(root, targetEntry);
    if (!parent) return;

    const depths = computeDepths(this.draft.nodes);
    const targetDepth = depths[targetIdx] ?? 1;
    const height = subtreeMaxHeight(targetEntry);
    if (targetDepth + 1 + height > MAX_COMPOSITE_DEPTH) {
      this.callbacks.onNotify("warn", `Cannot wrap: would exceed max depth ${MAX_COMPOSITE_DEPTH}.`);
      return;
    }

    const wrapperNode: CompositeNode = {
      kind: containerKind,
      gap_px: 6,
      ...(typeof targetEntry.node.grow === "number" && targetEntry.node.grow > 0
        ? { grow: targetEntry.node.grow }
        : {}),
    };
    const wrapperEntry: TreeEntry = {
      node: wrapperNode,
      origIdx: -1,
      children: [targetEntry],
    };

    const pos = parent.children.indexOf(targetEntry);
    if (pos !== -1) {
      parent.children.splice(pos, 1, wrapperEntry);
    }

    const flat = flattenTree(root, wrapperEntry);
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.notifyStructuralEdit();
  }

  private unwrapContainerNode(targetIdx: number): void {
    if (targetIdx <= 0) return;
    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;
    const targetEntry = findEntryByOrigIdx(root, targetIdx);
    if (!targetEntry || (targetEntry.node.kind !== "row" && targetEntry.node.kind !== "col")) return;
    const parent = findParentOfEntry(root, targetEntry);
    if (!parent) return;

    const pos = parent.children.indexOf(targetEntry);
    if (pos === -1) return;
    const hoisted = targetEntry.children;
    parent.children.splice(pos, 1, ...hoisted);

    const nextSelected = hoisted[0] ?? parent;
    const flat = flattenTree(root, nextSelected);
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.notifyStructuralEdit();
  }

  private copyNodeSubtree(targetIdx: number): void {
    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;
    const entry = findEntryByOrigIdx(root, targetIdx);
    if (!entry) return;

    const flatNodes: CompositeNode[] = [];
    const actions: Array<readonly [number, ButtonAction]> = [];
    const visit = (e: TreeEntry, parentFlatIdx: number | null): void => {
      const myIdx = flatNodes.length;
      const copy = JSON.parse(JSON.stringify(e.node)) as CompositeNode;
      if (parentFlatIdx === null) delete copy.parent_idx;
      else copy.parent_idx = parentFlatIdx;
      flatNodes.push(copy);
      const act = this.nodeActions.get(e.node);
      if (act) actions.push([myIdx, JSON.parse(JSON.stringify(act)) as ButtonAction]);
      for (const c of e.children) visit(c, myIdx);
    };
    visit(entry, null);
    this.copiedSubtree = { nodes: flatNodes, actionsByIndex: actions };
    this.callbacks.onNotify("info", `Copied #${targetIdx} (${flatNodes.length} node${flatNodes.length === 1 ? "" : "s"}).`);
  }

  private pasteCopiedSubtree(): void {
    const copied = this.copiedSubtree;
    if (!copied || copied.nodes.length === 0) return;
    if (this.draft.nodes.length + copied.nodes.length > MAX_NODES_PER_COMPOSITE) {
      this.callbacks.onNotify("warn", `Cannot paste: exceeds ${MAX_NODES_PER_COMPOSITE} node limit.`);
      return;
    }

    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;
    const selEntry = findEntryByOrigIdx(root, this.selectedNodeIdx) ?? root;
    const isSelContainer = selEntry.node.kind === "row" || selEntry.node.kind === "col";
    const destParent = isSelContainer ? selEntry : (findParentOfEntry(root, selEntry) ?? root);

    const copiedRoot = unflattenNodes(copied.nodes);
    if (!copiedRoot) return;
    const depths = computeDepths(this.draft.nodes);
    const destDepth = depths[destParent.origIdx] ?? 0;
    if (destDepth + 1 + subtreeMaxHeight(copiedRoot) > MAX_COMPOSITE_DEPTH) {
      this.callbacks.onNotify("warn", `Cannot paste here: exceeds max depth ${MAX_COMPOSITE_DEPTH}.`);
      return;
    }

    const usedIds = new Set<string>();
    for (const n of this.draft.nodes) if (n.id) usedIds.add(n.id);
    const actMap = new Map<number, ButtonAction>(copied.actionsByIndex);

    const cloneEntry = (e: TreeEntry): TreeEntry => {
      const clonedNode = JSON.parse(JSON.stringify(e.node)) as CompositeNode;
      if (clonedNode.id) clonedNode.id = makeUniqueSuffixedId(clonedNode.id, usedIds);
      const act = actMap.get(e.origIdx);
      if (act) this.nodeActions.set(clonedNode, JSON.parse(JSON.stringify(act)) as ButtonAction);
      return { node: clonedNode, origIdx: -1, children: e.children.map(cloneEntry) };
    };

    const pastedEntry = cloneEntry(copiedRoot);
    if (isSelContainer) {
      destParent.children.push(pastedEntry);
    } else {
      const pos = destParent.children.indexOf(selEntry);
      destParent.children.splice(pos + 1, 0, pastedEntry);
    }

    const flat = flattenTree(root, pastedEntry);
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.notifyStructuralEdit();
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
    if (pos < 0 || nextPos < 0 || nextPos >= parent.children.length) return;
    const other = parent.children[nextPos];
    if (!other) return;
    parent.children[nextPos] = targetEntry;
    parent.children[pos] = other;

    const selectedEntry = findEntryByOrigIdx(root, this.selectedNodeIdx) ?? targetEntry;
    const flat = flattenTree(root, selectedEntry);
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.notifyStructuralEdit();
  }

  private reparentNode(fromIdx: number, newParentIdx: number): void {
    if (fromIdx <= 0 || fromIdx === newParentIdx) return;
    const root = unflattenNodes(this.draft.nodes);
    if (!root) return;
    const moving = findEntryByOrigIdx(root, fromIdx);
    const dest = findEntryByOrigIdx(root, newParentIdx);
    if (!moving || !dest || (dest.node.kind !== "row" && dest.node.kind !== "col")) return;
    if (isDescendantOrSelf(moving, dest)) return;

    const depths = computeDepths(this.draft.nodes);
    if ((depths[newParentIdx] ?? 0) + 1 + subtreeMaxHeight(moving) > MAX_COMPOSITE_DEPTH) {
      this.callbacks.onNotify("warn", `Cannot move subtree into #${newParentIdx}: exceeds max depth ${MAX_COMPOSITE_DEPTH}.`);
      return;
    }

    const oldParent = findParentOfEntry(root, moving);
    if (!oldParent) return;
    const oldPos = oldParent.children.indexOf(moving);
    if (oldPos !== -1) oldParent.children.splice(oldPos, 1);
    dest.children.push(moving);

    const flat = flattenTree(root, moving);
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.notifyStructuralEdit();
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
    if (!moving || !target || isDescendantOrSelf(moving, target)) return;

    const oldParent = findParentOfEntry(root, moving);
    const destParent = findParentOfEntry(root, target);
    if (!oldParent || !destParent) return;

    const depths = computeDepths(this.draft.nodes);
    if ((depths[destParent.origIdx] ?? 0) + 1 + subtreeMaxHeight(moving) > MAX_COMPOSITE_DEPTH) {
      this.callbacks.onNotify("warn", `Cannot move subtree here: exceeds max depth ${MAX_COMPOSITE_DEPTH}.`);
      return;
    }

    const oldPos = oldParent.children.indexOf(moving);
    if (oldPos !== -1) oldParent.children.splice(oldPos, 1);
    const targetPos = destParent.children.indexOf(target);
    if (targetPos === -1) destParent.children.push(moving);
    else destParent.children.splice(position === "after" ? targetPos + 1 : targetPos, 0, moving);

    const flat = flattenTree(root, moving);
    this.draft.nodes = flat.nodes;
    this.selectedNodeIdx = flat.trackedNewIdx;
    this.notifyStructuralEdit();
  }

  // --- Right Pane: Figma-Style Selected Primitive Inspector ---

  private renderInspector(): void {
    this.inspectorMount.replaceChildren();
    const node = this.draft.nodes[this.selectedNodeIdx];
    const depths = computeDepths(this.draft.nodes);
    const depth = depths[this.selectedNodeIdx] ?? 0;

    const head = el("div", "studio-card-head");
    const headLeft = el("div", "studio-insp-head-left");
    if (node) {
      headLeft.append(
        el("span", `studio-kind-pill kind-${node.kind}`, `#${this.selectedNodeIdx} ${node.kind.toUpperCase()}`),
        el("span", "tag", `depth ${depth}/${MAX_COMPOSITE_DEPTH}`)
      );
    } else {
      headLeft.appendChild(el("span", "inspector-section-title", "Inspector"));
    }
    head.appendChild(headLeft);

    if (node && this.selectedNodeIdx > 0) {
      const headBtns = el("div", "btn-icon-group");
      const dupBtn = el("button", "btn btn-xs btn-ghost btn-icon-only");
      dupBtn.type = "button";
      dupBtn.title = "Duplicate Node (Ctrl+D)";
      dupBtn.appendChild(createUiIcon("copy", 12));
      dupBtn.addEventListener("click", () => this.duplicateNode(this.selectedNodeIdx));

      const delBtn = el("button", "btn btn-xs btn-danger btn-icon-only");
      delBtn.type = "button";
      delBtn.title = "Delete Node (Del)";
      delBtn.appendChild(createUiIcon("trash", 12));
      delBtn.addEventListener("click", () => this.deleteNodeSubtree(this.selectedNodeIdx));

      headBtns.append(dupBtn, delBtn);
      head.appendChild(headBtns);
    }
    this.inspectorMount.appendChild(head);

    if (!node) {
      this.inspectorMount.appendChild(
        el("p", "inspector-empty", "Select a node from the Stage or Tree to edit layout, styling, live bindings, and actions.")
      );
      return;
    }

    const parentNode =
      this.selectedNodeIdx > 0 && typeof node.parent_idx === "number"
        ? this.draft.nodes[node.parent_idx]
        : null;
    const parentAxis: "row" | "col" = parentNode?.kind === "row" ? "row" : "col";
    const isContainer = node.kind === "row" || node.kind === "col";
    const isInteractiveKind = node.kind === "button" || node.kind === "slider";

    // Helper: Granular Numeric Stepper
    const addStepper = (
      parent: HTMLElement,
      label: string,
      value: number | null | undefined,
      min: number,
      max: number,
      step: number,
      zeroMeansAuto: boolean,
      onChange: (n: number | null) => void
    ): void => {
      const f = el("div", "field");
      f.appendChild(el("label", undefined, label));
      const st = el("div", "num-stepper");
      const minus = el("button", "stepper-btn");
      minus.type = "button";
      minus.appendChild(createUiIcon("minus", 11));
      const inp = el("input", "stepper-input");
      inp.type = "number";
      inp.min = String(min);
      inp.max = String(max);
      inp.step = "1";
      inp.value = typeof value === "number" ? String(value) : "";
      inp.placeholder = zeroMeansAuto ? "auto" : "0";
      const plus = el("button", "stepper-btn");
      plus.type = "button";
      plus.appendChild(createUiIcon("plus", 11));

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

      minus.addEventListener("click", (evt) => {
        const delta = evt.shiftKey ? 1 : step;
        const parsed = Number.parseInt(inp.value, 10);
        const cur = Number.isInteger(parsed) ? parsed : 0;
        applyVal(Math.max(min, cur - delta));
      });
      plus.addEventListener("click", (evt) => {
        const delta = evt.shiftKey ? 1 : step;
        const parsed = Number.parseInt(inp.value, 10);
        const cur = Number.isInteger(parsed) ? parsed : 0;
        applyVal(Math.min(max, cur + delta));
      });
      inp.addEventListener("input", () => {
        const raw = inp.value.trim();
        if (raw === "") onChange(null);
        else {
          const parsed = Number.parseInt(raw, 10);
          if (Number.isInteger(parsed)) {
            const clamped = Math.max(min, Math.min(max, parsed));
            onChange(zeroMeansAuto && clamped === 0 ? null : clamped);
          }
        }
        this.notifyLightEdit();
      });
      st.append(minus, inp, plus);
      f.appendChild(st);
      parent.appendChild(f);
    };

    // Keep reference to Node ID input (in Technical & IDs) so binding an action auto-syncs it
    let nodeIdInputRef: HTMLInputElement | null = null;

    // =========================================================================
    // SECTION 1 (OPEN BY DEFAULT): Element (80-90% of everyday layout & styling)
    // =========================================================================
    const elemSummary =
      node.kind === "row"
        ? "Horizontal Row"
        : node.kind === "col"
          ? "Vertical Col"
          : node.text || node.id || node.kind;
    const elemAcc = createCollapsibleSection("Element", true, elemSummary, {
      stateKey: "studio_element",
      openStateMap: this.inspectorSectionStates,
    });

    // Text (Button / Label)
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
      elemAcc.body.appendChild(textField);
    }

    // Default Icon picker (non-container, non-spacer)
    if (node.kind !== "spacer" && !isContainer) {
      elemAcc.body.appendChild(
        buildDefaultIconField({
          target: node,
          defaultFgRgb: node.fg_rgb ?? this.draft.fg_rgb ?? DEFAULT_FG_RGB,
          iconService: this.props.iconService,
          connected: this.props.connected,
          label: "Icon",
          onLightChange: () => this.notifyLightEdit(),
          onStructuralChange: () => this.notifyStructuralEdit(),
        })
      );

      // Plain-English Live Data Picker
      elemAcc.body.appendChild(
        buildBindingPicker({
          value: node.bind,
          liveState: this.props.liveState,
          onChange: (nextBind) => {
            node.bind = nextBind;
            this.notifyLightEdit();
          },
        })
      );
    }

    // Plain-English Action Selector (for interactive or clickable leaf nodes)
    if (!isContainer && node.kind !== "spacer") {
      const currentAct = this.getNodeAction(node);
      const missingWarn =
        isInteractiveKind && !currentAct
          ? "Pick an action below so pressing this control does something."
          : null;

      elemAcc.body.appendChild(
        buildSharedActionEditor({
          bare: true,
          currentAction: currentAct,
          sceneTabs: this.props.sceneTabs,
          targets: this.props.targets,
          warnMissingAction: missingWarn,
          onSetAction: (nextAct, structural) => {
            if (nextAct && (!node.id || node.id.trim().length === 0)) {
              const usedIds = new Set<string>();
              for (const n of this.draft.nodes) if (n.id) usedIds.add(n.id);
              const prefix = node.kind === "slider" ? "slider" : node.kind === "button" ? "btn" : "node";
              node.id = makeUniqueSuffixedId(prefix, usedIds);
              if (nodeIdInputRef) nodeIdInputRef.value = node.id;
            }
            this.setNodeAction(node, nextAct);
            if (structural) this.notifyStructuralEdit();
            else this.notifyLightEdit();
          },
        })
      );
    }

    // Container Direction, Alignment & Gap
    if (isContainer) {
      const dirField = el("div", "field");
      dirField.appendChild(el("label", undefined, "Layout Direction"));
      const dirSeg = el("div", "segmented-group segmented-group-xs");
      const dirLabels: ReadonlyArray<readonly ["row" | "col", string]> = [
        ["row", "Stack Horizontally (Row)"],
        ["col", "Stack Vertically (Col)"],
      ];
      dirLabels.forEach(([k, lbl]) => {
        const b = el("button", "segmented-btn segmented-btn-xs");
        b.type = "button";
        b.setAttribute("aria-pressed", node.kind === k ? "true" : "false");
        b.append(createUiIcon(k === "row" ? "columns" : "rows", 12), el("span", undefined, lbl));
        b.addEventListener("click", () => {
          node.kind = k;
          this.notifyStructuralEdit();
        });
        dirSeg.appendChild(b);
      });
      dirField.appendChild(dirSeg);
      elemAcc.body.appendChild(dirField);

      const alignPair = el("div", "field-pair");
      const mainF = el("div", "field");
      mainF.appendChild(el("label", undefined, "Align Along Axis"));
      const mainSel = el("select", "inspector-select");
      const mainOpts: ReadonlyArray<readonly [AlignMain, string]> = [
        ["start", "Start"],
        ["center", "Center"],
        ["end", "End"],
        ["space_between", "Space Between"],
        ["space_evenly", "Space Evenly"],
        ["space_around", "Space Around"],
      ];
      mainOpts.forEach(([v, l]) => {
        const o = el("option", undefined, l);
        o.value = v;
        o.selected = (node.align_main ?? "start") === v;
        mainSel.appendChild(o);
      });
      mainSel.addEventListener("change", () => {
        node.align_main = mainSel.value === "start" ? null : (mainSel.value as AlignMain);
        this.notifyLightEdit();
      });
      mainF.appendChild(mainSel);

      const crossF = el("div", "field");
      crossF.appendChild(el("label", undefined, "Cross Alignment"));
      const crossSel = el("select", "inspector-select");
      const crossOpts: ReadonlyArray<readonly [AlignCross, string]> = [
        ["center", "Center"],
        ["start", "Start"],
        ["end", "End"],
        ["stretch", "Stretch to Fill"],
      ];
      crossOpts.forEach(([v, l]) => {
        const o = el("option", undefined, l);
        o.value = v;
        o.selected = (node.align_cross ?? "center") === v;
        crossSel.appendChild(o);
      });
      crossSel.addEventListener("change", () => {
        node.align_cross = crossSel.value === "center" ? null : (crossSel.value as AlignCross);
        this.notifyLightEdit();
      });
      crossF.appendChild(crossSel);
      alignPair.append(mainF, crossF);
      elemAcc.body.appendChild(alignPair);

      const gapWrap = el("div", "field-pair");
      addStepper(gapWrap, "Gap Between Items (px)", node.gap_px, 0, MAX_NODE_GAP_PX, 2, false, (v) => {
        node.gap_px = v;
      });
      elemAcc.body.appendChild(gapWrap);
    }

    // Sizing Mode (Hug | Fill | Fixed) + Square 1:1 for non-root nodes
    if (this.selectedNodeIdx > 0) {
      type SizeMode = "hug" | "fill" | "fixed";
      const isMainW = parentAxis === "row";
      const wMode: SizeMode =
        typeof node.w_px === "number" && node.w_px > 0
          ? "fixed"
          : isMainW && (node.grow ?? 0) > 0
            ? "fill"
            : "hug";
      const hMode: SizeMode =
        typeof node.h_px === "number" && node.h_px > 0
          ? "fixed"
          : !isMainW && (node.grow ?? 0) > 0
            ? "fill"
            : "hug";

      const buildAxisModeControl = (axis: "w" | "h", curMode: SizeMode, canFill: boolean): HTMLElement => {
        const f = el("div", "field");
        f.appendChild(el("label", undefined, axis === "w" ? "Width" : "Height"));
        const seg = el("div", "segmented-group segmented-group-xs");
        const modes: readonly SizeMode[] = canFill ? ["hug", "fill", "fixed"] : ["hug", "fixed"];
        modes.forEach((m) => {
          const b = el("button", "segmented-btn segmented-btn-xs", m === "hug" ? "Hug" : m === "fill" ? "Fill" : "Fixed");
          b.type = "button";
          b.setAttribute("aria-pressed", curMode === m ? "true" : "false");
          b.addEventListener("click", () => {
            if (axis === "w") {
              if (m === "hug") {
                node.w_px = null;
                if (isMainW) node.grow = 0;
              } else if (m === "fill") {
                node.w_px = null;
                node.grow = Math.max(1, node.grow ?? 1);
              } else {
                node.w_px = node.w_px && node.w_px > 0 ? node.w_px : 80;
                if (isMainW) node.grow = 0;
              }
            } else {
              if (m === "hug") {
                node.h_px = null;
                if (!isMainW) node.grow = 0;
              } else if (m === "fill") {
                node.h_px = null;
                node.grow = Math.max(1, node.grow ?? 1);
              } else {
                node.h_px = node.h_px && node.h_px > 0 ? node.h_px : 40;
                if (!isMainW) node.grow = 0;
              }
            }
            this.notifyStructuralEdit();
          });
          seg.appendChild(b);
        });
        f.appendChild(seg);
        return f;
      };

      const modePair = el("div", "field-pair");
      modePair.append(
        buildAxisModeControl("w", wMode, isMainW),
        buildAxisModeControl("h", hMode, !isMainW)
      );
      elemAcc.body.appendChild(modePair);

      const dimsRow = el("div", "field-triple");
      if (wMode === "fixed") {
        addStepper(dimsRow, "Width (px)", node.w_px, 4, MAX_NODE_W_PX, 4, false, (v) => {
          node.w_px = v;
        });
      }
      if (hMode === "fixed") {
        addStepper(dimsRow, "Height (px)", node.h_px, 4, MAX_NODE_H_PX, 4, false, (v) => {
          node.h_px = v;
        });
      }
      if (wMode === "fill" || hMode === "fill") {
        addStepper(dimsRow, "Fill Weight", node.grow ?? 1, 1, MAX_NODE_GROW, 1, false, (v) => {
          node.grow = v ?? 1;
        });
      }
      if (dimsRow.childElementCount > 0) {
        elemAcc.body.appendChild(dimsRow);
      }

      const sqLabel = el("label", "mod-check");
      const sqCb = el("input");
      sqCb.type = "checkbox";
      sqCb.checked = node.square === true;
      sqCb.addEventListener("change", () => {
        node.square = sqCb.checked ? true : null;
        this.notifyLightEdit();
      });
      sqLabel.append(sqCb, createUiIcon("square", 12), document.createTextNode("Keep Square (1:1)"));
      elemAcc.body.appendChild(sqLabel);
    }

    // Color Swatches right inside Element (zero raw hex clutter!)
    const effBg = node.bg_rgb ?? this.draft.bg_rgb ?? DEFAULT_BG_RGB;
    const effFg = node.fg_rgb ?? this.draft.fg_rgb ?? DEFAULT_FG_RGB;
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

    if (node.kind !== "spacer") {
      elemAcc.body.append(
        buildInlineColorSwatches({
          label: "Background Color",
          value: node.bg_rgb,
          fallback: effBg,
          optional: true,
          onChange: (rgb) => {
            node.bg_rgb = rgb;
            this.notifyLightEdit();
          },
        }),
        buildInlineColorSwatches({
          label: "Text / Accent Color",
          value: node.fg_rgb,
          fallback: effFg,
          optional: true,
          swatches: fgSwatches,
          onChange: (rgb) => {
            node.fg_rgb = rgb;
            this.notifyLightEdit();
          },
        })
      );
    }

    this.inspectorMount.appendChild(elemAcc.section);

    // =========================================================================
    // SECTION 2 (COLLAPSED BY DEFAULT): Appearance Details
    // =========================================================================
    const appSummaryParts: string[] = [];
    if (node.font_size) appSummaryParts.push(`${node.font_size}px`);
    if (typeof node.radius_px === "number") appSummaryParts.push(`r${node.radius_px}`);
    if (typeof node.border_px === "number" && node.border_px > 0) appSummaryParts.push(`b${node.border_px}`);
    if (node.pad_px || node.pad_x_px || node.pad_y_px) {
      appSummaryParts.push(`pad ${node.pad_x_px ?? node.pad_px ?? 0}/${node.pad_y_px ?? node.pad_px ?? 0}`);
    }
    if (node.scroll_text) appSummaryParts.push("scroll");
    if (node.image_fit && node.image_fit !== "auto") appSummaryParts.push(node.image_fit);

    const appAcc = createCollapsibleSection(
      "Appearance Details",
      false,
      appSummaryParts.length > 0 ? appSummaryParts.join(" · ") : null,
      {
        stateKey: "studio_appearance",
        openStateMap: this.inspectorSectionStates,
      }
    );

    if (node.kind === "label" || node.kind === "button") {
      const fsField = el("div", "field");
      fsField.appendChild(el("label", undefined, "Font Size (px)"));
      const fsPills = el("div", "segmented-group segmented-group-xs");
      const fsOpts: ReadonlyArray<readonly [number, string]> = [
        [0, "Auto"], [14, "14"], [16, "16"], [20, "20"], [24, "24"], [32, "32"],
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
      appAcc.body.appendChild(fsField);

      const textPair = el("div", "field-pair");
      const taField = el("div", "field");
      taField.appendChild(el("label", undefined, "Text Align"));
      const taSeg = el("div", "segmented-group segmented-group-xs");
      (["left", "center", "right"] as const).forEach((al: TextAlign) => {
        const b = el("button", "segmented-btn segmented-btn-xs", al[0]!.toUpperCase() + al.slice(1));
        b.type = "button";
        b.setAttribute("aria-pressed", (node.text_align ?? (node.kind === "button" ? "center" : "left")) === al ? "true" : "false");
        b.addEventListener("click", () => {
          node.text_align = al;
          taSeg.querySelectorAll<HTMLButtonElement>(".segmented-btn").forEach((x) => {
            x.setAttribute("aria-pressed", x === b ? "true" : "false");
          });
          this.notifyLightEdit();
        });
        taSeg.appendChild(b);
      });
      taField.appendChild(taSeg);

      const ipField = el("div", "field");
      ipField.appendChild(el("label", undefined, "Icon Position"));
      const ipSel = el("select", "inspector-select");
      (["left", "top", "right", "bottom"] as const).forEach((pos: IconPos) => {
        const o = el("option", undefined, pos[0]!.toUpperCase() + pos.slice(1));
        o.value = pos;
        o.selected = (node.icon_pos ?? "left") === pos;
        ipSel.appendChild(o);
      });
      ipSel.addEventListener("change", () => {
        node.icon_pos = ipSel.value === "left" ? null : (ipSel.value as IconPos);
        this.notifyLightEdit();
      });
      ipField.appendChild(ipSel);
      textPair.append(taField, ipField);
      appAcc.body.appendChild(textPair);

      const textExtraRow = el("div", "field-pair");
      const scWrap = el("label", "mod-check");
      const scCb = el("input");
      scCb.type = "checkbox";
      scCb.checked = node.scroll_text === true;
      scCb.addEventListener("change", () => {
        node.scroll_text = scCb.checked ? true : null;
        this.notifyLightEdit();
      });
      scWrap.append(scCb, document.createTextNode("Scroll Long Text"));
      textExtraRow.appendChild(scWrap);

      if (node.kind === "label") {
        const mlF = el("div", "field");
        mlF.appendChild(el("label", undefined, "Max Lines"));
        const mlSeg = el("div", "segmented-group segmented-group-xs");
        ([1, 2, 3] as const).forEach((ml) => {
          const b = el("button", "segmented-btn segmented-btn-xs", String(ml));
          b.type = "button";
          b.setAttribute("aria-pressed", (node.max_lines ?? 1) === ml ? "true" : "false");
          b.addEventListener("click", () => {
            node.max_lines = ml === 1 ? null : ml;
            mlSeg.querySelectorAll<HTMLButtonElement>(".segmented-btn").forEach((x) => {
              x.setAttribute("aria-pressed", x === b ? "true" : "false");
            });
            this.notifyLightEdit();
          });
          mlSeg.appendChild(b);
        });
        mlF.appendChild(mlSeg);
        textExtraRow.appendChild(mlF);
      }
      appAcc.body.appendChild(textExtraRow);
    }

    if (node.kind === "image") {
      const fitField = el("div", "field");
      fitField.appendChild(el("label", undefined, "Image Fit"));
      const fitSeg = el("div", "segmented-group segmented-group-xs");
      (["auto", "center", "contain", "cover"] as const).forEach((fit: ImageFit) => {
        const b = el("button", "segmented-btn segmented-btn-xs", fit[0]!.toUpperCase() + fit.slice(1));
        b.type = "button";
        b.setAttribute("aria-pressed", (node.image_fit ?? "auto") === fit ? "true" : "false");
        b.addEventListener("click", () => {
          node.image_fit = fit === "auto" ? null : fit;
          fitSeg.querySelectorAll<HTMLButtonElement>(".segmented-btn").forEach((x) => {
            x.setAttribute("aria-pressed", x === b ? "true" : "false");
          });
          this.notifyLightEdit();
        });
        fitSeg.appendChild(b);
      });
      fitField.appendChild(fitSeg);
      appAcc.body.appendChild(fitField);
    }

    // Pad X & Pad Y (for containers or cards)
    if (isContainer || node.kind === "button" || node.kind === "label") {
      const padRow = el("div", "field-pair");
      addStepper(padRow, "Pad X (px)", node.pad_x_px ?? node.pad_px, 0, MAX_NODE_PAD_PX, 2, false, (v) => {
        const curY = node.pad_y_px ?? node.pad_px ?? null;
        if (v === null) {
          delete node.pad_x_px;
          delete node.pad_px;
          if (curY !== null) node.pad_y_px = curY;
        } else if (curY !== null && v === curY) {
          node.pad_px = v;
          delete node.pad_x_px;
          delete node.pad_y_px;
        } else {
          node.pad_x_px = v;
          if (curY !== null) node.pad_y_px = curY;
          delete node.pad_px;
        }
      });
      addStepper(padRow, "Pad Y (px)", node.pad_y_px ?? node.pad_px, 0, MAX_NODE_PAD_PX, 2, false, (v) => {
        const curX = node.pad_x_px ?? node.pad_px ?? null;
        if (v === null) {
          delete node.pad_y_px;
          delete node.pad_px;
          if (curX !== null) node.pad_x_px = curX;
        } else if (curX !== null && v === curX) {
          node.pad_px = v;
          delete node.pad_x_px;
          delete node.pad_y_px;
        } else {
          node.pad_y_px = v;
          if (curX !== null) node.pad_x_px = curX;
          delete node.pad_px;
        }
      });
      appAcc.body.appendChild(padRow);
    }

    // Radius & Border
    const borderRow = el("div", "field-triple");
    addStepper(borderRow, "Radius (px)", node.radius_px, 0, MAX_NODE_RADIUS_PX, 2, false, (v) => {
      node.radius_px = v;
    });
    addStepper(borderRow, "Border (px)", node.border_px, 0, MAX_NODE_BORDER_PX, 1, false, (v) => {
      node.border_px = v;
    });
    borderRow.appendChild(
      buildColorFieldWithSwatches({
        label: "Border RGB",
        value: node.border_rgb,
        fallback: 0x0047_5569,
        optional: true,
        onChange: (rgb) => {
          node.border_rgb = rgb;
          this.notifyLightEdit();
        },
      })
    );
    appAcc.body.appendChild(borderRow);

    // Exact Hex Color Inputs + WCAG Contrast Check
    const contrastHead = el("div", "inspector-section-head");
    contrastHead.appendChild(el("span", "inline-field-label", "Exact Hex & Contrast"));
    const contrastHost = el("div");
    const refreshContrast = (): void => {
      contrastHost.replaceChildren(
        createContrastBadge(
          node.fg_rgb ?? this.draft.fg_rgb ?? DEFAULT_FG_RGB,
          node.bg_rgb ?? this.draft.bg_rgb ?? DEFAULT_BG_RGB
        )
      );
    };
    refreshContrast();
    contrastHead.appendChild(contrastHost);
    appAcc.body.appendChild(contrastHead);

    const colorPair = el("div", "field-pair");
    colorPair.append(
      buildColorFieldWithSwatches({
        label: "BG Hex",
        value: node.bg_rgb,
        fallback: effBg,
        optional: true,
        onChange: (rgb) => {
          node.bg_rgb = rgb;
          refreshContrast();
          this.notifyLightEdit();
        },
      }),
      buildColorFieldWithSwatches({
        label: "FG Hex",
        value: node.fg_rgb,
        fallback: effFg,
        optional: true,
        onChange: (rgb) => {
          node.fg_rgb = rgb;
          refreshContrast();
          this.notifyLightEdit();
        },
      })
    );
    appAcc.body.appendChild(colorPair);

    // Custom LVGL Image Asset Upload (for image / button)
    if (node.kind === "image" || node.kind === "button") {
      appAcc.body.appendChild(
        buildCustomAssetSection({
          currentHash: node.img_hash16,
          assets: this.props.assets,
          connected: this.props.connected,
          uploadBusy: this.props.uploadBusy,
          defaultDimPx: node.w_px && node.w_px >= 96 ? 128 : 96,
          onSelectHash: (hash) => {
            node.img_hash16 = hash;
            this.notifyStructuralEdit();
          },
          onUploadAsset: (req) => this.callbacks.onUploadAsset(req),
          onError: (msg) => this.callbacks.onNotify("error", msg),
        })
      );
    }

    this.inspectorMount.appendChild(appAcc.section);

    // =========================================================================
    // SECTION 3 (COLLAPSED BY DEFAULT): Active State
    // =========================================================================
    if (node.kind !== "spacer" && !isContainer) {
      const hasAnyActive =
        node.active_icon !== undefined ||
        (node.active_label !== undefined && node.active_label.length > 0) ||
        node.active_bg_rgb !== undefined ||
        node.active_fg_rgb !== undefined;

      const activeAcc = createCollapsibleSection(
        "Active State",
        false,
        hasAnyActive ? "Configured" : null,
        {
          stateKey: "studio_active_state",
          openStateMap: this.inspectorSectionStates,
        }
      );

      activeAcc.body.appendChild(
        buildActiveStateEditor({
          target: node,
          defaultFgRgb: node.fg_rgb ?? this.draft.fg_rgb ?? DEFAULT_FG_RGB,
          defaultBgRgb: node.bg_rgb ?? this.draft.bg_rgb ?? DEFAULT_BG_RGB,
          iconService: this.props.iconService,
          connected: this.props.connected,
          onLightChange: () => this.notifyLightEdit(),
          onStructuralChange: () => this.notifyStructuralEdit(),
        })
      );

      this.inspectorMount.appendChild(activeAcc.section);
    }

    // =========================================================================
    // SECTION 4 (COLLAPSED BY DEFAULT): Technical & IDs
    // =========================================================================
    const techSummary = node.id ? `#${node.id}` : this.draft.id;
    const techAcc = createCollapsibleSection("Technical & IDs", false, techSummary, {
      stateKey: "studio_technical",
      openStateMap: this.inspectorSectionStates,
    });

    // Node ID (object-identity action preservation!)
    const idField = el("div", "field");
    idField.appendChild(el("label", undefined, "Node ID"));
    const idInput = el("input");
    idInput.type = "text";
    idInput.maxLength = MAX_WIDGET_ID_LEN;
    idInput.value = node.id ?? "";
    idInput.placeholder = isInteractiveKind ? "Auto-assigned when action bound" : "Optional";
    idInput.spellcheck = false;
    idInput.addEventListener("input", () => {
      const nextId = idInput.value.trim();
      node.id = nextId.length > 0 ? nextId : null;
      this.notifyLightEdit();
    });
    nodeIdInputRef = idInput;
    idField.appendChild(idInput);
    techAcc.body.appendChild(idField);

    // Slider / Bar orientation & value range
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
      techAcc.body.appendChild(vertWrap);

      const valRow = el("div", "field-triple");
      addStepper(valRow, "Value", node.value, MIN_I32, MAX_I32, 50, false, (v) => { node.value = v; });
      addStepper(valRow, "Min", node.min_value, MIN_I32, MAX_I32, 50, false, (v) => { node.min_value = v; });
      addStepper(valRow, "Max", node.max_value, MIN_I32, MAX_I32, 50, false, (v) => { node.max_value = v; });
      techAcc.body.appendChild(valRow);
    }

    // Template ID & Description
    const tplIdField = el("div", "field");
    tplIdField.appendChild(el("label", undefined, "Template ID"));
    const tplIdInput = el("input");
    tplIdInput.type = "text";
    tplIdInput.maxLength = MAX_WIDGET_ID_LEN;
    tplIdInput.value = this.draft.id;
    tplIdInput.placeholder = "my_widget_id";
    tplIdInput.spellcheck = false;
    tplIdInput.addEventListener("input", () => {
      this.draft.id = tplIdInput.value;
      this.notifyLightEdit();
    });
    tplIdField.appendChild(tplIdInput);

    const descField = el("div", "field");
    descField.appendChild(el("label", undefined, "Template Description"));
    const descInput = el("input");
    descInput.type = "text";
    descInput.maxLength = MAX_TEMPLATE_DESCRIPTION_LEN;
    descInput.value = this.draft.description;
    descInput.placeholder = "Short description shown in library…";
    descInput.addEventListener("input", () => {
      this.draft.description = descInput.value;
      this.notifyLightEdit();
    });
    descField.appendChild(descInput);

    techAcc.body.append(tplIdField, descField);
    this.inspectorMount.appendChild(techAcc.section);
  }

  private renderLuaPreview(forceSync = false): void {
    this.projectNodeActionsToDraft();
    // Keep the Lua editor synced on visual edits unless the user is actively typing invalid Lua!
    if (
      !forceSync &&
      (this.luaHasInvalidSyntax || document.activeElement === this.luaTextareaEl)
    ) {
      return;
    }
    const generated = generateLuaCode(this.draft);
    if (this.luaTextareaEl.value !== generated) {
      this.luaTextareaEl.value = generated;
    }
    this.updateLuaLineCount();
  }
}
