/**
 * Strict TypeScript interfaces matching `crates/cyd-hub/src/api.rs`,
 * `crates/cyd-hub/src/session.rs`, `crates/cyd-hub/src/router.rs`,
 * `crates/cyd-protocol/src/types.rs`, and `crates/cyd-agent/src/capabilities.rs` 1:1.
 */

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

// --- Visual Scene Preview Types (matching crates/cyd-hub/src/scene.rs) ---

export type WidgetKind = "button" | "slider" | "gauge" | "clock";

export type DisplayProfileId = "1024x600" | "800x480";

export interface DisplayProfileSpec {
  readonly id: DisplayProfileId;
  readonly label: string;
  readonly boardName: string;
  readonly width: number;
  readonly height: number;
  readonly chromeHeightPx: number;
  readonly aspectRatioCss: string;
}

export interface ScenePreviewWidget {
  readonly id: string;
  readonly kind: WidgetKind;
  readonly label: string;
  readonly sublabel: string | null;
  readonly row: number;
  readonly col: number;
  readonly rowSpan: number;
  readonly colSpan: number;
  readonly bgHex: string;
  readonly fgHex: string;
  readonly minValue: number | null;
  readonly maxValue: number | null;
  readonly value: number | null;
  readonly longPressMs: number | null;
  readonly actionSummary: string;
  readonly capabilityHint: string;
}

export interface ScenePreviewLayout {
  readonly name: string;
  readonly tabId: string;
  readonly tabTitle: string;
  readonly cols: number;
  readonly rows: number;
  readonly defaultLongPressMs: number;
  readonly widgets: readonly ScenePreviewWidget[];
}
