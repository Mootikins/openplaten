/**
 * Strict TypeScript interfaces matching `crates/cyd-hub/src/api.rs`,
 * `crates/cyd-hub/src/scene.rs`, `crates/cyd-hub/src/assets.rs`,
 * `crates/cyd-hub/src/session.rs`, `crates/cyd-hub/src/router.rs`,
 * `crates/cyd-protocol/src/types.rs`, and `crates/cyd-agent/src/actions.rs` 1:1.
 */

// --- Scene & Protocol Limits (matching crates/cyd-hub/src/scene.rs & cyd-protocol) ---

export const MAX_TABS_PER_SCENE = 8;
export const MAX_WIDGETS_PER_TAB = 24;
export const MAX_COLS_PER_TAB = 16;
export const MAX_ROWS_PER_TAB = 12;
export const MAX_NODES_PER_COMPOSITE = 24;
export const MAX_COMPOSITE_NODES_PER_TAB = 96;
export const MAX_COMPOSITE_DEPTH = 6;
export const MAX_NODE_GROW = 16;
export const MAX_NODE_W_PX = 1024;
export const MAX_NODE_H_PX = 600;
export const MAX_NODE_GAP_PX = 64;
export const MAX_NODE_PAD_PX = 64;
export const MAX_NODE_RADIUS_PX = 64;
export const MAX_NODE_BORDER_PX = 8;
export const MAX_NODE_MAX_LINES = 3;
export const MAX_BIND_KEY_LEN = 64;
export const MAX_USER_META_WIDGETS = 64;
export const MAX_TEMPLATE_DESCRIPTION_LEN = 512;
export const MAX_WIDGET_ID_LEN = 64;
export const MAX_LABEL_LEN = 128;
export const MAX_MESSAGE_LEN = 128;
export const MAX_WIFI_SSID_LEN = 32;
export const MAX_WIFI_PASS_LEN = 64;
export const MAX_HUB_WSS_URL_LEN = 192;
export const MAX_RGB_COLOR = 0x00ff_ffff;
export const DEFAULT_SCREEN_W = 1024;
export const DEFAULT_SCREEN_H = 600;
export const DEFAULT_LONG_PRESS_MS = 500;

export const BUILTIN_META_WIDGET_IDS: readonly string[] = [
  "media_player",
  "sys_monitor",
  "volume_strip",
];

/** Client-side asset upload cap (1.4 MiB raw -> ~1.87 MiB base64 JSON, safely under Hub's 2 MiB limit). */
export const MAX_CLIENT_ASSET_BYTES = Math.floor(1.4 * 1024 * 1024);

// --- Device Telemetry & Control API Types ---

export type ActiveTransport = "None" | "Usb" | "Wifi";

export type MeasurementSource = "None" | "AdcDivider" | "FuelGaugeI2c";

export type DisplayState = "On" | "DimCue" | "Blanked" | "PanelStopped";

export type Capability =
  | "health_telemetry"
  | "media_control"
  | "volume_control"
  | "window_metadata"
  | "approved_app_launch"
  | "named_hotkeys"
  | "arbitrary_keyboard"
  | "arbitrary_text"
  | "arbitrary_process"
  | "shell_execution";

export type CapabilityState =
  | "available"
  | "unsupported"
  | "permission_required"
  | "permission_denied"
  | "temporarily_unavailable";

export type CapabilityMap = Partial<Record<Capability, CapabilityState>>;

export interface PowerTelemetry {
  readonly battery_present: boolean | null;
  readonly external_power: boolean | null;
  readonly charging: boolean | null;
  readonly usb_bus_active: boolean;
  readonly voltage_mv: number | null;
  readonly current_ma: number | null;
  readonly state_of_charge: number | null;
  readonly measurement_source: MeasurementSource;
  readonly sample_age_ms: number;
}

export interface Telemetry {
  readonly power: PowerTelemetry;
  readonly wifi_rssi_dbm: number | null;
  readonly free_internal_sram_bytes: number;
  readonly largest_dma_block_bytes: number;
  readonly free_psram_bytes: number;
  readonly active_transport: ActiveTransport;
  readonly display_state: DisplayState;
  readonly rgb_underrun_count: number;
  readonly uptime_ms: number;
}

export interface LatencyStats {
  readonly sample_count: number;
  readonly p50_us: number;
  readonly p95_us: number;
  readonly p99_us: number;
  readonly max_us: number;
}

export interface DeviceSummary {
  readonly device_id: string;
  readonly name: string;
  readonly connected: boolean;
  readonly session_id: number | null;
  readonly transport: ActiveTransport | null;
  readonly port_name: string | null;
  readonly fw_version: string | null;
  readonly screen_w: number | null;
  readonly screen_h: number | null;
  readonly applied_scene_rev: number | null;
  readonly serial_released: boolean;
  readonly latest_telemetry: Telemetry | null;
  readonly latency: LatencyStats;
  readonly framing_errors: number;
  readonly protocol_errors: number;
  readonly events_processed: number;
  readonly events_deduplicated: number;
}

export type DeviceSnapshot = DeviceSummary;

export interface HealthResponse {
  readonly status: string;
  readonly hub_id: string;
  readonly active_devices: number;
  readonly target_count: number;
  readonly active_target: string | null;
  readonly scene_revision: number;
}

export interface DevicesResponse {
  readonly devices: readonly DeviceSummary[];
}

export interface ReleaseSerialRequest {
  readonly ttl_secs: number;
}

export interface ReleaseSerialResponse {
  readonly device_id: string;
  readonly released: boolean;
  readonly ttl_secs: number;
  readonly closed_sessions: number;
  readonly all_handles_closed: boolean;
}

export interface ReclaimSerialResponse {
  readonly device_id: string;
  readonly reclaimed: boolean;
  readonly had_lease: boolean;
}

export interface TargetSummary {
  readonly target_id: string;
  readonly online: boolean;
  readonly active: boolean;
  readonly target_session: number;
  readonly capabilities: CapabilityMap;
}

export type TargetInfo = TargetSummary;

export interface TargetsResponse {
  readonly active_target: string | null;
  readonly targets: readonly TargetSummary[];
}

export interface SetActiveTargetRequest {
  readonly target_id: string;
}

export interface SetActiveTargetResponse {
  readonly active_target: string;
}

export interface SceneResyncResponse {
  readonly device_id: string;
  readonly scene_revision: number;
  readonly queued: boolean;
}

export interface ApiErrorBody {
  readonly error: string;
  readonly message: string;
}

// --- Assets, Toast & Hub Pairing API Types ---

export type AssetFormat = "rgb565" | "rgb565a8";
export type AssetTarget = "flash" | "psram";

export interface AssetMetadata {
  readonly hash16: string;
  readonly width: number;
  readonly height: number;
  readonly format: string;
  readonly byte_len: number;
}

export interface AssetsListResponse {
  readonly assets: readonly AssetMetadata[];
}

export interface UploadAssetRequest {
  readonly data_base64: string;
  readonly max_width: number;
  readonly max_height: number;
  readonly mime: string;
  readonly format?: AssetFormat;
  readonly target?: AssetTarget;
}

export interface ToastRequest {
  readonly message: string;
  readonly duration_ms?: number;
  readonly device_id?: string | null;
}

export interface ToastResponse {
  readonly sent: boolean;
  readonly delivered_devices: number;
}

export interface HubPairingInfo {
  readonly wss_port: number | null;
  readonly cert_sha256_hex: string | null;
  readonly cert_pem: string | null;
  readonly suggested_wss_urls?: string[];
}

export interface ProvisionNetRequest {
  readonly wifi_ssid?: string | null;
  readonly wifi_pass?: string | null;
  readonly hub_wss_url?: string | null;
}

export interface ProvisionNetResponse {
  readonly ok: boolean;
  readonly wifi_configured: boolean;
  readonly wss_configured: boolean;
  readonly hub_wss_url: string | null;
  readonly wifi_ip: string | null;
  readonly err: string | null;
}

// --- Live Scene Document & Hub-Side Action Bindings (matching scene.rs & actions.rs 1:1) ---

export type WidgetKind = "button" | "slider" | "gauge" | "clock" | "media_card" | "composite";

export type CompositeNodeKind =
  | "row"
  | "col"
  | "button"
  | "slider"
  | "label"
  | "image"
  | "bar"
  | "spacer";

export type AlignMain =
  | "start"
  | "center"
  | "end"
  | "space_between"
  | "space_evenly"
  | "space_around";

export type AlignCross = "center" | "start" | "end" | "stretch";

export type TextAlign = "left" | "center" | "right";

export type ImageFit = "auto" | "center" | "contain" | "cover";

export type IconPos = "left" | "top" | "right" | "bottom";

export interface IconSpec {
  name: string;
  color_rgb?: number;
  size_px?: number;
  stroke_width_x10?: number;
}

export interface IconCatalogItem {
  readonly name: string;
  readonly tags: readonly string[];
  readonly categories: readonly string[];
}

export interface IconCatalogResponse {
  readonly version: string;
  readonly total: number;
  readonly categories: readonly string[];
  readonly items: readonly IconCatalogItem[];
}

export interface IconRenderResponse {
  readonly hash16_hex: string;
  readonly width: number;
  readonly height: number;
  readonly format: string;
  readonly byte_len: number;
  readonly icon: IconSpec;
}

export interface CompositeNode {
  kind: CompositeNodeKind;
  parent_idx?: number | null;
  id?: string | null;
  text?: string | null;
  bind?: string | null;
  bg_rgb?: number | null;
  fg_rgb?: number | null;
  grow?: number | null;
  w_px?: number | null;
  h_px?: number | null;
  gap_px?: number | null;
  pad_px?: number | null;
  pad_x_px?: number | null;
  pad_y_px?: number | null;
  align_main?: AlignMain | null;
  align_cross?: AlignCross | null;
  text_align?: TextAlign | null;
  image_fit?: ImageFit | null;
  radius_px?: number | null;
  border_px?: number | null;
  border_rgb?: number | null;
  square?: boolean | null;
  scroll_text?: boolean | null;
  max_lines?: number | null;
  icon_pos?: IconPos | null;
  font_size?: number | null;
  vertical?: boolean | null;
  value?: number | null;
  min_value?: number | null;
  max_value?: number | null;
  img_hash16?: string | null;
  icon?: IconSpec;
  active_icon?: IconSpec;
  active_label?: string;
  active_bg_rgb?: number;
  active_fg_rgb?: number;
}

export type MetaWidgetSource = "builtin" | "user" | "lua";

export interface MetaWidgetTemplate {
  id: string;
  name: string;
  description: string;
  default_col_span: number;
  default_row_span: number;
  bg_rgb?: number | null;
  fg_rgb?: number | null;
  nodes: CompositeNode[];
  default_actions?: Record<string, ButtonAction>;
  source: MetaWidgetSource;
  has_builtin_default?: boolean;
  revision?: number;
  lua_code?: string | null;
}

export interface MetaWidgetsListResponse {
  readonly templates: readonly MetaWidgetTemplate[];
}

export interface MetaWidgetUpsertResponse {
  readonly template: MetaWidgetTemplate;
}

export interface MetaWidgetDeleteResponse {
  readonly deleted: boolean;
  readonly reset_to_default: boolean;
  readonly id: string;
  readonly template?: MetaWidgetTemplate | null;
}

export interface EvalLuaResponse {
  readonly ok: boolean;
  readonly template?: MetaWidgetTemplate;
  readonly error?: string;
}

export interface SyncMetaWidgetInstancesRequest {
  readonly widget_ids?: readonly string[];
  readonly preserve_span?: boolean;
  readonly preserve_custom_actions?: boolean;
}

export interface SyncMetaWidgetInstancesResponse {
  readonly template_id: string;
  readonly template_revision: number;
  readonly updated_widget_ids: readonly string[];
  readonly scene: SceneDocument;
}

export interface LiveStateMedia {
  readonly title: string;
  readonly artist: string;
  readonly album: string;
  readonly is_playing: boolean;
  readonly progress_permille: number;
  readonly position_ms: number | null;
  readonly duration_ms: number | null;
  readonly art_hash16_hex: string | null;
}

export interface LiveStateRex {
  readonly blocked_count: number;
  readonly working_count: number;
  readonly done_count: number;
  readonly error_count: number;
  readonly waiting_label: string;
  readonly summary: string;
}

export interface LiveStateSnapshot {
  readonly clock_time: string;
  readonly clock_date: string;
  readonly cpu_pct: number | null;
  readonly ram_pct: number | null;
  readonly ram_used_gb: number | null;
  readonly volume_pct: number | null;
  readonly muted: boolean | null;
  readonly active_target: string | null;
  readonly media: LiveStateMedia;
  readonly rex?: LiveStateRex | null;
  readonly bindings?: Readonly<Record<string, string | number | boolean | null>>;
  readonly lua?: Readonly<Record<string, string | number | boolean | null>>;
}

export type TabScope = "global" | "target_bound";

export interface WidgetDef {
  id: string;
  kind: WidgetKind;
  label: string;
  sublabel: string | null;
  bind?: string | null;
  row: number;
  col: number;
  row_span: number;
  col_span: number;
  bg_rgb: number | null;
  fg_rgb: number | null;
  radius_px?: number | null;
  border_px?: number | null;
  border_rgb?: number | null;
  min_value: number | null;
  max_value: number | null;
  value: number | null;
  long_press_ms: number | null;
  img_hash16?: string | null;
  icon?: IconSpec;
  active_icon?: IconSpec;
  active_label?: string;
  active_bg_rgb?: number;
  active_fg_rgb?: number;
  nodes?: CompositeNode[];
  template_id?: string | null;
  template_revision?: number | null;
  template_node_ids?: Record<string, string> | null;
}

export interface TabDef {
  id: string;
  title: string;
  scope: TabScope;
  target_id?: string;
  cols: number;
  rows: number;
  widgets: WidgetDef[];
}

export type Modifier = "ctrl" | "shift" | "alt" | "meta" | "mod";

export type MediaCmd =
  | "play_pause"
  | "play"
  | "pause"
  | "stop"
  | "next"
  | "previous"
  | "mute_toggle";

export type VolumeTarget = "master" | { app: string };

export type HotkeyMode =
  | "tap"
  | {
      press: {
        lease_id: string;
        ttl_ms?: number | null;
      };
    };

export type NamedPhysicalKey =
  | "key_a"
  | "key_b"
  | "key_c"
  | "key_d"
  | "key_e"
  | "key_f"
  | "key_g"
  | "key_h"
  | "key_i"
  | "key_j"
  | "key_k"
  | "key_l"
  | "key_m"
  | "key_n"
  | "key_o"
  | "key_p"
  | "key_q"
  | "key_r"
  | "key_s"
  | "key_t"
  | "key_u"
  | "key_v"
  | "key_w"
  | "key_x"
  | "key_y"
  | "key_z"
  | "digit0"
  | "digit1"
  | "digit2"
  | "digit3"
  | "digit4"
  | "digit5"
  | "digit6"
  | "digit7"
  | "digit8"
  | "digit9"
  | "f1"
  | "f2"
  | "f3"
  | "f4"
  | "f5"
  | "f6"
  | "f7"
  | "f8"
  | "f9"
  | "f10"
  | "f11"
  | "f12"
  | "f13"
  | "f14"
  | "f15"
  | "f16"
  | "f17"
  | "f18"
  | "f19"
  | "f20"
  | "f21"
  | "f22"
  | "f23"
  | "f24"
  | "escape"
  | "tab"
  | "caps_lock"
  | "space"
  | "enter"
  | "backspace"
  | "insert"
  | "delete"
  | "home"
  | "end"
  | "page_up"
  | "page_down"
  | "arrow_up"
  | "arrow_down"
  | "arrow_left"
  | "arrow_right"
  | "print_screen"
  | "scroll_lock"
  | "pause"
  | "minus"
  | "equal"
  | "bracket_left"
  | "bracket_right"
  | "backslash"
  | "semicolon"
  | "quote"
  | "backquote"
  | "comma"
  | "period"
  | "slash"
  | "num_lock"
  | "numpad0"
  | "numpad1"
  | "numpad2"
  | "numpad3"
  | "numpad4"
  | "numpad5"
  | "numpad6"
  | "numpad7"
  | "numpad8"
  | "numpad9"
  | "numpad_divide"
  | "numpad_multiply"
  | "numpad_subtract"
  | "numpad_add"
  | "numpad_enter"
  | "numpad_decimal"
  | "left_control"
  | "right_control"
  | "left_shift"
  | "right_shift"
  | "left_alt"
  | "right_alt"
  | "left_meta"
  | "right_meta"
  | "media_play_pause"
  | "media_stop"
  | "media_next_track"
  | "media_prev_track"
  | "audio_volume_mute"
  | "audio_volume_down"
  | "audio_volume_up";

export type PhysicalKey =
  | NamedPhysicalKey
  | {
      raw_scancode: {
        code: number;
        extended: boolean;
      };
    };

export type NamedLogicalKey =
  | "escape"
  | "tab"
  | "enter"
  | "backspace"
  | "space"
  | "insert"
  | "delete"
  | "home"
  | "end"
  | "page_up"
  | "page_down"
  | "arrow_up"
  | "arrow_down"
  | "arrow_left"
  | "arrow_right"
  | "f1"
  | "f2"
  | "f3"
  | "f4"
  | "f5"
  | "f6"
  | "f7"
  | "f8"
  | "f9"
  | "f10"
  | "f11"
  | "f12"
  | "f13"
  | "f14"
  | "f15"
  | "f16"
  | "f17"
  | "f18"
  | "f19"
  | "f20"
  | "f21"
  | "f22"
  | "f23"
  | "f24";

export type LogicalKey = { char: string } | { named: NamedLogicalKey };

export type KeyCode = { physical: PhysicalKey } | { logical: LogicalKey };

export type AgentCommand =
  | {
      type: "hotkey";
      data: {
        physical_or_logical: KeyCode;
        mods?: Modifier[];
        press_or_tap: HotkeyMode;
      };
    }
  | {
      type: "named_hotkey";
      data: {
        id: string;
        press_or_tap: HotkeyMode;
      };
    }
  | {
      type: "key_hold";
      data: {
        lease_id: string;
        keys: KeyCode[];
        mods?: Modifier[];
        ttl_ms?: number | null;
      };
    }
  | {
      type: "key_release";
      data: {
        lease_id: string;
      };
    }
  | { type: "release_all" }
  | {
      type: "type_text";
      data: {
        text: string;
      };
    }
  | {
      type: "launch_app";
      data: {
        id_or_name: string;
      };
    }
  | {
      type: "run_process";
      data: {
        executable: string;
        args?: string[];
      };
    }
  | {
      type: "run_shell";
      data: {
        command: string;
      };
    }
  | {
      type: "media";
      data: MediaCmd;
    }
  | {
      type: "volume_set";
      data: {
        target: VolumeTarget;
        level_0_to_1000: number;
      };
    }
  | {
      type: "volume_step";
      data: {
        target: VolumeTarget;
        delta: number;
      };
    }
  | { type: "get_master_volume" }
  | { type: "get_stats" }
  | { type: "get_idle_ms" }
  | { type: "get_foreground_app" };

export type ButtonAction =
  | ({ action: "agent" } & AgentCommand)
  | {
      action: "hold_key";
      keys: KeyCode[];
      mods?: Modifier[];
      ttl_ms?: number | null;
    }
  | {
      action: "volume_slider";
      target: VolumeTarget;
    }
  | {
      action: "switch_target";
      target_id: string;
    }
  | {
      action: "cycle_target";
    }
  | {
      action: "switch_tab";
      tab_id: string;
    }
  | {
      action: "focus_rex_waiting";
    };

export interface SceneDocument {
  revision: number;
  name: string;
  theme?: string | null;
  screen_w: number;
  screen_h: number;
  long_press_ms: number;
  active_tab: string;
  tabs: TabDef[];
  actions: Record<string, ButtonAction>;
}

export type DisplayProfileId = "1024x600" | "800x480";

export interface DisplayProfileSpec {
  readonly id: DisplayProfileId;
  readonly label: string;
  readonly boardName: string;
  readonly width: number;
  readonly height: number;
}
