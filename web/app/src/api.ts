import type {
  ApiErrorBody,
  AssetMetadata,
  AssetsListResponse,
  DevicesResponse,
  EvalLuaResponse,
  HealthResponse,
  HubPairingInfo,
  IconCatalogResponse,
  IconRenderResponse,
  IconSpec,
  LiveStateSnapshot,
  MetaWidgetDeleteResponse,
  MetaWidgetsListResponse,
  MetaWidgetTemplate,
  MetaWidgetUpsertResponse,
  ProvisionNetRequest,
  ProvisionNetResponse,
  ReclaimSerialResponse,
  ReleaseSerialRequest,
  ReleaseSerialResponse,
  SceneDocument,
  SceneResyncResponse,
  SetActiveTargetRequest,
  SetActiveTargetResponse,
  SyncMetaWidgetInstancesRequest,
  SyncMetaWidgetInstancesResponse,
  TargetsResponse,
  ToastRequest,
  ToastResponse,
  UploadAssetRequest,
} from "./types.ts";

export const DEFAULT_HUB_URL = "http://127.0.0.1:4170";
export const DEFAULT_RELEASE_TTL_SECS = 300;
export const MIN_RELEASE_TTL_SECS = 1;
export const MAX_RELEASE_TTL_SECS = 1800;

const TOKEN_STORAGE_PREFIX = "cyd_deck_token:";
const HUB_URL_STORAGE_KEY = "cyd_deck_hub_url";

export interface HubCredentials {
  readonly baseUrl: string;
  readonly token: string;
}

export class HubApiError extends Error {
  readonly status: number;
  readonly code: string;

  constructor(status: number, code: string, message: string) {
    super(message);
    this.name = "HubApiError";
    this.status = status;
    this.code = code;
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function parseApiErrorBody(value: unknown): ApiErrorBody | null {
  if (!isRecord(value)) {
    return null;
  }
  if (typeof value["error"] === "string" && typeof value["message"] === "string") {
    return {
      error: value["error"],
      message: value["message"],
    };
  }
  return null;
}

function isStrictLoopbackHostname(hostname: string): boolean {
  const lower = hostname.toLowerCase();
  return lower === "127.0.0.1" || lower === "localhost" || lower === "[::1]";
}

/**
 * Validates and normalizes a Hub Control API URL strictly to loopback HTTP origins:
 * `http://127.0.0.1[:port]`, `http://localhost[:port]`, or `http://[::1][:port]`.
 *
 * Rejects non-loopback hosts, HTTPS/non-HTTP schemes, embedded credentials, port 0,
 * and unexpected paths/queries/fragments to prevent Bearer token exfiltration.
 */
export function normalizeHubBaseUrl(rawUrl: string): string {
  const trimmed = rawUrl.trim().replace(/\/+$/, "");
  if (!trimmed) {
    throw new HubApiError(0, "invalid_url", "Hub URL cannot be empty.");
  }

  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    throw new HubApiError(
      0,
      "invalid_url",
      "Hub URL must be a valid loopback origin (http://127.0.0.1[:port], http://localhost[:port], or http://[::1][:port])."
    );
  }

  if (parsed.protocol !== "http:") {
    throw new HubApiError(
      0,
      "invalid_url",
      "Hub Control API URL must use http:// on loopback (127.0.0.1, localhost, or [::1])."
    );
  }

  if (parsed.username !== "" || parsed.password !== "") {
    throw new HubApiError(0, "invalid_url", "Hub URL must not contain embedded credentials.");
  }

  if (!isStrictLoopbackHostname(parsed.hostname)) {
    throw new HubApiError(
      0,
      "invalid_url",
      "Hub URL must target a loopback address (127.0.0.1, localhost, or [::1]) only."
    );
  }

  if (parsed.port !== "") {
    const portNum = Number.parseInt(parsed.port, 10);
    if (!/^\d+$/.test(parsed.port) || !Number.isInteger(portNum) || portNum < 1 || portNum > 65535) {
      throw new HubApiError(0, "invalid_url", "Hub URL port must be between 1 and 65535.");
    }
  }

  if ((parsed.pathname !== "" && parsed.pathname !== "/") || parsed.search !== "" || parsed.hash !== "") {
    throw new HubApiError(
      0,
      "invalid_url",
      "Hub URL must be an origin only without path, query, or hash."
    );
  }

  return parsed.origin;
}

export function tokenStorageKey(origin: string): string {
  return `${TOKEN_STORAGE_PREFIX}${normalizeHubBaseUrl(origin)}`;
}

function inferDefaultHubUrl(): string {
  if (typeof window === "undefined") {
    return DEFAULT_HUB_URL;
  }
  try {
    // Default to current loopback origin (same-origin `/api/v1/...` via Vite dev proxy or embedded Hub).
    return normalizeHubBaseUrl(window.location.origin);
  } catch {
    return DEFAULT_HUB_URL;
  }
}

export function loadStoredToken(origin: string): string {
  try {
    return window.sessionStorage.getItem(tokenStorageKey(origin)) ?? "";
  } catch {
    return "";
  }
}

/**
 * Reads bootstrap `#token=...` (and optional loopback-only `&hub=...`) from the URL hash,
 * stores tokens strictly scoped by normalized Hub origin (`cyd_deck_token:${origin}`),
 * and IMMEDIATELY strips the fragment via `history.replaceState` so tokens never remain
 * in browser history or bookmarks.
 */
export function bootstrapCredentialsFromSession(): HubCredentials {
  let baseUrl = inferDefaultHubUrl();

  try {
    const storedUrl = window.sessionStorage.getItem(HUB_URL_STORAGE_KEY);
    if (storedUrl) {
      baseUrl = normalizeHubBaseUrl(storedUrl);
    }
  } catch {
    // Ignore invalid/unavailable storage values and retain safe loopback default.
  }

  let hashTokenToPersist: string | null = null;
  let rejectedHashHub = false;

  if (window.location.hash.length > 1) {
    const params = new URLSearchParams(window.location.hash.slice(1));
    const hashToken = params.get("token");
    const hashHub = params.get("hub");

    if (hashToken !== null || hashHub !== null) {
      if (hashHub !== null) {
        try {
          baseUrl = normalizeHubBaseUrl(hashHub);
        } catch {
          // Reject non-loopback or malformed #hub= unconditionally and refuse to attach #token=.
          rejectedHashHub = true;
        }
      } else if (hashToken !== null) {
        // Fresh #token= without #hub= MUST bind strictly to the current loopback origin,
        // never to a stale loopback URL left over in sessionStorage.
        baseUrl = inferDefaultHubUrl();
      }

      if (!rejectedHashHub && hashToken) {
        hashTokenToPersist = hashToken.trim();
      }

      // Always strip sensitive hash parameters without adding a history entry.
      const cleanUrl = `${window.location.pathname}${window.location.search}`;
      window.history.replaceState(null, "", cleanUrl);
    }
  }

  let token: string;
  if (hashTokenToPersist !== null) {
    token = hashTokenToPersist;
    persistCredentials({ baseUrl, token });
  } else {
    // Strictly load token scoped to this exact normalized Hub origin only.
    token = loadStoredToken(baseUrl);
    try {
      window.sessionStorage.setItem(HUB_URL_STORAGE_KEY, baseUrl);
    } catch {
      // Ignore storage unavailability.
    }
  }

  return { baseUrl, token };
}

export function persistCredentials(creds: HubCredentials): void {
  const normalizedOrigin = normalizeHubBaseUrl(creds.baseUrl);
  const key = tokenStorageKey(normalizedOrigin);
  try {
    window.sessionStorage.setItem(HUB_URL_STORAGE_KEY, normalizedOrigin);
    if (creds.token) {
      window.sessionStorage.setItem(key, creds.token);
    } else {
      window.sessionStorage.removeItem(key);
    }
  } catch {
    // Ignore storage unavailability.
  }
}

export function clearStoredToken(origin: string): void {
  try {
    window.sessionStorage.removeItem(tokenStorageKey(origin));
  } catch {
    // Ignore storage unavailability.
  }
}

export class HubApiClient {
  private baseUrl: string;
  private token: string;

  constructor(baseUrl: string, token: string) {
    this.baseUrl = normalizeHubBaseUrl(baseUrl);
    this.token = token.trim();
  }

  setCredentials(baseUrl: string, token: string): void {
    this.baseUrl = normalizeHubBaseUrl(baseUrl);
    this.token = token.trim();
  }

  getBaseUrl(): string {
    return this.baseUrl;
  }

  hasToken(): boolean {
    return this.token.length > 0;
  }

  private resolveRequestUrl(path: string): string {
    if (typeof window !== "undefined" && this.baseUrl === window.location.origin) {
      // Same-origin relative path avoids CORS preflight on Vite dev proxy & embedded Hub.
      return path;
    }
    return `${this.baseUrl}${path}`;
  }

  private async requestJson<TResponse>(
    method: "GET" | "POST" | "PUT" | "DELETE",
    path: string,
    body?: unknown
  ): Promise<TResponse> {
    if (!this.token) {
      throw new HubApiError(
        401,
        "missing_token",
        "Enter the Hub Bearer token to authenticate with the loopback Control API."
      );
    }

    const headers: Record<string, string> = {
      Authorization: `Bearer ${this.token}`,
      Accept: "application/json",
    };

    const init: RequestInit = {
      method,
      headers,
      cache: "no-store",
    };

    if (method === "POST" || method === "PUT" || method === "DELETE") {
      headers["Content-Type"] = "application/json";
    }
    if (method === "POST" || method === "PUT") {
      init.body = JSON.stringify(body ?? {});
    }

    const targetUrl = this.resolveRequestUrl(path);
    let response: Response;
    try {
      response = await fetch(targetUrl, init);
    } catch (err) {
      const detail = err instanceof Error ? err.message : "Network request failed";
      throw new HubApiError(
        0,
        "network_error",
        `Cannot reach cyd-hub at ${this.baseUrl} (${detail}).`
      );
    }

    const contentType = response.headers.get("content-type") ?? "";
    const parsedJson: unknown = contentType.includes("application/json")
      ? await response.json().catch(() => null)
      : null;

    if (!response.ok) {
      const apiErr = parseApiErrorBody(parsedJson);
      if (apiErr) {
        throw new HubApiError(response.status, apiErr.error, apiErr.message);
      }
      throw new HubApiError(
        response.status,
        `http_${response.status}`,
        response.statusText || `Hub returned HTTP ${response.status}.`
      );
    }

    if (parsedJson === null) {
      throw new HubApiError(
        response.status,
        "invalid_json",
        "Hub returned an empty or non-JSON response."
      );
    }

    return parsedJson as TResponse;
  }

  getHealth(): Promise<HealthResponse> {
    return this.requestJson<HealthResponse>("GET", "/api/v1/health");
  }

  listDevices(): Promise<DevicesResponse> {
    return this.requestJson<DevicesResponse>("GET", "/api/v1/devices");
  }

  getDevices(): Promise<DevicesResponse> {
    return this.listDevices();
  }

  releaseSerial(
    deviceId: string,
    ttlSecs: number = DEFAULT_RELEASE_TTL_SECS
  ): Promise<ReleaseSerialResponse> {
    const clampedTtl = Math.min(
      MAX_RELEASE_TTL_SECS,
      Math.max(MIN_RELEASE_TTL_SECS, Math.round(ttlSecs))
    );
    const payload: ReleaseSerialRequest = { ttl_secs: clampedTtl };
    const encodedId = encodeURIComponent(deviceId);
    return this.requestJson<ReleaseSerialResponse>(
      "POST",
      `/api/v1/devices/${encodedId}/release-serial`,
      payload
    );
  }

  reclaimSerial(deviceId: string): Promise<ReclaimSerialResponse> {
    const encodedId = encodeURIComponent(deviceId);
    return this.requestJson<ReclaimSerialResponse>(
      "POST",
      `/api/v1/devices/${encodedId}/reclaim-serial`,
      {}
    );
  }

  listTargets(): Promise<TargetsResponse> {
    return this.requestJson<TargetsResponse>("GET", "/api/v1/targets");
  }

  getTargets(): Promise<TargetsResponse> {
    return this.listTargets();
  }

  setActiveTarget(targetId: string): Promise<SetActiveTargetResponse> {
    const payload: SetActiveTargetRequest = { target_id: targetId };
    return this.requestJson<SetActiveTargetResponse>("POST", "/api/v1/targets/active", payload);
  }

  resyncScene(deviceId: string): Promise<SceneResyncResponse> {
    const encodedId = encodeURIComponent(deviceId);
    return this.requestJson<SceneResyncResponse>(
      "POST",
      `/api/v1/devices/${encodedId}/scene/resync`,
      {}
    );
  }

  getScene(): Promise<SceneDocument> {
    return this.requestJson<SceneDocument>("GET", "/api/v1/scene");
  }

  putScene(scene: SceneDocument): Promise<SceneDocument> {
    return this.requestJson<SceneDocument>("PUT", "/api/v1/scene", scene);
  }

  async listAssets(): Promise<AssetMetadata[]> {
    const resp = await this.requestJson<AssetsListResponse>("GET", "/api/v1/assets");
    return [...resp.assets];
  }

  uploadAsset(req: UploadAssetRequest): Promise<AssetMetadata> {
    return this.requestJson<AssetMetadata>("POST", "/api/v1/assets", req);
  }

  sendToast(
    message: string,
    duration_ms?: number,
    device_id?: string | null
  ): Promise<ToastResponse> {
    const payload: ToastRequest = {
      message,
      ...(duration_ms !== undefined ? { duration_ms } : {}),
      ...(device_id !== undefined && device_id !== null && device_id !== ""
        ? { device_id }
        : {}),
    };
    return this.requestJson<ToastResponse>("POST", "/api/v1/toast", payload);
  }

  getHubPairing(): Promise<HubPairingInfo> {
    return this.requestJson<HubPairingInfo>("GET", "/api/v1/hub/pairing");
  }

  provisionNet(deviceId: string, req: ProvisionNetRequest): Promise<ProvisionNetResponse> {
    const encodedId = encodeURIComponent(deviceId);
    return this.requestJson<ProvisionNetResponse>(
      "POST",
      `/api/v1/devices/${encodedId}/provision-net`,
      req
    );
  }

  async listMetaWidgets(): Promise<MetaWidgetTemplate[]> {
    const resp = await this.requestJson<MetaWidgetsListResponse>("GET", "/api/v1/meta-widgets");
    return [...resp.templates];
  }

  async putMetaWidget(id: string, template: MetaWidgetTemplate): Promise<MetaWidgetTemplate> {
    const encodedId = encodeURIComponent(id);
    const resp = await this.requestJson<MetaWidgetUpsertResponse>(
      "PUT",
      `/api/v1/meta-widgets/${encodedId}`,
      template
    );
    return resp.template;
  }

  deleteMetaWidget(id: string): Promise<MetaWidgetDeleteResponse> {
    const encodedId = encodeURIComponent(id);
    return this.requestJson<MetaWidgetDeleteResponse>(
      "DELETE",
      `/api/v1/meta-widgets/${encodedId}`
    );
  }

  /**
   * Evaluates Lua 5.4 meta-widget code via `POST /api/v1/meta-widgets/eval-lua`.
   * Cleanly parses both `200 OK` (`{ ok: true, template }`) and `400 Bad Request` (`{ ok: false, error }`).
   */
  async evalMetaWidgetLua(luaCode: string): Promise<EvalLuaResponse> {
    if (!this.token) {
      throw new HubApiError(
        401,
        "missing_token",
        "Enter the Hub Bearer token to evaluate Lua scripts."
      );
    }

    const targetUrl = this.resolveRequestUrl("/api/v1/meta-widgets/eval-lua");
    let response: Response;
    try {
      response = await fetch(targetUrl, {
        method: "POST",
        headers: {
          Authorization: `Bearer ${this.token}`,
          Accept: "application/json",
          "Content-Type": "application/json",
        },
        cache: "no-store",
        body: JSON.stringify({ lua_code: luaCode }),
      });
    } catch (err) {
      const detail = err instanceof Error ? err.message : "Network request failed";
      throw new HubApiError(
        0,
        "network_error",
        `Cannot reach cyd-hub at ${this.baseUrl} (${detail}).`
      );
    }

    const contentType = response.headers.get("content-type") ?? "";
    const parsedJson: unknown = contentType.includes("application/json")
      ? await response.json().catch(() => null)
      : null;

    if (response.status === 200 || response.status === 400) {
      if (isRecord(parsedJson) && typeof parsedJson["ok"] === "boolean") {
        const ok = parsedJson["ok"];
        const template = isRecord(parsedJson["template"])
          ? (parsedJson["template"] as unknown as MetaWidgetTemplate)
          : undefined;
        const error =
          typeof parsedJson["error"] === "string"
            ? parsedJson["error"]
            : typeof parsedJson["message"] === "string"
              ? parsedJson["message"]
              : undefined;
        return {
          ok,
          ...(template ? { template } : {}),
          ...(error ? { error } : {}),
        };
      }
      if (response.status === 400) {
        const apiErr = parseApiErrorBody(parsedJson);
        return {
          ok: false,
          error: apiErr ? apiErr.message : "Invalid Lua meta-widget script.",
        };
      }
    }

    if (!response.ok) {
      const apiErr = parseApiErrorBody(parsedJson);
      if (apiErr) {
        throw new HubApiError(response.status, apiErr.error, apiErr.message);
      }
      throw new HubApiError(
        response.status,
        `http_${response.status}`,
        response.statusText || `Hub returned HTTP ${response.status}.`
      );
    }

    return { ok: false, error: "Hub returned an unexpected response for eval-lua." };
  }

  getLiveState(): Promise<LiveStateSnapshot> {
    return this.requestJson<LiveStateSnapshot>("GET", "/api/v1/live-state");
  }

  syncMetaWidgetInstances(
    id: string,
    req: SyncMetaWidgetInstancesRequest = {}
  ): Promise<SyncMetaWidgetInstancesResponse> {
    const encodedId = encodeURIComponent(id);
    return this.requestJson<SyncMetaWidgetInstancesResponse>(
      "POST",
      `/api/v1/meta-widgets/${encodedId}/sync-instances`,
      req
    );
  }

  listIcons(params?: {
    q?: string;
    category?: string;
    limit?: number;
    offset?: number;
  }): Promise<IconCatalogResponse> {
    const qs = new URLSearchParams();
    if (params?.q !== undefined && params.q !== "") {
      qs.set("q", params.q);
    }
    if (params?.category !== undefined && params.category !== "") {
      qs.set("category", params.category);
    }
    if (params?.limit !== undefined) {
      qs.set("limit", String(params.limit));
    }
    if (params?.offset !== undefined) {
      qs.set("offset", String(params.offset));
    }
    const suffix = qs.toString();
    return this.requestJson<IconCatalogResponse>(
      "GET",
      suffix ? `/api/v1/icons?${suffix}` : "/api/v1/icons"
    );
  }

  async getIconSvg(
    name: string,
    opts?: { colorHex?: string; strokeWidth?: number }
  ): Promise<string> {
    if (!this.token) {
      throw new HubApiError(
        401,
        "missing_token",
        "Enter the Hub Bearer token to fetch Lucide icons."
      );
    }
    const encodedName = encodeURIComponent(name);
    const qs = new URLSearchParams();
    if (opts?.colorHex) {
      const cleanHex = opts.colorHex.replace(/^#/, "").trim();
      if (/^[0-9a-fA-F]{6}$/.test(cleanHex)) {
        qs.set("color", cleanHex.toLowerCase());
      }
    }
    if (typeof opts?.strokeWidth === "number" && Number.isFinite(opts.strokeWidth)) {
      qs.set("stroke_width", opts.strokeWidth.toFixed(1));
    }
    const suffix = qs.toString();
    const path = suffix
      ? `/api/v1/icons/${encodedName}.svg?${suffix}`
      : `/api/v1/icons/${encodedName}.svg`;

    const targetUrl = this.resolveRequestUrl(path);
    let response: Response;
    try {
      response = await fetch(targetUrl, {
        method: "GET",
        headers: {
          Authorization: `Bearer ${this.token}`,
          Accept: "image/svg+xml",
        },
        cache: "no-store",
      });
    } catch (err) {
      const detail = err instanceof Error ? err.message : "Network request failed";
      throw new HubApiError(
        0,
        "network_error",
        `Cannot reach cyd-hub at ${this.baseUrl} (${detail}).`
      );
    }

    if (!response.ok) {
      throw new HubApiError(
        response.status,
        `http_${response.status}`,
        response.statusText || `Hub returned HTTP ${response.status} for icon "${name}".`
      );
    }

    return response.text();
  }

  renderIcon(spec: IconSpec): Promise<IconRenderResponse> {
    const body: Record<string, unknown> = { name: spec.name };
    if (typeof spec.color_rgb === "number") {
      body["color_rgb"] = spec.color_rgb;
    }
    if (typeof spec.size_px === "number") {
      body["size_px"] = spec.size_px;
    }
    if (typeof spec.stroke_width_x10 === "number") {
      body["stroke_width_x10"] = spec.stroke_width_x10;
    }
    return this.requestJson<IconRenderResponse>("POST", "/api/v1/icons/render", body);
  }
}
