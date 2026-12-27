#include <array>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <optional>
#include <span>
#include <string_view>

#include "openplaten/asset_cache.hpp"
#include "openplaten/auth.hpp"
#include "openplaten/cbor_codec.hpp"
#include "openplaten/improv.hpp"
#include "openplaten/scene_store.hpp"
#include "openplaten/state_machines.hpp"
#include "openplaten/ws_reassembler.hpp"

namespace {

int g_failures = 0;
int g_checks   = 0;

void check_impl(bool cond, const char* expr, const char* file, int line) noexcept {
    ++g_checks;
    if (!cond) {
        ++g_failures;
        std::printf("[FAIL] %s:%d: %s\n", file, line, expr);
    }
}

#define CHECK(expr) check_impl(static_cast<bool>(expr), #expr, __FILE__, __LINE__)

// ============================================================================
// 1. Improv Wi-Fi Serial v1 Parser / Encoder / Checksum / Fuzz-Bounds Tests
// ============================================================================
void test_improv_serial() noexcept {
    std::array<uint8_t, openplaten::kImprovMaxPacketBytes> buf{};
    size_t len = 0;
    openplaten::ImprovPacket pkt{};

    // 1A. CurrentState golden wire bytes: "IMPROV" + ver(1) + type(1) + len(1) + state + cksum
    {
        CHECK(openplaten::encode_improv_current_state(openplaten::ImprovState::Ready, buf, len) ==
              openplaten::ImprovStatus::Ok);
        CHECK(len == 11u);
        CHECK(std::memcmp(buf.data(), "IMPROV", 6u) == 0);
        CHECK(buf[6] == 0x01u && buf[7] == 0x01u && buf[8] == 0x01u && buf[9] == 0x02u);
        CHECK(buf[10] == openplaten::improv_checksum(std::span<const uint8_t>(buf.data(), 10u)));

        CHECK(openplaten::parse_improv_packet(std::span<const uint8_t>(buf.data(), len), pkt) ==
              openplaten::ImprovStatus::Ok);
        CHECK(pkt.type == openplaten::ImprovPacketType::CurrentState &&
              pkt.state == openplaten::ImprovState::Ready);

        for (auto st : {openplaten::ImprovState::Provisioning, openplaten::ImprovState::Provisioned}) {
            CHECK(openplaten::encode_improv_current_state(st, buf, len) == openplaten::ImprovStatus::Ok);
            CHECK(openplaten::parse_improv_packet({buf.data(), len}, pkt) == openplaten::ImprovStatus::Ok);
            CHECK(pkt.type == openplaten::ImprovPacketType::CurrentState && pkt.state == st);
        }
    }

    // 1B. ErrorState round-trip
    {
        for (auto err : {openplaten::ImprovError::NoError,
                         openplaten::ImprovError::InvalidRpcPacket,
                         openplaten::ImprovError::UnknownRpcCommand,
                         openplaten::ImprovError::UnableToConnect,
                         openplaten::ImprovError::NotAuthorized,
                         openplaten::ImprovError::UnknownError}) {
            CHECK(openplaten::encode_improv_error_state(err, buf, len) == openplaten::ImprovStatus::Ok);
            CHECK(len == 11u);
            CHECK(openplaten::parse_improv_packet({buf.data(), len}, pkt) == openplaten::ImprovStatus::Ok);
            CHECK(pkt.type == openplaten::ImprovPacketType::ErrorState && pkt.error == err);
        }
    }

    // 1C. RpcCommand: SendWifiSettings (normal, open network, max 32B SSID + 64B pass)
    {
        CHECK(openplaten::encode_improv_rpc_send_wifi("HomeWiFi", "s3cr3t-pass!", buf, len) ==
              openplaten::ImprovStatus::Ok);
        CHECK(len == 9u + (2u + 1u + 8u + 1u + 12u) + 1u);
        CHECK(openplaten::parse_improv_packet({buf.data(), len}, pkt) == openplaten::ImprovStatus::Ok);
        CHECK(pkt.type == openplaten::ImprovPacketType::RpcCommand);
        CHECK(pkt.command == openplaten::ImprovRpcCommand::SendWifiSettings);
        CHECK(pkt.wifi.ssid.view() == "HomeWiFi");
        CHECK(pkt.wifi.password.view() == "s3cr3t-pass!");

        // Open network (empty password)
        CHECK(openplaten::encode_improv_rpc_send_wifi("GuestNet", "", buf, len) == openplaten::ImprovStatus::Ok);
        CHECK(openplaten::parse_improv_packet({buf.data(), len}, pkt) == openplaten::ImprovStatus::Ok);
        CHECK(pkt.wifi.ssid.view() == "GuestNet" && pkt.wifi.password.empty());

        // Exact max boundaries: 32B SSID + 64B password
        const std::string_view max_ssid = "12345678901234567890123456789012";
        const std::string_view max_pass =
            "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!@";
        CHECK(max_ssid.size() == 32u && max_pass.size() == 64u);
        CHECK(openplaten::encode_improv_rpc_send_wifi(max_ssid, max_pass, buf, len) ==
              openplaten::ImprovStatus::Ok);
        CHECK(len <= openplaten::kImprovMaxPacketBytes);
        CHECK(openplaten::parse_improv_packet({buf.data(), len}, pkt) == openplaten::ImprovStatus::Ok);
        CHECK(pkt.wifi.ssid.view() == max_ssid && pkt.wifi.password.view() == max_pass);

        // Over-limit SSID (33B) and password (65B) and empty SSID rejected
        const std::string_view bad_ssid_33 = "123456789012345678901234567890123";
        const std::string_view bad_pass_65 =
            "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!@#";
        CHECK(openplaten::encode_improv_rpc_send_wifi("", "pass", buf, len) ==
              openplaten::ImprovStatus::InvalidPayload);
        CHECK(openplaten::encode_improv_rpc_send_wifi(bad_ssid_33, "pass", buf, len) ==
              openplaten::ImprovStatus::InvalidPayload);
        CHECK(openplaten::encode_improv_rpc_send_wifi("ok", bad_pass_65, buf, len) ==
              openplaten::ImprovStatus::InvalidPayload);

        // Embedded NUL byte rejected
        const char nul_ssid[] = {'a', '\0', 'b'};
        CHECK(openplaten::encode_improv_rpc_send_wifi(std::string_view(nul_ssid, 3u), "pass", buf, len) ==
              openplaten::ImprovStatus::InvalidPayload);
    }

    // 1D. RpcCommand: RequestCurrentState (0x02) & RequestDeviceInfo (0x03)
    {
        CHECK(openplaten::encode_improv_rpc_command(openplaten::ImprovRpcCommand::RequestCurrentState, buf, len) ==
              openplaten::ImprovStatus::Ok);
        CHECK(len == 12u);
        CHECK(openplaten::parse_improv_packet({buf.data(), len}, pkt) == openplaten::ImprovStatus::Ok);
        CHECK(pkt.type == openplaten::ImprovPacketType::RpcCommand &&
              pkt.command == openplaten::ImprovRpcCommand::RequestCurrentState);

        CHECK(openplaten::encode_improv_rpc_command(openplaten::ImprovRpcCommand::RequestDeviceInfo, buf, len) ==
              openplaten::ImprovStatus::Ok);
        CHECK(openplaten::parse_improv_packet({buf.data(), len}, pkt) == openplaten::ImprovStatus::Ok);
        CHECK(pkt.type == openplaten::ImprovPacketType::RpcCommand &&
              pkt.command == openplaten::ImprovRpcCommand::RequestDeviceInfo);
    }

    // 1E. RpcResult (0x04): DeviceInfo (4 strings) and SendWifiSettings (0 and 1 string)
    {
        const std::array<std::string_view, 4> info = {
            "OpenPlaten", "0.2.0", "ESP32-S3", "openplaten-aabbccddeeff",
        };
        CHECK(openplaten::encode_improv_rpc_result(openplaten::ImprovRpcCommand::RequestDeviceInfo, info, buf, len) ==
              openplaten::ImprovStatus::Ok);
        CHECK(openplaten::parse_improv_packet({buf.data(), len}, pkt) == openplaten::ImprovStatus::Ok);
        CHECK(pkt.type == openplaten::ImprovPacketType::RpcResult);
        CHECK(pkt.command == openplaten::ImprovRpcCommand::RequestDeviceInfo);
        CHECK(pkt.result_strings.size() == 4u);
        CHECK(pkt.result_strings[0].view() == "OpenPlaten");
        CHECK(pkt.result_strings[1].view() == "0.2.0");
        CHECK(pkt.result_strings[2].view() == "ESP32-S3");
        CHECK(pkt.result_strings[3].view() == "openplaten-aabbccddeeff");

        // Empty RpcResult (e.g. Wi-Fi provisioned with no redirect URL)
        CHECK(openplaten::encode_improv_rpc_result(openplaten::ImprovRpcCommand::SendWifiSettings, {}, buf, len) ==
              openplaten::ImprovStatus::Ok);
        CHECK(openplaten::parse_improv_packet({buf.data(), len}, pkt) == openplaten::ImprovStatus::Ok);
        CHECK(pkt.type == openplaten::ImprovPacketType::RpcResult &&
              pkt.command == openplaten::ImprovRpcCommand::SendWifiSettings &&
              pkt.result_strings.empty());
    }

    // 1F. Negative / boundary checks on parse_improv_packet
    {
        CHECK(openplaten::encode_improv_rpc_send_wifi("Net", "Pass", buf, len) == openplaten::ImprovStatus::Ok);

        // Single bit-flip in checksum -> ChecksumMismatch
        auto bad_ck = buf;
        bad_ck[len - 1u] ^= 0x01u;
        CHECK(openplaten::parse_improv_packet({bad_ck.data(), len}, pkt) ==
              openplaten::ImprovStatus::ChecksumMismatch);

        // Bad magic -> InvalidMagic
        auto bad_magic = buf;
        bad_magic[0] = 'X';
        CHECK(openplaten::parse_improv_packet({bad_magic.data(), len}, pkt) ==
              openplaten::ImprovStatus::InvalidMagic);

        // Bad version -> UnsupportedVersion
        auto bad_ver = buf;
        bad_ver[6] = 0x02u;
        bad_ver[len - 1u] = openplaten::improv_checksum({bad_ver.data(), len - 1u});
        CHECK(openplaten::parse_improv_packet({bad_ver.data(), len}, pkt) ==
              openplaten::ImprovStatus::UnsupportedVersion);

        // Bad type -> InvalidType
        auto bad_type = buf;
        bad_type[7] = 0x05u;
        bad_type[len - 1u] = openplaten::improv_checksum({bad_type.data(), len - 1u});
        CHECK(openplaten::parse_improv_packet({bad_type.data(), len}, pkt) ==
              openplaten::ImprovStatus::InvalidType);

        // Length > 246 -> LengthTooLarge
        std::array<uint8_t, 260> oversize{};
        std::memcpy(oversize.data(), "IMPROV", 6u);
        oversize[6] = 0x01u;
        oversize[7] = 0x03u;
        oversize[8] = 247u;
        CHECK(openplaten::parse_improv_packet({oversize.data(), 256u}, pkt) ==
              openplaten::ImprovStatus::LengthTooLarge);
        CHECK(openplaten::parse_improv_packet(oversize, pkt) == openplaten::ImprovStatus::LengthTooLarge);

        // Truncated & trailing bytes
        CHECK(openplaten::parse_improv_packet({buf.data(), len - 1u}, pkt) ==
              openplaten::ImprovStatus::Truncated);
        auto trail = buf;
        trail[len] = 0x0Au;
        CHECK(openplaten::parse_improv_packet({trail.data(), len + 1u}, pkt) ==
              openplaten::ImprovStatus::TrailingBytes);

        // Hand-crafted SendWifiSettings with ssid_len = 33 (exceeds 32B limit)
        std::array<uint8_t, 64> raw{};
        std::memcpy(raw.data(), "IMPROV", 6u);
        raw[6] = 0x01u;
        raw[7] = 0x03u;
        raw[8] = 37u;   // payload len = 2 + 1 + 33 + 1
        raw[9] = 0x01u; // SendWifiSettings
        raw[10] = 35u;  // cmd_data_len
        raw[11] = 33u;  // ssid_len = 33 (INVALID!)
        std::memset(raw.data() + 12u, 'A', 33u);
        raw[45] = 0u;   // pass_len = 0
        raw[46] = openplaten::improv_checksum({raw.data(), 46u});
        CHECK(openplaten::parse_improv_packet({raw.data(), 47u}, pkt) ==
              openplaten::ImprovStatus::InvalidPayload);

        // BufferTooSmall on encode
        std::array<uint8_t, 8> tiny{};
        CHECK(openplaten::encode_improv_current_state(openplaten::ImprovState::Ready, tiny, len) ==
              openplaten::ImprovStatus::BufferTooSmall);
    }

    // 1G. Streaming decoder: noise + overlapping "IIMPROV" prefix + corrupt frame + recovery
    {
        openplaten::ImprovStreamDecoder dec{};
        std::array<uint8_t, 128> pkt1{};
        std::array<uint8_t, 128> pkt2{};
        size_t len1 = 0, len2 = 0;
        CHECK(openplaten::encode_improv_rpc_command(openplaten::ImprovRpcCommand::RequestDeviceInfo, pkt1, len1) ==
              openplaten::ImprovStatus::Ok);
        CHECK(openplaten::encode_improv_rpc_send_wifi("LabAP", "MyPass123", pkt2, len2) ==
              openplaten::ImprovStatus::Ok);

        std::array<uint8_t, 256> stream{};
        size_t pos = 0;
        // Boot noise + overlapping 'I' before "IMPROV"
        const std::string_view noise = "ESP-ROM boot\r\nI";
        std::memcpy(stream.data() + pos, noise.data(), noise.size());
        pos += noise.size();
        // Valid packet 1
        std::memcpy(stream.data() + pos, pkt1.data(), len1);
        pos += len1;
        // Trailing newline + corrupted packet (bad checksum)
        stream[pos++] = '\n';
        std::memcpy(stream.data() + pos, pkt1.data(), len1);
        stream[pos + len1 - 1u] ^= 0xFFu;
        pos += len1;
        // Valid packet 2
        std::memcpy(stream.data() + pos, pkt2.data(), len2);
        pos += len2;

        size_t got = 0;
        openplaten::ImprovRpcCommand cmds[2]{};
        openplaten::FixedString<openplaten::kImprovMaxSsidLen> got_ssid{};
        openplaten::FixedString<openplaten::kImprovMaxPasswordLen> got_pass{};

        dec.feed(std::span<const uint8_t>(stream.data(), pos), [&](const openplaten::ImprovPacket& p) {
            if (got < 2u) {
                cmds[got] = p.command;
            }
            if (p.command == openplaten::ImprovRpcCommand::SendWifiSettings) {
                got_ssid = p.wifi.ssid;
                got_pass = p.wifi.password;
            }
            ++got;
        });

        CHECK(got == 2u);
        CHECK(cmds[0] == openplaten::ImprovRpcCommand::RequestDeviceInfo);
        CHECK(cmds[1] == openplaten::ImprovRpcCommand::SendWifiSettings);
        CHECK(got_ssid.view() == "LabAP" && got_pass.view() == "MyPass123");
        CHECK(dec.stats().packets_ok == 2u);
        CHECK(dec.stats().checksum_errors == 1u);
    }

    // 1H. Deterministic fuzz-bounds loop (2,048 pseudo-random mutated packets)
    {
        openplaten::ImprovStreamDecoder dec{};
        uint32_t rng = 0xC0FFEE42u;
        auto next_u8 = [&]() noexcept -> uint8_t {
            rng ^= rng << 13u;
            rng ^= rng >> 17u;
            rng ^= rng << 5u;
            return static_cast<uint8_t>(rng & 0xFFu);
        };

        std::array<uint8_t, 300> fuzz{};
        for (int iter = 0; iter < 2048; ++iter) {
            const size_t n = static_cast<size_t>(next_u8()) + (iter % 45u);
            for (size_t i = 0; i < n; ++i) {
                fuzz[i] = next_u8();
            }
            if ((iter & 3) == 0 && n >= 12u) {
                std::memcpy(fuzz.data(), "IMPROV", 6u);
                fuzz[6] = (iter & 4) ? 0x01u : next_u8();
                fuzz[7] = static_cast<uint8_t>((iter % 6) + 1);
                fuzz[8] = next_u8();
            }
            openplaten::ImprovPacket tmp{};
            (void)openplaten::parse_improv_packet(std::span<const uint8_t>(fuzz.data(), n), tmp);
            (void)dec.feed(std::span<const uint8_t>(fuzz.data(), n),
                           [](const openplaten::ImprovPacket&) noexcept {});
        }

        // After arbitrary fuzz noise, decoder MUST cleanly resync on a valid packet!
        dec.reset();
        CHECK(openplaten::encode_improv_current_state(openplaten::ImprovState::Provisioned, buf, len) ==
              openplaten::ImprovStatus::Ok);
        size_t recovered = 0;
        dec.feed({buf.data(), len}, [&](const openplaten::ImprovPacket& p) {
            if (p.type == openplaten::ImprovPacketType::CurrentState &&
                p.state == openplaten::ImprovState::Provisioned) {
                ++recovered;
            }
        });
        CHECK(recovered == 1u);
    }

    // 1I. SerialModeMux Improv Provisioning -> Discovery exit & Connected / unauthorized guards
    {
        openplaten::SerialModeMux mux{};
        CHECK(mux.mode() == openplaten::SerialMode::Discovery);
        // Unauthenticated provisioning when already provisioned (flag=false) MUST be rejected!
        CHECK(!mux.enter_provisioning(1000u, false));
        CHECK(mux.mode() == openplaten::SerialMode::Discovery);
        CHECK(mux.enter_provisioning(1000u, true));
        CHECK(mux.mode() == openplaten::SerialMode::Provisioning);
        mux.exit_provisioning();
        CHECK(mux.mode() == openplaten::SerialMode::Discovery);
        CHECK(mux.on_authenticated_session());
        CHECK(mux.mode() == openplaten::SerialMode::Connected);
        // exit_provisioning() MUST NOT disturb Connected mode
        mux.exit_provisioning();
        CHECK(mux.mode() == openplaten::SerialMode::Connected);
    }
}

// ============================================================================
// 2. RefCountedAssetCache Pin/Unpin Across Scene Rebuilds & WidgetPatch Swaps
// ============================================================================

/// Portable mirror of `LvglSceneUi`'s widget asset-binding lifecycle so host tests
/// exercise the exact pin/unpin invariants on every SceneCommit, WidgetPatch, and teardown.
class SimulatedSceneAssetBinder {
public:
    explicit SimulatedSceneAssetBinder(openplaten::RefCountedAssetCache& cache) noexcept
        : cache_(cache) {}

    ~SimulatedSceneAssetBinder() noexcept { unpin_all(); }

    void render_scene(const openplaten::WireSceneDocument& doc, size_t tab_idx) noexcept {
        // Mirror lv_obj_clean(grid_panel_): unpin ALL previously pinned assets first!
        unpin_all();

        if (tab_idx >= doc.tabs.size()) {
            return;
        }
        active_tab_             = tab_idx;
        const openplaten::WireTab& tab = doc.tabs[tab_idx];
        for (size_t i = 0; i < tab.widgets.size() && i < slots_.size(); ++i) {
            WidgetSlot& ws = slots_[count_++];
            ws             = WidgetSlot{};
            ws.id          = tab.widgets[i].id;
            sync_widget(ws, tab.widgets[i].img_hash16);
        }
        const size_t nc = tab.composite_node_count <= openplaten::kMaxCompositeNodesPerTab
                              ? static_cast<size_t>(tab.composite_node_count)
                              : openplaten::kMaxCompositeNodesPerTab;
        for (size_t i = 0; i < nc && sub_count_ < sub_slots_.size(); ++i) {
            const openplaten::WireNode& n = tab.composite_nodes[i];
            if (n.kind != openplaten::WireNodeKind::Image && n.kind != openplaten::WireNodeKind::Button) {
                continue;
            }
            WidgetSlot& sn    = sub_slots_[sub_count_++];
            sn                = WidgetSlot{};
            sn.id             = n.id;
            sn.tab_node_index = static_cast<uint16_t>(i);
            sync_widget(sn, n.img_hash16);
        }
    }

    void apply_dirty_scene(const openplaten::WireSceneDocument& doc) noexcept {
        for (size_t i = 0; i < count_; ++i) {
            const openplaten::WireWidget* w = doc.find_widget(slots_[i].id.view());
            if (w != nullptr) {
                sync_widget(slots_[i], w->img_hash16);
            }
        }
        if (active_tab_ < doc.tabs.size()) {
            const openplaten::WireTab& tab = doc.tabs[active_tab_];
            const size_t nc         = tab.composite_node_count <= openplaten::kMaxCompositeNodesPerTab
                                          ? static_cast<size_t>(tab.composite_node_count)
                                          : openplaten::kMaxCompositeNodesPerTab;
            for (size_t i = 0; i < sub_count_; ++i) {
                if (static_cast<size_t>(sub_slots_[i].tab_node_index) < nc) {
                    sync_widget(sub_slots_[i],
                                tab.composite_nodes[sub_slots_[i].tab_node_index].img_hash16);
                }
            }
        }
    }

    void unpin_all() noexcept {
        for (size_t i = 0; i < count_; ++i) {
            unpin_one(slots_[i]);
        }
        for (size_t i = 0; i < sub_count_; ++i) {
            unpin_one(sub_slots_[i]);
        }
        count_     = 0;
        sub_count_ = 0;
    }

    [[nodiscard]] size_t bound_count() const noexcept {
        size_t n = 0;
        for (size_t i = 0; i < count_; ++i) {
            if (slots_[i].has_pin) ++n;
        }
        for (size_t i = 0; i < sub_count_; ++i) {
            if (sub_slots_[i].has_pin) ++n;
        }
        return n;
    }

private:
    struct WidgetSlot {
        openplaten::FixedString<openplaten::kMaxWidgetIdLen> id{};
        uint16_t tab_node_index = 0u;
        uint8_t slot_id         = openplaten::kInvalidAssetSlot;
        std::array<uint8_t, 16> hash16{};
        bool has_pin            = false;
        openplaten::ParsedLvglImageHeader parsed_hdr{};
    };

    void unpin_one(WidgetSlot& ws) noexcept {
        if (ws.has_pin && ws.slot_id != openplaten::kInvalidAssetSlot) {
            CHECK(cache_.unpin(ws.slot_id));
        }
        ws.slot_id    = openplaten::kInvalidAssetSlot;
        ws.has_pin    = false;
        ws.parsed_hdr = openplaten::ParsedLvglImageHeader{};
        ws.hash16.fill(0u);
    }

    void sync_widget(WidgetSlot& ws,
                     const std::optional<std::array<uint8_t, 16>>& target_hash) noexcept {
        if (!target_hash.has_value()) {
            unpin_one(ws);
            return;
        }
        if (ws.has_pin && std::memcmp(ws.hash16.data(), target_hash->data(), 16u) == 0) {
            return;  // Already pinned to this exact asset; do NOT double-pin!
        }

        // Pin new asset first, validate header; if not cached yet, keep existing pinned image
        // visible (avoids blank flash during live swaps) until AssetPutCommit triggers refresh!
        std::optional<uint8_t> new_slot = cache_.pin(*target_hash);
        openplaten::ParsedLvglImageHeader new_hdr{};
        if (new_slot.has_value()) {
            const auto bytes = cache_.slot_bytes(*new_slot);
            if (!openplaten::parse_lvgl_v9_header(bytes, new_hdr)) {
                CHECK(cache_.unpin(*new_slot));
                new_slot.reset();
            }
        }
        if (!new_slot.has_value()) {
            return;
        }

        unpin_one(ws);

        ws.slot_id    = *new_slot;
        ws.hash16     = *target_hash;
        ws.has_pin    = true;
        ws.parsed_hdr = new_hdr;
    }

    openplaten::RefCountedAssetCache& cache_;
    size_t active_tab_ = 0;
    std::array<WidgetSlot, openplaten::kMaxWidgetsPerTab> slots_{};
    size_t count_      = 0;
    std::array<WidgetSlot, openplaten::kMaxCompositeNodesPerTab> sub_slots_{};
    size_t sub_count_  = 0;
};

void test_asset_pin_unpin_scene_and_patch() noexcept {
    static std::array<uint8_t, 2048> asset_pool{};
    openplaten::RefCountedAssetCache cache{asset_pool};
    openplaten::AssetReceiver asset_rx{cache};

    auto upload_icon = [&](uint8_t seed,
                           uint16_t w,
                           uint16_t h,
                           openplaten::AssetFormat fmt,
                           std::array<uint8_t, 16>& out_h16) -> openplaten::AssetError {
        const uint16_t stride = static_cast<uint16_t>(w * 2u);
        const size_t px_bytes = (fmt == openplaten::AssetFormat::Rgb565A8)
                                    ? static_cast<size_t>(h) * (stride + stride / 2u)
                                    : static_cast<size_t>(h) * stride;
        const size_t total = openplaten::kLvglImageHeaderSize + px_bytes;
        std::array<uint8_t, 512> img{};
        img[0] = openplaten::kLvglImageMagic;
        img[1] = (fmt == openplaten::AssetFormat::Rgb565A8) ? openplaten::kLvglCfRgb565A8 : openplaten::kLvglCfRgb565;
        img[4] = static_cast<uint8_t>(w & 0xFFu);
        img[5] = static_cast<uint8_t>((w >> 8u) & 0xFFu);
        img[6] = static_cast<uint8_t>(h & 0xFFu);
        img[7] = static_cast<uint8_t>((h >> 8u) & 0xFFu);
        img[8] = static_cast<uint8_t>(stride & 0xFFu);
        img[9] = static_cast<uint8_t>((stride >> 8u) & 0xFFu);
        for (size_t i = openplaten::kLvglImageHeaderSize; i < total; ++i) {
            img[i] = static_cast<uint8_t>(seed + (i & 0x1Fu));
        }

        const auto sha = openplaten::sha256(std::span<const uint8_t>(img.data(), total));
        std::memcpy(out_h16.data(), sha.data(), 16u);

        openplaten::AssetPutStart st{};
        st.hash16      = out_h16;
        st.fmt         = fmt;
        st.width       = w;
        st.height      = h;
        st.total_len   = static_cast<uint32_t>(total);
        st.target      = openplaten::AssetTarget::Psram;
        st.sha256_full = sha;

        uint32_t next_off = 0;
        if (auto e = asset_rx.on_put_start(st, next_off); e != openplaten::AssetError::Ok) return e;
        if (next_off < total) {
            // Upload across multiple chunks to exercise incremental streaming SHA-256!
            static openplaten::AssetPutChunk ch{};
            size_t off = 0;
            while (off < total) {
                const size_t n = (total - off > 53u) ? 53u : (total - off);
                ch.reset();
                ch.hash16 = out_h16;
                ch.offset = static_cast<uint32_t>(off);
                CHECK(ch.data.assign(std::span<const uint8_t>(img.data() + off, n)));
                if (auto e = asset_rx.on_put_chunk(ch, next_off); e != openplaten::AssetError::Ok) return e;
                off += n;
            }
        }
        uint32_t committed_len = 0u;
        const auto commit_err  = asset_rx.on_put_commit(openplaten::AssetPutCommit{out_h16}, committed_len);
        if (commit_err == openplaten::AssetError::Ok) {
            CHECK(committed_len == total);
        } else {
            CHECK(committed_len == 0u);
        }
        return commit_err;
    };

    // Upload 3 initial assets (8x8 RGB565 = 140B, 8x8 RGB565A8 = 204B)
    std::array<uint8_t, 16> hIcon1{}, hIcon2{}, hArt1{}, hArt2{}, hMissing{};
    hMissing.fill(0xEEu);
    CHECK(upload_icon(0x10u, 8u, 8u, openplaten::AssetFormat::Rgb565, hIcon1) == openplaten::AssetError::Ok);
    CHECK(upload_icon(0x20u, 8u, 8u, openplaten::AssetFormat::Rgb565A8, hIcon2) == openplaten::AssetError::Ok);
    CHECK(upload_icon(0x30u, 12u, 12u, openplaten::AssetFormat::Rgb565, hArt1) == openplaten::AssetError::Ok);

    // Verify parse_lvgl_v9_header on both RGB565 and RGB565A8 slots
    {
        openplaten::ParsedLvglImageHeader hdr{};
        const auto s1 = cache.find(hIcon1);
        const auto s2 = cache.find(hIcon2);
        CHECK(s1.has_value() && s2.has_value());
        CHECK(openplaten::parse_lvgl_v9_header(cache.slot_bytes(*s1), hdr));
        CHECK(hdr.cf == openplaten::kLvglCfRgb565 && hdr.width == 8u && hdr.height == 8u &&
              hdr.stride == 16u && hdr.data_size == 128u);
        CHECK(openplaten::parse_lvgl_v9_header(cache.slot_bytes(*s2), hdr));
        CHECK(hdr.cf == openplaten::kLvglCfRgb565A8 && hdr.width == 8u && hdr.height == 8u &&
              hdr.stride == 16u && hdr.data_size == 192u);

        // Non-zero reserved_2 (bytes 10..11) MUST be rejected by parse_lvgl_v9_header!
        std::array<uint8_t, 140> bad_res{};
        const auto s1_bytes = cache.slot_bytes(*s1);
        std::memcpy(bad_res.data(), s1_bytes.data(), bad_res.size());
        bad_res[10] = 0x01u;
        CHECK(!openplaten::parse_lvgl_v9_header(bad_res, hdr));

        // reserve_for_upload MUST reject duplicate hash16 against an actively uploading slot!
        std::array<uint8_t, 16> hDup{};
        std::array<uint8_t, 32> shaDup{};
        shaDup.fill(0x99u);
        std::memcpy(hDup.data(), shaDup.data(), 16u);
        openplaten::AssetPutStart st_up{hDup, openplaten::AssetFormat::Rgb565, 8u, 8u, 140u,
                                 openplaten::AssetTarget::Psram, shaDup};
        uint8_t slot_up1 = openplaten::kInvalidAssetSlot;
        uint8_t slot_up2 = openplaten::kInvalidAssetSlot;
        std::span<uint8_t> wbuf1{}, wbuf2{};
        CHECK(cache.reserve_for_upload(st_up, slot_up1, wbuf1) == openplaten::AssetError::Ok);
        CHECK(cache.reserve_for_upload(st_up, slot_up2, wbuf2) == openplaten::AssetError::HashMismatch);
        cache.abort_upload(slot_up1);
    }

    // Build Scene rev 1 with WireWidgetKind::MediaCard + initial img_hash16 (wire key 13)
    static openplaten::WireSceneDocument slot_a{};
    static openplaten::WireSceneDocument slot_b{};
    static std::array<uint8_t, openplaten::kMaxSceneBytes> staging{};
    static std::array<uint8_t, openplaten::kMaxSceneBytes> enc{};
    static openplaten::WireSceneDocument doc1{};
    static openplaten::WireSceneDocument doc2{};

    openplaten::TransactionalSceneReceiver scene_rx{slot_a, slot_b, staging};

    auto commit_doc = [&](const openplaten::WireSceneDocument& doc) noexcept {
        size_t enc_len = 0;
        CHECK(openplaten::encode_wire_scene_document(doc, enc, enc_len) == openplaten::CborError::Ok);
        const auto sha = openplaten::sha256(std::span<const uint8_t>(enc.data(), enc_len));
        CHECK(scene_rx.on_scene_begin(openplaten::SceneBegin{doc.revision, static_cast<uint32_t>(enc_len), sha}) ==
              openplaten::SceneResult::Ok);
        static openplaten::SceneChunk sc{};
        sc.reset();
        sc.rev    = doc.revision;
        sc.offset = 0u;
        CHECK(sc.data.assign(std::span<const uint8_t>(enc.data(), enc_len)));
        CHECK(scene_rx.on_scene_chunk(sc) == openplaten::SceneResult::Ok);
        CHECK(scene_rx.on_scene_commit(openplaten::SceneCommit{doc.revision}) == openplaten::SceneResult::Ok);
    };

    doc1.reset();
    doc1.revision = 1u;
    doc1.screen_w = 1024u;
    doc1.screen_h = 600u;
    {
        openplaten::WireTab tab{};
        CHECK(tab.id.assign("home"));
        CHECK(tab.title.assign("Home"));
        tab.cols = 4u;
        tab.rows = 3u;

        openplaten::WireWidget btn1{};
        CHECK(btn1.id.assign("btn_play"));
        btn1.kind       = openplaten::WireWidgetKind::Button;
        btn1.col        = 0u;
        btn1.row        = 0u;
        btn1.col_span   = 1u;
        btn1.row_span   = 1u;
        CHECK(btn1.label.assign("Play"));
        btn1.bg_rgb     = 0x1E293Bu;
        btn1.fg_rgb     = 0xF8FAFCu;
        btn1.img_hash16 = hIcon1;
        CHECK(tab.widgets.push_back(btn1));

        // Second button sharing the SAME hIcon1 -> ref_count must become 2!
        openplaten::WireWidget btn2 = btn1;
        CHECK(btn2.id.assign("btn_play_dup"));
        btn2.col = 1u;
        CHECK(tab.widgets.push_back(btn2));

        openplaten::WireWidget media{};
        CHECK(media.id.assign("now_playing"));
        media.kind       = openplaten::WireWidgetKind::MediaCard;
        media.col        = 2u;
        media.row        = 0u;
        media.col_span   = 2u;
        media.row_span   = 1u;
        CHECK(media.label.assign("Track One"));
        media.sublabel   = openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated("Artist A");
        media.bg_rgb     = 0x0F172Au;
        media.fg_rgb     = 0xF8FAFCu;
        media.img_hash16 = hArt1;
        CHECK(tab.widgets.push_back(media));

        CHECK(doc1.tabs.push_back(tab));
    }

    commit_doc(doc1);
    CHECK(scene_rx.active_scene() != nullptr);
    CHECK(scene_rx.active_scene()->find_widget("now_playing")->kind == openplaten::WireWidgetKind::MediaCard);
    CHECK(scene_rx.active_scene()->find_widget("now_playing")->img_hash16 == hArt1);

    {
        SimulatedSceneAssetBinder binder{cache};
        binder.render_scene(*scene_rx.active_scene(), 0u);

        const auto slot_icon1 = cache.find(hIcon1);
        const auto slot_icon2 = cache.find(hIcon2);
        const auto slot_art1  = cache.find(hArt1);
        CHECK(slot_icon1.has_value() && slot_icon2.has_value() && slot_art1.has_value());
        CHECK(cache.slot_info(*slot_icon1)->ref_count == 2u);
        CHECK(cache.slot_info(*slot_icon2)->ref_count == 0u);
        CHECK(cache.slot_info(*slot_art1)->ref_count == 1u);
        CHECK(cache.pinned_count() == 2u);
        CHECK(binder.bound_count() == 3u);

        // Idempotent WidgetPatch with identical hash -> NO refcount leak!
        static openplaten::WidgetPatch patch{};
        patch.reset();
        patch.base_rev  = 1u;
        patch.patch_seq = 1u;
        openplaten::WidgetDelta d_same{};
        CHECK(d_same.widget_id.assign("btn_play"));
        d_same.img_hash16 = hIcon1;
        CHECK(patch.deltas.push_back(d_same));
        CHECK(scene_rx.apply_widget_patch(patch) == openplaten::SceneResult::Ok);
        binder.apply_dirty_scene(*scene_rx.active_scene());
        CHECK(cache.slot_info(*slot_icon1)->ref_count == 2u);

        // Swap btn_play from hIcon1 -> hIcon2 via WidgetPatch:
        // hIcon1 drops 2 -> 1 (still pinned by btn_play_dup!), hIcon2 rises 0 -> 1.
        patch.reset();
        patch.base_rev  = 1u;
        patch.patch_seq = 2u;
        openplaten::WidgetDelta d_swap{};
        CHECK(d_swap.widget_id.assign("btn_play"));
        d_swap.img_hash16 = hIcon2;
        CHECK(patch.deltas.push_back(d_swap));
        CHECK(scene_rx.apply_widget_patch(patch) == openplaten::SceneResult::Ok);
        binder.apply_dirty_scene(*scene_rx.active_scene());
        CHECK(cache.slot_info(*slot_icon1)->ref_count == 1u);
        CHECK(cache.slot_info(*slot_icon2)->ref_count == 1u);
        CHECK(cache.pinned_count() == 3u);

        // Patch now_playing to an unuploaded hash -> keeps hArt1 pinned & visible (no blank flash!)
        patch.reset();
        patch.base_rev  = 1u;
        patch.patch_seq = 3u;
        openplaten::WidgetDelta d_miss{};
        CHECK(d_miss.widget_id.assign("now_playing"));
        d_miss.img_hash16 = hMissing;
        CHECK(patch.deltas.push_back(d_miss));
        CHECK(scene_rx.apply_widget_patch(patch) == openplaten::SceneResult::Ok);
        binder.apply_dirty_scene(*scene_rx.active_scene());
        CHECK(cache.slot_info(*slot_art1)->ref_count == 1u);
        CHECK(cache.pinned_count() == 3u);

        // Stress 20 album-art swaps in a tight 2048-byte cache:
        // If WidgetPatch ever leaked pins, cache would hit OutOfMemory after ~6 swaps!
        for (uint8_t step = 0; step < 20u; ++step) {
            CHECK(upload_icon(static_cast<uint8_t>(0x40u + step), 12u, 12u,
                              openplaten::AssetFormat::Rgb565, hArt2) == openplaten::AssetError::Ok);
            patch.reset();
            patch.base_rev  = 1u;
            patch.patch_seq = 10u + step;
            openplaten::WidgetDelta d_art{};
            CHECK(d_art.widget_id.assign("now_playing"));
            d_art.img_hash16 = hArt2;
            CHECK(patch.deltas.push_back(d_art));
            CHECK(scene_rx.apply_widget_patch(patch) == openplaten::SceneResult::Ok);
            binder.apply_dirty_scene(*scene_rx.active_scene());

            const auto cur_art_slot = cache.find(hArt2);
            CHECK(cur_art_slot.has_value());
            CHECK(cache.slot_info(*cur_art_slot)->ref_count == 1u);
            // Total pinned slots across entire cache must remain exactly 3 (hIcon1, hIcon2, latest hArt2)!
            CHECK(cache.pinned_count() == 3u);
        }
        // Verify original hArt1 was cleanly unpinned & became evictable once hArt2 swapped in!
        if (const auto old_art = cache.find(hArt1); old_art.has_value()) {
            CHECK(cache.slot_info(*old_art)->ref_count == 0u);
        }

        // Clear album art via all-zero [0; 16] sentinel in WidgetPatch (e.g. "Nothing Playing"):
        // MUST CBOR round-trip, clear img_hash16 -> nullopt, unpin latest hArt2 cleanly, and drop pinned_count 3 -> 2!
        {
            const auto slot_before_clear = cache.find(hArt2);
            CHECK(slot_before_clear.has_value());
            CHECK(cache.slot_info(*slot_before_clear)->ref_count == 1u);

            patch.reset();
            patch.base_rev  = 1u;
            patch.patch_seq = 99u;
            openplaten::WidgetDelta d_clear{};
            CHECK(d_clear.widget_id.assign("now_playing"));
            d_clear.img_hash16 = std::array<uint8_t, 16>{};  // All-zero clear sentinel!
            CHECK(patch.deltas.push_back(d_clear));

            static std::array<uint8_t, openplaten::kMaxCborPayload> cbor_clear{};
            static openplaten::WidgetPatch patch_decoded{};
            size_t cbor_len = 0;
            CHECK(openplaten::encode_envelope(
                      {99u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::WidgetPatch)},
                      patch, cbor_clear, cbor_len) == openplaten::CborError::Ok);
            openplaten::EnvelopeView env{};
            CHECK(openplaten::decode_envelope({cbor_clear.data(), cbor_len}, env) == openplaten::CborError::Ok);
            CHECK(openplaten::decode_payload(env.payload_cbor, patch_decoded, 1u) == openplaten::CborError::Ok);
            const std::array<uint8_t, 16> zero_hash{};
            CHECK(patch_decoded.deltas.size() == 1u &&
                  patch_decoded.deltas[0].img_hash16 == zero_hash);

            CHECK(scene_rx.apply_widget_patch(patch_decoded) == openplaten::SceneResult::Ok);
            CHECK(!scene_rx.active_scene()->find_widget("now_playing")->img_hash16.has_value());

            binder.apply_dirty_scene(*scene_rx.active_scene());
            CHECK(cache.slot_info(*slot_before_clear)->ref_count == 0u);
            CHECK(cache.pinned_count() == 2u);
            CHECK(binder.bound_count() == 2u);
        }

        // Scene rebuild (rev 2 with only 1 widget using hIcon2):
        // MUST unpin hIcon1, old hIcon2, and latest hArt2 BEFORE re-binding hIcon2!
        doc2.reset();
        doc2.revision = 2u;
        doc2.screen_w = 1024u;
        doc2.screen_h = 600u;
        {
            openplaten::WireTab tab{};
            CHECK(tab.id.assign("home"));
            CHECK(tab.title.assign("Home"));
            tab.cols = 2u;
            tab.rows = 2u;

            openplaten::WireWidget w{};
            CHECK(w.id.assign("btn_only"));
            w.kind       = openplaten::WireWidgetKind::Button;
            w.col        = 0u;
            w.row        = 0u;
            w.col_span   = 1u;
            w.row_span   = 1u;
            CHECK(w.label.assign("Only"));
            w.bg_rgb     = 0x111827u;
            w.fg_rgb     = 0xFFFFFFu;
            w.img_hash16 = hIcon2;
            CHECK(tab.widgets.push_back(w));
            CHECK(doc2.tabs.push_back(tab));
        }

        commit_doc(doc2);
        binder.render_scene(*scene_rx.active_scene(), 0u);
        CHECK(cache.pinned_count() == 1u);
        CHECK(cache.slot_info(*cache.find(hIcon1))->ref_count == 0u);
        CHECK(cache.slot_info(*cache.find(hIcon2))->ref_count == 1u);
        CHECK(cache.slot_info(*cache.find(hArt2))->ref_count == 0u);
    }

    // After binder destructor (UI teardown), EVERY refcount MUST be 0 and double-unpin must fail!
    CHECK(cache.pinned_count() == 0u);
    for (uint8_t s = 0; s < openplaten::kMaxCachedAssets; ++s) {
        const auto* info = cache.slot_info(s);
        if (info != nullptr && info->in_use) {
            CHECK(info->ref_count == 0u);
            CHECK(!cache.unpin(s));
        }
    }
}

// ============================================================================
// 3. RFC 6455 Multi-Frame Binary WebSocket Reassembler Tests (P0 Regression)
// ============================================================================
void test_ws_binary_reassembler() noexcept {
    static std::array<uint8_t, openplaten::kMaxCborPayload> staging{};
    openplaten::WsBinaryReassembler rx{staging};
    std::span<const uint8_t> msg{};

    // 3A. Single large 4096-byte binary frame split across two 2048-byte buffer chunks
    {
        static std::array<uint8_t, 4096> full{};
        for (size_t i = 0; i < full.size(); ++i) {
            full[i] = static_cast<uint8_t>((i * 7u + 3u) & 0xFFu);
        }
        CHECK(rx.feed_chunk(openplaten::kWsOpcodeBinary, /*fin=*/true, 0u, 4096u,
                            std::span<const uint8_t>(full.data(), 2048u), msg) ==
              openplaten::WsReassembleEvent::NeedMoreData);
        CHECK(rx.is_message_active() && rx.buffered_bytes() == 2048u);

        // Interleaved PING control frame MUST NOT disturb binary reassembly
        const std::array<uint8_t, 2> ping_data{0x01u, 0x02u};
        CHECK(rx.feed_chunk(openplaten::kWsOpcodePing, true, 0u, 2u, ping_data, msg) ==
              openplaten::WsReassembleEvent::IgnoredControlOrText);
        CHECK(rx.is_message_active() && rx.buffered_bytes() == 2048u);

        CHECK(rx.feed_chunk(openplaten::kWsOpcodeBinary, /*fin=*/true, 2048u, 4096u,
                            std::span<const uint8_t>(full.data() + 2048u, 2048u), msg) ==
              openplaten::WsReassembleEvent::MessageReady);
        CHECK(msg.size() == 4096u);
        CHECK(std::memcmp(msg.data(), full.data(), 4096u) == 0);
        CHECK(!rx.is_message_active());
    }

    // 3B. Multi-frame RFC 6455 fragmented message:
    //     BINARY(fin=false, 1000B) -> CONT(fin=false, 1500B) -> CONT(fin=true, split 400B + 300B)
    {
        static std::array<uint8_t, 3200> expected{};
        for (size_t i = 0; i < expected.size(); ++i) {
            expected[i] = static_cast<uint8_t>((i ^ 0xA5u) & 0xFFu);
        }
        CHECK(rx.feed_chunk(openplaten::kWsOpcodeBinary, false, 0u, 1000u,
                            {expected.data(), 1000u}, msg) ==
              openplaten::WsReassembleEvent::NeedMoreData);
        CHECK(rx.feed_chunk(openplaten::kWsOpcodeCont, false, 0u, 1500u,
                            {expected.data() + 1000u, 1500u}, msg) ==
              openplaten::WsReassembleEvent::NeedMoreData);
        // Interleaved PONG mid-fragmented message
        CHECK(rx.feed_chunk(openplaten::kWsOpcodePong, true, 0u, 0u, {}, msg) ==
              openplaten::WsReassembleEvent::IgnoredControlOrText);
        // Final CONT frame split across two buffer chunks (400B then 300B of 700B frame)
        CHECK(rx.feed_chunk(openplaten::kWsOpcodeCont, true, 0u, 700u,
                            {expected.data() + 2500u, 400u}, msg) ==
              openplaten::WsReassembleEvent::NeedMoreData);
        CHECK(rx.feed_chunk(openplaten::kWsOpcodeCont, true, 400u, 700u,
                            {expected.data() + 2900u, 300u}, msg) ==
              openplaten::WsReassembleEvent::MessageReady);
        CHECK(msg.size() == 3200u);
        CHECK(std::memcmp(msg.data(), expected.data(), 3200u) == 0);
    }

    // 3C. Cumulative overflow across continuation frames (> 4096B) stays sticky until final FIN,
    //     then cleanly recovers on the next valid binary frame!
    {
        static std::array<uint8_t, 2500> big{};
        big.fill(0x55u);
        CHECK(rx.feed_chunk(openplaten::kWsOpcodeBinary, false, 0u, 2500u, big, msg) ==
              openplaten::WsReassembleEvent::NeedMoreData);
        // 2500 + 2500 = 5000 > 4096 -> DroppedError (overflow sticky)
        CHECK(rx.feed_chunk(openplaten::kWsOpcodeCont, false, 0u, 2500u, big, msg) ==
              openplaten::WsReassembleEvent::DroppedError);
        // Final small CONT(fin=true) completes & resets overflowed message
        const std::array<uint8_t, 4> tail{1u, 2u, 3u, 4u};
        CHECK(rx.feed_chunk(openplaten::kWsOpcodeCont, true, 0u, 4u, tail, msg) ==
              openplaten::WsReassembleEvent::DroppedError);
        CHECK(!rx.is_message_active());

        // Next valid message MUST succeed cleanly!
        const std::array<uint8_t, 6> ok_msg{0xA1u, 0x00u, 0x01u, 0x02u, 0x03u, 0x04u};
        CHECK(rx.feed_chunk(openplaten::kWsOpcodeBinary, true, 0u, ok_msg.size(), ok_msg, msg) ==
              openplaten::WsReassembleEvent::MessageReady);
        CHECK(msg.size() == ok_msg.size() && std::memcmp(msg.data(), ok_msg.data(), ok_msg.size()) == 0);
    }

    // 3D. Stray CONT without prior BINARY and bad per-frame offset jump are rejected cleanly
    {
        const std::array<uint8_t, 4> b{1u, 2u, 3u, 4u};
        CHECK(rx.feed_chunk(openplaten::kWsOpcodeCont, true, 0u, 4u, b, msg) ==
              openplaten::WsReassembleEvent::DroppedError);
        CHECK(rx.feed_chunk(openplaten::kWsOpcodeBinary, false, 0u, 10u, b, msg) ==
              openplaten::WsReassembleEvent::NeedMoreData);
        // Expected offset 4, received offset 6 -> DroppedError
        CHECK(rx.feed_chunk(openplaten::kWsOpcodeBinary, true, 6u, 10u, b, msg) ==
              openplaten::WsReassembleEvent::DroppedError);
        CHECK(!rx.is_message_active());
    }
}

// ============================================================================
// 4. WireSceneDocument Key 6 (active_tab_index) & WidgetPatch Key 3 (active_tab_id)
// ============================================================================
void test_active_tab_and_switch_tab() noexcept {
    static openplaten::WireSceneDocument slot_a{};
    static openplaten::WireSceneDocument slot_b{};
    static openplaten::WireSceneDocument doc_src{};
    static openplaten::WireSceneDocument doc_out{};
    static std::array<uint8_t, openplaten::kMaxSceneBytes> staging{};
    static std::array<uint8_t, openplaten::kMaxSceneBytes> enc{};
    static std::array<uint8_t, openplaten::kMaxCborPayload> patch_buf{};
    static openplaten::WidgetPatch patch_src{};
    static openplaten::WidgetPatch patch_dec{};

    auto make_two_tab_doc = [](openplaten::WireSceneDocument& d, uint64_t rev,
                               std::optional<uint8_t> active_tab) noexcept {
        d.reset();
        d.revision         = rev;
        d.screen_w         = 1024u;
        d.screen_h         = 600u;
        d.active_tab_index = active_tab;

        openplaten::WireTab t0{};
        CHECK(t0.id.assign("home"));
        CHECK(t0.title.assign("Home"));
        t0.cols = 4u;
        t0.rows = 3u;
        openplaten::WireWidget w0{};
        CHECK(w0.id.assign("btn_home"));
        w0.kind   = openplaten::WireWidgetKind::Button;
        w0.col    = 0u;
        w0.row    = 0u;
        CHECK(w0.label.assign("Home"));
        w0.bg_rgb = 0x111827u;
        w0.fg_rgb = 0xF8FAFCu;
        CHECK(t0.widgets.push_back(w0));
        CHECK(d.tabs.push_back(t0));

        openplaten::WireTab t1{};
        CHECK(t1.id.assign("mixer"));
        CHECK(t1.title.assign("Mixer"));
        t1.cols = 4u;
        t1.rows = 3u;
        openplaten::WireWidget w1{};
        CHECK(w1.id.assign("slider_master"));
        w1.kind          = openplaten::WireWidgetKind::Slider;
        w1.col           = 0u;
        w1.row           = 0u;
        w1.col_span      = 2u;
        w1.row_span      = 1u;
        CHECK(w1.label.assign("Master"));
        w1.bg_rgb        = 0x0F172Au;
        w1.fg_rgb        = 0x38BDF8u;
        w1.initial_value = 500;
        w1.min_value     = 0;
        w1.max_value     = 1000;
        CHECK(t1.widgets.push_back(w1));
        CHECK(d.tabs.push_back(t1));
    };

    // 4A. WireSceneDocument WITHOUT key 6 (backwards-compatible)
    make_two_tab_doc(doc_src, 1u, std::nullopt);
    size_t enc_len = 0;
    CHECK(openplaten::encode_wire_scene_document(doc_src, enc, enc_len) == openplaten::CborError::Ok);
    CHECK(openplaten::decode_wire_scene_document({enc.data(), enc_len}, doc_out) == openplaten::CborError::Ok);
    CHECK(!doc_out.active_tab_index.has_value());

    // 4B. WireSceneDocument WITH key 6 = 1
    make_two_tab_doc(doc_src, 2u, uint8_t{1});
    CHECK(openplaten::encode_wire_scene_document(doc_src, enc, enc_len) == openplaten::CborError::Ok);
    CHECK(openplaten::decode_wire_scene_document({enc.data(), enc_len}, doc_out) == openplaten::CborError::Ok);
    CHECK(doc_out.active_tab_index == std::optional<uint8_t>{uint8_t{1}});

    // 4C. Out-of-range key 6 rejected (2 >= tabs.size() == 2)
    make_two_tab_doc(doc_src, 3u, uint8_t{2});
    CHECK(openplaten::encode_wire_scene_document(doc_src, enc, enc_len) == openplaten::CborError::OutOfRange);

    // Commit rev 2 into TransactionalSceneReceiver
    make_two_tab_doc(doc_src, 2u, uint8_t{1});
    CHECK(openplaten::encode_wire_scene_document(doc_src, enc, enc_len) == openplaten::CborError::Ok);
    openplaten::TransactionalSceneReceiver scene_rx{slot_a, slot_b, staging};
    const auto sha = openplaten::sha256({enc.data(), enc_len});
    CHECK(scene_rx.on_scene_begin(openplaten::SceneBegin{2u, static_cast<uint32_t>(enc_len), sha}) ==
          openplaten::SceneResult::Ok);
    static openplaten::SceneChunk sc{};
    sc.reset();
    sc.rev    = 2u;
    sc.offset = 0u;
    CHECK(sc.data.assign({enc.data(), enc_len}));
    CHECK(scene_rx.on_scene_chunk(sc) == openplaten::SceneResult::Ok);
    CHECK(scene_rx.on_scene_commit(openplaten::SceneCommit{2u}) == openplaten::SceneResult::Ok);

    // 4D. Empty-deltas SwitchTab WidgetPatch (key 3 = "home")
    patch_src.reset();
    patch_src.base_rev      = 2u;
    patch_src.patch_seq     = 1u;
    patch_src.active_tab_id = openplaten::FixedString<openplaten::kMaxWidgetIdLen>::from_truncated("home");
    size_t patch_len = 0;
    CHECK(openplaten::encode_envelope({1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::WidgetPatch)},
                               patch_src, patch_buf, patch_len) == openplaten::CborError::Ok);
    openplaten::EnvelopeView env{};
    CHECK(openplaten::decode_envelope({patch_buf.data(), patch_len}, env) == openplaten::CborError::Ok);
    CHECK(openplaten::decode_payload(env.payload_cbor, patch_dec, 1u) == openplaten::CborError::Ok);
    CHECK(patch_dec.deltas.empty());
    CHECK(patch_dec.active_tab_id.has_value() && patch_dec.active_tab_id->view() == "home");

    size_t applied = 0;
    std::optional<uint8_t> switched_tab{};
    CHECK(scene_rx.apply_widget_patch(patch_dec, &applied, &switched_tab) == openplaten::SceneResult::Ok);
    CHECK(applied == 0u && switched_tab == std::optional<uint8_t>{uint8_t{0}});
    CHECK(scene_rx.active_scene()->active_tab_index == std::optional<uint8_t>{uint8_t{0}});

    // 4E. Combined deltas + SwitchTab WidgetPatch (key 3 = "mixer")
    patch_src.reset();
    patch_src.base_rev      = 2u;
    patch_src.patch_seq     = 2u;
    patch_src.active_tab_id = openplaten::FixedString<openplaten::kMaxWidgetIdLen>::from_truncated("mixer");
    openplaten::WidgetDelta d{};
    CHECK(d.widget_id.assign("slider_master"));
    d.value = 720;
    CHECK(patch_src.deltas.push_back(d));
    CHECK(openplaten::encode_envelope({2u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::WidgetPatch)},
                               patch_src, patch_buf, patch_len) == openplaten::CborError::Ok);
    CHECK(openplaten::decode_envelope({patch_buf.data(), patch_len}, env) == openplaten::CborError::Ok);
    CHECK(openplaten::decode_payload(env.payload_cbor, patch_dec, 1u) == openplaten::CborError::Ok);
    CHECK(patch_dec.deltas.size() == 1u && patch_dec.active_tab_id->view() == "mixer");
    CHECK(scene_rx.apply_widget_patch(patch_dec, &applied, &switched_tab) == openplaten::SceneResult::Ok);
    CHECK(applied == 1u && switched_tab == std::optional<uint8_t>{uint8_t{1}});
    CHECK(scene_rx.active_scene()->find_widget("slider_master")->initial_value == 720);

    // 4F. Unknown active_tab_id gracefully ignored without error
    patch_src.reset();
    patch_src.base_rev      = 2u;
    patch_src.patch_seq     = 3u;
    patch_src.active_tab_id = openplaten::FixedString<openplaten::kMaxWidgetIdLen>::from_truncated("nonexistent");
    CHECK(scene_rx.apply_widget_patch(patch_src, &applied, &switched_tab) == openplaten::SceneResult::Ok);
    CHECK(!switched_tab.has_value());
    CHECK(scene_rx.active_scene()->active_tab_index == std::optional<uint8_t>{uint8_t{1}});
}

// ============================================================================
// 5. Composable Flexbox Composite Widgets (`WidgetKind::Composite = 5`)
// ============================================================================
void test_composite_widgets() noexcept {
    static openplaten::WireSceneDocument slot_a{};
    static openplaten::WireSceneDocument slot_b{};
    static openplaten::WireSceneDocument doc_src{};
    static openplaten::WireSceneDocument doc_dec{};
    static std::array<uint8_t, openplaten::kMaxSceneBytes> staging{};
    static std::array<uint8_t, openplaten::kMaxSceneBytes> enc{};
    static openplaten::WidgetPatch patch{};

    // Verify PSRAM-friendly document footprint
    static_assert(sizeof(openplaten::WireSceneDocument) < 350u * 1024u,
                  "WireSceneDocument must stay comfortably inside PSRAM budget");

    auto make_hash = [](uint8_t seed) noexcept -> std::array<uint8_t, 16> {
        std::array<uint8_t, 16> h{};
        for (size_t i = 0; i < 16u; ++i) {
            h[i] = static_cast<uint8_t>(seed + i);
        }
        return h;
    };

    const auto h_art_init = make_hash(0xA0u);
    const auto h_art_next = make_hash(0xB0u);
    const auto h_play_ico = make_hash(0xC0u);

    // 5A. Build realistic 3-composite studio tab:
    //     - volume_strip (8 nodes)
    //     - media_player (9 nodes)
    //     - sys_monitor  (8 nodes)
    doc_src.reset();
    doc_src.revision = 10u;
    doc_src.screen_w = 1024u;
    doc_src.screen_h = 600u;
    {
        openplaten::WireTab& tab = doc_src.tabs.items[0];
        tab.reset();
        CHECK(tab.id.assign("studio"));
        CHECK(tab.title.assign("Studio"));
        tab.cols = 6u;
        tab.rows = 4u;

        auto push_node = [&](const openplaten::WireNode& n) noexcept -> bool {
            if (tab.composite_node_count >= openplaten::kMaxCompositeNodesPerTab) return false;
            tab.composite_nodes[tab.composite_node_count++] = n;
            return true;
        };

        // --- Composite 1: volume_strip (8 nodes) ---
        {
            openplaten::WireWidget w{};
            w.reset();
            CHECK(w.id.assign("comp_volume_strip"));
            w.kind        = openplaten::WireWidgetKind::Composite;
            w.col         = 0u;
            w.row         = 0u;
            w.col_span    = 2u;
            w.row_span    = 4u;
            CHECK(w.label.assign("Volume"));
            w.bg_rgb      = 0x0F172Au;
            w.fg_rgb      = 0xF8FAFCu;
            w.node_offset = tab.composite_node_count;
            w.node_count  = 8u;

            // 0: Col root
            openplaten::WireNode n0{};
            n0.kind   = openplaten::WireNodeKind::Col;
            n0.pad_px = 10u;
            n0.gap_px = 8u;
            CHECK(push_node(n0));

            // 1: Row header
            openplaten::WireNode n1{};
            n1.kind       = openplaten::WireNodeKind::Row;
            n1.parent_idx = 0;
            n1.gap_px     = 4u;
            CHECK(push_node(n1));

            // 2: Label title
            openplaten::WireNode n2{};
            n2.kind       = openplaten::WireNodeKind::Label;
            n2.parent_idx = 1;
            CHECK(n2.text.assign("MASTER"));
            n2.font_size  = 14u;
            n2.fg_rgb     = 0x94A3B8u;
            CHECK(push_node(n2));

            // 3: Spacer
            openplaten::WireNode n3{};
            n3.kind       = openplaten::WireNodeKind::Spacer;
            n3.parent_idx = 1;
            n3.grow       = 1u;
            CHECK(push_node(n3));

            // 4: Label percentage
            openplaten::WireNode n4{};
            n4.kind       = openplaten::WireNodeKind::Label;
            n4.parent_idx = 1;
            CHECK(n4.id.assign("vol_master_pct"));
            CHECK(n4.text.assign("75%"));
            n4.font_size  = 16u;
            n4.fg_rgb     = 0x38BDF8u;
            CHECK(push_node(n4));

            // 5: Vertical Slider
            openplaten::WireNode n5{};
            n5.kind       = openplaten::WireNodeKind::Slider;
            n5.parent_idx = 0;
            CHECK(n5.id.assign("vol_master_slider"));
            n5.vertical   = true;
            n5.grow       = 1u;
            n5.w_px       = 24u;
            n5.min_value  = 0;
            n5.max_value  = 1000;
            n5.value      = 750;
            n5.fg_rgb     = 0x38BDF8u;
            CHECK(push_node(n5));

            // 6: Peak Bar
            openplaten::WireNode n6{};
            n6.kind       = openplaten::WireNodeKind::Bar;
            n6.parent_idx = 0;
            CHECK(n6.id.assign("vol_master_meter"));
            n6.h_px       = 10u;
            n6.min_value  = 0;
            n6.max_value  = 100;
            n6.value      = 60;
            n6.fg_rgb     = 0x10B981u;
            CHECK(push_node(n6));

            // 7: Mute Button
            openplaten::WireNode n7{};
            n7.kind       = openplaten::WireNodeKind::Button;
            n7.parent_idx = 0;
            CHECK(n7.id.assign("vol_master_mute"));
            CHECK(n7.text.assign("MUTE"));
            n7.h_px       = 42u;
            n7.bg_rgb     = 0x1E293Bu;
            n7.fg_rgb     = 0xF8FAFCu;
            n7.font_size  = 16u;
            CHECK(push_node(n7));

            CHECK(tab.widgets.push_back(w));
        }

        // --- Composite 2: media_player (9 nodes) ---
        {
            openplaten::WireWidget w{};
            w.reset();
            CHECK(w.id.assign("comp_media_player"));
            w.kind        = openplaten::WireWidgetKind::Composite;
            w.col         = 2u;
            w.row         = 0u;
            w.col_span    = 4u;
            w.row_span    = 2u;
            CHECK(w.label.assign("Media"));
            w.bg_rgb      = 0x0F172Au;
            w.fg_rgb      = 0xF8FAFCu;
            w.node_offset = tab.composite_node_count;
            w.node_count  = 9u;

            // 0: Col root
            openplaten::WireNode m0{};
            m0.kind   = openplaten::WireNodeKind::Col;
            m0.pad_px = 12u;
            m0.gap_px = 10u;
            CHECK(push_node(m0));

            // 1: Row top (art + metadata)
            openplaten::WireNode m1{};
            m1.kind       = openplaten::WireNodeKind::Row;
            m1.parent_idx = 0;
            m1.grow       = 1u;
            m1.gap_px     = 12u;
            CHECK(push_node(m1));

            // 2: Image album art
            openplaten::WireNode m2{};
            m2.kind       = openplaten::WireNodeKind::Image;
            m2.parent_idx = 1;
            CHECK(m2.id.assign("media_art"));
            m2.w_px       = 84u;
            m2.h_px       = 84u;
            m2.img_hash16 = h_art_init;
            CHECK(push_node(m2));

            // 3: Col metadata (depth 2)
            openplaten::WireNode m3{};
            m3.kind       = openplaten::WireNodeKind::Col;
            m3.parent_idx = 1;
            m3.grow       = 1u;
            m3.gap_px     = 4u;
            CHECK(push_node(m3));

            // 4: Title Label (depth 3)
            openplaten::WireNode m4{};
            m4.kind       = openplaten::WireNodeKind::Label;
            m4.parent_idx = 3;
            CHECK(m4.id.assign("media_title"));
            CHECK(m4.text.assign("Midnight City"));
            m4.font_size  = 24u;
            m4.fg_rgb     = 0xF8FAFCu;
            CHECK(push_node(m4));

            // 5: Artist Label (depth 3)
            openplaten::WireNode m5{};
            m5.kind       = openplaten::WireNodeKind::Label;
            m5.parent_idx = 3;
            CHECK(m5.id.assign("media_artist"));
            CHECK(m5.text.assign("M83"));
            m5.font_size  = 16u;
            m5.fg_rgb     = 0x94A3B8u;
            CHECK(push_node(m5));

            // 6: Row transport buttons
            openplaten::WireNode m6{};
            m6.kind       = openplaten::WireNodeKind::Row;
            m6.parent_idx = 0;
            m6.h_px       = 46u;
            m6.gap_px     = 8u;
            CHECK(push_node(m6));

            // 7: Play/Pause Button with icon
            openplaten::WireNode m7{};
            m7.kind       = openplaten::WireNodeKind::Button;
            m7.parent_idx = 6;
            CHECK(m7.id.assign("media_play"));
            CHECK(m7.text.assign("Play"));
            m7.grow       = 2u;
            m7.bg_rgb     = 0x1D4ED8u;
            m7.fg_rgb     = 0xFFFFFFu;
            m7.img_hash16 = h_play_ico;
            CHECK(push_node(m7));

            // 8: Next Button
            openplaten::WireNode m8{};
            m8.kind       = openplaten::WireNodeKind::Button;
            m8.parent_idx = 6;
            CHECK(m8.id.assign("media_next"));
            CHECK(m8.text.assign("Next"));
            m8.grow       = 1u;
            m8.bg_rgb     = 0x1E293Bu;
            m8.fg_rgb     = 0xF8FAFCu;
            CHECK(push_node(m8));

            CHECK(tab.widgets.push_back(w));
        }

        // --- Composite 3: sys_monitor (8 nodes) ---
        {
            openplaten::WireWidget w{};
            w.reset();
            CHECK(w.id.assign("comp_sys_monitor"));
            w.kind        = openplaten::WireWidgetKind::Composite;
            w.col         = 2u;
            w.row         = 2u;
            w.col_span    = 4u;
            w.row_span    = 2u;
            CHECK(w.label.assign("System"));
            w.bg_rgb      = 0x0F172Au;
            w.fg_rgb      = 0xF8FAFCu;
            w.node_offset = tab.composite_node_count;
            w.node_count  = 8u;

            // 0: Col root
            openplaten::WireNode s0{};
            s0.kind   = openplaten::WireNodeKind::Col;
            s0.pad_px = 12u;
            s0.gap_px = 8u;
            CHECK(push_node(s0));

            // 1: CPU header Row
            openplaten::WireNode s1{};
            s1.kind       = openplaten::WireNodeKind::Row;
            s1.parent_idx = 0;
            CHECK(push_node(s1));

            // 2: CPU Label
            openplaten::WireNode s2{};
            s2.kind       = openplaten::WireNodeKind::Label;
            s2.parent_idx = 1;
            CHECK(s2.text.assign("CPU"));
            s2.font_size  = 14u;
            CHECK(push_node(s2));

            // 3: CPU value Label
            openplaten::WireNode s3{};
            s3.kind       = openplaten::WireNodeKind::Label;
            s3.parent_idx = 1;
            CHECK(s3.id.assign("sys_cpu_lbl"));
            CHECK(s3.text.assign("38%"));
            s3.font_size  = 20u;
            s3.fg_rgb     = 0x38BDF8u;
            CHECK(push_node(s3));

            // 4: CPU Bar
            openplaten::WireNode s4{};
            s4.kind       = openplaten::WireNodeKind::Bar;
            s4.parent_idx = 0;
            CHECK(s4.id.assign("sys_cpu_bar"));
            s4.h_px       = 14u;
            s4.min_value  = 0;
            s4.max_value  = 100;
            s4.value      = 38;
            s4.fg_rgb     = 0x38BDF8u;
            CHECK(push_node(s4));

            // 5: RAM header Row
            openplaten::WireNode s5{};
            s5.kind       = openplaten::WireNodeKind::Row;
            s5.parent_idx = 0;
            CHECK(push_node(s5));

            // 6: RAM value Label
            openplaten::WireNode s6{};
            s6.kind       = openplaten::WireNodeKind::Label;
            s6.parent_idx = 5;
            CHECK(s6.id.assign("sys_ram_lbl"));
            CHECK(s6.text.assign("64%"));
            s6.font_size  = 20u;
            s6.fg_rgb     = 0x10B981u;
            CHECK(push_node(s6));

            // 7: RAM Bar
            openplaten::WireNode s7{};
            s7.kind       = openplaten::WireNodeKind::Bar;
            s7.parent_idx = 0;
            CHECK(s7.id.assign("sys_ram_bar"));
            s7.h_px       = 14u;
            s7.min_value  = 0;
            s7.max_value  = 100;
            s7.value      = 64;
            s7.fg_rgb     = 0x10B981u;
            CHECK(push_node(s7));

            CHECK(tab.widgets.push_back(w));
        }

        doc_src.tabs.len = 1u;
    }

    size_t enc_len = 0;
    CHECK(openplaten::encode_wire_scene_document(doc_src, enc, enc_len) == openplaten::CborError::Ok);
    CHECK(enc_len > 0u && enc_len < openplaten::kMaxSceneBytes);
    CHECK(openplaten::decode_wire_scene_document({enc.data(), enc_len}, doc_dec) == openplaten::CborError::Ok);

    CHECK(doc_dec.tabs.size() == 1u);
    CHECK(doc_dec.tabs[0].widgets.size() == 3u);
    CHECK(doc_dec.tabs[0].composite_node_count == 25u);
    CHECK(doc_dec.tabs[0].widgets[0].node_offset == 0u && doc_dec.tabs[0].widgets[0].node_count == 8u);
    CHECK(doc_dec.tabs[0].widgets[1].node_offset == 8u && doc_dec.tabs[0].widgets[1].node_count == 9u);
    CHECK(doc_dec.tabs[0].widgets[2].node_offset == 17u && doc_dec.tabs[0].widgets[2].node_count == 8u);

    // Spot-check decoded node fields across all 3 composites
    const openplaten::WireNode* vol_slider = doc_dec.find_composite_node("vol_master_slider");
    CHECK(vol_slider != nullptr && vol_slider->kind == openplaten::WireNodeKind::Slider &&
          vol_slider->vertical && vol_slider->grow == 1u && vol_slider->w_px == 24u &&
          vol_slider->min_value == 0 && vol_slider->max_value == 1000 && vol_slider->value == 750);
    const openplaten::WireNode* media_art = doc_dec.find_composite_node("media_art");
    CHECK(media_art != nullptr && media_art->kind == openplaten::WireNodeKind::Image &&
          media_art->w_px == 84u && media_art->h_px == 84u && media_art->img_hash16 == h_art_init);
    const openplaten::WireNode* media_play = doc_dec.find_composite_node("media_play");
    CHECK(media_play != nullptr && media_play->img_hash16 == h_play_ico && media_play->grow == 2u);
    const openplaten::WireNode* cpu_bar = doc_dec.find_composite_node("sys_cpu_bar");
    CHECK(cpu_bar != nullptr && cpu_bar->kind == openplaten::WireNodeKind::Bar &&
          cpu_bar->value == 38 && cpu_bar->max_value == 100);

    // 5B. Commit scene & test live WidgetPatch mutating composite sub-nodes!
    openplaten::TransactionalSceneReceiver scene_rx{slot_a, slot_b, staging};
    const auto sha = openplaten::sha256({enc.data(), enc_len});
    CHECK(scene_rx.on_scene_begin(openplaten::SceneBegin{10u, static_cast<uint32_t>(enc_len), sha}) ==
          openplaten::SceneResult::Ok);
    static openplaten::SceneChunk sc{};
    sc.reset();
    sc.rev    = 10u;
    sc.offset = 0u;
    CHECK(sc.data.assign({enc.data(), enc_len}));
    CHECK(scene_rx.on_scene_chunk(sc) == openplaten::SceneResult::Ok);
    CHECK(scene_rx.on_scene_commit(openplaten::SceneCommit{10u}) == openplaten::SceneResult::Ok);

    // Patch Label.text, Slider.value, Bar.value, Image.img_hash16 swap, Button.active/bg/enabled
    patch.reset();
    patch.base_rev  = 10u;
    patch.patch_seq = 1u;
    {
        openplaten::WidgetDelta d_lbl{};
        CHECK(d_lbl.widget_id.assign("media_title"));
        d_lbl.label  = openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated("Outro");
        d_lbl.fg_rgb = 0x38BDF8u;
        CHECK(patch.deltas.push_back(d_lbl));

        openplaten::WidgetDelta d_sl{};
        CHECK(d_sl.widget_id.assign("vol_master_slider"));
        d_sl.value = 420;
        CHECK(patch.deltas.push_back(d_sl));

        openplaten::WidgetDelta d_bar{};
        CHECK(d_bar.widget_id.assign("sys_cpu_bar"));
        d_bar.value  = 87;
        d_bar.fg_rgb = 0xEF4444u;
        CHECK(patch.deltas.push_back(d_bar));

        openplaten::WidgetDelta d_img{};
        CHECK(d_img.widget_id.assign("media_art"));
        d_img.img_hash16 = h_art_next;
        CHECK(patch.deltas.push_back(d_img));

        openplaten::WidgetDelta d_btn{};
        CHECK(d_btn.widget_id.assign("vol_master_mute"));
        d_btn.active  = true;
        d_btn.bg_rgb  = 0xDC2626u;
        d_btn.enabled = false;
        d_btn.visible = true;
        CHECK(patch.deltas.push_back(d_btn));
    }
    size_t applied = 0;
    CHECK(scene_rx.apply_widget_patch(patch, &applied) == openplaten::SceneResult::Ok);
    CHECK(applied == 5u);

    const openplaten::WireSceneDocument* active = scene_rx.active_scene();
    CHECK(active != nullptr);
    CHECK(active->find_composite_node("media_title")->text.view() == "Outro");
    CHECK(active->find_composite_node("media_title")->fg_rgb == std::optional<uint32_t>{0x38BDF8u});
    CHECK(active->find_composite_node("vol_master_slider")->value == 420);
    CHECK(active->find_composite_node("sys_cpu_bar")->value == 87);
    CHECK(active->find_composite_node("sys_cpu_bar")->fg_rgb == std::optional<uint32_t>{0xEF4444u});
    CHECK(active->find_composite_node("media_art")->img_hash16 == h_art_next);
    CHECK(active->find_composite_node("vol_master_mute")->active == true);
    CHECK(active->find_composite_node("vol_master_mute")->bg_rgb == std::optional<uint32_t>{0xDC2626u});
    CHECK(active->find_composite_node("vol_master_mute")->enabled == false);

    // Clear Image.img_hash16 via all-zero [0; 16] sentinel in WidgetPatch!
    patch.reset();
    patch.base_rev  = 10u;
    patch.patch_seq = 2u;
    {
        openplaten::WidgetDelta d_clr{};
        CHECK(d_clr.widget_id.assign("media_art"));
        d_clr.img_hash16 = std::array<uint8_t, 16>{};
        CHECK(patch.deltas.push_back(d_clr));
    }
    CHECK(scene_rx.apply_widget_patch(patch, &applied) == openplaten::SceneResult::Ok);
    CHECK(applied == 1u);
    CHECK(!scene_rx.active_scene()->find_composite_node("media_art")->img_hash16.has_value());

    // 5C. Negative validation tests via raw CBOR wire payloads!
    auto build_single_widget_scene = [&](uint8_t widget_kind,
                                         bool include_key14,
                                         auto&& write_nodes_fn) noexcept -> size_t {
        openplaten::CborWriter w(enc, openplaten::kMaxSceneBytes);
        (void)w.write_map_header(6);
        (void)w.write_uint(0); (void)w.write_uint(1);
        (void)w.write_uint(1); (void)w.write_uint(1);
        (void)w.write_uint(2); (void)w.write_uint(1024);
        (void)w.write_uint(3); (void)w.write_uint(600);
        (void)w.write_uint(4); (void)w.write_uint(500);
        (void)w.write_uint(5); (void)w.write_array_header(1);
        // Tab
        (void)w.write_map_header(5);
        (void)w.write_uint(0); (void)w.write_text("t0");
        (void)w.write_uint(1); (void)w.write_text("T0");
        (void)w.write_uint(2); (void)w.write_uint(4);
        (void)w.write_uint(3); (void)w.write_uint(3);
        (void)w.write_uint(4); (void)w.write_array_header(1);
        // Widget
        (void)w.write_map_header(include_key14 ? 10u : 9u);
        (void)w.write_uint(0); (void)w.write_text("w0");
        (void)w.write_uint(1); (void)w.write_uint(widget_kind);
        (void)w.write_uint(2); (void)w.write_uint(0);
        (void)w.write_uint(3); (void)w.write_uint(0);
        (void)w.write_uint(4); (void)w.write_uint(2);
        (void)w.write_uint(5); (void)w.write_uint(2);
        (void)w.write_uint(6); (void)w.write_text("Card");
        (void)w.write_uint(8); (void)w.write_uint(0x0F172Au);
        (void)w.write_uint(9); (void)w.write_uint(0xF8FAFCu);
        if (include_key14) {
            (void)w.write_uint(14);
            write_nodes_fn(w);
        }
        return w.size();
    };

    // (1) Empty composite (0 nodes) -> rejected
    {
        const size_t n = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(0);
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n}, doc_dec) ==
              openplaten::CborError::InvalidLength);
    }

    // (2) Composite missing key 14 entirely -> rejected
    {
        const size_t n = build_single_widget_scene(5u, false, [](openplaten::CborWriter&) {});
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n}, doc_dec) ==
              openplaten::CborError::MissingRequiredField);
    }

    // (3) Key 14 on non-composite widget (Button = 0) -> rejected
    {
        const size_t n = build_single_widget_scene(0u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(1);
            (void)w.write_uint(0); (void)w.write_uint(0);
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n}, doc_dec) ==
              openplaten::CborError::OutOfRange);
    }

    // (4) parent_idx >= self_idx (node 1 references self = 1) -> rejected
    {
        const size_t n = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(2);
            (void)w.write_map_header(1);
            (void)w.write_uint(0); (void)w.write_uint(1);  // Col root
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(4);  // Label
            (void)w.write_uint(1); (void)w.write_int(1);   // INVALID self parent!
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n}, doc_dec) ==
              openplaten::CborError::OutOfRange);
    }

    // (5) Root node 0 with parent_idx != -1 -> rejected
    {
        const size_t n = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(1);
            (void)w.write_uint(1); (void)w.write_int(0);  // INVALID root parent!
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n}, doc_dec) ==
              openplaten::CborError::OutOfRange);
    }

    // (6) Non-container parent (Label node 1 used as parent of node 2) -> rejected
    {
        const size_t n = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(3);
            (void)w.write_map_header(1);
            (void)w.write_uint(0); (void)w.write_uint(1);  // 0: Col
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(4);  // 1: Label
            (void)w.write_uint(1); (void)w.write_int(0);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(4);  // 2: Label under Label!
            (void)w.write_uint(1); (void)w.write_int(1);
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n}, doc_dec) ==
              openplaten::CborError::OutOfRange);
    }

    // (7) Exact max depth 6 ACCEPTED; depth 7 REJECTED!
    {
        // Depth 6: 0(Col) -> 1(Row) -> 2(Col) -> 3(Row) -> 4(Col) -> 5(Row) -> 6(Label)
        const size_t n_ok = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(7);
            (void)w.write_map_header(1);
            (void)w.write_uint(0); (void)w.write_uint(1);
            for (int i = 1; i < 6; ++i) {
                (void)w.write_map_header(2);
                (void)w.write_uint(0); (void)w.write_uint(static_cast<uint64_t>(i & 1));
                (void)w.write_uint(1); (void)w.write_int(i - 1);
            }
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(4);
            (void)w.write_uint(1); (void)w.write_int(5);
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_ok}, doc_dec) == openplaten::CborError::Ok);

        // Depth 7: 0(Col) -> ... -> 6(Col) -> 7(Label)
        const size_t n_deep = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(8);
            (void)w.write_map_header(1);
            (void)w.write_uint(0); (void)w.write_uint(1);
            for (int i = 1; i < 7; ++i) {
                (void)w.write_map_header(2);
                (void)w.write_uint(0); (void)w.write_uint(static_cast<uint64_t>(i & 1));
                (void)w.write_uint(1); (void)w.write_int(i - 1);
            }
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(4);
            (void)w.write_uint(1); (void)w.write_int(6);
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_deep}, doc_dec) ==
              openplaten::CborError::OutOfRange);
    }

    // (8) > 24 nodes (25 nodes) -> rejected
    {
        const size_t n = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(25);
            (void)w.write_map_header(1);
            (void)w.write_uint(0); (void)w.write_uint(1);
            for (size_t i = 1; i < 25u; ++i) {
                (void)w.write_map_header(2);
                (void)w.write_uint(0); (void)w.write_uint(7);  // Spacer
                (void)w.write_uint(1); (void)w.write_int(0);
            }
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n}, doc_dec) ==
              openplaten::CborError::InvalidLength);
    }

    // (9) Bad bg_rgb, bad gap_px, bad pad_px, bad font_size, min > max, embedded NUL, all-zero img_hash16
    {
        // Bad bg_rgb (> 0x00FFFFFF)
        const size_t n_rgb = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(1);
            (void)w.write_uint(4); (void)w.write_uint(0x01000000u);
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_rgb}, doc_dec) ==
              openplaten::CborError::OutOfRange);

        // Bad gap_px (> 64)
        const size_t n_gap = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(1);
            (void)w.write_uint(9); (void)w.write_uint(65);
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_gap}, doc_dec) ==
              openplaten::CborError::OutOfRange);

        // Bad pad_px (> 64)
        const size_t n_pad = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(1);
            (void)w.write_uint(10); (void)w.write_uint(65);
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_pad}, doc_dec) ==
              openplaten::CborError::OutOfRange);

        // Bad font_size (18 not in {0, 14, 16, 20, 24, 32})
        const size_t n_fs = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(4);
            (void)w.write_uint(11); (void)w.write_uint(18);
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_fs}, doc_dec) ==
              openplaten::CborError::OutOfRange);

        // min_value > max_value
        const size_t n_mm = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(3);
            (void)w.write_uint(0); (void)w.write_uint(3);
            (void)w.write_uint(14); (void)w.write_int(100);
            (void)w.write_uint(15); (void)w.write_int(50);
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_mm}, doc_dec) ==
              openplaten::CborError::OutOfRange);

        // Embedded NUL in text
        const size_t n_nul = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(4);
            (void)w.write_uint(3);
            const char bad_txt[] = {'o', 'k', '\0', '!'};
            (void)w.write_text(std::string_view(bad_txt, 4u));
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_nul}, doc_dec) ==
              openplaten::CborError::InvalidUtf8);

        // All-zero [0; 16] img_hash16 on wire -> decoded as std::nullopt!
        const size_t n_zero_img = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(5);
            (void)w.write_uint(16);
            const std::array<uint8_t, 16> zeros{};
            (void)w.write_bytes(zeros);
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_zero_img}, doc_dec) ==
              openplaten::CborError::Ok);
        CHECK(!doc_dec.tabs[0].composite_nodes[0].img_hash16.has_value());

        // Duplicate sub-node ID colliding with top-level widget ID ("w0") -> DuplicateKey
        const size_t n_dup = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(4);
            (void)w.write_uint(2); (void)w.write_text("w0");
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_dup}, doc_dec) ==
              openplaten::CborError::DuplicateKey);

        // Embedded NUL in sub-node `id` -> InvalidUtf8
        const size_t n_nul_id = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(4);
            (void)w.write_uint(2);
            const char bad_id[] = {'i', 'd', '\0', '1'};
            (void)w.write_text(std::string_view(bad_id, 4u));
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_nul_id}, doc_dec) ==
              openplaten::CborError::InvalidUtf8);

        // Single-sided min_value <= 1000 retains default max_value = 1000 (0..1000 parity!)
        const size_t n_min_250 = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(3);   // Slider
            (void)w.write_uint(14); (void)w.write_int(250); // min_value only (<= 1000)
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_min_250}, doc_dec) ==
              openplaten::CborError::Ok);
        CHECK(doc_dec.tabs[0].composite_nodes[0].min_value == 250 &&
              doc_dec.tabs[0].composite_nodes[0].max_value == 1000);

        // Single-sided min_value > 1000 resolves max_value = min_value (Ok!)
        const size_t n_min_only = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(3);    // Slider
            (void)w.write_uint(14); (void)w.write_int(1250); // min_value only (> 1000)
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_min_only}, doc_dec) ==
              openplaten::CborError::Ok);
        CHECK(doc_dec.tabs[0].composite_nodes[0].min_value == 1250 &&
              doc_dec.tabs[0].composite_nodes[0].max_value == 1250);

        // Single-sided max_value < 0 resolves min_value = max_value (Ok!)
        const size_t n_max_only = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(6);   // Bar
            (void)w.write_uint(15); (void)w.write_int(-25); // max_value only (< 0)
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_max_only}, doc_dec) ==
              openplaten::CborError::Ok);
        CHECK(doc_dec.tabs[0].composite_nodes[0].min_value == -25 &&
              doc_dec.tabs[0].composite_nodes[0].max_value == -25);

        // Single-sided min_value == INT32_MAX resolves max_value == INT32_MAX without UB
        const size_t n_intmax = build_single_widget_scene(5u, true, [](openplaten::CborWriter& w) {
            (void)w.write_array_header(1);
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(3);
            (void)w.write_uint(14); (void)w.write_int(2147483647);
        });
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n_intmax}, doc_dec) ==
              openplaten::CborError::Ok);
        CHECK(doc_dec.tabs[0].composite_nodes[0].min_value == 2147483647 &&
              doc_dec.tabs[0].composite_nodes[0].max_value == 2147483647);
    }

    // (10) Rollback of tab.composite_node_count & doc state on failed mid-tab decode!
    {
        // First populate doc_dec with a valid composite scene (25 nodes)
        CHECK(openplaten::encode_wire_scene_document(doc_src, enc, enc_len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_wire_scene_document({enc.data(), enc_len}, doc_dec) == openplaten::CborError::Ok);
        CHECK(doc_dec.tabs[0].composite_node_count == 25u);

        // Build a 2-widget tab where widget 0 succeeds (4 nodes) and widget 1 fails validation!
        openplaten::CborWriter w(enc, openplaten::kMaxSceneBytes);
        (void)w.write_map_header(6);
        (void)w.write_uint(0); (void)w.write_uint(1);
        (void)w.write_uint(1); (void)w.write_uint(99);
        (void)w.write_uint(2); (void)w.write_uint(1024);
        (void)w.write_uint(3); (void)w.write_uint(600);
        (void)w.write_uint(4); (void)w.write_uint(500);
        (void)w.write_uint(5); (void)w.write_array_header(1);
        (void)w.write_map_header(5);
        (void)w.write_uint(0); (void)w.write_text("t0");
        (void)w.write_uint(1); (void)w.write_text("T0");
        (void)w.write_uint(2); (void)w.write_uint(4);
        (void)w.write_uint(3); (void)w.write_uint(3);
        (void)w.write_uint(4); (void)w.write_array_header(2);
        // Widget 0: valid 4-node composite
        (void)w.write_map_header(10);
        (void)w.write_uint(0); (void)w.write_text("w0");
        (void)w.write_uint(1); (void)w.write_uint(5);
        (void)w.write_uint(2); (void)w.write_uint(0);
        (void)w.write_uint(3); (void)w.write_uint(0);
        (void)w.write_uint(4); (void)w.write_uint(1);
        (void)w.write_uint(5); (void)w.write_uint(1);
        (void)w.write_uint(6); (void)w.write_text("W0");
        (void)w.write_uint(8); (void)w.write_uint(0x0F172Au);
        (void)w.write_uint(9); (void)w.write_uint(0xF8FAFCu);
        (void)w.write_uint(14); (void)w.write_array_header(4);
        (void)w.write_map_header(1); (void)w.write_uint(0); (void)w.write_uint(1);
        for (int j = 0; j < 3; ++j) {
            (void)w.write_map_header(2);
            (void)w.write_uint(0); (void)w.write_uint(7);
            (void)w.write_uint(1); (void)w.write_int(0);
        }
        // Widget 1: invalid composite (node 1 parent_idx == 1)
        (void)w.write_map_header(10);
        (void)w.write_uint(0); (void)w.write_text("w1");
        (void)w.write_uint(1); (void)w.write_uint(5);
        (void)w.write_uint(2); (void)w.write_uint(1);
        (void)w.write_uint(3); (void)w.write_uint(0);
        (void)w.write_uint(4); (void)w.write_uint(1);
        (void)w.write_uint(5); (void)w.write_uint(1);
        (void)w.write_uint(6); (void)w.write_text("W1");
        (void)w.write_uint(8); (void)w.write_uint(0x0F172Au);
        (void)w.write_uint(9); (void)w.write_uint(0xF8FAFCu);
        (void)w.write_uint(14); (void)w.write_array_header(2);
        (void)w.write_map_header(1); (void)w.write_uint(0); (void)w.write_uint(1);
        (void)w.write_map_header(2); (void)w.write_uint(0); (void)w.write_uint(4);
        (void)w.write_uint(1); (void)w.write_int(1);

        CHECK(openplaten::decode_wire_scene_document(w.written(), doc_dec) == openplaten::CborError::OutOfRange);
        CHECK(doc_dec.tabs.empty());
        CHECK(doc_dec.tabs.items[0].composite_node_count == 0u);
    }

    // (11) Tab cumulative composite node cap: 96 OK vs 97 rejected!
    {
        auto build_tab_with_n_nodes = [&](size_t extra_widget_nodes) noexcept -> size_t {
            const size_t n_widgets = 4u + (extra_widget_nodes > 0u ? 1u : 0u);
            openplaten::CborWriter w(enc, openplaten::kMaxSceneBytes);
            (void)w.write_map_header(6);
            (void)w.write_uint(0); (void)w.write_uint(1);
            (void)w.write_uint(1); (void)w.write_uint(11);
            (void)w.write_uint(2); (void)w.write_uint(1024);
            (void)w.write_uint(3); (void)w.write_uint(600);
            (void)w.write_uint(4); (void)w.write_uint(500);
            (void)w.write_uint(5); (void)w.write_array_header(1);
            (void)w.write_map_header(5);
            (void)w.write_uint(0); (void)w.write_text("cap");
            (void)w.write_uint(1); (void)w.write_text("Cap");
            (void)w.write_uint(2); (void)w.write_uint(6);
            (void)w.write_uint(3); (void)w.write_uint(2);
            (void)w.write_uint(4); (void)w.write_array_header(n_widgets);
            for (size_t wi = 0; wi < n_widgets; ++wi) {
                const size_t cnt = (wi < 4u) ? 24u : extra_widget_nodes;
                char wid[16]{};
                std::snprintf(wid, sizeof(wid), "c_%zu", wi);
                (void)w.write_map_header(10);
                (void)w.write_uint(0); (void)w.write_text(wid);
                (void)w.write_uint(1); (void)w.write_uint(5);
                (void)w.write_uint(2); (void)w.write_uint(wi);
                (void)w.write_uint(3); (void)w.write_uint(0);
                (void)w.write_uint(4); (void)w.write_uint(1);
                (void)w.write_uint(5); (void)w.write_uint(1);
                (void)w.write_uint(6); (void)w.write_text("C");
                (void)w.write_uint(8); (void)w.write_uint(0x0F172Au);
                (void)w.write_uint(9); (void)w.write_uint(0xF8FAFCu);
                (void)w.write_uint(14); (void)w.write_array_header(cnt);
                (void)w.write_map_header(1); (void)w.write_uint(0); (void)w.write_uint(1);
                for (size_t j = 1; j < cnt; ++j) {
                    (void)w.write_map_header(2);
                    (void)w.write_uint(0); (void)w.write_uint(7);
                    (void)w.write_uint(1); (void)w.write_int(0);
                }
            }
            return w.size();
        };

        const size_t n96 = build_tab_with_n_nodes(0u);
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n96}, doc_dec) == openplaten::CborError::Ok);
        CHECK(doc_dec.tabs[0].composite_node_count == 96u);

        const size_t n97 = build_tab_with_n_nodes(1u);
        CHECK(openplaten::decode_wire_scene_document({enc.data(), n97}, doc_dec) ==
              openplaten::CborError::InvalidLength);
        CHECK(doc_dec.tabs.empty());
        CHECK(doc_dec.tabs.items[0].composite_node_count == 0u);
    }

    // (12) Duplicate sub-node IDs: same-tab AND cross-tab rejected with DuplicateKey!
    {
        // Same-tab duplicate across two composite widgets
        openplaten::CborWriter w_same(enc, openplaten::kMaxSceneBytes);
        (void)w_same.write_map_header(6);
        (void)w_same.write_uint(0); (void)w_same.write_uint(1);
        (void)w_same.write_uint(1); (void)w_same.write_uint(12);
        (void)w_same.write_uint(2); (void)w_same.write_uint(1024);
        (void)w_same.write_uint(3); (void)w_same.write_uint(600);
        (void)w_same.write_uint(4); (void)w_same.write_uint(500);
        (void)w_same.write_uint(5); (void)w_same.write_array_header(1);
        (void)w_same.write_map_header(5);
        (void)w_same.write_uint(0); (void)w_same.write_text("t0");
        (void)w_same.write_uint(1); (void)w_same.write_text("T0");
        (void)w_same.write_uint(2); (void)w_same.write_uint(4);
        (void)w_same.write_uint(3); (void)w_same.write_uint(2);
        (void)w_same.write_uint(4); (void)w_same.write_array_header(2);
        for (size_t wi = 0; wi < 2u; ++wi) {
            (void)w_same.write_map_header(10);
            (void)w_same.write_uint(0); (void)w_same.write_text(wi == 0u ? "c0" : "c1");
            (void)w_same.write_uint(1); (void)w_same.write_uint(5);
            (void)w_same.write_uint(2); (void)w_same.write_uint(wi);
            (void)w_same.write_uint(3); (void)w_same.write_uint(0);
            (void)w_same.write_uint(4); (void)w_same.write_uint(1);
            (void)w_same.write_uint(5); (void)w_same.write_uint(1);
            (void)w_same.write_uint(6); (void)w_same.write_text("C");
            (void)w_same.write_uint(8); (void)w_same.write_uint(0x0F172Au);
            (void)w_same.write_uint(9); (void)w_same.write_uint(0xF8FAFCu);
            (void)w_same.write_uint(14); (void)w_same.write_array_header(2);
            (void)w_same.write_map_header(1); (void)w_same.write_uint(0); (void)w_same.write_uint(1);
            (void)w_same.write_map_header(3);
            (void)w_same.write_uint(0); (void)w_same.write_uint(4);
            (void)w_same.write_uint(1); (void)w_same.write_int(0);
            (void)w_same.write_uint(2); (void)w_same.write_text("dup_sub");
        }
        CHECK(openplaten::decode_wire_scene_document(w_same.written(), doc_dec) ==
              openplaten::CborError::DuplicateKey);

        // Cross-tab duplicate sub-node ID across tab 0 and tab 1
        openplaten::CborWriter w_cross(enc, openplaten::kMaxSceneBytes);
        (void)w_cross.write_map_header(6);
        (void)w_cross.write_uint(0); (void)w_cross.write_uint(1);
        (void)w_cross.write_uint(1); (void)w_cross.write_uint(13);
        (void)w_cross.write_uint(2); (void)w_cross.write_uint(1024);
        (void)w_cross.write_uint(3); (void)w_cross.write_uint(600);
        (void)w_cross.write_uint(4); (void)w_cross.write_uint(500);
        (void)w_cross.write_uint(5); (void)w_cross.write_array_header(2);
        for (size_t ti = 0; ti < 2u; ++ti) {
            (void)w_cross.write_map_header(5);
            (void)w_cross.write_uint(0); (void)w_cross.write_text(ti == 0u ? "t0" : "t1");
            (void)w_cross.write_uint(1); (void)w_cross.write_text(ti == 0u ? "T0" : "T1");
            (void)w_cross.write_uint(2); (void)w_cross.write_uint(4);
            (void)w_cross.write_uint(3); (void)w_cross.write_uint(2);
            (void)w_cross.write_uint(4); (void)w_cross.write_array_header(1);
            (void)w_cross.write_map_header(10);
            (void)w_cross.write_uint(0); (void)w_cross.write_text(ti == 0u ? "c0" : "c1");
            (void)w_cross.write_uint(1); (void)w_cross.write_uint(5);
            (void)w_cross.write_uint(2); (void)w_cross.write_uint(0);
            (void)w_cross.write_uint(3); (void)w_cross.write_uint(0);
            (void)w_cross.write_uint(4); (void)w_cross.write_uint(1);
            (void)w_cross.write_uint(5); (void)w_cross.write_uint(1);
            (void)w_cross.write_uint(6); (void)w_cross.write_text("C");
            (void)w_cross.write_uint(8); (void)w_cross.write_uint(0x0F172Au);
            (void)w_cross.write_uint(9); (void)w_cross.write_uint(0xF8FAFCu);
            (void)w_cross.write_uint(14); (void)w_cross.write_array_header(2);
            (void)w_cross.write_map_header(1); (void)w_cross.write_uint(0); (void)w_cross.write_uint(1);
            (void)w_cross.write_map_header(3);
            (void)w_cross.write_uint(0); (void)w_cross.write_uint(2);
            (void)w_cross.write_uint(1); (void)w_cross.write_int(0);
            (void)w_cross.write_uint(2); (void)w_cross.write_text("shared_sub_id");
        }
        CHECK(openplaten::decode_wire_scene_document(w_cross.written(), doc_dec) ==
              openplaten::CborError::DuplicateKey);
    }

    // (13) Composite Image & Button sub-node asset pin / swap / clear / unpin lifecycle!
    {
        static std::array<uint8_t, 2048> comp_asset_pool{};
        openplaten::RefCountedAssetCache comp_cache{comp_asset_pool};
        openplaten::AssetReceiver comp_asset_rx{comp_cache};

        auto upload_comp_img = [&](uint8_t seed, std::array<uint8_t, 16>& out_h16) noexcept -> bool {
            constexpr uint16_t w = 8u;
            constexpr uint16_t h = 8u;
            constexpr uint16_t stride = 16u;
            constexpr size_t total = openplaten::kLvglImageHeaderSize + h * stride;
            std::array<uint8_t, total> img{};
            img[0] = openplaten::kLvglImageMagic;
            img[1] = openplaten::kLvglCfRgb565;
            img[4] = static_cast<uint8_t>(w & 0xFFu);
            img[6] = static_cast<uint8_t>(h & 0xFFu);
            img[8] = static_cast<uint8_t>(stride & 0xFFu);
            for (size_t i = openplaten::kLvglImageHeaderSize; i < total; ++i) {
                img[i] = static_cast<uint8_t>(seed + (i & 0x0Fu));
            }
            const auto sha = openplaten::sha256(img);
            std::memcpy(out_h16.data(), sha.data(), 16u);
            uint32_t next_off = 0;
            openplaten::AssetPutStart st{out_h16, openplaten::AssetFormat::Rgb565, w, h,
                                  static_cast<uint32_t>(total), openplaten::AssetTarget::Psram, sha};
            if (comp_asset_rx.on_put_start(st, next_off) != openplaten::AssetError::Ok) return false;
            static openplaten::AssetPutChunk ch{};
            ch.reset();
            ch.hash16 = out_h16;
            ch.offset = 0u;
            if (!ch.data.assign(img)) return false;
            if (comp_asset_rx.on_put_chunk(ch, next_off) != openplaten::AssetError::Ok) return false;
            uint32_t committed = 0;
            return comp_asset_rx.on_put_commit(openplaten::AssetPutCommit{out_h16}, committed) ==
                   openplaten::AssetError::Ok;
        };

        std::array<uint8_t, 16> h_a{}, h_b{}, h_c{};
        CHECK(upload_comp_img(0x11u, h_a));
        CHECK(upload_comp_img(0x22u, h_b));
        CHECK(upload_comp_img(0x33u, h_c));

        // Build scene with composite Image (h_a) + Button (h_a shared!) + Button (h_b)
        doc_src.reset();
        doc_src.revision = 20u;
        doc_src.screen_w = 1024u;
        doc_src.screen_h = 600u;
        {
            openplaten::WireTab& tab = doc_src.tabs.items[0];
            tab.reset();
            CHECK(tab.id.assign("comp_assets"));
            CHECK(tab.title.assign("Assets"));
            tab.cols = 4u;
            tab.rows = 2u;

            openplaten::WireWidget w{};
            w.reset();
            CHECK(w.id.assign("comp_card"));
            w.kind        = openplaten::WireWidgetKind::Composite;
            w.col         = 0u;
            w.row         = 0u;
            w.col_span    = 4u;
            w.row_span    = 2u;
            CHECK(w.label.assign("Media"));
            w.bg_rgb      = 0x0F172Au;
            w.fg_rgb      = 0xF8FAFCu;
            w.node_offset = 0u;
            w.node_count  = 4u;

            openplaten::WireNode r0{};
            r0.kind = openplaten::WireNodeKind::Row;
            tab.composite_nodes[tab.composite_node_count++] = r0;

            openplaten::WireNode img1{};
            img1.kind       = openplaten::WireNodeKind::Image;
            img1.parent_idx = 0;
            CHECK(img1.id.assign("sub_img"));
            img1.img_hash16 = h_a;
            tab.composite_nodes[tab.composite_node_count++] = img1;

            openplaten::WireNode btn1{};
            btn1.kind       = openplaten::WireNodeKind::Button;
            btn1.parent_idx = 0;
            CHECK(btn1.id.assign("sub_btn_1"));
            btn1.img_hash16 = h_a;  // Shares h_a with sub_img!
            tab.composite_nodes[tab.composite_node_count++] = btn1;

            openplaten::WireNode btn2{};
            btn2.kind       = openplaten::WireNodeKind::Button;
            btn2.parent_idx = 0;
            CHECK(btn2.id.assign("sub_btn_2"));
            btn2.img_hash16 = h_b;
            tab.composite_nodes[tab.composite_node_count++] = btn2;

            CHECK(tab.widgets.push_back(w));
            doc_src.tabs.len = 1u;
        }

        size_t comp_len = 0;
        CHECK(openplaten::encode_wire_scene_document(doc_src, enc, comp_len) == openplaten::CborError::Ok);
        const auto comp_sha = openplaten::sha256({enc.data(), comp_len});
        CHECK(scene_rx.on_scene_begin(openplaten::SceneBegin{20u, static_cast<uint32_t>(comp_len), comp_sha}) ==
              openplaten::SceneResult::Ok);
        sc.reset();
        sc.rev    = 20u;
        sc.offset = 0u;
        CHECK(sc.data.assign({enc.data(), comp_len}));
        CHECK(scene_rx.on_scene_chunk(sc) == openplaten::SceneResult::Ok);
        CHECK(scene_rx.on_scene_commit(openplaten::SceneCommit{20u}) == openplaten::SceneResult::Ok);

        {
            SimulatedSceneAssetBinder binder{comp_cache};
            binder.render_scene(*scene_rx.active_scene(), 0u);
            const auto sa = comp_cache.find(h_a);
            const auto sb = comp_cache.find(h_b);
            const auto sc_slot = comp_cache.find(h_c);
            CHECK(sa.has_value() && sb.has_value() && sc_slot.has_value());
            CHECK(comp_cache.slot_info(*sa)->ref_count == 2u);
            CHECK(comp_cache.slot_info(*sb)->ref_count == 1u);
            CHECK(comp_cache.slot_info(*sc_slot)->ref_count == 0u);
            CHECK(comp_cache.pinned_count() == 2u);
            CHECK(binder.bound_count() == 3u);

            // Swap sub_img: h_a -> h_c, clear sub_btn_2: h_b -> [0; 16]
            patch.reset();
            patch.base_rev  = 20u;
            patch.patch_seq = 1u;
            {
                openplaten::WidgetDelta d1{};
                CHECK(d1.widget_id.assign("sub_img"));
                d1.img_hash16 = h_c;
                CHECK(patch.deltas.push_back(d1));

                openplaten::WidgetDelta d2{};
                CHECK(d2.widget_id.assign("sub_btn_2"));
                d2.img_hash16 = std::array<uint8_t, 16>{};
                CHECK(patch.deltas.push_back(d2));
            }
            CHECK(scene_rx.apply_widget_patch(patch, &applied) == openplaten::SceneResult::Ok);
            CHECK(applied == 2u);
            binder.apply_dirty_scene(*scene_rx.active_scene());

            CHECK(comp_cache.slot_info(*sa)->ref_count == 1u);  // Still pinned by sub_btn_1
            CHECK(comp_cache.slot_info(*sb)->ref_count == 0u);  // Cleared cleanly
            CHECK(comp_cache.slot_info(*sc_slot)->ref_count == 1u);
            CHECK(comp_cache.pinned_count() == 2u);
            CHECK(binder.bound_count() == 2u);
        }

        // After teardown, ALL composite sub-node asset pins must be 0!
        CHECK(comp_cache.pinned_count() == 0u);
    }

    std::printf("[INFO] sizeof(WireNode)=%zu B, sizeof(WireTab)=%zu B, sizeof(WireSceneDocument)=%zu B\n",
                sizeof(openplaten::WireNode), sizeof(openplaten::WireTab), sizeof(openplaten::WireSceneDocument));
}

// ============================================================================
// 6. Overlay Picker Modal Codec Tests (OverlayShow / OverlayDismiss / OverlaySelect)
// ============================================================================
void test_overlay_messages() noexcept {
    static openplaten::OverlayShow show{};
    static openplaten::OverlayShow decoded_show{};
    static std::array<uint8_t, openplaten::kMaxCborPayload> buf{};

    show.reset();
    CHECK(show.overlay_id.assign("rex_picker"));
    CHECK(show.title.assign("Rex Agents"));
    show.subtitle.emplace();
    CHECK(show.subtitle->assign("Tap an agent to jump"));
    show.timeout_ms = 15000u;

    show.items[0].reset();
    CHECK(show.items[0].id.assign("block:01a2"));
    CHECK(show.items[0].label.assign("codex"));
    show.items[0].sublabel.emplace();
    CHECK(show.items[0].sublabel->assign("Approve deploy?"));
    show.items[0].badge.emplace();
    CHECK(show.items[0].badge->assign("WAIT"));
    show.items[0].accent_rgb = 0x00F59E0Bu;
    show.items[0].disabled   = false;

    show.items[1].reset();
    CHECK(show.items[1].id.assign("block:01a3"));
    CHECK(show.items[1].label.assign("antigravity"));
    show.items[1].sublabel.emplace();
    CHECK(show.items[1].sublabel->assign(""));  // Empty sublabel permitted (0..96)
    show.items[1].disabled = true;
    show.item_count        = 2u;

    // Round-trip OverlayShow envelope
    size_t len = 0u;
    CHECK(openplaten::encode_envelope(
              {9u, 8u, static_cast<uint32_t>(openplaten::MsgType::OverlayShow)},
              show, buf, len) == openplaten::CborError::Ok);
    openplaten::EnvelopeView env{};
    CHECK(openplaten::decode_envelope({buf.data(), len}, env) == openplaten::CborError::Ok);
    CHECK(env.header.typed() == openplaten::MsgType::OverlayShow);
    CHECK(openplaten::decode_payload(env.payload_cbor, decoded_show, 1u) == openplaten::CborError::Ok);
    CHECK(decoded_show.overlay_id == show.overlay_id);
    CHECK(decoded_show.title == show.title);
    CHECK(decoded_show.subtitle == show.subtitle);
    CHECK(decoded_show.item_count == 2u);
    CHECK(decoded_show.timeout_ms == 15000u);
    CHECK(decoded_show.items[0].id.view() == "block:01a2");
    CHECK(decoded_show.items[0].badge.has_value() && decoded_show.items[0].badge->view() == "WAIT");
    CHECK(decoded_show.items[0].accent_rgb == 0x00F59E0Bu);
    CHECK(!decoded_show.items[0].disabled);
    CHECK(decoded_show.items[1].sublabel.has_value() && decoded_show.items[1].sublabel->empty());
    CHECK(decoded_show.items[1].disabled);

    // Worst-case 12 maximal items fit inside kMaxCborPayload (4096 B)
    show.reset();
    std::string_view max64 = "0123456789012345678901234567890123456789012345678901234567890123";
    std::string_view max96 =
        "0123456789012345678901234567890123456789012345678901234567890123"
        "01234567890123456789012345678901";
    std::string_view max16 = "0123456789ABCDEF";
    CHECK(show.overlay_id.assign(max64));
    CHECK(show.title.assign(max64));
    show.subtitle.emplace();
    CHECK(show.subtitle->assign(max96));
    show.timeout_ms = openplaten::kMaxOverlayTimeoutMs;
    for (size_t i = 0; i < openplaten::kMaxOverlayItems; ++i) {
        show.items[i].reset();
        CHECK(show.items[i].id.assign(max64));
        CHECK(show.items[i].label.assign(max64));
        show.items[i].sublabel.emplace();
        CHECK(show.items[i].sublabel->assign(max96));
        show.items[i].badge.emplace();
        CHECK(show.items[i].badge->assign(max16));
        show.items[i].accent_rgb = 0x00FFFFFFu;
        show.items[i].disabled   = (i % 2u) == 1u;
    }
    show.item_count = openplaten::kMaxOverlayItems;
    CHECK(openplaten::encode_envelope(
              {10u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::OverlayShow)},
              show, buf, len) == openplaten::CborError::Ok);
    CHECK(len <= openplaten::kMaxCborPayload);
    CHECK(openplaten::decode_envelope({buf.data(), len}, env) == openplaten::CborError::Ok);
    CHECK(openplaten::decode_payload(env.payload_cbor, decoded_show, 1u) == openplaten::CborError::Ok);
    CHECK(decoded_show.item_count == openplaten::kMaxOverlayItems);
    CHECK(decoded_show.timeout_ms == openplaten::kMaxOverlayTimeoutMs);

    // OverlayDismiss with ID and empty map {}
    {
        openplaten::OverlayDismiss d_id{};
        d_id.overlay_id.emplace();
        CHECK(d_id.overlay_id->assign("rex_picker"));
        CHECK(openplaten::encode_envelope(
                  {11u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::OverlayDismiss)},
                  d_id, buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({buf.data(), len}, env) == openplaten::CborError::Ok);
        openplaten::OverlayDismiss d_dec{};
        CHECK(openplaten::decode_payload(env.payload_cbor, d_dec, 1u) == openplaten::CborError::Ok);
        CHECK(d_dec.overlay_id.has_value() && d_dec.overlay_id->view() == "rex_picker");

        openplaten::OverlayDismiss d_any{};
        CHECK(openplaten::encode_envelope(
                  {12u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::OverlayDismiss)},
                  d_any, buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({buf.data(), len}, env) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_payload(env.payload_cbor, d_dec, 1u) == openplaten::CborError::Ok);
        CHECK(!d_dec.overlay_id.has_value());
    }

    // OverlaySelect encode/decode round-trip and index bound
    {
        openplaten::OverlaySelect sel{};
        CHECK(sel.overlay_id.assign("rex_picker"));
        CHECK(sel.item_id.assign("block:01a2"));
        sel.index = 11u;
        CHECK(openplaten::encode_envelope(
                  {13u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::OverlaySelect)},
                  sel, buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({buf.data(), len}, env) == openplaten::CborError::Ok);
        CHECK(env.header.typed() == openplaten::MsgType::OverlaySelect);
        openplaten::OverlaySelect sel_dec{};
        CHECK(openplaten::decode_payload(env.payload_cbor, sel_dec, 1u) == openplaten::CborError::Ok);
        CHECK(sel_dec.overlay_id.view() == "rex_picker");
        CHECK(sel_dec.item_id.view() == "block:01a2");
        CHECK(sel_dec.index == 11u);

        sel.index = 12u;
        CHECK(openplaten::encode_envelope(
                  {14u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::OverlaySelect)},
                  sel, buf, len) == openplaten::CborError::OutOfRange);
    }

    // Strict rejections: 0 items, 13 items, timeout > 60000, accent_rgb > 0x00FFFFFF,
    // duplicate key, and forward-compat ignore unknown integer key.
    {
        openplaten::CborWriter w_empty(buf);
        (void)w_empty.write_map_header(3);
        (void)w_empty.write_uint(0); (void)w_empty.write_text("ov");
        (void)w_empty.write_uint(1); (void)w_empty.write_text("T");
        (void)w_empty.write_uint(3); (void)w_empty.write_array_header(0);
        CHECK(openplaten::decode_payload(w_empty.written(), decoded_show, 1u) ==
              openplaten::CborError::InvalidLength);

        openplaten::CborWriter w_thirteen(buf);
        (void)w_thirteen.write_map_header(3);
        (void)w_thirteen.write_uint(0); (void)w_thirteen.write_text("ov");
        (void)w_thirteen.write_uint(1); (void)w_thirteen.write_text("T");
        (void)w_thirteen.write_uint(3); (void)w_thirteen.write_array_header(13);
        for (size_t i = 0; i < 13u; ++i) {
            (void)w_thirteen.write_map_header(2);
            (void)w_thirteen.write_uint(0); (void)w_thirteen.write_text("i");
            (void)w_thirteen.write_uint(1); (void)w_thirteen.write_text("L");
        }
        CHECK(openplaten::decode_payload(w_thirteen.written(), decoded_show, 1u) ==
              openplaten::CborError::InvalidLength);

        openplaten::CborWriter w_timeout(buf);
        (void)w_timeout.write_map_header(4);
        (void)w_timeout.write_uint(0); (void)w_timeout.write_text("ov");
        (void)w_timeout.write_uint(1); (void)w_timeout.write_text("T");
        (void)w_timeout.write_uint(3); (void)w_timeout.write_array_header(1);
        (void)w_timeout.write_map_header(2);
        (void)w_timeout.write_uint(0); (void)w_timeout.write_text("i0");
        (void)w_timeout.write_uint(1); (void)w_timeout.write_text("L0");
        (void)w_timeout.write_uint(4); (void)w_timeout.write_uint(60001u);
        CHECK(openplaten::decode_payload(w_timeout.written(), decoded_show, 1u) ==
              openplaten::CborError::OutOfRange);

        openplaten::CborWriter w_rgb(buf);
        (void)w_rgb.write_map_header(3);
        (void)w_rgb.write_uint(0); (void)w_rgb.write_text("ov");
        (void)w_rgb.write_uint(1); (void)w_rgb.write_text("T");
        (void)w_rgb.write_uint(3); (void)w_rgb.write_array_header(1);
        (void)w_rgb.write_map_header(3);
        (void)w_rgb.write_uint(0); (void)w_rgb.write_text("i0");
        (void)w_rgb.write_uint(1); (void)w_rgb.write_text("L0");
        (void)w_rgb.write_uint(4); (void)w_rgb.write_uint(0x01000000u);
        CHECK(openplaten::decode_payload(w_rgb.written(), decoded_show, 1u) ==
              openplaten::CborError::OutOfRange);

        openplaten::CborWriter w_dup(buf);
        (void)w_dup.write_map_header(4);
        (void)w_dup.write_uint(0); (void)w_dup.write_text("ov");
        (void)w_dup.write_uint(0); (void)w_dup.write_text("ov2");
        (void)w_dup.write_uint(1); (void)w_dup.write_text("T");
        (void)w_dup.write_uint(3); (void)w_dup.write_array_header(1);
        (void)w_dup.write_map_header(2);
        (void)w_dup.write_uint(0); (void)w_dup.write_text("i0");
        (void)w_dup.write_uint(1); (void)w_dup.write_text("L0");
        CHECK(openplaten::decode_payload(w_dup.written(), decoded_show, 1u) ==
              openplaten::CborError::DuplicateKey);

        openplaten::CborWriter w_unk(buf);
        (void)w_unk.write_map_header(4);
        (void)w_unk.write_uint(0); (void)w_unk.write_text("ov");
        (void)w_unk.write_uint(1); (void)w_unk.write_text("T");
        (void)w_unk.write_uint(3); (void)w_unk.write_array_header(1);
        (void)w_unk.write_map_header(3);
        (void)w_unk.write_uint(0); (void)w_unk.write_text("i0");
        (void)w_unk.write_uint(1); (void)w_unk.write_text("L0");
        (void)w_unk.write_uint(99); (void)w_unk.write_bool(true);
        (void)w_unk.write_uint(77); (void)w_unk.write_text("future");
        CHECK(openplaten::decode_payload(w_unk.written(), decoded_show, 1u) ==
              openplaten::CborError::Ok);
        CHECK(decoded_show.item_count == 1u && decoded_show.items[0].id.view() == "i0");

        openplaten::CborWriter w_zero_t(buf);
        (void)w_zero_t.write_map_header(4);
        (void)w_zero_t.write_uint(0); (void)w_zero_t.write_text("ov");
        (void)w_zero_t.write_uint(1); (void)w_zero_t.write_text("T");
        (void)w_zero_t.write_uint(3); (void)w_zero_t.write_array_header(1);
        (void)w_zero_t.write_map_header(2);
        (void)w_zero_t.write_uint(0); (void)w_zero_t.write_text("i0");
        (void)w_zero_t.write_uint(1); (void)w_zero_t.write_text("L0");
        (void)w_zero_t.write_uint(4); (void)w_zero_t.write_uint(0u);
        CHECK(openplaten::decode_payload(w_zero_t.written(), decoded_show, 1u) ==
              openplaten::CborError::Ok);
        CHECK(decoded_show.timeout_ms.has_value() && *decoded_show.timeout_ms == 0u);
    }

    // InputKind::ShortClick (8) round-trip and invalid kind (9) rejection
    {
        openplaten::InputEvent ev{};
        ev.event_id       = 42u;
        ev.scene_revision = 7u;
        CHECK(ev.widget_id.assign("btn_rex"));
        ev.kind = openplaten::InputKind::ShortClick;
        CHECK(static_cast<uint8_t>(ev.kind) == 8u);
        CHECK(openplaten::encode_envelope(
                  {15u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::InputEvent)},
                  ev, buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({buf.data(), len}, env) == openplaten::CborError::Ok);
        openplaten::InputEvent ev_dec{};
        CHECK(openplaten::decode_payload(env.payload_cbor, ev_dec, 1u) == openplaten::CborError::Ok);
        CHECK(ev_dec.event_id == 42u);
        CHECK(ev_dec.scene_revision == 7u);
        CHECK(ev_dec.widget_id.view() == "btn_rex");
        CHECK(ev_dec.kind == openplaten::InputKind::ShortClick);

        openplaten::CborWriter w_bad_kind(buf);
        (void)w_bad_kind.write_map_header(4);
        (void)w_bad_kind.write_uint(0); (void)w_bad_kind.write_uint(1u);
        (void)w_bad_kind.write_uint(1); (void)w_bad_kind.write_uint(1u);
        (void)w_bad_kind.write_uint(2); (void)w_bad_kind.write_text("b");
        (void)w_bad_kind.write_uint(3); (void)w_bad_kind.write_uint(9u);
        CHECK(openplaten::decode_payload(w_bad_kind.written(), ev_dec, 1u) ==
              openplaten::CborError::OutOfRange);
    }

    // Cross-language canonical CBOR golden vectors matching Rust minicbor encoding
    {
        // OverlayShow { 0: "rex_picker", 1: "Rex Agents", 2: "Tap",
        //   3: [{ 0: "block:01a2", 1: "codex", 2: "Run?", 3: "WAIT", 4: 0x00F59E0B, 5: false }],
        //   4: 15000 }
        static constexpr uint8_t kRustOverlayShowGolden[] = {
            0xA5u,
            0x00u, 0x6Au, 0x72u, 0x65u, 0x78u, 0x5Fu, 0x70u, 0x69u, 0x63u, 0x6Bu, 0x65u, 0x72u,
            0x01u, 0x6Au, 0x52u, 0x65u, 0x78u, 0x20u, 0x41u, 0x67u, 0x65u, 0x6Eu, 0x74u, 0x73u,
            0x02u, 0x63u, 0x54u, 0x61u, 0x70u,
            0x03u, 0x81u,
            0xA6u,
            0x00u, 0x6Au, 0x62u, 0x6Cu, 0x6Fu, 0x63u, 0x6Bu, 0x3Au, 0x30u, 0x31u, 0x61u, 0x32u,
            0x01u, 0x65u, 0x63u, 0x6Fu, 0x64u, 0x65u, 0x78u,
            0x02u, 0x64u, 0x52u, 0x75u, 0x6Eu, 0x3Fu,
            0x03u, 0x64u, 0x57u, 0x41u, 0x49u, 0x54u,
            0x04u, 0x1Au, 0x00u, 0xF5u, 0x9Eu, 0x0Bu,
            0x05u, 0xF4u,
            0x04u, 0x19u, 0x3Au, 0x98u,
        };
        CHECK(openplaten::decode_payload(kRustOverlayShowGolden, decoded_show, 1u) ==
              openplaten::CborError::Ok);
        CHECK(decoded_show.overlay_id.view() == "rex_picker");
        CHECK(decoded_show.title.view() == "Rex Agents");
        CHECK(decoded_show.subtitle.has_value() && decoded_show.subtitle->view() == "Tap");
        CHECK(decoded_show.item_count == 1u);
        CHECK(decoded_show.items[0].id.view() == "block:01a2");
        CHECK(decoded_show.items[0].label.view() == "codex");
        CHECK(decoded_show.items[0].sublabel.has_value() &&
              decoded_show.items[0].sublabel->view() == "Run?");
        CHECK(decoded_show.items[0].badge.has_value() &&
              decoded_show.items[0].badge->view() == "WAIT");
        CHECK(decoded_show.items[0].accent_rgb == 0x00F59E0Bu);
        CHECK(!decoded_show.items[0].disabled);
        CHECK(decoded_show.timeout_ms == 15000u);

        // OverlaySelect { 0: "rex_picker", 1: "block:01a2", 2: 0 } byte-for-byte vs Rust minicbor
        static constexpr uint8_t kRustOverlaySelectGolden[] = {
            0xA3u,
            0x00u, 0x6Au, 0x72u, 0x65u, 0x78u, 0x5Fu, 0x70u, 0x69u, 0x63u, 0x6Bu, 0x65u, 0x72u,
            0x01u, 0x6Au, 0x62u, 0x6Cu, 0x6Fu, 0x63u, 0x6Bu, 0x3Au, 0x30u, 0x31u, 0x61u, 0x32u,
            0x02u, 0x00u,
        };
        openplaten::OverlaySelect sel_golden{};
        CHECK(sel_golden.overlay_id.assign("rex_picker"));
        CHECK(sel_golden.item_id.assign("block:01a2"));
        sel_golden.index = 0u;
        openplaten::CborWriter w_sel(buf);
        CHECK(openplaten::encode_payload(w_sel, sel_golden) == openplaten::CborError::Ok);
        CHECK(w_sel.size() == sizeof(kRustOverlaySelectGolden));
        CHECK(std::memcmp(w_sel.written().data(), kRustOverlaySelectGolden,
                          sizeof(kRustOverlaySelectGolden)) == 0);
    }

    std::printf("[INFO] sizeof(OverlayItem)=%zu B, sizeof(OverlayShow)=%zu B, sizeof(OverlaySelect)=%zu B\n",
                sizeof(openplaten::OverlayItem), sizeof(openplaten::OverlayShow), sizeof(openplaten::OverlaySelect));
}

}  // namespace

int main() {
    test_improv_serial();
    test_asset_pin_unpin_scene_and_patch();
    test_ws_binary_reassembler();
    test_active_tab_and_switch_tab();
    test_composite_widgets();
    test_overlay_messages();

    if (g_failures == 0) {
        std::printf("[PASS] All %d Improv + Asset Pin/Unpin + WS Reassembler + Tab Switch + Composite + Overlay checks passed!\n",
                    g_checks);
        return 0;
    }
    std::printf("[FAIL] %d / %d checks failed.\n", g_failures, g_checks);
    return 1;
}
