#!/usr/bin/env node
/**
 * Dev-only generator for `crates/openplaten-assets/data/lucide-pack.json.gz`.
 *
 * Reads `lucide-static` (`icon-nodes.json`, `tags.json`, `LICENSE`), validates every
 * SVG primitive against a strict safe geometric allowlist, assigns search categories,
 * and writes a compact deterministic gzipped JSON pack + ISC license file.
 *
 * Usage:
 *   node scripts/build_lucide_pack.mjs <path-to-node_modules/lucide-static>
 */

import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";
import { fileURLToPath } from "node:url";

const ALLOWED_TAGS = new Set([
  "path",
  "circle",
  "rect",
  "line",
  "polyline",
  "polygon",
  "ellipse",
]);

const ALLOWED_ATTRS = new Set([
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
]);

const CATEGORIES = [
  "media",
  "audio",
  "system",
  "arrows",
  "communication",
  "layout",
  "files",
  "alerts",
  "devices",
];

const CATEGORY_KEYWORDS = {
  media: [
    "play", "pause", "skip", "music", "video", "film", "camera", "image",
    "disc", "radio", "tv", "cast", "shuffle", "repeat", "fast-forward",
    "rewind", "clapperboard", "youtube", "twitch", "spotify", "record",
  ],
  audio: [
    "volume", "sound", "speaker", "audio", "mic", "microphone", "headphone",
    "ear", "mute", "voicemail", "podcast", "radio", "waveform",
  ],
  system: [
    "cpu", "memory", "ram", "hard-drive", "server", "database", "terminal",
    "code", "settings", "cog", "sliders", "gauge", "activity", "power",
    "battery", "wifi", "bluetooth", "clock", "timer", "alarm", "gauge",
    "wrench", "bug", "command", "keyboard", "mouse",
  ],
  arrows: [
    "arrow", "chevron", "move", "corner", "undo", "redo", "refresh", "rotate",
    "repeat", "shuffle", "expand", "shrink", "maximize", "minimize", "log-in",
    "log-out", "external-link", "download", "upload", "share", "send",
  ],
  communication: [
    "mail", "message", "chat", "phone", "call", "bell", "notification",
    "users", "user", "contact", "at-sign", "hash", "inbox", "megaphone",
  ],
  layout: [
    "layout", "grid", "columns", "rows", "panel", "sidebar", "layers",
    "window", "square", "circle", "box", "kanban", "table", "align",
    "maximize", "minimize", "split", "crop", "frame",
  ],
  files: [
    "file", "folder", "copy", "clipboard", "paste", "save", "trash",
    "archive", "book", "bookmark", "note", "edit", "pen", "pencil",
    "scissors", "paperclip", "link", "tag", "search", "zoom",
  ],
  alerts: [
    "alert", "shield", "lock", "unlock", "key", "warning", "error", "info",
    "help", "check", "x", "ban", "flag", "flame", "zap", "sparkles", "star",
    "heart", "eye", "eye-off", "ban", "octagon",
  ],
  devices: [
    "monitor", "laptop", "smartphone", "tablet", "watch", "printer",
    "gamepad", "joystick", "usb", "plug", "router", "hard-drive", "webcam",
    "keyboard", "mouse", "lightbulb", "lamp", "home", "thermometer",
  ],
};

function escapeXmlAttr(value) {
  return String(value)
    .replace(/&/g, "&amp;")
    .replace(/"/g, "&quot;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;");
}

function serializeNodes(nodeList, iconName) {
  if (!Array.isArray(nodeList) || nodeList.length === 0) {
    throw new Error(`Icon "${iconName}" has empty node list`);
  }
  const parts = [];
  for (const entry of nodeList) {
    if (!Array.isArray(entry) || entry.length !== 2) {
      throw new Error(`Icon "${iconName}" has malformed node entry`);
    }
    const [tag, attrs] = entry;
    if (!ALLOWED_TAGS.has(tag)) {
      throw new Error(`Icon "${iconName}" contains disallowed SVG tag <${tag}>`);
    }
    const attrParts = [];
    for (const key of Object.keys(attrs).sort()) {
      if (!ALLOWED_ATTRS.has(key)) {
        throw new Error(`Icon "${iconName}" contains disallowed attr "${key}"`);
      }
      attrParts.push(`${key}="${escapeXmlAttr(attrs[key])}"`);
    }
    parts.push(`<${tag} ${attrParts.join(" ")}/>`);
  }
  return parts.join("");
}

function classifyCategories(name, tags) {
  const haystack = [name, ...tags].join(" ").toLowerCase();
  const matched = [];
  for (let i = 0; i < CATEGORIES.length; i++) {
    const cat = CATEGORIES[i];
    const keywords = CATEGORY_KEYWORDS[cat];
    if (keywords.some((kw) => haystack.includes(kw))) {
      matched.push(i);
    }
  }
  return matched;
}

function main() {
  const pkgDir = process.argv[2];
  if (!pkgDir) {
    console.error("Usage: node scripts/build_lucide_pack.mjs <path-to-lucide-static>");
    process.exit(1);
  }

  const pkgJson = JSON.parse(fs.readFileSync(path.join(pkgDir, "package.json"), "utf8"));
  const iconNodes = JSON.parse(fs.readFileSync(path.join(pkgDir, "icon-nodes.json"), "utf8"));
  const tagsMap = JSON.parse(fs.readFileSync(path.join(pkgDir, "tags.json"), "utf8"));
  const licenseText = fs.readFileSync(path.join(pkgDir, "LICENSE"), "utf8");

  const sortedNames = Object.keys(iconNodes).sort();
  const icons = {};
  for (const name of sortedNames) {
    if (!/^[a-z0-9-]+$/.test(name)) {
      continue;
    }
    const rawTags = Array.isArray(tagsMap[name]) ? tagsMap[name] : [];
    const cleanTags = [...new Set(
      rawTags
        .map((t) => String(t).trim().toLowerCase())
        .filter((t) => t.length > 0 && t.length <= 32)
    )];
    const body = serializeNodes(iconNodes[name], name);
    const cats = classifyCategories(name, cleanTags);
    icons[name] = {
      t: cleanTags,
      c: cats,
      b: body,
    };
  }

  const pack = {
    version: String(pkgJson.version || "unknown"),
    categories: CATEGORIES,
    icons,
  };

  const jsonBytes = Buffer.from(JSON.stringify(pack), "utf8");
  const gzBytes = zlib.gzipSync(jsonBytes, { level: 9, mtime: 0 });

  const scriptDir = path.dirname(fileURLToPath(import.meta.url));
  const outDir = path.resolve(scriptDir, "..", "crates", "openplaten-assets", "data");
  fs.mkdirSync(outDir, { recursive: true });
  fs.writeFileSync(path.join(outDir, "lucide-pack.json.gz"), gzBytes);
  fs.writeFileSync(path.join(outDir, "LICENSE-lucide-ISC"), licenseText, "utf8");

  console.log(
    `Generated lucide-pack.json.gz (v${pack.version}): ${Object.keys(icons).length} icons, ` +
      `${(jsonBytes.length / 1024).toFixed(1)} KiB JSON -> ${(gzBytes.length / 1024).toFixed(1)} KiB gzip`
  );
}

main();
