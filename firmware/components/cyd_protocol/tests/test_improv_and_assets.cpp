#include <array>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <optional>
#include <span>
#include <string_view>

#include "cyd/asset_cache.hpp"
#include "cyd/auth.hpp"
#include "cyd/cbor_codec.hpp"
#include "cyd/improv.hpp"
#include "cyd/scene_store.hpp"
#include "cyd/state_machines.hpp"
#include "cyd/ws_reassembler.hpp"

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
    std::array<uint8_t, cyd::kImprovMaxPacketBytes> buf{};
    size_t len = 0;
    cyd::ImprovPacket pkt{};

    // 1A. CurrentState golden wire bytes: "IMPROV" + ver(1) + type(1) + len(1) + state + cksum
    {
        CHECK(cyd::encode_improv_current_state(cyd::ImprovState::Ready, buf, len) ==
              cyd::ImprovStatus::Ok);
        CHECK(len == 11u);
        CHECK(std::memcmp(buf.data(), "IMPROV", 6u) == 0);
        CHECK(buf[6] == 0x01u && buf[7] == 0x01u && buf[8] == 0x01u && buf[9] == 0x02u);
        CHECK(buf[10] == cyd::improv_checksum(std::span<const uint8_t>(buf.data(), 10u)));

        CHECK(cyd::parse_improv_packet(std::span<const uint8_t>(buf.data(), len), pkt) ==
              cyd::ImprovStatus::Ok);
        CHECK(pkt.type == cyd::ImprovPacketType::CurrentState &&
              pkt.state == cyd::ImprovState::Ready);

        for (auto st : {cyd::ImprovState::Provisioning, cyd::ImprovState::Provisioned}) {
            CHECK(cyd::encode_improv_current_state(st, buf, len) == cyd::ImprovStatus::Ok);
            CHECK(cyd::parse_improv_packet({buf.data(), len}, pkt) == cyd::ImprovStatus::Ok);
            CHECK(pkt.type == cyd::ImprovPacketType::CurrentState && pkt.state == st);
        }
    }

    // 1B. ErrorState round-trip
    {
        for (auto err : {cyd::ImprovError::NoError,
                         cyd::ImprovError::InvalidRpcPacket,
                         cyd::ImprovError::UnknownRpcCommand,
                         cyd::ImprovError::UnableToConnect,
                         cyd::ImprovError::NotAuthorized,
                         cyd::ImprovError::UnknownError}) {
            CHECK(cyd::encode_improv_error_state(err, buf, len) == cyd::ImprovStatus::Ok);
            CHECK(len == 11u);
            CHECK(cyd::parse_improv_packet({buf.data(), len}, pkt) == cyd::ImprovStatus::Ok);
            CHECK(pkt.type == cyd::ImprovPacketType::ErrorState && pkt.error == err);
        }
    }

    // 1C. RpcCommand: SendWifiSettings (normal, open network, max 32B SSID + 64B pass)
    {
        CHECK(cyd::encode_improv_rpc_send_wifi("HomeWiFi", "s3cr3t-pass!", buf, len) ==
              cyd::ImprovStatus::Ok);
        CHECK(len == 9u + (2u + 1u + 8u + 1u + 12u) + 1u);
        CHECK(cyd::parse_improv_packet({buf.data(), len}, pkt) == cyd::ImprovStatus::Ok);
        CHECK(pkt.type == cyd::ImprovPacketType::RpcCommand);
        CHECK(pkt.command == cyd::ImprovRpcCommand::SendWifiSettings);
        CHECK(pkt.wifi.ssid.view() == "HomeWiFi");
        CHECK(pkt.wifi.password.view() == "s3cr3t-pass!");

        // Open network (empty password)
        CHECK(cyd::encode_improv_rpc_send_wifi("GuestNet", "", buf, len) == cyd::ImprovStatus::Ok);
        CHECK(cyd::parse_improv_packet({buf.data(), len}, pkt) == cyd::ImprovStatus::Ok);
        CHECK(pkt.wifi.ssid.view() == "GuestNet" && pkt.wifi.password.empty());

        // Exact max boundaries: 32B SSID + 64B password
        const std::string_view max_ssid = "12345678901234567890123456789012";
        const std::string_view max_pass =
            "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!@";
        CHECK(max_ssid.size() == 32u && max_pass.size() == 64u);
        CHECK(cyd::encode_improv_rpc_send_wifi(max_ssid, max_pass, buf, len) ==
              cyd::ImprovStatus::Ok);
        CHECK(len <= cyd::kImprovMaxPacketBytes);
        CHECK(cyd::parse_improv_packet({buf.data(), len}, pkt) == cyd::ImprovStatus::Ok);
        CHECK(pkt.wifi.ssid.view() == max_ssid && pkt.wifi.password.view() == max_pass);

        // Over-limit SSID (33B) and password (65B) and empty SSID rejected
        const std::string_view bad_ssid_33 = "123456789012345678901234567890123";
        const std::string_view bad_pass_65 =
            "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!@#";
        CHECK(cyd::encode_improv_rpc_send_wifi("", "pass", buf, len) ==
              cyd::ImprovStatus::InvalidPayload);
        CHECK(cyd::encode_improv_rpc_send_wifi(bad_ssid_33, "pass", buf, len) ==
              cyd::ImprovStatus::InvalidPayload);
        CHECK(cyd::encode_improv_rpc_send_wifi("ok", bad_pass_65, buf, len) ==
              cyd::ImprovStatus::InvalidPayload);

        // Embedded NUL byte rejected
        const char nul_ssid[] = {'a', '\0', 'b'};
        CHECK(cyd::encode_improv_rpc_send_wifi(std::string_view(nul_ssid, 3u), "pass", buf, len) ==
              cyd::ImprovStatus::InvalidPayload);
    }

    // 1D. RpcCommand: RequestCurrentState (0x02) & RequestDeviceInfo (0x03)
    {
        CHECK(cyd::encode_improv_rpc_command(cyd::ImprovRpcCommand::RequestCurrentState, buf, len) ==
              cyd::ImprovStatus::Ok);
        CHECK(len == 12u);
        CHECK(cyd::parse_improv_packet({buf.data(), len}, pkt) == cyd::ImprovStatus::Ok);
        CHECK(pkt.type == cyd::ImprovPacketType::RpcCommand &&
              pkt.command == cyd::ImprovRpcCommand::RequestCurrentState);

        CHECK(cyd::encode_improv_rpc_command(cyd::ImprovRpcCommand::RequestDeviceInfo, buf, len) ==
              cyd::ImprovStatus::Ok);
        CHECK(cyd::parse_improv_packet({buf.data(), len}, pkt) == cyd::ImprovStatus::Ok);
        CHECK(pkt.type == cyd::ImprovPacketType::RpcCommand &&
              pkt.command == cyd::ImprovRpcCommand::RequestDeviceInfo);
    }

    // 1E. RpcResult (0x04): DeviceInfo (4 strings) and SendWifiSettings (0 and 1 string)
    {
        const std::array<std::string_view, 4> info = {
            "cyd-deck", "0.2.0", "ESP32-S3", "cyd-aabbccddeeff",
        };
        CHECK(cyd::encode_improv_rpc_result(cyd::ImprovRpcCommand::RequestDeviceInfo, info, buf, len) ==
              cyd::ImprovStatus::Ok);
        CHECK(cyd::parse_improv_packet({buf.data(), len}, pkt) == cyd::ImprovStatus::Ok);
        CHECK(pkt.type == cyd::ImprovPacketType::RpcResult);
        CHECK(pkt.command == cyd::ImprovRpcCommand::RequestDeviceInfo);
        CHECK(pkt.result_strings.size() == 4u);
        CHECK(pkt.result_strings[0].view() == "cyd-deck");
        CHECK(pkt.result_strings[1].view() == "0.2.0");
        CHECK(pkt.result_strings[2].view() == "ESP32-S3");
        CHECK(pkt.result_strings[3].view() == "cyd-aabbccddeeff");

        // Empty RpcResult (e.g. Wi-Fi provisioned with no redirect URL)
        CHECK(cyd::encode_improv_rpc_result(cyd::ImprovRpcCommand::SendWifiSettings, {}, buf, len) ==
              cyd::ImprovStatus::Ok);
        CHECK(cyd::parse_improv_packet({buf.data(), len}, pkt) == cyd::ImprovStatus::Ok);
        CHECK(pkt.type == cyd::ImprovPacketType::RpcResult &&
              pkt.command == cyd::ImprovRpcCommand::SendWifiSettings &&
              pkt.result_strings.empty());
    }

    // 1F. Negative / boundary checks on parse_improv_packet
    {
        CHECK(cyd::encode_improv_rpc_send_wifi("Net", "Pass", buf, len) == cyd::ImprovStatus::Ok);

        // Single bit-flip in checksum -> ChecksumMismatch
        auto bad_ck = buf;
        bad_ck[len - 1u] ^= 0x01u;
        CHECK(cyd::parse_improv_packet({bad_ck.data(), len}, pkt) ==
              cyd::ImprovStatus::ChecksumMismatch);

        // Bad magic -> InvalidMagic
        auto bad_magic = buf;
        bad_magic[0] = 'X';
        CHECK(cyd::parse_improv_packet({bad_magic.data(), len}, pkt) ==
              cyd::ImprovStatus::InvalidMagic);

        // Bad version -> UnsupportedVersion
        auto bad_ver = buf;
        bad_ver[6] = 0x02u;
        bad_ver[len - 1u] = cyd::improv_checksum({bad_ver.data(), len - 1u});
        CHECK(cyd::parse_improv_packet({bad_ver.data(), len}, pkt) ==
              cyd::ImprovStatus::UnsupportedVersion);

        // Bad type -> InvalidType
        auto bad_type = buf;
        bad_type[7] = 0x05u;
        bad_type[len - 1u] = cyd::improv_checksum({bad_type.data(), len - 1u});
        CHECK(cyd::parse_improv_packet({bad_type.data(), len}, pkt) ==
              cyd::ImprovStatus::InvalidType);

        // Length > 246 -> LengthTooLarge
        std::array<uint8_t, 260> oversize{};
        std::memcpy(oversize.data(), "IMPROV", 6u);
        oversize[6] = 0x01u;
        oversize[7] = 0x03u;
        oversize[8] = 247u;
        CHECK(cyd::parse_improv_packet({oversize.data(), 256u}, pkt) ==
              cyd::ImprovStatus::LengthTooLarge);
        CHECK(cyd::parse_improv_packet(oversize, pkt) == cyd::ImprovStatus::LengthTooLarge);

        // Truncated & trailing bytes
        CHECK(cyd::parse_improv_packet({buf.data(), len - 1u}, pkt) ==
              cyd::ImprovStatus::Truncated);
        auto trail = buf;
        trail[len] = 0x0Au;
        CHECK(cyd::parse_improv_packet({trail.data(), len + 1u}, pkt) ==
              cyd::ImprovStatus::TrailingBytes);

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
        raw[46] = cyd::improv_checksum({raw.data(), 46u});
        CHECK(cyd::parse_improv_packet({raw.data(), 47u}, pkt) ==
              cyd::ImprovStatus::InvalidPayload);

        // BufferTooSmall on encode
        std::array<uint8_t, 8> tiny{};
        CHECK(cyd::encode_improv_current_state(cyd::ImprovState::Ready, tiny, len) ==
              cyd::ImprovStatus::BufferTooSmall);
    }

    // 1G. Streaming decoder: noise + overlapping "IIMPROV" prefix + corrupt frame + recovery
    {
        cyd::ImprovStreamDecoder dec{};
        std::array<uint8_t, 128> pkt1{};
        std::array<uint8_t, 128> pkt2{};
        size_t len1 = 0, len2 = 0;
        CHECK(cyd::encode_improv_rpc_command(cyd::ImprovRpcCommand::RequestDeviceInfo, pkt1, len1) ==
              cyd::ImprovStatus::Ok);
        CHECK(cyd::encode_improv_rpc_send_wifi("LabAP", "MyPass123", pkt2, len2) ==
              cyd::ImprovStatus::Ok);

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
        cyd::ImprovRpcCommand cmds[2]{};
        cyd::FixedString<cyd::kImprovMaxSsidLen> got_ssid{};
        cyd::FixedString<cyd::kImprovMaxPasswordLen> got_pass{};

        dec.feed(std::span<const uint8_t>(stream.data(), pos), [&](const cyd::ImprovPacket& p) {
            if (got < 2u) {
                cmds[got] = p.command;
            }
            if (p.command == cyd::ImprovRpcCommand::SendWifiSettings) {
                got_ssid = p.wifi.ssid;
                got_pass = p.wifi.password;
            }
            ++got;
        });

        CHECK(got == 2u);
        CHECK(cmds[0] == cyd::ImprovRpcCommand::RequestDeviceInfo);
        CHECK(cmds[1] == cyd::ImprovRpcCommand::SendWifiSettings);
        CHECK(got_ssid.view() == "LabAP" && got_pass.view() == "MyPass123");
        CHECK(dec.stats().packets_ok == 2u);
        CHECK(dec.stats().checksum_errors == 1u);
    }

    // 1H. Deterministic fuzz-bounds loop (2,048 pseudo-random mutated packets)
    {
        cyd::ImprovStreamDecoder dec{};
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
            cyd::ImprovPacket tmp{};
            (void)cyd::parse_improv_packet(std::span<const uint8_t>(fuzz.data(), n), tmp);
            (void)dec.feed(std::span<const uint8_t>(fuzz.data(), n),
                           [](const cyd::ImprovPacket&) noexcept {});
        }

        // After arbitrary fuzz noise, decoder MUST cleanly resync on a valid packet!
        dec.reset();
        CHECK(cyd::encode_improv_current_state(cyd::ImprovState::Provisioned, buf, len) ==
              cyd::ImprovStatus::Ok);
        size_t recovered = 0;
        dec.feed({buf.data(), len}, [&](const cyd::ImprovPacket& p) {
            if (p.type == cyd::ImprovPacketType::CurrentState &&
                p.state == cyd::ImprovState::Provisioned) {
                ++recovered;
            }
        });
        CHECK(recovered == 1u);
    }

    // 1I. SerialModeMux Improv Provisioning -> Discovery exit & Connected / unauthorized guards
    {
        cyd::SerialModeMux mux{};
        CHECK(mux.mode() == cyd::SerialMode::Discovery);
        // Unauthenticated provisioning when already provisioned (flag=false) MUST be rejected!
        CHECK(!mux.enter_provisioning(1000u, false));
        CHECK(mux.mode() == cyd::SerialMode::Discovery);
        CHECK(mux.enter_provisioning(1000u, true));
        CHECK(mux.mode() == cyd::SerialMode::Provisioning);
        mux.exit_provisioning();
        CHECK(mux.mode() == cyd::SerialMode::Discovery);
        CHECK(mux.on_authenticated_session());
        CHECK(mux.mode() == cyd::SerialMode::Connected);
        // exit_provisioning() MUST NOT disturb Connected mode
        mux.exit_provisioning();
        CHECK(mux.mode() == cyd::SerialMode::Connected);
    }
}

// ============================================================================
// 2. RefCountedAssetCache Pin/Unpin Across Scene Rebuilds & WidgetPatch Swaps
// ============================================================================

/// Portable mirror of `LvglSceneUi`'s widget asset-binding lifecycle so host tests
/// exercise the exact pin/unpin invariants on every SceneCommit, WidgetPatch, and teardown.
class SimulatedSceneAssetBinder {
public:
    explicit SimulatedSceneAssetBinder(cyd::RefCountedAssetCache& cache) noexcept
        : cache_(cache) {}

    ~SimulatedSceneAssetBinder() noexcept { unpin_all(); }

    void render_scene(const cyd::WireSceneDocument& doc, size_t tab_idx) noexcept {
        // Mirror lv_obj_clean(grid_panel_): unpin ALL previously pinned assets first!
        unpin_all();

        if (tab_idx >= doc.tabs.size()) {
            return;
        }
        const cyd::WireTab& tab = doc.tabs[tab_idx];
        for (size_t i = 0; i < tab.widgets.size() && i < slots_.size(); ++i) {
            WidgetSlot& ws = slots_[count_++];
            ws             = WidgetSlot{};
            ws.id          = tab.widgets[i].id;
            sync_widget(ws, tab.widgets[i].img_hash16);
        }
    }

    void apply_dirty_scene(const cyd::WireSceneDocument& doc) noexcept {
        for (size_t i = 0; i < count_; ++i) {
            const cyd::WireWidget* w = doc.find_widget(slots_[i].id.view());
            if (w != nullptr) {
                sync_widget(slots_[i], w->img_hash16);
            }
        }
    }

    void unpin_all() noexcept {
        for (size_t i = 0; i < count_; ++i) {
            unpin_one(slots_[i]);
        }
        count_ = 0;
    }

    [[nodiscard]] size_t bound_count() const noexcept {
        size_t n = 0;
        for (size_t i = 0; i < count_; ++i) {
            if (slots_[i].has_pin) ++n;
        }
        return n;
    }

private:
    struct WidgetSlot {
        cyd::FixedString<cyd::kMaxWidgetIdLen> id{};
        uint8_t slot_id = cyd::kInvalidAssetSlot;
        std::array<uint8_t, 16> hash16{};
        bool has_pin = false;
        cyd::ParsedLvglImageHeader parsed_hdr{};
    };

    void unpin_one(WidgetSlot& ws) noexcept {
        if (ws.has_pin && ws.slot_id != cyd::kInvalidAssetSlot) {
            CHECK(cache_.unpin(ws.slot_id));
        }
        ws.slot_id    = cyd::kInvalidAssetSlot;
        ws.has_pin    = false;
        ws.parsed_hdr = cyd::ParsedLvglImageHeader{};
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
        cyd::ParsedLvglImageHeader new_hdr{};
        if (new_slot.has_value()) {
            const auto bytes = cache_.slot_bytes(*new_slot);
            if (!cyd::parse_lvgl_v9_header(bytes, new_hdr)) {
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

    cyd::RefCountedAssetCache& cache_;
    std::array<WidgetSlot, cyd::kMaxWidgetsPerTab> slots_{};
    size_t count_ = 0;
};

void test_asset_pin_unpin_scene_and_patch() noexcept {
    static std::array<uint8_t, 2048> asset_pool{};
    cyd::RefCountedAssetCache cache{asset_pool};
    cyd::AssetReceiver asset_rx{cache};

    auto upload_icon = [&](uint8_t seed,
                           uint16_t w,
                           uint16_t h,
                           cyd::AssetFormat fmt,
                           std::array<uint8_t, 16>& out_h16) -> cyd::AssetError {
        const uint16_t stride = static_cast<uint16_t>(w * 2u);
        const size_t px_bytes = (fmt == cyd::AssetFormat::Rgb565A8)
                                    ? static_cast<size_t>(h) * (stride + stride / 2u)
                                    : static_cast<size_t>(h) * stride;
        const size_t total = cyd::kLvglImageHeaderSize + px_bytes;
        std::array<uint8_t, 512> img{};
        img[0] = cyd::kLvglImageMagic;
        img[1] = (fmt == cyd::AssetFormat::Rgb565A8) ? cyd::kLvglCfRgb565A8 : cyd::kLvglCfRgb565;
        img[4] = static_cast<uint8_t>(w & 0xFFu);
        img[5] = static_cast<uint8_t>((w >> 8u) & 0xFFu);
        img[6] = static_cast<uint8_t>(h & 0xFFu);
        img[7] = static_cast<uint8_t>((h >> 8u) & 0xFFu);
        img[8] = static_cast<uint8_t>(stride & 0xFFu);
        img[9] = static_cast<uint8_t>((stride >> 8u) & 0xFFu);
        for (size_t i = cyd::kLvglImageHeaderSize; i < total; ++i) {
            img[i] = static_cast<uint8_t>(seed + (i & 0x1Fu));
        }

        const auto sha = cyd::sha256(std::span<const uint8_t>(img.data(), total));
        std::memcpy(out_h16.data(), sha.data(), 16u);

        cyd::AssetPutStart st{};
        st.hash16      = out_h16;
        st.fmt         = fmt;
        st.width       = w;
        st.height      = h;
        st.total_len   = static_cast<uint32_t>(total);
        st.target      = cyd::AssetTarget::Psram;
        st.sha256_full = sha;

        uint32_t next_off = 0;
        if (auto e = asset_rx.on_put_start(st, next_off); e != cyd::AssetError::Ok) return e;
        if (next_off < total) {
            // Upload across multiple chunks to exercise incremental streaming SHA-256!
            static cyd::AssetPutChunk ch{};
            size_t off = 0;
            while (off < total) {
                const size_t n = (total - off > 53u) ? 53u : (total - off);
                ch.reset();
                ch.hash16 = out_h16;
                ch.offset = static_cast<uint32_t>(off);
                CHECK(ch.data.assign(std::span<const uint8_t>(img.data() + off, n)));
                if (auto e = asset_rx.on_put_chunk(ch, next_off); e != cyd::AssetError::Ok) return e;
                off += n;
            }
        }
        uint32_t committed_len = 0u;
        const auto commit_err  = asset_rx.on_put_commit(cyd::AssetPutCommit{out_h16}, committed_len);
        if (commit_err == cyd::AssetError::Ok) {
            CHECK(committed_len == total);
        } else {
            CHECK(committed_len == 0u);
        }
        return commit_err;
    };

    // Upload 3 initial assets (8x8 RGB565 = 140B, 8x8 RGB565A8 = 204B)
    std::array<uint8_t, 16> hIcon1{}, hIcon2{}, hArt1{}, hArt2{}, hMissing{};
    hMissing.fill(0xEEu);
    CHECK(upload_icon(0x10u, 8u, 8u, cyd::AssetFormat::Rgb565, hIcon1) == cyd::AssetError::Ok);
    CHECK(upload_icon(0x20u, 8u, 8u, cyd::AssetFormat::Rgb565A8, hIcon2) == cyd::AssetError::Ok);
    CHECK(upload_icon(0x30u, 12u, 12u, cyd::AssetFormat::Rgb565, hArt1) == cyd::AssetError::Ok);

    // Verify parse_lvgl_v9_header on both RGB565 and RGB565A8 slots
    {
        cyd::ParsedLvglImageHeader hdr{};
        const auto s1 = cache.find(hIcon1);
        const auto s2 = cache.find(hIcon2);
        CHECK(s1.has_value() && s2.has_value());
        CHECK(cyd::parse_lvgl_v9_header(cache.slot_bytes(*s1), hdr));
        CHECK(hdr.cf == cyd::kLvglCfRgb565 && hdr.width == 8u && hdr.height == 8u &&
              hdr.stride == 16u && hdr.data_size == 128u);
        CHECK(cyd::parse_lvgl_v9_header(cache.slot_bytes(*s2), hdr));
        CHECK(hdr.cf == cyd::kLvglCfRgb565A8 && hdr.width == 8u && hdr.height == 8u &&
              hdr.stride == 16u && hdr.data_size == 192u);

        // Non-zero reserved_2 (bytes 10..11) MUST be rejected by parse_lvgl_v9_header!
        std::array<uint8_t, 140> bad_res{};
        const auto s1_bytes = cache.slot_bytes(*s1);
        std::memcpy(bad_res.data(), s1_bytes.data(), bad_res.size());
        bad_res[10] = 0x01u;
        CHECK(!cyd::parse_lvgl_v9_header(bad_res, hdr));

        // reserve_for_upload MUST reject duplicate hash16 against an actively uploading slot!
        std::array<uint8_t, 16> hDup{};
        std::array<uint8_t, 32> shaDup{};
        shaDup.fill(0x99u);
        std::memcpy(hDup.data(), shaDup.data(), 16u);
        cyd::AssetPutStart st_up{hDup, cyd::AssetFormat::Rgb565, 8u, 8u, 140u,
                                 cyd::AssetTarget::Psram, shaDup};
        uint8_t slot_up1 = cyd::kInvalidAssetSlot;
        uint8_t slot_up2 = cyd::kInvalidAssetSlot;
        std::span<uint8_t> wbuf1{}, wbuf2{};
        CHECK(cache.reserve_for_upload(st_up, slot_up1, wbuf1) == cyd::AssetError::Ok);
        CHECK(cache.reserve_for_upload(st_up, slot_up2, wbuf2) == cyd::AssetError::HashMismatch);
        cache.abort_upload(slot_up1);
    }

    // Build Scene rev 1 with WireWidgetKind::MediaCard + initial img_hash16 (wire key 13)
    static cyd::WireSceneDocument slot_a{};
    static cyd::WireSceneDocument slot_b{};
    static std::array<uint8_t, cyd::kMaxSceneBytes> staging{};
    static std::array<uint8_t, cyd::kMaxSceneBytes> enc{};
    static cyd::WireSceneDocument doc1{};
    static cyd::WireSceneDocument doc2{};

    cyd::TransactionalSceneReceiver scene_rx{slot_a, slot_b, staging};

    auto commit_doc = [&](const cyd::WireSceneDocument& doc) noexcept {
        size_t enc_len = 0;
        CHECK(cyd::encode_wire_scene_document(doc, enc, enc_len) == cyd::CborError::Ok);
        const auto sha = cyd::sha256(std::span<const uint8_t>(enc.data(), enc_len));
        CHECK(scene_rx.on_scene_begin(cyd::SceneBegin{doc.revision, static_cast<uint32_t>(enc_len), sha}) ==
              cyd::SceneResult::Ok);
        static cyd::SceneChunk sc{};
        sc.reset();
        sc.rev    = doc.revision;
        sc.offset = 0u;
        CHECK(sc.data.assign(std::span<const uint8_t>(enc.data(), enc_len)));
        CHECK(scene_rx.on_scene_chunk(sc) == cyd::SceneResult::Ok);
        CHECK(scene_rx.on_scene_commit(cyd::SceneCommit{doc.revision}) == cyd::SceneResult::Ok);
    };

    doc1.reset();
    doc1.revision = 1u;
    doc1.screen_w = 1024u;
    doc1.screen_h = 600u;
    {
        cyd::WireTab tab{};
        CHECK(tab.id.assign("home"));
        CHECK(tab.title.assign("Home"));
        tab.cols = 4u;
        tab.rows = 3u;

        cyd::WireWidget btn1{};
        CHECK(btn1.id.assign("btn_play"));
        btn1.kind       = cyd::WireWidgetKind::Button;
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
        cyd::WireWidget btn2 = btn1;
        CHECK(btn2.id.assign("btn_play_dup"));
        btn2.col = 1u;
        CHECK(tab.widgets.push_back(btn2));

        cyd::WireWidget media{};
        CHECK(media.id.assign("now_playing"));
        media.kind       = cyd::WireWidgetKind::MediaCard;
        media.col        = 2u;
        media.row        = 0u;
        media.col_span   = 2u;
        media.row_span   = 1u;
        CHECK(media.label.assign("Track One"));
        media.sublabel   = cyd::FixedString<cyd::kMaxLabelLen>::from_truncated("Artist A");
        media.bg_rgb     = 0x0F172Au;
        media.fg_rgb     = 0xF8FAFCu;
        media.img_hash16 = hArt1;
        CHECK(tab.widgets.push_back(media));

        CHECK(doc1.tabs.push_back(tab));
    }

    commit_doc(doc1);
    CHECK(scene_rx.active_scene() != nullptr);
    CHECK(scene_rx.active_scene()->find_widget("now_playing")->kind == cyd::WireWidgetKind::MediaCard);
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
        static cyd::WidgetPatch patch{};
        patch.reset();
        patch.base_rev  = 1u;
        patch.patch_seq = 1u;
        cyd::WidgetDelta d_same{};
        CHECK(d_same.widget_id.assign("btn_play"));
        d_same.img_hash16 = hIcon1;
        CHECK(patch.deltas.push_back(d_same));
        CHECK(scene_rx.apply_widget_patch(patch) == cyd::SceneResult::Ok);
        binder.apply_dirty_scene(*scene_rx.active_scene());
        CHECK(cache.slot_info(*slot_icon1)->ref_count == 2u);

        // Swap btn_play from hIcon1 -> hIcon2 via WidgetPatch:
        // hIcon1 drops 2 -> 1 (still pinned by btn_play_dup!), hIcon2 rises 0 -> 1.
        patch.reset();
        patch.base_rev  = 1u;
        patch.patch_seq = 2u;
        cyd::WidgetDelta d_swap{};
        CHECK(d_swap.widget_id.assign("btn_play"));
        d_swap.img_hash16 = hIcon2;
        CHECK(patch.deltas.push_back(d_swap));
        CHECK(scene_rx.apply_widget_patch(patch) == cyd::SceneResult::Ok);
        binder.apply_dirty_scene(*scene_rx.active_scene());
        CHECK(cache.slot_info(*slot_icon1)->ref_count == 1u);
        CHECK(cache.slot_info(*slot_icon2)->ref_count == 1u);
        CHECK(cache.pinned_count() == 3u);

        // Patch now_playing to an unuploaded hash -> keeps hArt1 pinned & visible (no blank flash!)
        patch.reset();
        patch.base_rev  = 1u;
        patch.patch_seq = 3u;
        cyd::WidgetDelta d_miss{};
        CHECK(d_miss.widget_id.assign("now_playing"));
        d_miss.img_hash16 = hMissing;
        CHECK(patch.deltas.push_back(d_miss));
        CHECK(scene_rx.apply_widget_patch(patch) == cyd::SceneResult::Ok);
        binder.apply_dirty_scene(*scene_rx.active_scene());
        CHECK(cache.slot_info(*slot_art1)->ref_count == 1u);
        CHECK(cache.pinned_count() == 3u);

        // Stress 20 album-art swaps in a tight 2048-byte cache:
        // If WidgetPatch ever leaked pins, cache would hit OutOfMemory after ~6 swaps!
        for (uint8_t step = 0; step < 20u; ++step) {
            CHECK(upload_icon(static_cast<uint8_t>(0x40u + step), 12u, 12u,
                              cyd::AssetFormat::Rgb565, hArt2) == cyd::AssetError::Ok);
            patch.reset();
            patch.base_rev  = 1u;
            patch.patch_seq = 10u + step;
            cyd::WidgetDelta d_art{};
            CHECK(d_art.widget_id.assign("now_playing"));
            d_art.img_hash16 = hArt2;
            CHECK(patch.deltas.push_back(d_art));
            CHECK(scene_rx.apply_widget_patch(patch) == cyd::SceneResult::Ok);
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
            cyd::WidgetDelta d_clear{};
            CHECK(d_clear.widget_id.assign("now_playing"));
            d_clear.img_hash16 = std::array<uint8_t, 16>{};  // All-zero clear sentinel!
            CHECK(patch.deltas.push_back(d_clear));

            static std::array<uint8_t, cyd::kMaxCborPayload> cbor_clear{};
            static cyd::WidgetPatch patch_decoded{};
            size_t cbor_len = 0;
            CHECK(cyd::encode_envelope(
                      {99u, std::nullopt, static_cast<uint32_t>(cyd::MsgType::WidgetPatch)},
                      patch, cbor_clear, cbor_len) == cyd::CborError::Ok);
            cyd::EnvelopeView env{};
            CHECK(cyd::decode_envelope({cbor_clear.data(), cbor_len}, env) == cyd::CborError::Ok);
            CHECK(cyd::decode_payload(env.payload_cbor, patch_decoded, 1u) == cyd::CborError::Ok);
            const std::array<uint8_t, 16> zero_hash{};
            CHECK(patch_decoded.deltas.size() == 1u &&
                  patch_decoded.deltas[0].img_hash16 == zero_hash);

            CHECK(scene_rx.apply_widget_patch(patch_decoded) == cyd::SceneResult::Ok);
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
            cyd::WireTab tab{};
            CHECK(tab.id.assign("home"));
            CHECK(tab.title.assign("Home"));
            tab.cols = 2u;
            tab.rows = 2u;

            cyd::WireWidget w{};
            CHECK(w.id.assign("btn_only"));
            w.kind       = cyd::WireWidgetKind::Button;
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
    for (uint8_t s = 0; s < cyd::kMaxCachedAssets; ++s) {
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
    static std::array<uint8_t, cyd::kMaxCborPayload> staging{};
    cyd::WsBinaryReassembler rx{staging};
    std::span<const uint8_t> msg{};

    // 3A. Single large 4096-byte binary frame split across two 2048-byte buffer chunks
    {
        static std::array<uint8_t, 4096> full{};
        for (size_t i = 0; i < full.size(); ++i) {
            full[i] = static_cast<uint8_t>((i * 7u + 3u) & 0xFFu);
        }
        CHECK(rx.feed_chunk(cyd::kWsOpcodeBinary, /*fin=*/true, 0u, 4096u,
                            std::span<const uint8_t>(full.data(), 2048u), msg) ==
              cyd::WsReassembleEvent::NeedMoreData);
        CHECK(rx.is_message_active() && rx.buffered_bytes() == 2048u);

        // Interleaved PING control frame MUST NOT disturb binary reassembly
        const std::array<uint8_t, 2> ping_data{0x01u, 0x02u};
        CHECK(rx.feed_chunk(cyd::kWsOpcodePing, true, 0u, 2u, ping_data, msg) ==
              cyd::WsReassembleEvent::IgnoredControlOrText);
        CHECK(rx.is_message_active() && rx.buffered_bytes() == 2048u);

        CHECK(rx.feed_chunk(cyd::kWsOpcodeBinary, /*fin=*/true, 2048u, 4096u,
                            std::span<const uint8_t>(full.data() + 2048u, 2048u), msg) ==
              cyd::WsReassembleEvent::MessageReady);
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
        CHECK(rx.feed_chunk(cyd::kWsOpcodeBinary, false, 0u, 1000u,
                            {expected.data(), 1000u}, msg) ==
              cyd::WsReassembleEvent::NeedMoreData);
        CHECK(rx.feed_chunk(cyd::kWsOpcodeCont, false, 0u, 1500u,
                            {expected.data() + 1000u, 1500u}, msg) ==
              cyd::WsReassembleEvent::NeedMoreData);
        // Interleaved PONG mid-fragmented message
        CHECK(rx.feed_chunk(cyd::kWsOpcodePong, true, 0u, 0u, {}, msg) ==
              cyd::WsReassembleEvent::IgnoredControlOrText);
        // Final CONT frame split across two buffer chunks (400B then 300B of 700B frame)
        CHECK(rx.feed_chunk(cyd::kWsOpcodeCont, true, 0u, 700u,
                            {expected.data() + 2500u, 400u}, msg) ==
              cyd::WsReassembleEvent::NeedMoreData);
        CHECK(rx.feed_chunk(cyd::kWsOpcodeCont, true, 400u, 700u,
                            {expected.data() + 2900u, 300u}, msg) ==
              cyd::WsReassembleEvent::MessageReady);
        CHECK(msg.size() == 3200u);
        CHECK(std::memcmp(msg.data(), expected.data(), 3200u) == 0);
    }

    // 3C. Cumulative overflow across continuation frames (> 4096B) stays sticky until final FIN,
    //     then cleanly recovers on the next valid binary frame!
    {
        static std::array<uint8_t, 2500> big{};
        big.fill(0x55u);
        CHECK(rx.feed_chunk(cyd::kWsOpcodeBinary, false, 0u, 2500u, big, msg) ==
              cyd::WsReassembleEvent::NeedMoreData);
        // 2500 + 2500 = 5000 > 4096 -> DroppedError (overflow sticky)
        CHECK(rx.feed_chunk(cyd::kWsOpcodeCont, false, 0u, 2500u, big, msg) ==
              cyd::WsReassembleEvent::DroppedError);
        // Final small CONT(fin=true) completes & resets overflowed message
        const std::array<uint8_t, 4> tail{1u, 2u, 3u, 4u};
        CHECK(rx.feed_chunk(cyd::kWsOpcodeCont, true, 0u, 4u, tail, msg) ==
              cyd::WsReassembleEvent::DroppedError);
        CHECK(!rx.is_message_active());

        // Next valid message MUST succeed cleanly!
        const std::array<uint8_t, 6> ok_msg{0xA1u, 0x00u, 0x01u, 0x02u, 0x03u, 0x04u};
        CHECK(rx.feed_chunk(cyd::kWsOpcodeBinary, true, 0u, ok_msg.size(), ok_msg, msg) ==
              cyd::WsReassembleEvent::MessageReady);
        CHECK(msg.size() == ok_msg.size() && std::memcmp(msg.data(), ok_msg.data(), ok_msg.size()) == 0);
    }

    // 3D. Stray CONT without prior BINARY and bad per-frame offset jump are rejected cleanly
    {
        const std::array<uint8_t, 4> b{1u, 2u, 3u, 4u};
        CHECK(rx.feed_chunk(cyd::kWsOpcodeCont, true, 0u, 4u, b, msg) ==
              cyd::WsReassembleEvent::DroppedError);
        CHECK(rx.feed_chunk(cyd::kWsOpcodeBinary, false, 0u, 10u, b, msg) ==
              cyd::WsReassembleEvent::NeedMoreData);
        // Expected offset 4, received offset 6 -> DroppedError
        CHECK(rx.feed_chunk(cyd::kWsOpcodeBinary, true, 6u, 10u, b, msg) ==
              cyd::WsReassembleEvent::DroppedError);
        CHECK(!rx.is_message_active());
    }
}

// ============================================================================
// 4. WireSceneDocument Key 6 (active_tab_index) & WidgetPatch Key 3 (active_tab_id)
// ============================================================================
void test_active_tab_and_switch_tab() noexcept {
    static cyd::WireSceneDocument slot_a{};
    static cyd::WireSceneDocument slot_b{};
    static cyd::WireSceneDocument doc_src{};
    static cyd::WireSceneDocument doc_out{};
    static std::array<uint8_t, cyd::kMaxSceneBytes> staging{};
    static std::array<uint8_t, cyd::kMaxSceneBytes> enc{};
    static std::array<uint8_t, cyd::kMaxCborPayload> patch_buf{};
    static cyd::WidgetPatch patch_src{};
    static cyd::WidgetPatch patch_dec{};

    auto make_two_tab_doc = [](cyd::WireSceneDocument& d, uint64_t rev,
                               std::optional<uint8_t> active_tab) noexcept {
        d.reset();
        d.revision         = rev;
        d.screen_w         = 1024u;
        d.screen_h         = 600u;
        d.active_tab_index = active_tab;

        cyd::WireTab t0{};
        CHECK(t0.id.assign("home"));
        CHECK(t0.title.assign("Home"));
        t0.cols = 4u;
        t0.rows = 3u;
        cyd::WireWidget w0{};
        CHECK(w0.id.assign("btn_home"));
        w0.kind   = cyd::WireWidgetKind::Button;
        w0.col    = 0u;
        w0.row    = 0u;
        CHECK(w0.label.assign("Home"));
        w0.bg_rgb = 0x111827u;
        w0.fg_rgb = 0xF8FAFCu;
        CHECK(t0.widgets.push_back(w0));
        CHECK(d.tabs.push_back(t0));

        cyd::WireTab t1{};
        CHECK(t1.id.assign("mixer"));
        CHECK(t1.title.assign("Mixer"));
        t1.cols = 4u;
        t1.rows = 3u;
        cyd::WireWidget w1{};
        CHECK(w1.id.assign("slider_master"));
        w1.kind          = cyd::WireWidgetKind::Slider;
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
    CHECK(cyd::encode_wire_scene_document(doc_src, enc, enc_len) == cyd::CborError::Ok);
    CHECK(cyd::decode_wire_scene_document({enc.data(), enc_len}, doc_out) == cyd::CborError::Ok);
    CHECK(!doc_out.active_tab_index.has_value());

    // 4B. WireSceneDocument WITH key 6 = 1
    make_two_tab_doc(doc_src, 2u, uint8_t{1});
    CHECK(cyd::encode_wire_scene_document(doc_src, enc, enc_len) == cyd::CborError::Ok);
    CHECK(cyd::decode_wire_scene_document({enc.data(), enc_len}, doc_out) == cyd::CborError::Ok);
    CHECK(doc_out.active_tab_index == std::optional<uint8_t>{uint8_t{1}});

    // 4C. Out-of-range key 6 rejected (2 >= tabs.size() == 2)
    make_two_tab_doc(doc_src, 3u, uint8_t{2});
    CHECK(cyd::encode_wire_scene_document(doc_src, enc, enc_len) == cyd::CborError::OutOfRange);

    // Commit rev 2 into TransactionalSceneReceiver
    make_two_tab_doc(doc_src, 2u, uint8_t{1});
    CHECK(cyd::encode_wire_scene_document(doc_src, enc, enc_len) == cyd::CborError::Ok);
    cyd::TransactionalSceneReceiver scene_rx{slot_a, slot_b, staging};
    const auto sha = cyd::sha256({enc.data(), enc_len});
    CHECK(scene_rx.on_scene_begin(cyd::SceneBegin{2u, static_cast<uint32_t>(enc_len), sha}) ==
          cyd::SceneResult::Ok);
    static cyd::SceneChunk sc{};
    sc.reset();
    sc.rev    = 2u;
    sc.offset = 0u;
    CHECK(sc.data.assign({enc.data(), enc_len}));
    CHECK(scene_rx.on_scene_chunk(sc) == cyd::SceneResult::Ok);
    CHECK(scene_rx.on_scene_commit(cyd::SceneCommit{2u}) == cyd::SceneResult::Ok);

    // 4D. Empty-deltas SwitchTab WidgetPatch (key 3 = "home")
    patch_src.reset();
    patch_src.base_rev      = 2u;
    patch_src.patch_seq     = 1u;
    patch_src.active_tab_id = cyd::FixedString<cyd::kMaxWidgetIdLen>::from_truncated("home");
    size_t patch_len = 0;
    CHECK(cyd::encode_envelope({1u, std::nullopt, static_cast<uint32_t>(cyd::MsgType::WidgetPatch)},
                               patch_src, patch_buf, patch_len) == cyd::CborError::Ok);
    cyd::EnvelopeView env{};
    CHECK(cyd::decode_envelope({patch_buf.data(), patch_len}, env) == cyd::CborError::Ok);
    CHECK(cyd::decode_payload(env.payload_cbor, patch_dec, 1u) == cyd::CborError::Ok);
    CHECK(patch_dec.deltas.empty());
    CHECK(patch_dec.active_tab_id.has_value() && patch_dec.active_tab_id->view() == "home");

    size_t applied = 0;
    std::optional<uint8_t> switched_tab{};
    CHECK(scene_rx.apply_widget_patch(patch_dec, &applied, &switched_tab) == cyd::SceneResult::Ok);
    CHECK(applied == 0u && switched_tab == std::optional<uint8_t>{uint8_t{0}});
    CHECK(scene_rx.active_scene()->active_tab_index == std::optional<uint8_t>{uint8_t{0}});

    // 4E. Combined deltas + SwitchTab WidgetPatch (key 3 = "mixer")
    patch_src.reset();
    patch_src.base_rev      = 2u;
    patch_src.patch_seq     = 2u;
    patch_src.active_tab_id = cyd::FixedString<cyd::kMaxWidgetIdLen>::from_truncated("mixer");
    cyd::WidgetDelta d{};
    CHECK(d.widget_id.assign("slider_master"));
    d.value = 720;
    CHECK(patch_src.deltas.push_back(d));
    CHECK(cyd::encode_envelope({2u, std::nullopt, static_cast<uint32_t>(cyd::MsgType::WidgetPatch)},
                               patch_src, patch_buf, patch_len) == cyd::CborError::Ok);
    CHECK(cyd::decode_envelope({patch_buf.data(), patch_len}, env) == cyd::CborError::Ok);
    CHECK(cyd::decode_payload(env.payload_cbor, patch_dec, 1u) == cyd::CborError::Ok);
    CHECK(patch_dec.deltas.size() == 1u && patch_dec.active_tab_id->view() == "mixer");
    CHECK(scene_rx.apply_widget_patch(patch_dec, &applied, &switched_tab) == cyd::SceneResult::Ok);
    CHECK(applied == 1u && switched_tab == std::optional<uint8_t>{uint8_t{1}});
    CHECK(scene_rx.active_scene()->find_widget("slider_master")->initial_value == 720);

    // 4F. Unknown active_tab_id gracefully ignored without error
    patch_src.reset();
    patch_src.base_rev      = 2u;
    patch_src.patch_seq     = 3u;
    patch_src.active_tab_id = cyd::FixedString<cyd::kMaxWidgetIdLen>::from_truncated("nonexistent");
    CHECK(scene_rx.apply_widget_patch(patch_src, &applied, &switched_tab) == cyd::SceneResult::Ok);
    CHECK(!switched_tab.has_value());
    CHECK(scene_rx.active_scene()->active_tab_index == std::optional<uint8_t>{uint8_t{1}});
}

}  // namespace

int main() {
    test_improv_serial();
    test_asset_pin_unpin_scene_and_patch();
    test_ws_binary_reassembler();
    test_active_tab_and_switch_tab();

    if (g_failures == 0) {
        std::printf("[PASS] All %d Improv + Asset Pin/Unpin + WS Reassembler + Tab Switch checks passed!\n",
                    g_checks);
        return 0;
    }
    std::printf("[FAIL] %d / %d checks failed.\n", g_failures, g_checks);
    return 1;
}
