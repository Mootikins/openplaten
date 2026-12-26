# openplaten Architecture Specification

**Status:** Draft v0.2 (Revised after Fable/Claude & Astra/Codex Architecture Reviews)  
**Primary Target Hardware:** Waveshare `ESP32-S3-Touch-LCD-5` Rev 1.2 (DeskOS enclosure; PCB carries `1024×600` `-5B` panel sticker — supports both `1024×600` primary and `800×480` fallback profiles)  
**Firmware Stack:** C++20 + ESP-IDF (pinned 5.5.x) + LVGL (pinned 9.3.x) + `esp_lvgl_port`  
**Host / Desktop Stack:** Rust (Tokio + `mlua` Lua 5.4 + `minicbor`) + Embedded Web UI (ESP Web Tools + Config SPA) + Optional Standalone GPUI App

---

## 1. Goals, Scope & Threat Model

`openplaten` replaces proprietary ESP32 desk-controller software (such as DeskOS) with a reliable, open, cross-platform **Stream Deck + Live Dashboard** platform.

### Core Requirements
1. **1 ESP32 → Multi-Computer Control:** One touchscreen deck controls and monitors multiple target computers (Windows, macOS, Linux) and network services (Home Assistant, OBS, MQTT, HTTP).
2. **Dual Transport (Local USB + Wi-Fi):** One canonical binary protocol over **local USB** (ESP32-S3 USB-Serial-JTAG) *and* **Wi-Fi WebSocket (`wss://`)**, with authenticated session migration and dumb-charger detection.
3. **Battery & Power Aware:** Honest, capability-driven `PowerTelemetry` HAL + separated Display, Transport, and Power state machines tuned for an 800×480 RGB IPS panel.
4. **Dynamic Layouts & Host-Transcoded Images:** Tabs, modes, push/pop folder stacks, momentary layers, modal overlays, dashboard widgets (gauges, sparklines, sliders, Now Playing), and host-transcoded LVGL-native images with reference-counted PSRAM/LittleFS caching.
5. **Simple + Extensible Actions:** Zero-code declarative built-ins (TOML/JSON) paired with an embedded **Lua 5.4** (`mlua`) runtime for dynamic widgets, cross-host workflows, and runtime-generated menus.
6. **Web Flasher/Config + Optional Native Rust/GPUI App:** Browser-based initial flashing (ESP Web Tools + Improv Wi-Fi) and configuration SPA, plus a decoupled standalone **Rust/GPUI** control client talking to the same authenticated Hub API.

### Explicit v1 Scope Cuts (Deferred Post-v1)
- Automatic multi-Hub failover / replicated Hub authorities (v1 = one paired primary Hub; USB Agent Relay covers laptop tethering cleanly).
- BLE HID offline fallback (high internal-SRAM & Wi-Fi/BLE coexistence cost; TinyUSB CDC+HID is the preferred future no-agent option).
- Offline remote actions (HTTP/MQTT from ESP32 when disconnected); v1 offline mode is strictly local (cached UI, RTC clock, battery/status, settings).
- QOI codec (start with LVGL v9 native `RGB565` / `RGB565A8` + LVGL v9 native LZ4/RLE if needed).
- Speculative fuel-gauge drivers before physical hardware exists (keep the `BatterySource` trait; implement drivers when a board has the sensor).

### Security & Trust Posture
- **Hub = Privileged Remote-Control Plane:** Any host permitted to inject keyboard/text input effectively grants interactive code execution on that desktop. **Compromising the Hub implies control over every input-enabled Agent.**
- **Deck = Low-Trust Input Peripheral:** Because WebSerial reflashing precludes irreversible Secure Boot/Flash Encryption during development, physical USB access can dump NVS tokens. The Hub and Agents—never the deck—authorize what an input event may execute. Device tokens are per-device and revocable.
- **Lua Trust Model:** v1 targets **user-authored scripts** running in-process with resource/capability limits for robustness and defense-in-depth. Imported community profiles have scripting **disabled by default** until explicitly reviewed and approved.

---

## 2. System Topology (`1 ESP32 → Multi-Computer`)

`openplaten` uses a **Single-Brain Hub + Outbound Agents** architecture so the ESP32 maintains one active authenticated session while controlling and monitoring multiple computers simultaneously.

```mermaid
flowchart LR
    subgraph Device["ESP32-S3-Touch-LCD-5 (C++20 + LVGL v9)"]
        UI["Core 1: LVGL Scene Graph + Coalesced Patch Queue"]
        HAL["Board HAL (RGB/GT911/Expander/Power)"]
        XPORT["Core 0: Transport Mgr (USB COBS / Wi-Fi WSS)"]
    end

    subgraph HubHost["openplaten Hub (Rust: --mode hub | standalone)"]
        ACTOR["Per-Deck Session Actor & Scene Revision Mgr"]
        LUA["Lua 5.4 Supervisor (1 VM / Script, LocalSet)"]
        IMG["Asset Transcoder (LVGL RGB565 / RGB565A8)"]
        INT["Integrations (HA / OBS / MQTT / HTTP)"]
        API["Authenticated Control API (127.0.0.1 HTTP+WS)"]
    end

    subgraph Targets["Target Computers (Interactive User-Session Agents)"]
        WIN["Windows Agent (Win32/SMTC/WASAPI)"]
        MAC["macOS Agent (LaunchAgent/CG/AX/CoreAudio)"]
        LIN["Linux Agent (Wayland Portal/X11/PipeWire/MPRIS)"]
    end

    subgraph Clients["Control Surfaces"]
        FLASH["Static HTTPS Web Flasher (ESP Web Tools)"]
        WEB["Embedded Config SPA (Authenticated Loopback)"]
        GPUI["Standalone Rust/GPUI App (Phase 5)"]
    end

    XPORT <-->|"USB (COBS+CBOR) OR Wi-Fi WSS (CBOR)"| ACTOR
    ACTOR <--> LUA
    ACTOR <--> IMG
    ACTOR <--> INT
    WIN -->|"Outbound Mutual-Auth TLS WS (+ Optional USB Relay)"| ACTOR
    MAC -->|"Outbound Mutual-Auth TLS WS (+ Optional USB Relay)"| ACTOR
    LIN -->|"Outbound Mutual-Auth TLS WS (+ Optional USB Relay)"| ACTOR
    API <--> WEB
    API <--> GPUI
    FLASH -.->|"WebSerial (after Hub release-serial)"| XPORT
```

### Operating Modes & Binary Packaging
Cargo feature flags split dependencies cleanly so `openplaten-agent` never links `mlua`, `resvg`, `axum`, or image codecs (smaller binary, smaller attack surface, fewer Windows Defender heuristics):
- **`openplaten standalone`** (default): Hub + local user-session Agent in one process (ideal for single-PC use or travel).
- **`openplaten hub`**: Central Hub (always-on desktop or homelab server) coordinating decks, profiles, Lua runtime, integrations, and connected Agents.
- **`openplaten-agent`**: Lightweight **interactive user-session** daemon on each controlled Windows/macOS/Linux machine.

### Connection Direction, Relay & Routing Rules
1. **Agents Dial Out to the Hub:** Controlled computers never open a listening input-injection port. Outbound connections traverse NAT/firewalls cleanly and work for roaming laptops.
2. **USB Agent Relay (Solves Tethering Without Split-Brain):** When the deck is plugged via USB into a secondary laptop running `openplaten-agent`, the Agent can transparently relay raw USB frames over its authenticated tunnel back to the primary Hub—giving the deck USB power/stability while keeping the Hub as the single source of truth.
3. **One Paired Primary Hub (v1):** Automatic USB↔Wi-Fi migration only occurs against the **same paired Hub identity**. Switching to a different paired Hub (e.g., a laptop's `standalone` Hub on the road) is an explicit user action with a separate profile namespace—never silent cross-authority failover.
4. **Immutable Interaction Context (Fixes Active-Target Race):** Switching `active_target` changes routing for *new* interactions only. Every press, hold, slider drag, delayed sequence, and Lua coroutine captures an immutable `ActionContext { deck_id, interaction_id, scene_revision, target_id, target_session, deadline }` at interaction start so key releases and delayed macros never misroute after a target switch.
5. **Active-Target Follow-Focus (Optional KVM Mode):** Agents report OS idle time (`GetLastInputInfo` / `CGEventSourceSecondsSinceLastEventType` / desktop idle APIs) so the Hub can optionally track whichever computer received the most recent keyboard/mouse input.
6. **LAN Discovery Scope:** ESP32-S3 is 2.4 GHz Wi-Fi only and cannot run Tailscale; mDNS (`_openplaten._tcp.local`) is LAN-only discovery with manual hostname/IP fallback. mDNS is strictly untrusted discovery—identity is always proven cryptographically.

---

## 3. Target Hardware Architecture (`Waveshare ESP32-S3-Touch-LCD-5` Rev 1.2)

### 3.1 Reference Hardware Profile *(Pending Phase 0A Verification)*
> **Verification Notice:** Waveshare's published LCD-5 Rev 1.2 documentation and older sibling-board examples disagree on several expander lines, and DeskOS's enclosure/PCB may include minor revisions (e.g., CH422G vs. newer CH32V003 helper MCU). Every pin below is treated as a reference baseline to verify in Phase 0A before locking `boards/waveshare_lcd5_r12.hpp`.

- **Module:** `ESP32-S3-WROOM-1-N16R8` (Dual-core Xtensa LX7 @ 240 MHz, 16 MiB Flash, 8 MiB OPI PSRAM, 2.4 GHz Wi-Fi + BLE 5).
- **Display:** 5.0" IPS parallel 16-bit RGB (`esp_lcd_panel_rgb`). **Board sticker note:** Waveshare shares the same PCB silkscreen between `800×480` (`-5`) and `1024×600` (`-5B`) and uses a QC checkbox sticker on the back; this DeskOS unit is marked **`1024×600`**, so `waveshare_lcd5b_1024x600.hpp` is the default profile (with `waveshare_lcd5_r12.hpp` retained for `800×480`).
- **USB & CAN (Published LCD-5 Table):** Native USB D−/D+ on `GPIO19`/`GPIO20`; CAN TX/RX on `GPIO15`/`GPIO16`. *(Do NOT assume `EXIO5 = USB_SEL` without schematic/PCB confirmation—Waveshare's published LCD-5 interface table maps `EXIO0 = DI0`, `EXIO5 = DI1`; `USB_SEL` appears on other Waveshare variants.)*
- **Shared I²C Bus (`SDA=GPIO8`, `SCL=GPIO9`, single IDF 5.5 `i2c_master` bus handle):**
  - **GT911 Capacitive Touch:** `TP_IRQ = GPIO4`, `TP_RST = EXIO1`. Address (`0x5D` vs `0x14`) is latched by driving `GPIO4` to the desired level during the `TP_RST` release sequence before returning `GPIO4` to input/interrupt mode.
  - **I/O Expander (CH422G on reference Rev 1.2):** `EXIO1 = TP_RST`, `EXIO2 = LCD_BL` (binary ON/OFF), `EXIO3 = LCD_RST`, `EXIO4 = SD_CS` (`SPI MOSI=11, SCK=12, MISO=13`).
  - **PCF85063 RTC:** `0x51` (stores **UTC**; Hub syncs UTC epoch + POSIX `TZ` string).
- **Power / Charging:** CS8501 single-cell 3.7V/4.2V LiPo charger/power-path + USB-C 5V VBUS + physical battery switch.

### 3.2 CH422G Ownership & Bus Rules
The CH422G has write-only whole-port output registers, shared direction/output-enable control across `IO0–IO7`, responds across `0x20–0x27` & `0x30–0x3F`, and is **not** reset by the ESP32 `EN` pin:
1. **Single Owner with Shadow Register + Mutex:** All expander writes go through one `IoExpander` driver holding a shadow output byte and explicit startup defaults (`SD_CS` deselected, `LCD_BL` off, `LCD_RST`/`TP_RST` sequenced cleanly).
2. **No Blind I²C Write-Probes:** Because CH422G interprets addresses in `0x20–0x3F` as commands/registers, runtime probing only performs read transactions at specific, whitelisted non-conflicting addresses (`0x0B`, `0x55`, `0x40–0x4F`). Phase 0A diagnostics explicitly note ghost ACKs across `0x20–0x3F`.
3. **Single `i2c_master` Driver:** All I²C peripherals (CH422G, GT911, PCF85063, optional battery sensor) use IDF 5.5's new `driver/i2c_master.h` exclusively (never mixing legacy `driver/i2c.h`) with bounded bus timeouts.
4. **No Blind ADC Pin Probing:** Many ESP32-S3 ADC1 pins (`GPIO1–10`) are already bound to RGB signals or strapping pins (`GPIO0`, `GPIO3`, `GPIO45`, `GPIO46`). Only read an ADC pin confirmed free on the Rev 1.2 schematic.

### 3.3 RGB Panel Timing, Render Mode & Memory Budget
At **1024×600 RGB565** with Waveshare `-5B` porches (`10+160+160` H → `1,354` total clocks/line; `10+23+12` V → `645` total lines/frame = `873,330` clocks/frame):

| Resolution / PCLK | Physical Refresh | Frame Period | PSRAM Read BW | Bounce Refill Budget |
| :--- | ---: | ---: | ---: | ---: |
| `1024×600` @ 16 MHz *(Phase 0B default)* | ~18.3 Hz | 54.6 ms | ~22.5 MB/s | ~1.27 ms *(15 lines)* |
| `1024×600` @ 21 MHz *(target if stable)* | ~24.1 Hz | 41.6 ms | ~29.5 MB/s | ~0.97 ms *(15 lines)* |
| `800×480` @ 14 MHz *(fallback profile)* | ~34.1 Hz | 29.3 ms | ~26.2 MB/s | ~1.17 ms *(20 lines)* |

- **Bounce-Buffer Divisibility Invariant:** ESP-IDF's `esp_lcd_new_rgb_panel()` requires `v_res % kBounceBufferLines == 0` (and an even number of bounce buffers per frame). For `1024×600`, **15 lines** (`1024 × 15 × 2 = 30 KiB × 2 = 60 KiB` internal DMA SRAM, `600 / 15 = 40` buffers/frame) or **12 lines** (`48 KiB`, `50` buffers/frame) are valid; `16` lines is invalid (`600 / 16 = 37.5`). Enforced via compile-time `static_assert`.
- **Render Mode & Ownership:** Start with **RGB-driver-owned double framebuffers in PSRAM (`num_fbs = 2`, `fb_in_psram = 1`) + internal SRAM bounce buffers (`1024 * 15` px = 60 KiB total for 1024×600; `800 * 20` px = 62.5 KiB for 800×480) + LVGL v9 `DIRECT` mode with `esp_lvgl_port` `avoid_tearing`**, benchmarked in Phase 0B against single-framebuffer `PARTIAL` mode (especially important at `1024×600` where 2 FBs consume 2.34 MiB PSRAM). Never accidentally allocate two extra full-screen LVGL buffers.
- **Flash-Contention Fix:** Enable **`CONFIG_SPIRAM_XIP_FROM_PSRAM`** (supersedes separate fetch/rodata flags in IDF 5.5) so flash erases/writes do not stall the bounce-buffer ISR reading PSRAM framebuffers, and call **`esp_wifi_set_storage(WIFI_STORAGE_RAM)`** so the Wi-Fi driver never writes NVS silently behind our back. Persist Wi-Fi credentials explicitly in controlled windows.
- **Core & Thread Ownership:**
  - Initialize the RGB panel from a pinned task on the chosen core (interrupt allocation follows the initializing core).
  - **Core 1** owns LVGL exclusively. Network/USB tasks on **Core 0** never call `lvgl_port_lock`; they enqueue bounded patch/scene messages that the LVGL task drains and coalesces once per frame.
  - Pin exact tested versions of **ESP-IDF 5.5.x**, **LVGL 9.3.x**, **`esp_lvgl_port`**, **`esp_lcd_touch_gt911`**, and **`esp_websocket_client`** (to prevent IRAM-safe RGB callback regressions and LVGL binary header/stride drift).

#### Explicit Memory Budget (Mandatory Release-Build Instrumentation)
- **OPI PSRAM (8 MiB total — `1024×600` primary / `800×480` alt):**
  - 2× RGB565 framebuffers: `2.34 MiB` (`1.50 MiB` at 800×480) — or `1.17 MiB` in 1-FB `PARTIAL` mode
  - `CONFIG_SPIRAM_XIP_FROM_PSRAM` app copy: `~2.0–2.8 MiB`
  - Ephemeral image cache (album art, ref-counted): `1.0 MiB`
  - LVGL heap + decoded image/font cache + scene objects: `~1.0 MiB`
  - Headroom / mbedTLS / WebSocket buffers: `~0.9–1.5 MiB` (monitor high-water mark tightly at `1024×600`!)
- **Internal SRAM (512 KiB total — tightly constrained):**
  - 2× 15-line DMA bounce buffers (`1024×15×2 × 2`): `60 KiB` (allocated **before** starting Wi-Fi/networking)
  - Wi-Fi + LWIP + IRAM-opt paths + TLS handshake peak + task stacks + USB/protocol queues: benchmarked in Phase 0B.
  - Telemetry tracks `heap_caps_get_free_size(MALLOC_CAP_INTERNAL)`, `heap_caps_get_largest_free_block(MALLOC_CAP_DMA | MALLOC_CAP_INTERNAL)`, PSRAM high-water mark, task stack high-water marks, and RGB underrun/restart counts from Day 1.

### 3.4 Battery & Power Telemetry (`PowerTelemetry` HAL)
Because stock Waveshare LCD-5 Rev 1.2 uses the CS8501 autonomously without a confirmed `VBAT` ADC trace (and USB SOF only proves USB host bus activity, *not* charging or battery presence), the protocol exposes **distinct, honest optional facts**:

```rust
struct PowerTelemetry {
    battery_present: Option<bool>,
    external_power: Option<bool>,
    charging: Option<bool>,
    usb_bus_active: bool,           // USB-Serial-JTAG SOF detected
    voltage_mv: Option<u16>,
    current_ma: Option<i32>,
    state_of_charge: Option<u8>,    // 0..=100 only when calibrated/fuel-gauge backed
    measurement: MeasurementSource, // None | AdcDivider | FuelGaugeI2c
    sample_age_ms: u32,
}
```

- **Pluggable `BatterySource` Interface:** Keep the interface in firmware from Day 1, but implement only `PowerStateOnly` in v1 until Phase 0A confirms hardware on the DeskOS PCB (or an add-on sensor is attached).
  - If an ADC divider is confirmed/added: use IDF 5.5 **`adc_oneshot` + `adc_cali`** curve-fitting on **ADC1 only**, compensate for 400–650 mA backlight/Wi-Fi load sag (or report coarse buckets), and never show misleading `100%` during CV charging without a charge-status signal.
  - If an external I²C fuel gauge is added to `GPIO8/9`: use **LC709203F (`0x0B`)** or **BQ27441 (`0x55`)**. *(Avoid MAX17048 at `0x36` due to CH422G's `0x20–0x3F` address overlap; note INA219 is a V/I monitor, not a fuel gauge.)*
- **Energy Budget Reality:** A 2000 mAh / 3.7V cell (~7.4 Wh) under 400–650 mA on the 5V rail yields roughly **2.3–3.7 hours** continuous before conversion losses—Phase 0A measures actual enclosure current draw and thermal behavior.

### 3.5 Decoupled Display, Transport & Power State Machines
Sleep and USB-Serial-JTAG conflict (light/deep sleep powers down the USB PHY and drops host sessions). Keep three independent state machines:

```text
Display:    ON | DIM_CUE (software scrim, UX cue only — ~0 mW saved) | BLANKED (BL off) | PANEL_STOPPED (BL off + RGB DMA torn down)
Transport:  DISCONNECTED | DISCOVERING | AUTHENTICATING | SYNCHRONIZING | ACTIVE_USB | ACTIVE_WIFI | SUSPECT
Power:      RUN (WIFI_PS_NONE while ACTIVE) | MODEM_SLEEP (only when Display != ON) | LIGHT_SLEEP (Wi-Fi-only battery) | DEEP_SLEEP (optional)
```

- **USB Awake Rule:** Enable `CONFIG_USJ_NO_AUTO_LS_ON_CONNECTION`; never enter light/deep sleep while an authenticated USB session is active.
- **Low-Latency Active Wi-Fi:** Use `WIFI_PS_NONE` while `Display == ON` (IDF's `WIFI_PS_MIN_MODEM` adds DTIM jitter of hundreds of ms to inbound WebSocket updates, and Wi-Fi idle draw is tiny compared to the 5" backlight). Switch to `WIFI_PS_MIN_MODEM` when blanked on battery.
- **Wake UX:** First touch while `Display == BLANKED` wakes the screen and is **consumed** (never fires the underlying button). Verify GT911 `GPIO4` wake electrically in Phase 0A. Do not promise USB wake from deep sleep without VBUS wake hardware; disable percentage-based shutdown when `state_of_charge == None`.
- **Brownout & Crash-Loop Guard:** Refuse OTA below safe voltage (when measured); track rapid reset counter in RTC memory—after `N` consecutive crashes before session health, boot into **Safe Mode** (offline UI + recovery/USB bootloader menu only).

### 3.6 16 MiB Flash Partition Table & OTA Rollback
| Partition | Type | Size | Notes |
| :--- | :--- | ---: | :--- |
| `nvs` | data/nvs | 64 KiB | Config, Wi-Fi creds, pairing tokens |
| `otadata` | data/ota | 8 KiB | Active OTA slot & rollback state |
| `ota_0` | app | 4 MiB | Primary app slot (64 KiB aligned; CI checks binary size ceiling) |
| `ota_1` | app | 4 MiB | Secondary OTA slot |
| `assets` | data/littlefs | 7.5 MiB | Persistent icon/font cache + offline layout snapshot |
| `coredump` | data/coredump | 128 KiB | ELF coredump (64 KiB is too small for multi-task builds) |

- **Verified Rollback Contract:** Enable `CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE=y`, and call **`esp_ota_mark_app_valid_cancel_rollback()`** *only* after the new image completes display init, input init, and either a verified Hub `HelloAck` + first scene render or an explicit local self-test pass.

---

## 4. Dual Transport & Wire Protocol

### 4.1 Transport Architecture
Both **Local USB** and **Wi-Fi WebSocket** carry the **exact same canonical integer-keyed CBOR messages**.

| Aspect | Local USB Mode | Wi-Fi WebSocket Mode |
| :--- | :--- | :--- |
| **Peripheral / Stack** | ESP32-S3 fixed-function **USB-Serial-JTAG** (`driver/usb_serial_jtag.h`) — fixed VID/PID `303A:1001` (no custom descriptors). *(TinyUSB CDC+HID is a future build profile, not v1.)* | `esp_websocket_client` over verified **`wss://`** (ECDSA P-256 pinned Hub cert) |
| **Host Discovery & Driver** | `tokio-serial` scans `303A:1001` as **candidates only**; device identity confirmed via authenticated handshake. Explicit non-toggling DTR/RTS on open (prevents accidental esptool auto-reset; tested per OS). Ship Linux udev rule `ENV{ID_MM_DEVICE_IGNORE}="1"` to stop ModemManager AT probing. | `axum` TLS WebSocket server + `mdns-sd` (`_openplaten._tcp.local`) as discovery hint + manual hostname/IP fallback |
| **Framing** | `[cbor_payload] [crc16_ibm3740 (2B LE)]` → **COBS** + `0x00` delimiter (`MAX_FRAME = 4,120 B`). Host & device parsers tolerate garbage/boot text between `0x00` delimiters. | One complete binary WebSocket **message** = one CBOR envelope (reassembled across fragmented `esp_websocket_client` events; single reconnect owner in `TransportMgr`) |
| **Flow Control** | **Unified app-level credit window** protecting the full pipeline (IDF USJ RX ring buffer can silently drop bytes when full) | **Same app-level credit window**, with priority lanes separating input/ack/control from bulk asset/OTA chunks |

### 4.2 Serial Port Ownership & Mode Multiplexing (4-Protocol Coexistence)
One USB-C port serves ROM flashing, Improv Wi-Fi provisioning, binary session frames, and early boot/panic diagnostics. Handle this via **mutually exclusive modes** and explicit host port handoff:

1. **Firmware Serial Modes:** `Bootloader` (ROM) | `Provisioning` (Improv Wi-Fi only; active only on first boot or explicit physical *Settings → Setup* with timeout; never scan active binary payloads for `"IMPROV"`) | `Discovery` (awaits authenticated binary `Hello`) | `Connected` (framed CBOR only) | `Recovery`.
2. **Console Discipline:** Disable raw USB console logging in app builds (`CONFIG_ESP_CONSOLE_SECONDARY_NONE`, route `ESP_LOG` to UART or bounded ring buffer forwarded optionally as `Log` CBOR frames; never let LVGL touch stdout so TX stalls cannot freeze UI). Consider `CONFIG_BOOT_ROM_LOG_ALWAYS_OFF` for production builds.
3. **Host COM Port Release for WebSerial Flashing:** Because Windows locks COM ports exclusively, the Hub exposes an authenticated Control API endpoint **`POST /api/v1/devices/{id}/release-serial`** (with lease timeout, e.g. 5 min). The Web Flasher calls it before requesting WebSerial access so the Hub closes `tokio-serial` and suppresses auto-reclaim during flashing.
4. **Dumb-Charger Detection:** `usb_serial_jtag_is_connected()` only reports SOF activity (true even if no host app has the port open). USB mode activates **only** after a valid authenticated Hub `Hello` completes.

### 4.3 Transport Migration, Session Ownership & Delivery Semantics
Every transport attach creates a **new session** with a monotonically increasing `session_id` (no trying to stitch `seq` across sockets):
- **Single-Owner Session Lease:** Authenticate a candidate transport *before* switching. When a new session for the same Hub takes over, the previous session receives `Superseded` and disconnects; stale frames from old generations are dropped. Hysteresis + capped exponential backoff with jitter prevent flapping.
- **Wi-Fi Policy While on USB:** Configurable (`fast_failover` default: stay associated in `WIFI_PS_MIN_MODEM` so unplug recovery is fast and display stability under Wi-Fi is continuously proven; `power_saving`: `esp_wifi_stop()` while USB is active).
- **Explicit Correlation IDs & Per-Class Delivery Semantics:**
  - IDs: `device_id` (persistent), `boot_id` (per boot), `session_id` (per auth session), `event_id` (per user interaction), `command_id` (per side effect), `scene_revision` (per committed scene), `seq` (per session direction).
  - **Telemetry & slider drags:** latest-value wins (coalesced).
  - **Slider release:** guaranteed final-value delivery.
  - **Widget patches:** coalesced per widget, tagged with `base_revision` (stale patches rejected; device requests `ResyncRequired`).
  - **Button presses / toggles / hotkeys / shell:** deduplicated by `(session_id, event_id)`; **never blindly retried across reconnect/migration** if completion is ambiguous (report `outcome_unknown` instead of double-toggling mute!).
  - **Absolute actions (e.g., `volume_set(0.65)`):** idempotent retry allowed.
  - **Asset & OTA chunks:** offset-addressed and resumable from last committed offset.
- **Stuck-Key Safety:** Momentary/held actions register an active-key lease on the Agent. If the Hub↔Agent session drops, the desktop locks, or the device↔Hub session drops (Hub synthesizes `release` + `release_all`), the Agent immediately releases all injected keys/modifiers.

### 4.4 Canonical CBOR Schema, IDL & Interop Testing
- **One Encoding Everywhere:** Integer-keyed CBOR only (no dev-mode string keys). Use a shared IDL (**CDDL → `zcbor`** on ESP32 + **`minicbor`** `#[n(k)]` derive in Rust, avoiding naive `ciborium` string-key serialization).
- **Negotiation & Limits:** Protocol version & capability bitset negotiated in `Hello` (not repeated per message). Unknown keys/message types ignored for forward compatibility; duplicate keys rejected; strict decoder bounds (`MAX_CBOR_MSG = 4,096 B`, `MAX_NESTING = 8`, `ASSET_CHUNK = 1,024–2,048 B`, `MAX_CONCURRENT_UPLOADS = 1`).
- **Golden Interop Vectors & Fuzzing:** Both C++ (compiled natively on host with `libFuzzer`) and Rust (`cargo-fuzz`) run identical golden test vectors (including malformed, truncated, and boundary frames) in CI before touching hardware.

#### Core Message Set
- **Session & Health:** `Hello`, `HelloAck` (auth challenge/response, capabilities, `scene_revision`, `scene_hash`, cached asset digest/list, UTC + POSIX `TZ`), `Ping/Pong`, `CreditGrant`, `Superseded`, `Telemetry`.
- **Transactional Scene Graph:** `SceneBegin(rev, limits)`, `SceneChunk(rev, offset, data)`, `SceneCommit(rev, sha256)`, `SceneApplied(rev)`, `ResyncRequired(cur_rev)`, `LayerPush`, `LayerPop`, `OverlayShow`, `OverlayDismiss`, `WidgetPatch(base_rev, patches[])`, `Toast`.
- **Input:** `InputEvent { event_id, scene_revision, widget_id, kind: press|release|long_press|swipe|slider_move|slider_end, value? }` (long-press thresholds delivered in scene config; device decides locally).
- **Assets:** `AssetPutStart(hash16, fmt, w, h, total_len, target: flash|psram)`, `AssetPutChunk(offset, bytes)`, `AssetPutCommit(sha256_full)`, `AssetAck(offset, credits)`.
- **Admin Class (Restricted Authority):** `SetConfig`, `OtaBegin/Chunk/Commit`, `Reboot`, `EnterBootloader` (**USB-only or physical confirmation — rejected over Wi-Fi**).

---

## 5. Scene Graph, Dynamic Layouts, Assets & Fonts

### 5.1 Composable Scene Hierarchy & Optimistic Local UX
```text
DeviceScene (revision: u64, limits enforced)
├── Theme (palette, radii, fonts, dim_scrim_alpha)
├── Chrome (optional pinned 40px bar: ActiveTargetPill, TabStrip, RTC Clock, Transport, Power)
├── Tabs[] (scope: global | target_bound, grid: cols×rows)
│   └── LayerStack[] (base | folder | momentary | dynamic, optional auto_pop_ms)
└── Overlay? (modal sheet/drawer above Chrome & Tabs; tap backdrop to dismiss)
```

- **Transactional Scene Swap:** Device builds and validates incoming `SceneBegin..Commit` off-screen (checking widget count, depth, string length, and memory limits) before swapping atomically; on error, retains last-known-good scene.
- **Optimistic Local Feedback:** Device immediately renders pressed styling, touch capture, swipe/navigation transitions, slider thumb tracking (reconciled when Hub reports authoritative volume), and disconnected/reconnecting/unpaired/OTA/low-battery banners.
- **Widget Catalog (v1):** `button`, `slider`, `gauge`/`bar`, `sparkline`, `media_card`, `clock`/`text`. (Avoid arbitrarily deep nested layout containers in v1; use flat grids + structured compound widgets.)

### 5.2 Host-Side Image Pipeline & Ref-Counted Cache
- **Formats:** Hub (`image`, `resvg`) converts PNG/JPG/WebP/SVG/album art to exact widget pixel dimensions in **LVGL v9 native `RGB565`** (opaque) or **planar `RGB565A8`** (alpha), matching the pinned LVGL v9 binary header and `LV_DRAW_BUF_STRIDE_ALIGN`. Optional LVGL v9 native **LZ4/RLE** compression if transfer size bottlenecks are measured.
- **Lifetime & Safety:**
  - **PSRAM Ephemeral Cache (1–1.5 MiB):** Strict **reference-counted / pinned handles**—an image slot can never be evicted or overwritten while referenced by a live LVGL object or pending flush.
  - **LittleFS Persistent Cache (7.5 MiB):** Content-addressed by 16-byte SHA-256 prefix (full SHA-256 verified on upload commit), written atomically (`tmp` → `rename`), LRU evicted when unreferenced.
- **Fonts & i18n (Required for Now Playing):** Bundle a compact Latin + icon font (Lucide/Material subset) in firmware; handle non-ASCII / CJK / emoji strings cleanly via **Hub-side rasterized text-label images** (cached in PSRAM) or `tiny_ttf` subsetting so track titles never render as missing-glyph boxes.
- **LVGL Desktop Simulator (Phase 1):** Compile the exact C++ LVGL scene renderer against **SDL2** on desktop for rapid iteration, golden screenshot CI tests, and accurate layout previews.

---

## 6. Action Engine & Lua 5.4 Runtime (`mlua`)

### 6.1 Tier 1: Declarative Built-ins (TOML / JSON)
Typed actions with schema versioning & migrations (`schema_version`), stable UUIDs decoupled from display labels, and secrets stored via key references (never exported in shareable profiles):
- **Host/OS:** `hotkey` (explicit physical key vs logical key + `Mod` alias = Cmd on macOS / Ctrl on Win/Linux), `type_text`, `launch_app`, `media`, `volume_set`, `volume_step`, `audio_output`, `shell` (disabled by default on Agents).
- **Network/Integrations:** `http`, `mqtt`, `obs`, `home_assistant` (Phase 4 starts with one integration done thoroughly—Home Assistant or OBS—before adding the rest).
- **Deck UI & Routing:** `ui.switch_tab`, `ui.push_layer`, `ui.pop_layer`, `ui.overlay`, `target.set`, `target.cycle`.
- **Composition:** `sequence` (ordered steps with delays, bound to immutable `ActionContext`), `toggle`.

### 6.2 Tier 2: Embedded Lua 5.4 (`mlua`)
- **Threading & Concurrency Model:**
  - Do **NOT** enable `mlua`'s `send` mutex wrapper. Run the Lua supervisor on a dedicated OS thread with a `tokio::runtime::Builder::new_current_thread()` + `LocalSet`, communicating with the Hub over bounded `mpsc`/`oneshot` channels.
  - Spawn each async Lua callback as an independent `spawn_local` coroutine future with **per-handler concurrency policies** (`drop_if_running`, `replace_pending`, `queue_one`, or bounded concurrency) and bounded coalescing event queues so slow network/RPC calls never serialize unrelated buttons or pile up timers.
- **One VM Per Script / Plugin + Transactional Hot Reload:**
  - Each script owns its own lightweight `mlua::Lua` VM + generation ID + `CancellationToken`/`JoinSet`.
  - **`deck.state` lives in Rust** as versioned serde values (never raw Lua tables/userdata), surviving reloads cleanly.
  - Reload sequence: read snapshot → spin up isolated candidate VM with external side effects disabled → compile + run init/registration checks → validate capabilities → atomically publish new generation → cancel old generation's timers/futures & drop late callbacks → drop old VM. Library reloads cascade to dependent scripts via the loader dependency graph.
- **Allowlist Sandbox & Hard Limits:**
  - Construct globals from an explicit allowlist: safe `table`, `string` (bounded lengths), `math`, `utf8`, safe `os.time`/`os.date`/`os.clock`, redirected `print`.
  - Explicitly exclude: `io`, `debug`, `collectgarbage`, `string.dump`, `dofile`, `loadfile`, `package.searchers`/C loaders, `os.exit/getenv/execute/remove/rename/tmpname`.
  - Wrap `load` to enforce **text mode only (`mode = "t"`)** (Lua 5.4 has no bytecode verifier; malicious binary chunks corrupt memory). Canonicalize `require` paths strictly inside `<config>/scripts/lib/`, rejecting `..` and symlinks.
  - **Sticky Budget Enforcement Across All Coroutines:** Attach `set_global_hook` + per-coroutine thread hooks (`HookTriggers::new().every_nth_instruction(10_000)`) checking both instruction count and wall-clock time (small ms-scale sync budget, e.g. 20–50 ms; Tokio timeout for async I/O). Once exhausted, mark the callback **sticky-aborted** so `while true do pcall(f) end` cannot swallow the error.
  - Cap Lua allocator memory (`lua.set_memory_limit`) *and* bound Rust-side allocations (HTTP response size caps, SSRF destination rules/allowlists, max UI patch rate). Document Lua's yield-across-C-boundary rule (`table.sort`/`string.gsub` callbacks cannot call async host functions).

### 6.3 Consistent Lua API & Shared Error Taxonomy
Consistent `:` method syntax everywhere, explicit `ctx` parameter (never mixed with implicit globals), and uniform `(result, err)` error handling across declarative actions, Lua, and UIs:
- Error codes: `host_offline`, `permission_denied`, `unsupported`, `timeout`, `outcome_unknown`, `cancelled`, `stale_context`.
- Core handles: `ctx:host("active" | id)` (`:hotkey`, `:type`, `:launch`, `:media`, `:volume_set`, `:audio_outputs`, `:stats`), `ctx:ui()` (`:patch`, `:push_layer`, `:pop_layer`, `:push_overlay`, `:switch_tab`, `:toast`), `ctx:http()`, `ctx:state()`, `deck:on(event, opts, fn)`, `deck:every(ms, opts, fn)`.

---

## 7. Security & Pairing Architecture

1. **Device ↔ Hub Pairing & Transport Security:**
   - **Mandatory Verified `wss://`:** Hub generates an ECDSA P-256 identity keypair/cert; deck pins the Hub cert fingerprint at pairing (never allow unverified TLS).
   - **Authenticated Pairing:** Default to **physical USB pairing** (or Wi-Fi pairing via **PAKE / EC J-PAKE** or physically confirmed public-key short-code comparison) inside a short, rate-limited pairing window. `trust_local_usb` defaults to **`false`** (USB simplifies pairing initiation, never bypasses pairing).
   - **Factory Reset & Revocation:** Long-press hardware/settings factory-reset erases NVS credentials; Hub UI supports immediate per-device token revocation/rotation.
2. **Hub ↔ Agent Mutual Authentication & Local Enforcement:**
   - Always TLS (even over Tailscale—no fragile interface/CGNAT plaintext heuristics). Agents enroll via a k3s-style join string (`openplaten-agent join <hub-url> <one-time-token+cert-fingerprint>`) establishing pinned mutual credentials (or Noise XX static keys).
   - **Agent-Enforced Granular Capabilities** (Agent can revoke its Hub independently; tray shows live injection indicator):
     - *Allowed post-pairing:* basic health telemetry.
     - *Explicit opt-in grant:* media playback, volume control, window/media metadata.
     - *Local allowlist:* approved app launches, named hotkeys.
     - *Disabled by default (high privilege):* arbitrary keyboard injection, arbitrary text injection, arbitrary process/shell execution.
3. **Loopback Control API Hardening (`127.0.0.1:4170`):**
   - Require bearer/session token authentication **even on `127.0.0.1`** (bootstrapped via short-lived login token/URL when launched from tray).
   - Strictly validate `Host` and `Origin` headers (defeats DNS rebinding & cross-site WebSocket hijacking), enforce JSON-only `Content-Type` on mutations (defeats form-POST CSRF), cap payload sizes, and separate read-only vs. admin scopes.
   - Serve the static HTTPS Web Flasher independently from the privileged local Config API.

---

## 8. Cross-Platform Agents & Control Surfaces

### 8.1 Interactive User-Session Agents & Capability Negotiation
Agents run inside the **interactive desktop user session** (Windows per-user Logon Scheduled Task / startup app—**never a Session 0 service**; macOS **LaunchAgent** in a signed `.app` bundle; Linux **user-session systemd** service with D-Bus/display access). Input injection auto-disables on screen lock, logout, or fast user switching.

Every Agent reports a dynamic capability map on `Hello` and on permission changes (`Available | Unsupported | PermissionRequired | PermissionDenied | TemporarilyUnavailable`) so the Hub/UI greys out unsupported actions cleanly per host:

- **Windows:** Win32 `SendInput` using **scancodes** (`KEYEVENTF_SCANCODE`) for game compatibility (document UIPI elevation & UAC limits); dedicated message-loop thread for `SetWinEventHook`; `GlobalSystemMediaTransportControlsSessionManager` (SMTC) for media; WASAPI `IAudioSessionManager2` for per-app volume (treat default playback endpoint switching via undocumented `IPolicyConfig` as an explicit optional/best-effort feature); plan for code signing to mitigate Defender/SmartScreen flags.
- **macOS:** CoreGraphics (`NX_KEYTYPE_*` for media keys) + `NSWorkspace.frontmostApplication`; Accessibility (`AXIsProcessTrusted`) and Automation permissions tracked separately (sign dev builds with a stable identity so TCC permissions persist across rebuilds); treat private `MediaRemote` (restricted since macOS 15.4) as best-effort/optional; document lack of native per-app audio mixer without a virtual driver.
- **Linux (X11 & Wayland):** Support telemetry, MPRIS D-Bus media, and `pipewire-pulse` (`libpulse`, not shelling `wpctl`) independently of input injection; negotiate Wayland input via **XDG RemoteDesktop Portal + `libei`** using `persist_mode` + restore token; compositor-specific foreground-window adapters (Hyprland/Sway IPC, KWin, optional GNOME Shell extension) are opt-in capabilities; defer `uinput`.

### 8.2 Rust Runtime Architecture & Observability
- **Concurrency Discipline:** Per-deck session actor, single outbound writer per transport (avoiding `tokio::select!` cancellation hazards on `write_all`/`Framed`), bounded `mpsc` channels, `watch` channels for latest-state telemetry, zero locks held across `.await`.
- **Structured Observability (From Phase 1):** Rust `tracing` with correlation IDs (`session_id`, `interaction_id`, `command_id`), tracking active transport/generation, queue depth/drops, USB framing/CRC errors, Agent RPC latency (p50/p95/p99 end-to-end touch→Agent), Lua execution time/failures, device SRAM/PSRAM fragmentation, RGB frame duration/underruns, and firmware reset reason.

### 8.3 Web UI & Standalone GPUI Control App
- **Web Flasher (`web/flasher`):** Static HTTPS site (ESP Web Tools + Improv Wi-Fi) + `release-serial` coordination with local Hub.
- **Embedded Config SPA (`web/app`, bundled via `rust-embed`):** Primary v1 configuration UI—profile/layout editor with schema validation & preview, Lua editor + live error console, Agent pairing/capability view, diagnostics, OTA uploader.
- **Native Rust/GPUI App (`crates/openplaten-gpui`, Phase 5):** Built on pinned standalone `gpui` + `gpui-component` as a **separate executable API client** (never embedding the Hub, avoiding daemon lifecycle and macOS `tray-icon` / GPUI main-thread event-loop conflicts). Tray launcher (`tray-icon` + `muda`) lives in a thin launcher/daemon wrapper independent of GPUI.

---

## 9. Repository Layout (Pragmatic Crate Boundaries)

Start lean and split further only as real compile/dependency boundaries require:

```text
openplaten/
├── docs/
│   └── ARCHITECTURE.md
├── firmware/                      # ESP-IDF 5.5.x C++20 + LVGL 9.3.x
│   ├── CMakeLists.txt
│   ├── partitions.csv             # 16 MiB dual-OTA + 7.5 MiB LittleFS + 128 KiB coredump
│   ├── sdkconfig.defaults         # XIP_FROM_PSRAM, USJ console off, rollback enabled
│   ├── boards/
│   │   └── waveshare_lcd5_r12.hpp # Verified in Phase 0A
│   ├── sim/                       # Desktop LVGL SDL2 simulator + host fuzz target
│   └── main/
│       ├── hal/                   # display, touch, io_expander, power, state_machines
│       ├── transport/             # usb_cobs, wss_client, serial_mux, transport_mgr
│       ├── protocol/              # zcbor codec, session_mgr, ota
│       ├── assets/                # refcounted psram_cache, atomic littlefs_cache
│       └── ui/                    # lvgl_scene (Core 1), coalesced_queue, widgets/*
├── protocol/
│   ├── schema.cddl                # Canonical integer-keyed CBOR IDL
│   └── vectors/                   # Shared C++ & Rust golden test vectors
├── crates/
│   ├── openplaten-protocol/              # minicbor wire types + COBS/CRC-16 + golden tests
│   ├── openplaten-agent/                 # Lean user-session OS agent (Win/Mac/Linux)
│   ├── openplaten-hub/                   # Hub daemon, Lua 5.4 runtime, asset transcoder, API
│   └── openplaten-gpui/                  # Optional standalone native GPUI client (Phase 5)
└── web/
    ├── flasher/                   # Static HTTPS ESP Web Tools + Improv Wi-Fi
    └── app/                       # Embedded Config SPA
```

---

## 10. Risk-First Implementation Roadmap & Acceptance Gates

| Phase | Deliverable | Exit Criterion / Acceptance Gate |
| :--- | :--- | :--- |
| **0A** | **Hardware Verification (LCD-5 Rev 1.2)** | Verified expander IC (CH422G vs CH32V003), pinout (`EXIO5`, GT911 reset/config dump, any ADC/I²C battery path), DTR/RTS open/close behavior on Windows, current draw (`ACTIVE` vs `BLANKED`), and physical recovery procedure. |
| **0B** | **RGB Display Stress Harness** | **8-hour soak test:** stable 800×480 RGB rendering under concurrent Wi-Fi iperf, TLS, USB traffic, and LittleFS writes—zero persistent shift, zero corruption, zero resets, stable internal DMA heap & PSRAM. Benchmark `DIRECT` (2 FB) vs `PARTIAL` (1 FB). |
| **1A** | **USB Protocol + LVGL SDL Simulator** | `schema.cddl` → `zcbor` + `minicbor` passing shared golden vectors + fuzzing (`cargo-fuzz` + `libFuzzer`); reliable USB reconnect, COBS resync after boot noise, credit-window flow control. |
| **1B** | **Windows Standalone USB Deck** | 12 buttons + live volume slider + basic telemetry/media working end-to-end on Windows over USB; zero stuck keys on cable yank; measured touch→Agent p50/p95/p99 latency. |
| **2A** | **Secure Wi-Fi (`wss://`) & Session Migration** | Pinned-cert `wss://`, authenticated pairing, USB↔Wi-Fi migration without duplicate actions or dual-session split-brain; `release-serial` WebSerial flasher handoff verified. |
| **2B** | **Second Computer Agent (`1 ESP32 → Multi-PC`)** | Outbound mutual-auth Agent on a second machine, immutable `ActionContext` across target switches, Agent-enforced capability policies & revocation, USB Agent Relay tested. |
| **3** | **Profiles, Assets & Embedded Web Config UI** | Transactional `SceneBegin..Commit`, ref-counted PSRAM + atomic LittleFS image caches, non-ASCII label rendering, profile schema migrations, Config SPA + diagnostics view. |
| **4** | **Lua 5.4 Engine & First Deep Integration** | Per-script `mlua` VMs (`LocalSet`), sticky instruction/wall-clock hooks, allowlist sandbox, transactional hot-reload, dynamic layers/overlays, plus first full integration (Home Assistant or OBS). |
| **5** | **macOS/Linux Agents, OTA & GPUI Native App** | Cross-platform capability negotiation & acceptance tests; dual-slot OTA with verified power-loss rollback; standalone `openplaten-gpui` client + remaining integrations. |

### Mandatory Release Acceptance Tests
1. **8-hour RGB stress test:** Concurrent Wi-Fi/TLS/USB/flash activity with zero display shift or heap leak.
2. **Cable yank during held modifier:** Zero stuck keys on target PC.
3. **Wi-Fi drop immediately after toggle execution:** No duplicate toggle execution on reconnect.
4. **USB takeover during active Wi-Fi session:** Exactly one authoritative session (`Superseded` enforced).
5. **Target switch mid-delayed macro:** Remaining steps still route to the original target.
6. **Hub crash mid-asset/scene commit:** Device retains last-known-good scene.
7. **Malformed CBOR & serial noise fuzzing:** Bounded memory usage, clean COBS resync.
8. **Runaway Lua script (`while true do pcall(f) end`):** Terminated within sync budget; unrelated buttons stay responsive.
9. **Script hot-reload during in-flight RPC:** Obsolete generation cannot mutate current state or UI.
10. **Power loss mid-OTA & crash-looping OTA:** Automatic rollback to last valid slot.
11. **Host sleep/resume & locked desktop:** Clean session recovery; local input policy enforced while locked.
