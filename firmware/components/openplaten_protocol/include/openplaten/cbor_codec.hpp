#pragma once

#include <array>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <optional>
#include <span>
#include <string_view>

#include "openplaten/cobs.hpp"

namespace openplaten {

/// Strict CBOR & schema bounds matching protocol/schema.cddl
inline constexpr uint32_t kProtocolVersion     = 1u;
inline constexpr uint8_t  kMaxNestingDepth     = 8u;
inline constexpr size_t   kMaxAssetChunk       = 2048u;
inline constexpr size_t   kMaxSceneChunk       = 2048u;
inline constexpr size_t   kMaxPatchesPerFrame  = 32u;
inline constexpr size_t   kMaxWidgetIdLen      = 64u;
inline constexpr size_t   kMaxLabelLen         = 128u;
inline constexpr size_t   kMaxDeviceIdLen        = 64u;
inline constexpr size_t   kMaxFwVersionLen       = 32u;
inline constexpr size_t   kMaxPosixTzLen         = 64u;
inline constexpr size_t   kMaxOverlayIdLen       = 64u;
inline constexpr size_t   kMaxOverlayTitleLen    = 64u;
inline constexpr size_t   kMaxOverlaySubtitleLen = 96u;
inline constexpr size_t   kMaxOverlayBadgeLen    = 16u;
inline constexpr size_t   kMaxOverlayItems       = 12u;
inline constexpr uint32_t kMaxOverlayTimeoutMs   = 60000u;
inline constexpr uint32_t kBootloaderMagic       = 0xB00710ADu;

/// Zero-allocation fixed-capacity UTF-8 string.
template <size_t Capacity>
struct FixedString {
    std::array<char, Capacity> data{};
    size_t len = 0;

    constexpr FixedString() noexcept = default;

    [[nodiscard]] constexpr std::string_view view() const noexcept {
        return std::string_view(data.data(), len);
    }

    [[nodiscard]] constexpr bool empty() const noexcept { return len == 0; }
    [[nodiscard]] constexpr size_t size() const noexcept { return len; }
    static constexpr size_t capacity() noexcept { return Capacity; }

    bool assign(std::string_view sv) noexcept {
        if (sv.size() > Capacity) {
            return false;
        }
        if (!sv.empty()) {
            std::memcpy(data.data(), sv.data(), sv.size());
        }
        len = sv.size();
        return true;
    }

    static FixedString from_truncated(std::string_view sv) noexcept {
        FixedString s{};
        size_t n = sv.size() <= Capacity ? sv.size() : Capacity;
        // Never split a multi-byte UTF-8 sequence when truncating at Capacity.
        if (n < sv.size()) {
            while (n > 0u && (static_cast<uint8_t>(sv[n]) & 0xC0u) == 0x80u) {
                --n;
            }
        }
        if (n > 0u) {
            std::memcpy(s.data.data(), sv.data(), n);
        }
        s.len = n;
        return s;
    }

    bool operator==(const FixedString& rhs) const noexcept {
        return view() == rhs.view();
    }
};

/// Zero-allocation fixed-capacity byte buffer.
template <size_t Capacity>
struct FixedBytes {
    std::array<uint8_t, Capacity> data{};
    size_t len = 0;

    constexpr FixedBytes() noexcept = default;

    [[nodiscard]] constexpr std::span<const uint8_t> span() const noexcept {
        return std::span<const uint8_t>(data.data(), len);
    }

    [[nodiscard]] constexpr bool empty() const noexcept { return len == 0; }
    [[nodiscard]] constexpr size_t size() const noexcept { return len; }
    static constexpr size_t capacity() noexcept { return Capacity; }

    bool assign(std::span<const uint8_t> src) noexcept {
        if (src.size() > Capacity) {
            return false;
        }
        if (!src.empty()) {
            std::memcpy(data.data(), src.data(), src.size());
        }
        len = src.size();
        return true;
    }

    bool operator==(const FixedBytes& rhs) const noexcept {
        if (len != rhs.len) {
            return false;
        }
        return len == 0 || std::memcmp(data.data(), rhs.data.data(), len) == 0;
    }
};

/// Zero-allocation fixed-capacity vector.
template <typename T, size_t Capacity>
struct FixedVec {
    std::array<T, Capacity> items{};
    size_t len = 0;

    [[nodiscard]] constexpr bool empty() const noexcept { return len == 0; }
    [[nodiscard]] constexpr size_t size() const noexcept { return len; }
    static constexpr size_t capacity() noexcept { return Capacity; }

    bool push_back(const T& item) noexcept {
        if (len >= Capacity) {
            return false;
        }
        items[len++] = item;
        return true;
    }

    [[nodiscard]] T& operator[](size_t idx) noexcept { return items[idx]; }
    [[nodiscard]] const T& operator[](size_t idx) const noexcept { return items[idx]; }

    [[nodiscard]] T* begin() noexcept { return items.data(); }
    [[nodiscard]] T* end() noexcept { return items.data() + len; }
    [[nodiscard]] const T* begin() const noexcept { return items.data(); }
    [[nodiscard]] const T* end() const noexcept { return items.data() + len; }
};

enum class CborError : uint8_t {
    Ok = 0,
    BufferTooSmall,
    UnexpectedEof,
    PayloadTooLarge,
    MaxDepthExceeded,
    DuplicateKey,
    InvalidType,
    InvalidLength,
    InvalidUtf8,
    MissingRequiredField,
    OutOfRange,
    IndefiniteLengthUnsupported,
    TrailingBytes,
    TooManyUnknownKeys,
};

enum class MsgType : uint32_t {
    // Session & Control (0..15)
    Hello           = 0,
    HelloAck        = 1,
    Ping            = 2,
    Pong            = 3,
    CreditGrant     = 4,
    Superseded      = 5,
    Telemetry       = 6,
    Error           = 7,
    AuthChallenge   = 8,
    AuthResponse    = 9,
    // Input (16..31)
    InputEvent      = 16,
    ReleaseAll      = 17,
    // Transactional Scene Graph (32..47)
    SceneBegin      = 32,
    SceneChunk      = 33,
    SceneCommit     = 34,
    SceneApplied    = 35,
    ResyncRequired  = 36,
    WidgetPatch     = 37,
    LayerPush       = 38,
    LayerPop        = 39,
    OverlayShow     = 40,
    OverlayDismiss  = 41,
    Toast           = 42,
    OverlaySelect   = 43,
    // Assets (48..63)
    AssetPutStart   = 48,
    AssetPutChunk   = 49,
    AssetPutCommit  = 50,
    AssetAck        = 51,
    // Admin (64..79)
    SetConfig       = 64,
    OtaBegin        = 65,
    OtaChunk        = 66,
    OtaCommit       = 67,
    Reboot          = 68,
    EnterBootloader = 69,
    ProvisionNet    = 70,
    ProvisionNetAck = 71,
};

enum class MeasurementSource : uint8_t {
    None         = 0,
    AdcDivider   = 1,
    FuelGaugeI2c = 2,
};

enum class ActiveTransportCode : uint8_t {
    None = 0,
    Usb  = 1,
    Wifi = 2,
};

enum class DisplayStateCode : uint8_t {
    On           = 0,
    DimCue       = 1,
    Blanked      = 2,
    PanelStopped = 3,
};

enum class ProtoErrorCode : uint32_t {
    BadFrame     = 1,
    Unsupported  = 2,
    Unauth       = 3,
    Busy         = 4,
    InvalidState = 5,
    Oom          = 6,
    StaleRev     = 7,
};

enum class InputKind : uint8_t {
    Press        = 0,
    Release      = 1,
    LongPress    = 2,
    Swipe        = 3,
    SliderMove   = 4,
    SliderEnd    = 5,
    TabSelect    = 6,
    TargetSelect = 7,
    ShortClick   = 8,
};

enum class ReleaseAllReason : uint8_t {
    User        = 0,
    SessionDrop = 1,
    SceneSwap   = 2,
    Sleep       = 3,
};

enum class AssetFormat : uint8_t {
    Rgb565      = 0,
    Rgb565A8    = 1,
    Rgb565Lz4   = 2,
    Rgb565A8Lz4 = 3,
};

enum class AssetTarget : uint8_t {
    Psram = 0,
    Flash = 1,
};

// --- Envelope & Wire Messages (1:1 with protocol/schema.cddl) ---

struct EnvelopeHeader {
    uint64_t seq = 0;
    std::optional<uint64_t> ack;
    uint32_t msg_type = 0;  // raw u32 matching Rust openplaten-protocol; unknown values stay forward-compatible

    [[nodiscard]] MsgType typed() const noexcept { return static_cast<MsgType>(msg_type); }
};

struct EnvelopeView {
    EnvelopeHeader header{};
    std::span<const uint8_t> payload_cbor{};
};

struct Hello {
    uint32_t protocol_version = kProtocolVersion;
    FixedString<kMaxDeviceIdLen> device_id{};
    uint64_t boot_id = 0;
    FixedString<kMaxFwVersionLen> fw_version{};
    uint64_t capabilities = 0;
    uint16_t screen_w = 0;
    uint16_t screen_h = 0;
    uint64_t scene_revision = 0;
    std::optional<std::array<uint8_t, 32>> scene_hash;
    std::optional<std::array<uint8_t, 32>> auth_nonce;  // Required non-zero 32B device challenge
    std::optional<std::array<uint8_t, 32>> auth_mac;    // Deprecated / reserved
};

struct AuthChallenge {
    uint32_t protocol_version = kProtocolVersion;
    FixedString<kMaxDeviceIdLen> hub_id{};
    uint64_t session_id = 0;
    uint64_t negotiated_caps = 0;
    std::array<uint8_t, 32> hub_nonce{};  // Required non-zero 32B Hub challenge
    std::array<uint8_t, 32> hub_mac{};
};

struct AuthResponse {
    uint64_t session_id = 0;
    std::array<uint8_t, 32> device_mac{};
};

struct HelloAck {
    uint32_t protocol_version = kProtocolVersion;
    uint64_t session_id = 0;
    uint64_t negotiated_caps = 0;
    bool authenticated = false;
    uint32_t initial_control_credits = 0;
    uint32_t initial_bulk_credits = 0;
    uint64_t utc_epoch_secs = 0;
    std::optional<FixedString<kMaxPosixTzLen>> posix_tz;
    std::optional<std::array<uint8_t, 32>> auth_mac;
    std::optional<FixedString<kMaxLabelLen>> reject_reason;
};

struct PingPong {
    uint64_t ts_ms = 0;
};

struct CreditGrant {
    uint8_t lane = 0;  // 0 = control, 1 = bulk
    uint32_t credits = 0;
};

struct Superseded {
    uint64_t new_session_id = 0;
    std::optional<FixedString<kMaxLabelLen>> reason;
};

struct PowerTelemetry {
    std::optional<bool> battery_present;
    std::optional<bool> external_power;
    std::optional<bool> charging;
    bool usb_bus_active = false;
    std::optional<uint16_t> voltage_mv;
    std::optional<int32_t> current_ma;
    std::optional<uint8_t> state_of_charge;  // 0..=100
    MeasurementSource measurement_source = MeasurementSource::None;
    uint32_t sample_age_ms = 0;
};

struct Telemetry {
    PowerTelemetry power{};
    std::optional<int32_t> wifi_rssi_dbm;
    uint32_t free_internal_sram_bytes = 0;
    uint32_t largest_dma_block_bytes = 0;
    uint32_t free_psram_bytes = 0;
    ActiveTransportCode active_transport = ActiveTransportCode::None;
    DisplayStateCode display_state = DisplayStateCode::On;
    uint32_t rgb_underrun_count = 0;
    uint64_t uptime_ms = 0;
};

struct ProtoError {
    uint32_t code = 0;
    std::optional<uint64_t> ref_seq;
    std::optional<FixedString<kMaxLabelLen>> message;
};

struct InputEvent {
    uint64_t event_id = 0;
    uint64_t scene_revision = 0;
    FixedString<kMaxWidgetIdLen> widget_id{};
    InputKind kind = InputKind::Press;
    std::optional<int32_t> value;
};

struct ReleaseAll {
    ReleaseAllReason reason = ReleaseAllReason::User;
};

struct SceneBegin {
    uint64_t rev = 0;
    uint32_t total_len = 0;
    std::array<uint8_t, 32> sha256{};
};

struct SceneChunk {
    uint64_t rev = 0;
    uint32_t offset = 0;
    FixedBytes<kMaxSceneChunk> data{};

    void reset() noexcept {
        rev      = 0;
        offset   = 0;
        data.len = 0;
    }
};

struct SceneCommit {
    uint64_t rev = 0;
};

struct SceneApplied {
    uint64_t rev = 0;
    bool ok = false;
    std::optional<FixedString<kMaxLabelLen>> err;
};

struct ResyncRequired {
    uint64_t cur_rev = 0;
};

struct WidgetDelta {
    FixedString<kMaxWidgetIdLen> widget_id{};
    std::optional<FixedString<kMaxLabelLen>> label;
    std::optional<FixedString<kMaxLabelLen>> sublabel;
    std::optional<uint32_t> bg_rgb;
    std::optional<uint32_t> fg_rgb;
    std::optional<int32_t> value;
    std::optional<int32_t> sparkline_push;
    std::optional<std::array<uint8_t, 16>> img_hash16;
    std::optional<bool> active;
    std::optional<bool> visible;
    std::optional<bool> enabled;

    void reset() noexcept {
        widget_id.len = 0;
        label.reset();
        sublabel.reset();
        bg_rgb.reset();
        fg_rgb.reset();
        value.reset();
        sparkline_push.reset();
        img_hash16.reset();
        active.reset();
        visible.reset();
        enabled.reset();
    }
};

/// Batched widget state update (`msg_type = 37`).
/// WARNING: sizeof(WidgetPatch) is ~12-14 KiB due to 32 inline WidgetDelta entries.
/// NEVER stack-allocate WidgetPatch on FreeRTOS tasks! Store in static/BSS or arena memory.
struct WidgetPatch {
    uint64_t base_rev = 0;
    uint64_t patch_seq = 0;
    FixedVec<WidgetDelta, kMaxPatchesPerFrame> deltas{};
    std::optional<FixedString<kMaxWidgetIdLen>> active_tab_id;  // Optional key 3 (SwitchTab)

    void reset() noexcept {
        base_rev   = 0;
        patch_seq  = 0;
        deltas.len = 0;
        active_tab_id.reset();
    }
};

/// Single selectable row inside an OverlayShow picker modal.
struct OverlayItem {
    FixedString<kMaxOverlayIdLen> id{};
    FixedString<kMaxOverlayTitleLen> label{};
    std::optional<FixedString<kMaxOverlaySubtitleLen>> sublabel;
    std::optional<FixedString<kMaxOverlayBadgeLen>> badge;
    std::optional<uint32_t> accent_rgb;
    bool disabled = false;

    void reset() noexcept {
        id.len    = 0;
        label.len = 0;
        sublabel.reset();
        badge.reset();
        accent_rgb.reset();
        disabled = false;
    }
};

/// Show a transient selectable picker modal overlay on the device (`msg_type = 40`).
/// WARNING: sizeof(OverlayShow) is ~3.5 KiB due to 12 inline OverlayItem entries.
/// NEVER stack-allocate OverlayShow on FreeRTOS tasks! Store in static/BSS or PSRAM.
struct OverlayShow {
    FixedString<kMaxOverlayIdLen> overlay_id{};
    FixedString<kMaxOverlayTitleLen> title{};
    std::optional<FixedString<kMaxOverlaySubtitleLen>> subtitle;
    std::array<OverlayItem, kMaxOverlayItems> items{};
    size_t item_count = 0;
    std::optional<uint32_t> timeout_ms;

    void reset() noexcept {
        overlay_id.len = 0;
        title.len      = 0;
        subtitle.reset();
        for (size_t i = 0; i < items.size(); ++i) {
            items[i].reset();
        }
        item_count = 0;
        timeout_ms.reset();
    }
};

/// Dismiss the active overlay modal on the device (`msg_type = 41`).
struct OverlayDismiss {
    std::optional<FixedString<kMaxOverlayIdLen>> overlay_id;
};

/// Device-to-Hub selection callback emitted when a user taps a row in OverlayShow (`msg_type = 43`).
struct OverlaySelect {
    FixedString<kMaxOverlayIdLen> overlay_id{};
    FixedString<kMaxOverlayIdLen> item_id{};
    uint16_t index = 0;
};

struct Toast {
    FixedString<kMaxLabelLen> message{};
    uint32_t duration_ms = 0;
};

struct AssetPutStart {
    std::array<uint8_t, 16> hash16{};
    AssetFormat fmt = AssetFormat::Rgb565;
    uint16_t width = 0;
    uint16_t height = 0;
    uint32_t total_len = 0;
    AssetTarget target = AssetTarget::Psram;
    std::array<uint8_t, 32> sha256_full{};
};

struct AssetPutChunk {
    std::array<uint8_t, 16> hash16{};
    uint32_t offset = 0;
    FixedBytes<kMaxAssetChunk> data{};

    void reset() noexcept {
        hash16.fill(0u);
        offset   = 0;
        data.len = 0;
    }
};

struct AssetPutCommit {
    std::array<uint8_t, 16> hash16{};
};

struct AssetAck {
    std::array<uint8_t, 16> hash16{};
    uint32_t next_offset = 0;
    bool ok = false;
    std::optional<FixedString<kMaxLabelLen>> err;
};

struct EnterBootloader {
    uint32_t confirm_magic = kBootloaderMagic;
};

struct Reboot {
    uint32_t delay_ms = 0;
};

/// USB-only authenticated Wi-Fi + Hub `wss://` provisioning request (`msg_type = 70`).
/// WARNING: sizeof(ProvisionNet) is ~2.4 KiB due to the 2 KiB pinned PEM certificate buffer.
/// NEVER stack-allocate ProvisionNet on FreeRTOS tasks! Store in PSRAM via `alloc_psram_object`.
struct ProvisionNet {
    std::optional<FixedString<32>> wifi_ssid;
    std::optional<FixedString<64>> wifi_pass;
    std::optional<FixedString<192>> hub_wss_url;
    std::optional<FixedString<2048>> hub_cert_pem;
    std::optional<std::array<uint8_t, 32>> hub_cert_sha256;
    bool has_psk = false;
    std::array<uint8_t, 64> psk{};
    size_t psk_len = 0;

    ProvisionNet() noexcept = default;
    ~ProvisionNet() noexcept;

    ProvisionNet(const ProvisionNet&)            = delete;
    ProvisionNet& operator=(const ProvisionNet&) = delete;
    ProvisionNet(ProvisionNet&&)                 = delete;
    ProvisionNet& operator=(ProvisionNet&&)      = delete;

    /// Securely zeroizes `wifi_pass` and `psk` via `openplaten::secure_zero` and clears all fields.
    void reset() noexcept;

    [[nodiscard]] std::span<const uint8_t> psk_span() const noexcept {
        return std::span<const uint8_t>(psk.data(), psk_len);
    }
};

/// Device -> Hub provisioning confirmation (`msg_type = 71`, credit-exempt).
struct ProvisionNetAck {
    bool ok = false;
    bool wifi_configured = false;
    bool wss_configured = false;
    std::optional<FixedString<kMaxLabelLen>> err;
    std::optional<FixedString<45>> wifi_ip;
};

// --- Low-Level Bounded RFC 8949 Canonical CBOR Writer & Reader ---

class CborWriter {
public:
    explicit CborWriter(std::span<uint8_t> buf, size_t max_size = kMaxCborPayload) noexcept
        : buf_(buf.size() > max_size ? buf.subspan(0, max_size) : buf) {}

    [[nodiscard]] CborError error() const noexcept { return err_; }
    [[nodiscard]] bool ok() const noexcept { return err_ == CborError::Ok; }
    [[nodiscard]] size_t size() const noexcept { return pos_; }
    [[nodiscard]] std::span<const uint8_t> written() const noexcept {
        return std::span<const uint8_t>(buf_.data(), pos_);
    }

    CborError write_uint(uint64_t value) noexcept;
    CborError write_int(int64_t value) noexcept;
    CborError write_bool(bool value) noexcept;
    CborError write_bytes(std::span<const uint8_t> bytes) noexcept;
    CborError write_text(std::string_view text) noexcept;
    CborError write_array_header(size_t count) noexcept;
    CborError write_map_header(size_t count) noexcept;
    CborError write_raw(std::span<const uint8_t> raw) noexcept;

private:
    CborError write_type_and_arg(uint8_t major, uint64_t arg) noexcept;
    CborError write_byte(uint8_t b) noexcept;

    std::span<uint8_t> buf_;
    size_t pos_     = 0;
    CborError err_  = CborError::Ok;
};

class CborReader {
public:
    explicit CborReader(std::span<const uint8_t> buf, size_t max_size = kMaxCborPayload) noexcept
        : buf_(buf) {
        if (buf.size() > max_size) {
            err_ = CborError::PayloadTooLarge;
        }
    }

    [[nodiscard]] CborError error() const noexcept { return err_; }
    [[nodiscard]] bool ok() const noexcept { return err_ == CborError::Ok; }
    [[nodiscard]] size_t position() const noexcept { return pos_; }
    [[nodiscard]] size_t remaining() const noexcept { return buf_.size() - pos_; }
    [[nodiscard]] bool eof() const noexcept { return pos_ == buf_.size(); }

    CborError read_uint(uint64_t& out) noexcept;
    CborError read_int(int64_t& out) noexcept;
    CborError read_bool(bool& out) noexcept;
    CborError read_bytes(std::span<const uint8_t>& out) noexcept;
    CborError read_text(std::string_view& out) noexcept;
    CborError read_array_header(size_t& out_count) noexcept;
    CborError read_map_header(size_t& out_count) noexcept;

    /// Read a map key as a signed/unsigned CBOR integer (full 64-bit RFC 8949 major 0/1 range).
    CborError read_map_key_int(bool& out_is_neg, uint64_t& out_arg) noexcept;

    /// Iteratively skip any definite CBOR value while enforcing max nesting depth,
    /// strict UTF-8, canonical simple values, and duplicate integer-key rejection
    /// inside skipped maps (bounded fixed stack, zero recursion).
    CborError skip_value(uint8_t current_depth) noexcept;

    /// Capture raw slice of the next CBOR value while validating it via `skip_value`.
    CborError capture_value(uint8_t current_depth, std::span<const uint8_t>& out_raw) noexcept;

private:
    CborError peek_byte(uint8_t& out) noexcept;
    CborError read_byte(uint8_t& out) noexcept;
    CborError read_head(uint8_t& out_major, uint64_t& out_arg) noexcept;

    std::span<const uint8_t> buf_;
    size_t pos_    = 0;
    CborError err_ = CborError::Ok;
};

// --- Schema Encode / Decode API ---

CborError decode_envelope(std::span<const uint8_t> cbor, EnvelopeView& out) noexcept;

// Payload encoders (write directly into CborWriter)
CborError encode_payload(CborWriter& w, const Hello& v) noexcept;
CborError encode_payload(CborWriter& w, const AuthChallenge& v) noexcept;
CborError encode_payload(CborWriter& w, const AuthResponse& v) noexcept;
CborError encode_payload(CborWriter& w, const HelloAck& v) noexcept;
CborError encode_payload(CborWriter& w, const PingPong& v) noexcept;
CborError encode_payload(CborWriter& w, const CreditGrant& v) noexcept;
CborError encode_payload(CborWriter& w, const Superseded& v) noexcept;
CborError encode_payload(CborWriter& w, const PowerTelemetry& v) noexcept;
CborError encode_payload(CborWriter& w, const Telemetry& v) noexcept;
CborError encode_payload(CborWriter& w, const ProtoError& v) noexcept;
CborError encode_payload(CborWriter& w, const InputEvent& v) noexcept;
CborError encode_payload(CborWriter& w, const ReleaseAll& v) noexcept;
CborError encode_payload(CborWriter& w, const SceneBegin& v) noexcept;
CborError encode_payload(CborWriter& w, const SceneChunk& v) noexcept;
CborError encode_payload(CborWriter& w, const SceneCommit& v) noexcept;
CborError encode_payload(CborWriter& w, const SceneApplied& v) noexcept;
CborError encode_payload(CborWriter& w, const ResyncRequired& v) noexcept;
CborError encode_payload(CborWriter& w, const WidgetDelta& v) noexcept;
CborError encode_payload(CborWriter& w, const WidgetPatch& v) noexcept;
CborError encode_payload(CborWriter& w, const OverlayItem& v) noexcept;
CborError encode_payload(CborWriter& w, const OverlayShow& v) noexcept;
CborError encode_payload(CborWriter& w, const OverlayDismiss& v) noexcept;
CborError encode_payload(CborWriter& w, const OverlaySelect& v) noexcept;
CborError encode_payload(CborWriter& w, const Toast& v) noexcept;
CborError encode_payload(CborWriter& w, const AssetPutStart& v) noexcept;
CborError encode_payload(CborWriter& w, const AssetPutChunk& v) noexcept;
CborError encode_payload(CborWriter& w, const AssetPutCommit& v) noexcept;
CborError encode_payload(CborWriter& w, const AssetAck& v) noexcept;
CborError encode_payload(CborWriter& w, const EnterBootloader& v) noexcept;
CborError encode_payload(CborWriter& w, const Reboot& v) noexcept;
CborError encode_payload(CborWriter& w, const ProvisionNet& v) noexcept;
CborError encode_payload(CborWriter& w, const ProvisionNetAck& v) noexcept;

// Payload decoders (initial_depth = 1 when decoding payload extracted from an EnvelopeView)
CborError decode_payload(std::span<const uint8_t> cbor, Hello& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, AuthChallenge& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, AuthResponse& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, HelloAck& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, PingPong& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, CreditGrant& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, Superseded& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, PowerTelemetry& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, Telemetry& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, ProtoError& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, InputEvent& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, ReleaseAll& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, SceneBegin& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, SceneChunk& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, SceneCommit& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, SceneApplied& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, ResyncRequired& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, WidgetDelta& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, WidgetPatch& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, OverlayItem& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, OverlayShow& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, OverlayDismiss& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, OverlaySelect& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, Toast& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, AssetPutStart& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, AssetPutChunk& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, AssetPutCommit& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, AssetAck& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, EnterBootloader& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, Reboot& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, ProvisionNet& out, uint8_t initial_depth = 1) noexcept;
CborError decode_payload(std::span<const uint8_t> cbor, ProvisionNetAck& out, uint8_t initial_depth = 1) noexcept;

/// Encode a full Envelope + typed payload into `out_buf` in a single pass.
template <typename PayloadT>
CborError encode_envelope(const EnvelopeHeader& hdr,
                          const PayloadT& payload,
                          std::span<uint8_t> out_buf,
                          size_t& out_len) noexcept {
    out_len = 0;
    CborWriter w(out_buf);
    const size_t field_count = hdr.ack.has_value() ? 4u : 3u;
    if (auto e = w.write_map_header(field_count); e != CborError::Ok) return e;
    if (auto e = w.write_uint(0); e != CborError::Ok) return e;
    if (auto e = w.write_uint(hdr.seq); e != CborError::Ok) return e;
    if (hdr.ack.has_value()) {
        if (auto e = w.write_uint(1); e != CborError::Ok) return e;
        if (auto e = w.write_uint(*hdr.ack); e != CborError::Ok) return e;
    }
    if (auto e = w.write_uint(2); e != CborError::Ok) return e;
    if (auto e = w.write_uint(hdr.msg_type); e != CborError::Ok) return e;
    if (auto e = w.write_uint(3); e != CborError::Ok) return e;
    if (auto e = encode_payload(w, payload); e != CborError::Ok) return e;
    out_len = w.size();
    return CborError::Ok;
}

}  // namespace openplaten
