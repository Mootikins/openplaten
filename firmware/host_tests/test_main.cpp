#include <array>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <limits>
#include <new>
#include <span>
#include <string_view>
#include <utility>

#include "board_profile.hpp"
#include "openplaten/asset_cache.hpp"
#include "openplaten/auth.hpp"
#include "openplaten/cbor_codec.hpp"
#include "openplaten/cobs.hpp"
#include "openplaten/crc16.hpp"
#include "openplaten/scene_store.hpp"
#include "openplaten/state_machines.hpp"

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

int hex_nibble(char c) noexcept {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return 10 + (c - 'a');
    if (c >= 'A' && c <= 'F') return 10 + (c - 'A');
    return -1;
}

template <size_t MaxN>
size_t from_hex(std::string_view hex, std::array<uint8_t, MaxN>& out) noexcept {
    if ((hex.size() & 1u) != 0u || (hex.size() / 2u) > MaxN) {
        return 0;
    }
    const size_t n = hex.size() / 2u;
    for (size_t i = 0; i < n; ++i) {
        const int hi = hex_nibble(hex[i * 2u]);
        const int lo = hex_nibble(hex[i * 2u + 1u]);
        if (hi < 0 || lo < 0) return 0;
        out[i] = static_cast<uint8_t>((hi << 4) | lo);
    }
    return n;
}

void print_hex(const char* label, std::span<const uint8_t> data) noexcept {
    std::printf("  %s: ", label);
    for (uint8_t b : data) {
        std::printf("%02x", static_cast<unsigned>(b));
    }
    std::printf("\n");
}

bool bytes_eq_hex(std::span<const uint8_t> bytes, std::string_view expected_hex) noexcept {
    if (expected_hex.size() != bytes.size() * 2u) {
        return false;
    }
    for (size_t i = 0; i < bytes.size(); ++i) {
        const int hi = hex_nibble(expected_hex[i * 2u]);
        const int lo = hex_nibble(expected_hex[i * 2u + 1u]);
        if (hi < 0 || lo < 0) return false;
        const uint8_t exp = static_cast<uint8_t>((hi << 4) | lo);
        if (bytes[i] != exp) return false;
    }
    return true;
}

// ============================================================================
// 1. CRC-16/IBM-3740 Tests
// ============================================================================
void test_crc16() noexcept {
    const uint8_t check_vec[] = {'1', '2', '3', '4', '5', '6', '7', '8', '9'};
    const uint16_t crc = openplaten::crc16_ibm3740(check_vec);
    CHECK(crc == 0x29B1u);

    // Empty input returns init (0xFFFF)
    CHECK(openplaten::crc16_ibm3740(std::span<const uint8_t>{}) == 0xFFFFu);

    // Incremental continuation matches single-shot
    const uint16_t part1 = openplaten::crc16_ibm3740(std::span<const uint8_t>(check_vec, 4));
    const uint16_t part2 = openplaten::crc16_ibm3740(std::span<const uint8_t>(check_vec + 4, 5), part1);
    CHECK(part2 == 0x29B1u);

    // Little-endian wire encoding
    uint8_t le[2]{};
    openplaten::crc16_write_le(le, 0x29B1u);
    CHECK(le[0] == 0xB1u && le[1] == 0x29u);
    CHECK(openplaten::crc16_read_le(le) == 0x29B1u);
}

// ============================================================================
// 2. COBS + Streaming UsbFrameDecoder Tests
// ============================================================================
void test_cobs_and_usb_framing() noexcept {
    // Edge case 0: 0-length COBS encode/decode ([] -> [0x01] -> [])
    {
        std::array<uint8_t, 4> enc{};
        std::array<uint8_t, 4> dec{};
        const auto elen = openplaten::cobs_encode(std::span<const uint8_t>{}, enc);
        CHECK(elen.has_value() && *elen == 1u && enc[0] == 0x01u);
        const auto dlen = openplaten::cobs_decode(std::span<const uint8_t>(enc.data(), *elen), dec);
        CHECK(dlen.has_value() && *dlen == 0u);
        // Empty input to cobs_decode and usb_frame_encode must fail
        CHECK(!openplaten::cobs_decode(std::span<const uint8_t>{}, dec).has_value());
        CHECK(!openplaten::usb_frame_encode(std::span<const uint8_t>{}, enc).has_value());
    }

    // Embedded-zero COBS rejection
    {
        const std::array<uint8_t, 4> bad1{0x03u, 0x11u, 0x00u, 0x22u};
        const std::array<uint8_t, 2> bad2{0x00u, 0x01u};
        std::array<uint8_t, 8> dec{};
        CHECK(!openplaten::cobs_decode(bad1, dec).has_value());
        CHECK(!openplaten::cobs_decode(bad2, dec).has_value());
    }

    // Edge case 1: [0x00] -> [0x01, 0x01]
    {
        const std::array<uint8_t, 1> in{0x00u};
        std::array<uint8_t, 8> enc{};
        std::array<uint8_t, 8> dec{};
        const auto elen = openplaten::cobs_encode(in, enc);
        CHECK(elen.has_value() && *elen == 2u && enc[0] == 0x01u && enc[1] == 0x01u);
        const auto dlen = openplaten::cobs_decode(std::span<const uint8_t>(enc.data(), *elen), dec);
        CHECK(dlen.has_value() && *dlen == 1u && dec[0] == 0x00u);
    }

    // Edge case 2: exact 254 non-zero bytes (must NOT emit trailing 0x01)
    {
        std::array<uint8_t, 254> in{};
        for (size_t i = 0; i < in.size(); ++i) in[i] = static_cast<uint8_t>((i % 254u) + 1u);
        std::array<uint8_t, 260> enc{};
        std::array<uint8_t, 260> dec{};
        const auto elen = openplaten::cobs_encode(in, enc);
        CHECK(elen.has_value() && *elen == 255u && enc[0] == 0xFFu);
        const auto dlen = openplaten::cobs_decode(std::span<const uint8_t>(enc.data(), *elen), dec);
        CHECK(dlen.has_value() && *dlen == 254u);
        CHECK(std::memcmp(in.data(), dec.data(), 254u) == 0);
    }

    // Edge case 3: 254 non-zero bytes + 0x00
    {
        std::array<uint8_t, 255> in{};
        for (size_t i = 0; i < 254u; ++i) in[i] = 0x5Au;
        in[254] = 0x00u;
        std::array<uint8_t, 265> enc{};
        std::array<uint8_t, 265> dec{};
        const auto elen = openplaten::cobs_encode(in, enc);
        CHECK(elen.has_value() && *elen == 257u);
        const auto dlen = openplaten::cobs_decode(std::span<const uint8_t>(enc.data(), *elen), dec);
        CHECK(dlen.has_value() && *dlen == 255u);
        CHECK(std::memcmp(in.data(), dec.data(), 255u) == 0);
    }

    // Edge case 4: maximum payload (4096 bytes) fits inside MAX_WIRE_USB_FRAME (4120)
    // and caller-scratch usb_frame_decode round-trips with zero stack bloat
    {
        static std::array<uint8_t, openplaten::kMaxCborPayload> max_payload{};
        for (size_t i = 0; i < max_payload.size(); ++i) {
            max_payload[i] = static_cast<uint8_t>(i & 0xFFu);
        }
        static std::array<uint8_t, openplaten::kMaxWireUsbFrame> wire{};
        static std::array<uint8_t, openplaten::kMaxCborPayload> out_cbor{};
        static std::array<uint8_t, openplaten::kMaxUnencodedUsb> scratch{};

        const auto wlen = openplaten::usb_frame_encode(max_payload, wire);
        CHECK(wlen.has_value() && *wlen <= openplaten::kMaxWireUsbFrame && wire[*wlen - 1u] == 0x00u);

        const auto dlen = openplaten::usb_frame_decode(
            std::span<const uint8_t>(wire.data(), *wlen - 1u), out_cbor, scratch);
        CHECK(dlen.has_value() && *dlen == max_payload.size());
        CHECK(std::memcmp(out_cbor.data(), max_payload.data(), *dlen) == 0);

        // Scratch smaller than kMaxUnencodedUsb must be rejected
        CHECK(!openplaten::usb_frame_decode(
                   std::span<const uint8_t>(wire.data(), *wlen - 1u),
                   out_cbor,
                   std::span<uint8_t>(scratch.data(), openplaten::kMaxUnencodedUsb - 1u))
                   .has_value());

        openplaten::UsbFrameDecoder decoder{};
        size_t got = 0;
        decoder.feed(std::span<const uint8_t>(wire.data(), *wlen), [&](std::span<const uint8_t> p) {
            ++got;
            CHECK(p.size() == max_payload.size());
            CHECK(std::memcmp(p.data(), max_payload.data(), p.size()) == 0);
        });
        CHECK(got == 1u && decoder.stats().frames_ok == 1u);
    }

    // Exact 4120-byte wire frame boundary (4119 non-zero bytes + 0x00):
    // must NOT trigger OversizeError (triggers CobsError/CrcError instead),
    // whereas 4120 non-zero bytes + 0x00 (4121 bytes) MUST trigger OversizeError.
    {
        openplaten::UsbFrameDecoder decoder{};
        std::span<const uint8_t> out{};
        for (size_t i = 0; i < openplaten::kMaxWireUsbFrame - 1u; ++i) {
            CHECK(decoder.feed_byte(0x01u, out) == openplaten::UsbDecodeEvent::NeedMoreData);
        }
        const auto ev4120 = decoder.feed_byte(0x00u, out);
        CHECK(ev4120 != openplaten::UsbDecodeEvent::OversizeError);
        CHECK(decoder.stats().oversize_errors == 0u);

        for (size_t i = 0; i < openplaten::kMaxWireUsbFrame; ++i) {
            CHECK(decoder.feed_byte(0x01u, out) == openplaten::UsbDecodeEvent::NeedMoreData);
        }
        CHECK(decoder.feed_byte(0x00u, out) == openplaten::UsbDecodeEvent::OversizeError);
        CHECK(decoder.stats().oversize_errors == 1u);
    }

    // Negative: bad_crc from golden.json
    {
        std::array<uint8_t, 64> raw{};
        const size_t n = from_hex("02a30601020203a1021a0601e2400e4000", raw);
        CHECK(n > 0);
        openplaten::UsbFrameDecoder decoder{};
        size_t frames = 0;
        decoder.feed(std::span<const uint8_t>(raw.data(), n), [&](std::span<const uint8_t>) { ++frames; });
        CHECK(frames == 0u && decoder.stats().crc_errors == 1u);
    }

    // Negative: truncated_cobs from golden.json
    {
        std::array<uint8_t, 16> raw{};
        const size_t n = from_hex("05112200", raw);
        openplaten::UsbFrameDecoder decoder{};
        size_t frames = 0;
        decoder.feed(std::span<const uint8_t>(raw.data(), n), [&](std::span<const uint8_t>) { ++frames; });
        CHECK(frames == 0u && decoder.stats().cobs_errors == 1u);
    }

    // Negative: oversized (4121 bytes > MAX_WIRE_USB_FRAME)
    {
        openplaten::UsbFrameDecoder decoder{};
        std::span<const uint8_t> out{};
        for (size_t i = 0; i < openplaten::kMaxWireUsbFrame; ++i) {
            CHECK(decoder.feed_byte(0x01u, out) == openplaten::UsbDecodeEvent::NeedMoreData);
        }
        CHECK(decoder.feed_byte(0x00u, out) == openplaten::UsbDecodeEvent::OversizeError);
        CHECK(decoder.stats().oversize_errors == 1u);
    }

    // Streaming resync: boot_garbage_then_ping from golden.json
    {
        std::array<uint8_t, 128> stream{};
        const size_t n = from_hex(
            "4553502d524f4d3a657370333273332d32303231303332370d0a626f6f743a3078380d0a00"
            "02a30601020203a1021a0601e2400e4100",
            stream);
        CHECK(n > 0);
        openplaten::UsbFrameDecoder decoder{};
        size_t valid_frames = 0;
        decoder.feed(std::span<const uint8_t>(stream.data(), n), [&](std::span<const uint8_t> p) {
            ++valid_frames;
            CHECK(bytes_eq_hex(p, "a30001020203a1001a0001e240"));
        });
        CHECK(valid_frames == 1u);
        CHECK(decoder.stats().frames_ok == 1u);
        CHECK(decoder.stats().cobs_errors + decoder.stats().crc_errors == 1u);
    }
}

// ============================================================================
// 3. Canonical CBOR Codec + Golden Cross-Check with Rust (protocol/vectors/golden.json)
// ============================================================================
void test_cbor_and_golden_vectors() noexcept {
    std::array<uint8_t, openplaten::kMaxCborPayload> cbor_buf{};
    std::array<uint8_t, openplaten::kMaxWireUsbFrame> wire_buf{};

    // --- Golden 1: ping ---
    {
        openplaten::EnvelopeHeader hdr{1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::Ping)};
        openplaten::PingPong ping{123456u};
        size_t cbor_len = 0;
        CHECK(openplaten::encode_envelope(hdr, ping, cbor_buf, cbor_len) == openplaten::CborError::Ok);
        const std::span<const uint8_t> cbor(cbor_buf.data(), cbor_len);
        const auto wire_len = openplaten::usb_frame_encode(cbor, wire_buf);
        CHECK(wire_len.has_value());
        const std::span<const uint8_t> wire(wire_buf.data(), *wire_len);

        std::printf("[GOLDEN] ping:\n");
        print_hex("cbor_hex", cbor);
        print_hex("usb_wire_hex", wire);

        CHECK(bytes_eq_hex(cbor, "a30001020203a1001a0001e240"));
        CHECK(bytes_eq_hex(wire, "02a30601020203a1021a0601e2400e4100"));

        openplaten::EnvelopeView view{};
        CHECK(openplaten::decode_envelope(cbor, view) == openplaten::CborError::Ok);
        CHECK(view.header.seq == 1u && !view.header.ack.has_value() &&
              view.header.typed() == openplaten::MsgType::Ping);
        openplaten::PingPong dec{};
        CHECK(openplaten::decode_payload(view.payload_cbor, dec, 1u) == openplaten::CborError::Ok);
        CHECK(dec.ts_ms == 123456u);
    }

    // --- Golden 2: hello (1024x600 -5B) ---
    {
        openplaten::EnvelopeHeader hdr{1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::Hello)};
        openplaten::Hello h{};
        h.protocol_version = 1u;
        CHECK(h.device_id.assign("openplaten-lcd5-001"));
        h.boot_id = 0x01020304u;
        CHECK(h.fw_version.assign("0.1.0"));
        h.capabilities   = 0x07u;
        h.screen_w       = 1024u;
        h.screen_h       = 600u;
        h.scene_revision = 0u;
        std::array<uint8_t, 32> nonce{};
        for (size_t i = 0; i < 32u; ++i) nonce[i] = static_cast<uint8_t>(i + 1u);
        h.auth_nonce = nonce;

        size_t cbor_len = 0;
        CHECK(openplaten::encode_envelope(hdr, h, cbor_buf, cbor_len) == openplaten::CborError::Ok);
        const std::span<const uint8_t> cbor(cbor_buf.data(), cbor_len);
        const auto wire_len = openplaten::usb_frame_encode(cbor, wire_buf);
        CHECK(wire_len.has_value());

        CHECK(bytes_eq_hex(
            cbor,
            "a30001020003a9000101736f70656e706c6174656e2d6c6364352d303031021a010203040365302e312e300407051904000619025807000958200102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20"));
        CHECK(bytes_eq_hex(
            std::span<const uint8_t>(wire_buf.data(), *wire_len),
            "02a30301020303a9290101736f70656e706c6174656e2d6c6364352d303031021a010203040365302e312e300407051904060619025807260958200102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f2079b800"));

        openplaten::EnvelopeView view{};
        CHECK(openplaten::decode_envelope(cbor, view) == openplaten::CborError::Ok);
        openplaten::Hello dec{};
        CHECK(openplaten::decode_payload(view.payload_cbor, dec, 1u) == openplaten::CborError::Ok);
        CHECK(dec.device_id.view() == "openplaten-lcd5-001");
        CHECK(dec.boot_id == 0x01020304u && dec.screen_w == 1024u && dec.screen_h == 600u);
        CHECK(dec.auth_nonce.has_value() && *dec.auth_nonce == nonce);
    }

    // --- Golden 3: hello_ack ---
    {
        openplaten::EnvelopeHeader hdr{1u, 1u, static_cast<uint32_t>(openplaten::MsgType::HelloAck)};
        openplaten::HelloAck ack{};
        ack.protocol_version        = 1u;
        ack.session_id              = 42u;
        ack.negotiated_caps         = 7u;
        ack.authenticated           = true;
        ack.initial_control_credits = 16u;
        ack.initial_bulk_credits    = 4u;
        ack.utc_epoch_secs          = 0x694bb6c7u;
        openplaten::FixedString<openplaten::kMaxPosixTzLen> tz{};
        CHECK(tz.assign("CST6CDT,M3.2.0,M11.1.0"));
        ack.posix_tz = tz;
        std::array<uint8_t, 32> mac{};
        CHECK(from_hex("1290b85132675a359f17df652a24d12475ecc383e88b1dac8c24b05b19a7bece", mac) == 32u);
        ack.auth_mac = mac;

        size_t cbor_len = 0;
        CHECK(openplaten::encode_envelope(hdr, ack, cbor_buf, cbor_len) == openplaten::CborError::Ok);
        const std::span<const uint8_t> cbor(cbor_buf.data(), cbor_len);
        const auto wire_len = openplaten::usb_frame_encode(cbor, wire_buf);
        CHECK(wire_len.has_value());

        CHECK(bytes_eq_hex(
            cbor,
            "a400010101020103a9000101182a020703f504100504061a694bb6c70776435354364344542c4d332e322e302c4d31312e312e300858201290b85132675a359f17df652a24d12475ecc383e88b1dac8c24b05b19a7bece"));
        CHECK(bytes_eq_hex(
            std::span<const uint8_t>(wire_buf.data(), *wire_len),
            "02a408010101020103a9500101182a020703f504100504061a694bb6c70776435354364344542c4d332e322e302c4d31312e312e300858201290b85132675a359f17df652a24d12475ecc383e88b1dac8c24b05b19a7bece565f00"));

        openplaten::EnvelopeView view{};
        CHECK(openplaten::decode_envelope(cbor, view) == openplaten::CborError::Ok);
        openplaten::HelloAck dec{};
        CHECK(openplaten::decode_payload(view.payload_cbor, dec, 1u) == openplaten::CborError::Ok);
        CHECK(dec.session_id == 42u && dec.authenticated && dec.posix_tz.has_value() &&
              dec.posix_tz->view() == "CST6CDT,M3.2.0,M11.1.0");
    }

    // --- Golden 4: input_event ---
    {
        openplaten::EnvelopeHeader hdr{2u, 1u, static_cast<uint32_t>(openplaten::MsgType::InputEvent)};
        openplaten::InputEvent ev{};
        ev.event_id       = 1u;
        ev.scene_revision = 1u;
        CHECK(ev.widget_id.assign("btn_mute"));
        ev.kind  = openplaten::InputKind::Press;
        ev.value = std::nullopt;

        size_t cbor_len = 0;
        CHECK(openplaten::encode_envelope(hdr, ev, cbor_buf, cbor_len) == openplaten::CborError::Ok);
        const std::span<const uint8_t> cbor(cbor_buf.data(), cbor_len);
        const auto wire_len = openplaten::usb_frame_encode(cbor, wire_buf);
        CHECK(wire_len.has_value());
        const std::span<const uint8_t> wire(wire_buf.data(), *wire_len);

        std::printf("[GOLDEN] input_event:\n");
        print_hex("cbor_hex", cbor);
        print_hex("usb_wire_hex", wire);

        CHECK(bytes_eq_hex(cbor, "a400020101021003a400010101026862746e5f6d7574650300"));
        CHECK(bytes_eq_hex(wire, "02a408020101021003a40f010101026862746e5f6d7574650303e64600"));

        openplaten::EnvelopeView view{};
        CHECK(openplaten::decode_envelope(cbor, view) == openplaten::CborError::Ok);
        openplaten::InputEvent dec{};
        CHECK(openplaten::decode_payload(view.payload_cbor, dec, 1u) == openplaten::CborError::Ok);
        CHECK(dec.event_id == 1u && dec.scene_revision == 1u && dec.widget_id.view() == "btn_mute" &&
              dec.kind == openplaten::InputKind::Press && !dec.value.has_value());
    }

    // --- Golden 5: telemetry (nested PowerTelemetry, negative current_ma & wifi_rssi_dbm) ---
    {
        openplaten::EnvelopeHeader hdr{3u, 2u, static_cast<uint32_t>(openplaten::MsgType::Telemetry)};
        openplaten::Telemetry tel{};
        tel.power.battery_present    = true;
        tel.power.external_power     = true;
        tel.power.charging           = false;
        tel.power.usb_bus_active     = true;
        tel.power.voltage_mv         = static_cast<uint16_t>(4120u);
        tel.power.current_ma         = -380;
        tel.power.state_of_charge    = static_cast<uint8_t>(85u);
        tel.power.measurement_source = openplaten::MeasurementSource::FuelGaugeI2c;
        tel.power.sample_age_ms      = 250u;
        tel.wifi_rssi_dbm            = -58;
        tel.free_internal_sram_bytes = 180224u;
        tel.largest_dma_block_bytes  = 65536u;
        tel.free_psram_bytes         = 4194304u;
        tel.active_transport         = openplaten::ActiveTransportCode::Usb;
        tel.display_state            = openplaten::DisplayStateCode::On;
        tel.rgb_underrun_count       = 0u;
        tel.uptime_ms                = 90000u;

        size_t cbor_len = 0;
        CHECK(openplaten::encode_envelope(hdr, tel, cbor_buf, cbor_len) == openplaten::CborError::Ok);
        const std::span<const uint8_t> cbor(cbor_buf.data(), cbor_len);
        const auto wire_len = openplaten::usb_frame_encode(cbor, wire_buf);
        CHECK(wire_len.has_value());

        CHECK(bytes_eq_hex(
            cbor,
            "a400030102020603a900a900f501f502f403f5041910180539017b06185507020818fa013839021a0002c000031a00010000041a00400000050106000700081a00015f90"));
        CHECK(bytes_eq_hex(
            std::span<const uint8_t>(wire_buf.data(), *wire_len),
            "02a408030102020603a902a91df501f502f403f5041910180539017b06185507020818fa013839021a0302c003031a02010103041a02400104050106020703081a06015f90573900"));

        openplaten::EnvelopeView view{};
        CHECK(openplaten::decode_envelope(cbor, view) == openplaten::CborError::Ok);
        openplaten::Telemetry dec{};
        CHECK(openplaten::decode_payload(view.payload_cbor, dec, 1u) == openplaten::CborError::Ok);
        CHECK(dec.power.current_ma == -380 && dec.wifi_rssi_dbm == -58 &&
              dec.power.state_of_charge == 85u && dec.free_psram_bytes == 4194304u);
    }

    // --- Golden 6: widget_patch ---
    {
        openplaten::EnvelopeHeader hdr{4u, 3u, static_cast<uint32_t>(openplaten::MsgType::WidgetPatch)};
        static openplaten::WidgetPatch patch{};
        patch = openplaten::WidgetPatch{};
        patch.base_rev  = 1u;
        patch.patch_seq = 10u;

        openplaten::WidgetDelta d{};
        CHECK(d.widget_id.assign("slider_vol"));
        d.label    = openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated("Master");
        d.sublabel = openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated("65%");
        d.bg_rgb   = 0x1E1E2Eu;
        d.fg_rgb   = 0xCDD6F4u;
        d.value    = 650;
        std::array<uint8_t, 16> h16{};
        for (size_t i = 0; i < 16u; ++i) h16[i] = static_cast<uint8_t>(0x10u + i);
        d.img_hash16 = h16;
        d.active     = true;
        d.visible    = true;
        d.enabled    = true;
        CHECK(patch.deltas.push_back(d));

        size_t cbor_len = 0;
        CHECK(openplaten::encode_envelope(hdr, patch, cbor_buf, cbor_len) == openplaten::CborError::Ok);
        const std::span<const uint8_t> cbor(cbor_buf.data(), cbor_len);
        const auto wire_len = openplaten::usb_frame_encode(cbor, wire_buf);
        CHECK(wire_len.has_value());

        CHECK(bytes_eq_hex(
            cbor,
            "a40004010302182503a30001010a0281aa006a736c696465725f766f6c01664d61737465720263363525031a001e1e2e041a00cdd6f40519028a0750101112131415161718191a1b1c1d1e1f08f509f50af5"));
        CHECK(bytes_eq_hex(
            std::span<const uint8_t>(wire_buf.data(), *wire_len),
            "02a40904010302182503a30701010a0281aa1b6a736c696465725f766f6c01664d61737465720263363525031a061e1e2e041a22cdd6f40519028a0750101112131415161718191a1b1c1d1e1f08f509f50af5cb4800"));

        openplaten::EnvelopeView view{};
        CHECK(openplaten::decode_envelope(cbor, view) == openplaten::CborError::Ok);
        static openplaten::WidgetPatch dec{};
        CHECK(openplaten::decode_payload(view.payload_cbor, dec, 1u) == openplaten::CborError::Ok);
        CHECK(dec.base_rev == 1u && dec.patch_seq == 10u && dec.deltas.size() == 1u);
        CHECK(dec.deltas[0].widget_id.view() == "slider_vol" && dec.deltas[0].value == 650);
    }

    // --- Golden 7: scene_chunk_260b (COBS 254-byte 0xFF block boundary) ---
    {
        openplaten::EnvelopeHeader hdr{5u, 4u, static_cast<uint32_t>(openplaten::MsgType::SceneChunk)};
        static openplaten::SceneChunk sc{};
        sc = openplaten::SceneChunk{};
        sc.rev    = 2u;
        sc.offset = 0u;
        std::array<uint8_t, 260> chunk_bytes{};
        for (size_t i = 0; i < 260u; ++i) {
            chunk_bytes[i] = static_cast<uint8_t>((i % 255u) + 1u);
        }
        CHECK(sc.data.assign(chunk_bytes));

        size_t cbor_len = 0;
        CHECK(openplaten::encode_envelope(hdr, sc, cbor_buf, cbor_len) == openplaten::CborError::Ok);
        const std::span<const uint8_t> cbor(cbor_buf.data(), cbor_len);
        const auto wire_len = openplaten::usb_frame_encode(cbor, wire_buf);
        CHECK(wire_len.has_value());

        CHECK(bytes_eq_hex(
            cbor,
            "a40005010402182103a300020100025901040102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f606162636465666768696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9fa0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc0c1c2c3c4c5c6c7c8c9cacbcccdcecfd0d1d2d3d4d5d6d7d8d9dadbdcdddedfe0e1e2e3e4e5e6e7e8e9eaebecedeeeff0f1f2f3f4f5f6f7f8f9fafbfcfdfeff0102030405"));
        CHECK(bytes_eq_hex(
            std::span<const uint8_t>(wire_buf.data(), *wire_len),
            "02a40905010402182103a3030201ff025901040102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f606162636465666768696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9fa0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc0c1c2c3c4c5c6c7c8c9cacbcccdcecfd0d1d2d3d4d5d6d7d8d9dadbdcdddedfe0e1e2e3e4e5e6e7e8e9eaebecedeeeff0f1f2f3f4f5f6f7f8f9fa0dfbfcfdfeff01020304056d0400"));

        openplaten::UsbFrameDecoder dec_stream{};
        size_t got = 0;
        dec_stream.feed(std::span<const uint8_t>(wire_buf.data(), *wire_len),
                        [&](std::span<const uint8_t> p) {
                            ++got;
                            openplaten::EnvelopeView ev{};
                            CHECK(openplaten::decode_envelope(p, ev) == openplaten::CborError::Ok);
                            static openplaten::SceneChunk sc_d{};
                            CHECK(openplaten::decode_payload(ev.payload_cbor, sc_d, 1u) == openplaten::CborError::Ok);
                            CHECK(sc_d.rev == 2u && sc_d.data.size() == 260u);
                            CHECK(std::memcmp(sc_d.data.data.data(), chunk_bytes.data(), 260u) == 0);
                        });
        CHECK(got == 1u);
    }

    // --- Round-trip remaining schema messages ---
    {
        size_t len = 0;
        openplaten::EnvelopeView v{};

        // CreditGrant
        openplaten::CreditGrant cg{1u, 12u};
        CHECK(openplaten::encode_envelope({5u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::CreditGrant)},
                                   cg, cbor_buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({cbor_buf.data(), len}, v) == openplaten::CborError::Ok);
        openplaten::CreditGrant cg_d{};
        CHECK(openplaten::decode_payload(v.payload_cbor, cg_d, 1u) == openplaten::CborError::Ok);
        CHECK(cg_d.lane == 1u && cg_d.credits == 12u);

        // Superseded
        openplaten::Superseded sup{99u, openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated("usb takeover")};
        CHECK(openplaten::encode_envelope({6u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::Superseded)},
                                   sup, cbor_buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({cbor_buf.data(), len}, v) == openplaten::CborError::Ok);
        openplaten::Superseded sup_d{};
        CHECK(openplaten::decode_payload(v.payload_cbor, sup_d, 1u) == openplaten::CborError::Ok);
        CHECK(sup_d.new_session_id == 99u && sup_d.reason->view() == "usb takeover");

        // SceneBegin / SceneChunk / SceneCommit / SceneApplied / ResyncRequired
        openplaten::SceneBegin sb{7u, 1024u, {}};
        sb.sha256.fill(0xAAu);
        CHECK(openplaten::encode_envelope({7u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::SceneBegin)},
                                   sb, cbor_buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({cbor_buf.data(), len}, v) == openplaten::CborError::Ok);
        openplaten::SceneBegin sb_d{};
        CHECK(openplaten::decode_payload(v.payload_cbor, sb_d, 1u) == openplaten::CborError::Ok);
        CHECK(sb_d.rev == 7u && sb_d.total_len == 1024u && sb_d.sha256[31] == 0xAAu);

        // Toast & AssetPutStart & EnterBootloader & Reboot
        openplaten::Toast toast{openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated("Connected"), 2500u};
        CHECK(openplaten::encode_envelope({8u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::Toast)},
                                   toast, cbor_buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({cbor_buf.data(), len}, v) == openplaten::CborError::Ok);
        openplaten::Toast toast_d{};
        CHECK(openplaten::decode_payload(v.payload_cbor, toast_d, 1u) == openplaten::CborError::Ok);
        CHECK(toast_d.message.view() == "Connected" && toast_d.duration_ms == 2500u);

        openplaten::EnterBootloader bl{openplaten::kBootloaderMagic};
        CHECK(openplaten::encode_envelope({9u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::EnterBootloader)},
                                   bl, cbor_buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({cbor_buf.data(), len}, v) == openplaten::CborError::Ok);
        openplaten::EnterBootloader bl_d{};
        CHECK(openplaten::decode_payload(v.payload_cbor, bl_d, 1u) == openplaten::CborError::Ok);
        CHECK(bl_d.confirm_magic == openplaten::kBootloaderMagic);

        openplaten::Reboot rb{500u};
        CHECK(openplaten::encode_envelope({10u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::Reboot)},
                                   rb, cbor_buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({cbor_buf.data(), len}, v) == openplaten::CborError::Ok);
        openplaten::Reboot rb_d{};
        CHECK(openplaten::decode_payload(v.payload_cbor, rb_d, 1u) == openplaten::CborError::Ok);
        CHECK(rb_d.delay_ms == 500u);
    }

    // --- Negative CBOR: duplicate_cbor_key from golden.json ---
    {
        std::array<uint8_t, 32> dup{};
        const size_t n = from_hex("a400010002020203a1001a0001e240", dup);
        openplaten::EnvelopeView view{};
        CHECK(openplaten::decode_envelope(std::span<const uint8_t>(dup.data(), n), view) ==
              openplaten::CborError::DuplicateKey);
    }

    // --- Negative CBOR: nesting_too_deep from golden.json (9 nested arrays) ---
    {
        std::array<uint8_t, 16> deep{};
        const size_t n = from_hex("818181818181818180", deep);
        openplaten::CborReader r(std::span<const uint8_t>(deep.data(), n));
        CHECK(r.skip_value(0u) == openplaten::CborError::MaxDepthExceeded);

        // 8 nested arrays is at the boundary and MUST succeed
        std::array<uint8_t, 16> ok8{};
        const size_t n8 = from_hex("8181818181818180", ok8);
        openplaten::CborReader r8(std::span<const uint8_t>(ok8.data(), n8));
        CHECK(r8.skip_value(0u) == openplaten::CborError::Ok);
    }

    // --- Additional negative vectors from golden.json ---
    {
        // non_minimal_dup_key: a2 00 01 18 00 02
        std::array<uint8_t, 16> nm{};
        const size_t n1 = from_hex("a20001180002", nm);
        CHECK(openplaten::CborReader(std::span<const uint8_t>(nm.data(), n1)).skip_value(0u) ==
              openplaten::CborError::DuplicateKey);

        // indefinite_length_cbor: bf ff
        std::array<uint8_t, 8> indef{};
        const size_t n2 = from_hex("bfff", indef);
        CHECK(openplaten::CborReader(std::span<const uint8_t>(indef.data(), n2)).skip_value(0u) ==
              openplaten::CborError::IndefiniteLengthUnsupported);

        // trailing_cbor_bytes: a0 00
        std::array<uint8_t, 8> trail{};
        const size_t n3 = from_hex("a000", trail);
        openplaten::EnvelopeView ev{};
        CHECK(openplaten::decode_envelope(std::span<const uint8_t>(trail.data(), n3), ev) ==
              openplaten::CborError::TrailingBytes);
    }

    // --- UTF-8 char-boundary safe FixedString::from_truncated ---
    {
        // "ab" (2B) + "€" (3B: E2 82 AC) = 5 bytes total; truncating to 4 or 3 bytes MUST yield "ab"
        const std::string_view euro_str = "ab\xE2\x82\xAC";
        const auto t4 = openplaten::FixedString<4>::from_truncated(euro_str);
        const auto t3 = openplaten::FixedString<3>::from_truncated(euro_str);
        const auto t5 = openplaten::FixedString<5>::from_truncated(euro_str);
        CHECK(t4.view() == "ab" && t4.size() == 2u);
        CHECK(t3.view() == "ab" && t3.size() == 2u);
        CHECK(t5.view() == euro_str && t5.size() == 5u);

        // 4-byte UTF-8 emoji (F0 9F 8E 9B) truncated to 3 bytes MUST yield empty string (valid UTF-8)
        const std::string_view emoji_str = "\xF0\x9F\x8E\x9B";
        const auto e3 = openplaten::FixedString<3>::from_truncated(emoji_str);
        CHECK(e3.empty());

        // Truncated string must pass strict CborWriter::write_text UTF-8 validation
        openplaten::CborWriter w(cbor_buf);
        CHECK(w.write_text(t4.view()) == openplaten::CborError::Ok);
    }

    // --- Forward-compat: unknown map keys & unknown msg_type ---
    {
        openplaten::CborWriter w(cbor_buf);
        CHECK(w.write_map_header(4) == openplaten::CborError::Ok);
        CHECK(w.write_uint(0) == openplaten::CborError::Ok);
        CHECK(w.write_uint(77) == openplaten::CborError::Ok);
        CHECK(w.write_uint(2) == openplaten::CborError::Ok);
        CHECK(w.write_uint(999) == openplaten::CborError::Ok);  // unknown msg_type
        CHECK(w.write_uint(3) == openplaten::CborError::Ok);
        CHECK(w.write_map_header(1) == openplaten::CborError::Ok);
        CHECK(w.write_uint(42) == openplaten::CborError::Ok);
        CHECK(w.write_text("future_field") == openplaten::CborError::Ok);
        CHECK(w.write_uint(99) == openplaten::CborError::Ok);  // unknown envelope key
        CHECK(w.write_array_header(2) == openplaten::CborError::Ok);
        CHECK(w.write_int(-123) == openplaten::CborError::Ok);
        CHECK(w.write_bool(true) == openplaten::CborError::Ok);

        openplaten::EnvelopeView view{};
        CHECK(openplaten::decode_envelope(w.written(), view) == openplaten::CborError::Ok);
        CHECK(view.header.seq == 77u && view.header.msg_type == 999u);
    }

    // --- INT64_MIN / UINT64_MAX round-trip + extreme integer map keys in skip_value ---
    {
        openplaten::CborWriter w(cbor_buf);
        CHECK(w.write_int(std::numeric_limits<int64_t>::min()) == openplaten::CborError::Ok);
        CHECK(w.write_uint(std::numeric_limits<uint64_t>::max()) == openplaten::CborError::Ok);

        openplaten::CborReader r(w.written());
        int64_t min_v  = 0;
        uint64_t max_v = 0;
        CHECK(r.read_int(min_v) == openplaten::CborError::Ok && min_v == std::numeric_limits<int64_t>::min());
        CHECK(r.read_uint(max_v) == openplaten::CborError::Ok && max_v == std::numeric_limits<uint64_t>::max());

        // Map with UINT64_MAX key and -2^64 key (nint arg=UINT64_MAX): distinct, MUST skip cleanly
        const std::array<uint8_t, 21> extreme_map{
            0xA2u,
            0x1Bu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0x01u,
            0x3Bu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0x02u,
        };
        openplaten::CborReader r_ext(extreme_map);
        CHECK(r_ext.skip_value(0u) == openplaten::CborError::Ok && r_ext.eof());

        // Duplicate UINT64_MAX key inside skipped map MUST be rejected
        const std::array<uint8_t, 21> dup_extreme_map{
            0xA2u,
            0x1Bu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0x01u,
            0x1Bu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0x02u,
        };
        openplaten::CborReader r_dup(dup_extreme_map);
        CHECK(r_dup.skip_value(0u) == openplaten::CborError::DuplicateKey);
    }

    // --- Invalid UTF-8 & non-canonical RFC 8949 simple values (< 32) ---
    {
        // Overlong 2-byte UTF-8: 0xC0 0xAF in major 3 text string (0x62 0xC0 0xAF)
        const std::array<uint8_t, 3> bad_utf8_overlong{0x62u, 0xC0u, 0xAFu};
        // UTF-16 surrogate U+D800: 0xED 0xA0 0x80
        const std::array<uint8_t, 4> bad_utf8_surrogate{0x63u, 0xEDu, 0xA0u, 0x80u};
        // Out of range > U+10FFFF: 0xF4 0x90 0x80 0x80
        const std::array<uint8_t, 5> bad_utf8_high{0x64u, 0xF4u, 0x90u, 0x80u, 0x80u};

        std::string_view sv{};
        CHECK(openplaten::CborReader(bad_utf8_overlong).read_text(sv) == openplaten::CborError::InvalidUtf8);
        CHECK(openplaten::CborReader(bad_utf8_surrogate).read_text(sv) == openplaten::CborError::InvalidUtf8);
        CHECK(openplaten::CborReader(bad_utf8_high).read_text(sv) == openplaten::CborError::InvalidUtf8);
        CHECK(openplaten::CborReader(bad_utf8_overlong).skip_value(0u) == openplaten::CborError::InvalidUtf8);
        CHECK(openplaten::CborReader(bad_utf8_surrogate).skip_value(0u) == openplaten::CborError::InvalidUtf8);

        // Non-canonical RFC 8949 simple value 0xF8 0x1F (31 < 32) MUST be rejected
        const std::array<uint8_t, 2> bad_simple_31{0xF8u, 0x1Fu};
        const std::array<uint8_t, 2> bad_simple_00{0xF8u, 0x00u};
        const std::array<uint8_t, 2> ok_simple_32{0xF8u, 0x20u};
        CHECK(openplaten::CborReader(bad_simple_31).skip_value(0u) == openplaten::CborError::InvalidType);
        CHECK(openplaten::CborReader(bad_simple_00).skip_value(0u) == openplaten::CborError::InvalidType);
        CHECK(openplaten::CborReader(ok_simple_32).skip_value(0u) == openplaten::CborError::Ok);
    }

    // --- Semantic validation parity with Rust openplaten-protocol ---
    {
        size_t len = 0;

        // Hello.protocol_version == 0 rejected
        openplaten::Hello bad_h{};
        bad_h.protocol_version = 0u;
        CHECK(bad_h.device_id.assign("dev"));
        CHECK(bad_h.fw_version.assign("0.1.0"));
        CHECK(openplaten::encode_envelope({1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::Hello)},
                                   bad_h, cbor_buf, len) == openplaten::CborError::OutOfRange);

        // SceneBegin rev == 0 or total_len == 0 rejected
        openplaten::SceneBegin bad_sb{0u, 100u, {}};
        CHECK(openplaten::encode_envelope({1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::SceneBegin)},
                                   bad_sb, cbor_buf, len) == openplaten::CborError::OutOfRange);
        bad_sb.rev       = 1u;
        bad_sb.total_len = 0u;
        CHECK(openplaten::encode_envelope({1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::SceneBegin)},
                                   bad_sb, cbor_buf, len) == openplaten::CborError::OutOfRange);

        // WidgetDelta RGB > 0x00FFFFFF rejected
        openplaten::WidgetDelta bad_wd{};
        CHECK(bad_wd.widget_id.assign("w1"));
        bad_wd.bg_rgb = 0x01000000u;
        openplaten::CborWriter w_wd(cbor_buf);
        CHECK(openplaten::encode_payload(w_wd, bad_wd) == openplaten::CborError::OutOfRange);

        // AssetPutStart: mismatched hash16 vs sha256_full[..16] rejected; valid accepted
        openplaten::AssetPutStart ap{};
        ap.sha256_full.fill(0x55u);
        ap.hash16.fill(0x44u);  // mismatch!
        ap.width     = 64u;
        ap.height    = 64u;
        ap.total_len = 8192u;
        CHECK(openplaten::encode_envelope({1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::AssetPutStart)},
                                   ap, cbor_buf, len) == openplaten::CborError::OutOfRange);
        ap.hash16.fill(0x55u);  // matches sha256_full[..16]
        CHECK(openplaten::encode_envelope({1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::AssetPutStart)},
                                   ap, cbor_buf, len) == openplaten::CborError::Ok);
        openplaten::EnvelopeView v{};
        CHECK(openplaten::decode_envelope({cbor_buf.data(), len}, v) == openplaten::CborError::Ok);
        openplaten::AssetPutStart ap_d{};
        CHECK(openplaten::decode_payload(v.payload_cbor, ap_d, 1u) == openplaten::CborError::Ok);
        CHECK(ap_d.width == 64u && ap_d.height == 64u && ap_d.total_len == 8192u);

        // CreditGrant invalid lane rejected
        openplaten::CreditGrant bad_cg{2u, 4u};
        CHECK(openplaten::encode_envelope({1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::CreditGrant)},
                                   bad_cg, cbor_buf, len) == openplaten::CborError::OutOfRange);
    }
}

// ============================================================================
// 4. CH422G Shadow Register & Probe Filter Tests
// ============================================================================
void test_ch422g_shadow() noexcept {
    openplaten::Ch422gShadow s{};

    // Verify startup defaults: SD_CS=1 (deselected), LCD_BL=0 (off), EXIO5=0
    CHECK(s.get_pin(openplaten::ch422g_pin::kExio4SdCs) == true);
    CHECK(s.get_pin(openplaten::ch422g_pin::kExio2LcdBl) == false);
    CHECK(s.get_pin(openplaten::ch422g_pin::kExio1TpRst) == true);
    CHECK(s.get_pin(openplaten::ch422g_pin::kExio3LcdRst) == true);
    CHECK(s.get_pin(openplaten::ch422g_pin::kExio5Di1) == false);
    CHECK(s.out_byte() == 0x1Au);

    // Atomic single-bit update: turning backlight ON must NOT disturb SD_CS or resets
    const auto b1 = s.set_pin(openplaten::ch422g_pin::kExio2LcdBl, true);
    CHECK(b1.has_value() && *b1 == 0x1Eu);
    CHECK(s.get_pin(openplaten::ch422g_pin::kExio4SdCs) == true);
    CHECK(s.get_pin(openplaten::ch422g_pin::kExio2LcdBl) == true);

    // Pulsing TP_RST LOW must leave BL ON and SD_CS HIGH
    const auto b2 = s.set_pin(openplaten::ch422g_pin::kExio1TpRst, false);
    CHECK(b2.has_value() && *b2 == 0x1Cu);
    CHECK(s.get_pin(openplaten::ch422g_pin::kExio2LcdBl) == true);
    CHECK(s.get_pin(openplaten::ch422g_pin::kExio4SdCs) == true);

    // Out-of-range pin index rejected
    CHECK(!s.set_pin(8u, true).has_value());

    // Safe read-only probe filter:
    //   - 0x36 (MAX17048) MUST be rejected (CH422G 0x20..0x3F overlap)
    //   - All of 0x20..0x3F rejected
    //   - 0x0B (LC709203F), 0x55 (BQ27441), 0x51 (PCF85063), 0x5D/0x14 (GT911) allowed
    CHECK(!openplaten::Ch422gShadow::is_safe_probe_addr(0x36u));
    for (uint8_t a = 0x20u; a <= 0x3Fu; ++a) {
        CHECK(openplaten::Ch422gShadow::is_ch422g_conflict_addr(a));
        CHECK(!openplaten::Ch422gShadow::is_safe_probe_addr(a));
    }
    CHECK(openplaten::Ch422gShadow::is_safe_probe_addr(0x0Bu));  // LC709203F
    CHECK(openplaten::Ch422gShadow::is_safe_probe_addr(0x55u));  // BQ27441
    CHECK(openplaten::Ch422gShadow::is_safe_probe_addr(0x51u));  // PCF85063
    CHECK(openplaten::Ch422gShadow::is_safe_probe_addr(0x5Du));  // GT911
    CHECK(openplaten::Ch422gShadow::is_safe_probe_addr(0x14u));  // GT911 alt
    CHECK(!openplaten::Ch422gShadow::is_safe_probe_addr(0x00u)); // Reserved
    CHECK(!openplaten::Ch422gShadow::is_safe_probe_addr(0x78u)); // Reserved 10-bit
}

// ============================================================================
// 5. Display/Transport/Power State Machines, CreditWindow & SerialModeMux Tests
// ============================================================================
void test_state_machines() noexcept {
    // 5A. USB-awake invariant + WIFI_PS_NONE while Display==ON + consume-first-wake-touch
    {
        openplaten::PowerDisplayConfig cfg{};
        cfg.dim_timeout_ms          = 10'000u;
        cfg.blank_timeout_ms        = 20'000u;
        cfg.panel_stop_timeout_ms   = 40'000u;
        cfg.light_sleep_timeout_ms  = 60'000u;
        cfg.transport_hysteresis_ms = 3'000u;

        openplaten::DevicePowerDisplayController ctrl(cfg);
        CHECK(ctrl.display_state() == openplaten::DisplayState::On);
        CHECK(ctrl.power_state() == openplaten::PowerState::Run);
        CHECK(ctrl.recommended_wifi_ps() == openplaten::WifiPsPolicy::None);

        // Active Wi-Fi while Display == ON MUST enforce WIFI_PS_NONE
        CHECK(ctrl.transition_transport(openplaten::TransportState::ActiveWifi, 100u));
        CHECK(ctrl.recommended_wifi_ps() == openplaten::WifiPsPolicy::None);
        CHECK(ctrl.power_state() == openplaten::PowerState::Run);

        // Hysteresis prevents rapid flip back to ActiveUsb within 3000 ms
        CHECK(!ctrl.transition_transport(openplaten::TransportState::ActiveUsb, 500u));
        CHECK(ctrl.transport_state() == openplaten::TransportState::ActiveWifi);

        // After hysteresis window, transition to ActiveUsb succeeds
        CHECK(ctrl.transition_transport(openplaten::TransportState::ActiveUsb, 4000u));
        CHECK(ctrl.transport_state() == openplaten::TransportState::ActiveUsb);

        // Advance well past light_sleep_timeout_ms: USB session MUST NEVER enter Light/DeepSleep!
        ctrl.tick(200'000u);
        CHECK(ctrl.display_state() == openplaten::DisplayState::PanelStopped);
        CHECK(ctrl.power_state() != openplaten::PowerState::LightSleep);
        CHECK(ctrl.power_state() != openplaten::PowerState::DeepSleep);

        // First touch while PanelStopped wakes display to ON and is CONSUMED
        CHECK(ctrl.on_touch_activity(200'100u) == openplaten::TouchDisposition::ConsumedForWake);
        CHECK(ctrl.display_state() == openplaten::DisplayState::On);
        CHECK(ctrl.power_state() == openplaten::PowerState::Run);
        CHECK(ctrl.recommended_wifi_ps() == openplaten::WifiPsPolicy::None);

        // Second touch while Display == ON forwards directly to UI
        CHECK(ctrl.on_touch_activity(200'200u) == openplaten::TouchDisposition::ForwardToUi);

        // Switch to Wi-Fi-only battery mode: blanked -> ModemSleep, then LightSleep
        ctrl.set_usb_bus_active(false);
        ctrl.set_external_power(false);
        CHECK(ctrl.transition_transport(openplaten::TransportState::ActiveWifi, 205'000u));

        // Blanked at +25s idle -> ModemSleep (WIFI_PS_MIN_MODEM)
        ctrl.tick(225'200u);
        CHECK(ctrl.display_state() == openplaten::DisplayState::Blanked);
        CHECK(ctrl.power_state() == openplaten::PowerState::ModemSleep);
        CHECK(ctrl.recommended_wifi_ps() == openplaten::WifiPsPolicy::MinModem);

        // Past light_sleep_timeout_ms -> LightSleep on battery Wi-Fi
        ctrl.tick(270'000u);
        CHECK(ctrl.power_state() == openplaten::PowerState::LightSleep);

        // Calling set_usb_bus_active(false) or set_external_power(false) during LightSleep
        // MUST preserve elapsed idle_ms and stay in LightSleep (no flicker back to ModemSleep!)
        ctrl.set_usb_bus_active(false);
        CHECK(ctrl.power_state() == openplaten::PowerState::LightSleep);
        ctrl.set_external_power(false);
        CHECK(ctrl.power_state() == openplaten::PowerState::LightSleep);

        // First wake touch from Blanked/PanelStopped consumes touch & restores WIFI_PS_NONE
        CHECK(ctrl.on_touch_activity(270'500u) == openplaten::TouchDisposition::ConsumedForWake);
        CHECK(ctrl.display_state() == openplaten::DisplayState::On);
        CHECK(ctrl.power_state() == openplaten::PowerState::Run);
        CHECK(ctrl.recommended_wifi_ps() == openplaten::WifiPsPolicy::None);
    }

    // 5A-2. Display Power Policy: DimOnly, AlwaysOn, skip-DimCue, and live update_config
    {
        // DimOnly: blank_timeout_ms == 0 never blanks, stops panel, or light-sleeps
        openplaten::PowerDisplayConfig dim_only{};
        dim_only.dim_timeout_ms         = 10'000u;
        dim_only.blank_timeout_ms       = 0u;
        dim_only.panel_stop_timeout_ms  = 40'000u;  // Ignored when blank_timeout_ms == 0
        dim_only.light_sleep_timeout_ms = 60'000u;  // Ignored when blank_timeout_ms == 0
        dim_only.deep_sleep_timeout_ms  = 90'000u;

        openplaten::DevicePowerDisplayController ctrl(dim_only);
        ctrl.set_usb_bus_active(false);
        ctrl.set_external_power(false);
        CHECK(ctrl.transition_transport(openplaten::TransportState::ActiveWifi, 0u));

        ctrl.tick(9'999u);
        CHECK(ctrl.display_state() == openplaten::DisplayState::On);
        CHECK(ctrl.is_backlight_on());
        ctrl.tick(10'000u);
        CHECK(ctrl.display_state() == openplaten::DisplayState::DimCue);
        CHECK(ctrl.is_backlight_on());
        CHECK(ctrl.power_state() == openplaten::PowerState::Run);
        CHECK(ctrl.recommended_wifi_ps() == openplaten::WifiPsPolicy::None);
        ctrl.tick(500'000u);
        CHECK(ctrl.display_state() == openplaten::DisplayState::DimCue);
        CHECK(ctrl.is_backlight_on());
        CHECK(ctrl.power_state() == openplaten::PowerState::Run);
        CHECK(ctrl.recommended_wifi_ps() == openplaten::WifiPsPolicy::None);

        // Live update_config from DimCue -> AlwaysOn wakes immediately to On
        openplaten::PowerDisplayConfig always_on = dim_only;
        always_on.dim_timeout_ms                 = 0u;
        always_on.blank_timeout_ms               = 0u;
        always_on.panel_stop_timeout_ms          = 0u;
        ctrl.update_config(always_on, 500'100u);
        CHECK(ctrl.config().dim_timeout_ms == 0u);
        CHECK(ctrl.config().blank_timeout_ms == 0u);
        CHECK(ctrl.display_state() == openplaten::DisplayState::On);
        CHECK(ctrl.power_state() == openplaten::PowerState::Run);
        ctrl.tick(1'000'000u);
        CHECK(ctrl.display_state() == openplaten::DisplayState::On);
        CHECK(ctrl.is_backlight_on());
        CHECK(ctrl.power_state() == openplaten::PowerState::Run);
        CHECK(ctrl.recommended_wifi_ps() == openplaten::WifiPsPolicy::None);

        // Skip DimCue: dim_timeout_ms == 0 with blank_timeout_ms > 0 goes straight to Blanked
        openplaten::PowerDisplayConfig no_dim{};
        no_dim.dim_timeout_ms         = 0u;
        no_dim.blank_timeout_ms       = 20'000u;
        no_dim.panel_stop_timeout_ms  = 40'000u;
        no_dim.light_sleep_timeout_ms = 60'000u;
        openplaten::DevicePowerDisplayController ctrl2(no_dim);
        ctrl2.set_usb_bus_active(false);
        ctrl2.set_external_power(false);
        CHECK(ctrl2.transition_transport(openplaten::TransportState::ActiveWifi, 0u));

        ctrl2.tick(19'999u);
        CHECK(ctrl2.display_state() == openplaten::DisplayState::On);
        ctrl2.tick(20'000u);
        CHECK(ctrl2.display_state() == openplaten::DisplayState::Blanked);
        CHECK(!ctrl2.is_backlight_on());
        CHECK(ctrl2.power_state() == openplaten::PowerState::ModemSleep);

        // Live update_config from Blanked -> DimOnly wakes to On and resets idle timer
        ctrl2.update_config(dim_only, 25'000u);
        CHECK(ctrl2.display_state() == openplaten::DisplayState::On);
        CHECK(ctrl2.is_backlight_on());
        CHECK(ctrl2.power_state() == openplaten::PowerState::Run);
        CHECK(ctrl2.recommended_wifi_ps() == openplaten::WifiPsPolicy::None);
        ctrl2.tick(34'999u);
        CHECK(ctrl2.display_state() == openplaten::DisplayState::On);
        ctrl2.tick(35'000u);
        CHECK(ctrl2.display_state() == openplaten::DisplayState::DimCue);
        ctrl2.tick(500'000u);
        CHECK(ctrl2.display_state() == openplaten::DisplayState::DimCue);

        // Live update_config from PanelStopped -> AlwaysOn wakes to On immediately
        ctrl2.update_config(no_dim, 500'100u);
        ctrl2.tick(541'000u);
        CHECK(ctrl2.display_state() == openplaten::DisplayState::PanelStopped);
        ctrl2.update_config(always_on, 542'000u);
        CHECK(ctrl2.display_state() == openplaten::DisplayState::On);
        CHECK(ctrl2.is_backlight_on());
        CHECK(ctrl2.power_state() == openplaten::PowerState::Run);
        CHECK(ctrl2.recommended_wifi_ps() == openplaten::WifiPsPolicy::None);
    }

    // 5B. CreditWindow dual-lane isolation
    {
        openplaten::CreditWindow cw(2u, 1u, 16u);
        CHECK(cw.try_consume(openplaten::CreditLane::Bulk));
        CHECK(!cw.try_consume(openplaten::CreditLane::Bulk));      // Bulk exhausted
        CHECK(cw.can_send(openplaten::CreditLane::Control));       // Control unaffected
        CHECK(cw.try_consume(openplaten::CreditLane::Control));
        cw.grant(openplaten::CreditLane::Bulk, 100u);
        CHECK(cw.available(openplaten::CreditLane::Bulk) == 16u);  // Capped at max
    }

    // 5C. SerialModeMux rules
    {
        openplaten::SerialModeMux mux{};
        CHECK(mux.mode() == openplaten::SerialMode::Discovery);
        CHECK(!mux.accepts_improv_bytes());
        CHECK(mux.accepts_binary_frames());

        // Provisioning requires explicit/first-boot flag and times out back to Discovery
        CHECK(!mux.enter_provisioning(1000u, false));
        CHECK(mux.enter_provisioning(1000u, true));
        CHECK(mux.accepts_improv_bytes());
        mux.tick(200'000u);
        CHECK(mux.mode() == openplaten::SerialMode::Discovery);

        // Connected mode blocks Improv provisioning
        CHECK(mux.on_authenticated_session());
        CHECK(mux.mode() == openplaten::SerialMode::Connected);
        CHECK(!mux.enter_provisioning(201'000u, true));

        // EnterBootloader rejected over Wi-Fi without physical confirmation, and on bad magic
        CHECK(!mux.request_bootloader(openplaten::kBootloaderMagic, /*over_usb=*/false, false));
        CHECK(!mux.request_bootloader(0x12345678u, /*over_usb=*/true, true));
        CHECK(mux.request_bootloader(openplaten::kBootloaderMagic, /*over_usb=*/true, false));
        CHECK(mux.mode() == openplaten::SerialMode::Bootloader);
    }
}

// ============================================================================
// 6. Active Board Profile (1024x600 LCD-5B Default) Constants Verification
// ============================================================================
void test_board_profile_constants() noexcept {
    namespace b = openplaten::board::active;
    CHECK(b::kLcdHRes == 1024u);
    CHECK(b::kLcdVRes == 600u);
    CHECK(b::kBounceBufferLines == 15u);
    CHECK((b::kLcdVRes % b::kBounceBufferLines) == 0u);
    CHECK(((b::kLcdVRes / b::kBounceBufferLines) % 2u) == 0u);
    CHECK(b::kBounceBufferSizePx == 1024u * 15u);
    CHECK(b::kBounceBufferTotalBytes == 61440u);   // 30 KiB x 2 = 60 KiB internal DMA SRAM
    CHECK(b::kSingleFbBytes == 1'228'800u);        // ~1.17 MiB PSRAM
    CHECK(b::kDoubleFbBytes == 2'457'600u);        // ~2.34 MiB PSRAM
    CHECK(b::kLcdPclkConservativeHz == 16'000'000u);
    CHECK(b::kLcdPclkSnappyHz == 20'000'000u);
    CHECK(b::kLcdPclkDefaultHz == 20'000'000u);    // 22.90 Hz snappy interactive default
    CHECK(b::kHardwareVerifiedPhase0A == true);
    CHECK(b::kPinI2cSda == 8 && b::kPinI2cScl == 9);
    CHECK(b::kPinTpIrq == 4);
}

// ============================================================================
// 7. SHA-256, HMAC-SHA256 & 2-Round Mutual Challenge-Response Handshake Tests
// ============================================================================
void test_sha256_hmac_and_mutual_auth() noexcept {
    // NIST FIPS 180-4 SHA-256 standard vectors
    {
        const uint8_t abc[] = {'a', 'b', 'c'};
        const auto d_abc    = openplaten::sha256(abc);
        CHECK(bytes_eq_hex(
            d_abc, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));

        const auto d_empty = openplaten::sha256(std::span<const uint8_t>{});
        CHECK(bytes_eq_hex(
            d_empty, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"));

        const std::string_view two_blk =
            "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        const auto d_2blk = openplaten::sha256(std::span<const uint8_t>(
            reinterpret_cast<const uint8_t*>(two_blk.data()), two_blk.size()));
        CHECK(bytes_eq_hex(
            d_2blk, "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"));
    }

    // RFC 4231 HMAC-SHA256 Test Case 2 ("Jefe") & Test Case 6 (131-byte key > 64B block)
    {
        const std::string_view key2 = "Jefe";
        const std::string_view msg2 = "what do ya want for nothing?";
        const auto mac2 = openplaten::hmac_sha256(
            std::span<const uint8_t>(reinterpret_cast<const uint8_t*>(key2.data()), key2.size()),
            std::span<const uint8_t>(reinterpret_cast<const uint8_t*>(msg2.data()), msg2.size()));
        CHECK(bytes_eq_hex(
            mac2, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"));

        std::array<uint8_t, 131> key6{};
        key6.fill(0xAAu);
        const std::string_view msg6 = "Test Using Larger Than Block-Size Key - Hash Key First";
        const auto mac6 = openplaten::hmac_sha256(
            key6,
            std::span<const uint8_t>(reinterpret_cast<const uint8_t*>(msg6.data()), msg6.size()));
        CHECK(bytes_eq_hex(
            mac6, "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"));
    }

    // Golden auth_vector from protocol/vectors/golden.json
    {
        const std::string_view psk_str = "openplaten-golden-test-psk-01234";
        const std::span<const uint8_t> psk(
            reinterpret_cast<const uint8_t*>(psk_str.data()), psk_str.size());
        std::array<uint8_t, 32> nonce{};
        for (size_t i = 0; i < 32u; ++i) nonce[i] = static_cast<uint8_t>(i + 1u);

        std::array<uint8_t, 32> mac{};
        CHECK(openplaten::compute_auth_mac(psk, openplaten::kDomainHubAuth, nonce, "openplaten-lcd5-001", mac));
        CHECK(bytes_eq_hex(
            mac, "1290b85132675a359f17df652a24d12475ecc383e88b1dac8c24b05b19a7bece"));
        CHECK(openplaten::verify_auth_mac(psk, openplaten::kDomainHubAuth, nonce, "openplaten-lcd5-001", mac));
    }

    // Full 2-round Mutual Handshake: AuthChallenge (8) + AuthResponse (9) + Transcript MACs
    {
        const std::string_view psk_str = "openplaten-golden-test-psk-01234";
        const std::span<const uint8_t> psk(
            reinterpret_cast<const uint8_t*>(psk_str.data()), psk_str.size());

        std::array<uint8_t, 32> device_nonce{};
        std::array<uint8_t, 32> hub_nonce{};
        for (size_t i = 0; i < 32u; ++i) {
            device_nonce[i] = static_cast<uint8_t>(i + 1u);
            hub_nonce[i]    = static_cast<uint8_t>(0xA1u + i);
        }

        openplaten::HandshakeTranscript t{};
        t.protocol_version = 1u;
        t.device_id        = "openplaten-lcd5-001";
        t.hub_id           = "openplaten-hub-main";
        t.boot_id          = 0x01020304u;
        t.session_id       = 42u;
        t.device_caps      = 7u;
        t.negotiated_caps  = 7u;
        t.device_nonce     = device_nonce;
        t.hub_nonce        = hub_nonce;

        std::array<uint8_t, 32> hub_mac{};
        std::array<uint8_t, 32> device_mac{};
        CHECK(openplaten::compute_transcript_mac(psk, openplaten::kDomainHubTranscript, t, hub_mac));
        CHECK(openplaten::compute_transcript_mac(psk, openplaten::kDomainDeviceTranscript, t, device_mac));
        CHECK(!openplaten::ct_eq_32(hub_mac, device_mac));  // Domain separation prevents reflection!

        std::printf("[GOLDEN] transcript_auth_vector:\n");
        print_hex("expected_hub_mac_hex", hub_mac);
        print_hex("expected_device_mac_hex", device_mac);

        // Byte-for-byte cross-check against Rust protocol/vectors/golden.json
        CHECK(bytes_eq_hex(
            hub_mac, "07801707b7c8371cdfe674e20d3c1b0ddac9cecaa81cc476eeec3ba538a0fc6e"));
        CHECK(bytes_eq_hex(
            device_mac, "6b896cbd3f22a8fd1452da431c2b7c0b165acef05e1467809da148b8dc35ecd9"));

        CHECK(openplaten::verify_transcript_mac(psk, openplaten::kDomainHubTranscript, t, hub_mac));
        CHECK(openplaten::verify_transcript_mac(psk, openplaten::kDomainDeviceTranscript, t, device_mac));
        CHECK(!openplaten::verify_transcript_mac(psk, openplaten::kDomainHubTranscript, t, device_mac));

        // Single bit-flip in hub_mac MUST fail constant-time verify
        auto flipped_mac = hub_mac;
        flipped_mac[31] ^= 0x01u;
        CHECK(!openplaten::verify_transcript_mac(psk, openplaten::kDomainHubTranscript, t, flipped_mac));

        // Byte-for-byte cross-check AuthChallenge (8) and AuthResponse (9) against golden.json
        std::array<uint8_t, openplaten::kMaxCborPayload> buf{};
        std::array<uint8_t, openplaten::kMaxWireUsbFrame> wire{};
        size_t len = 0;

        openplaten::AuthChallenge ch{};
        ch.protocol_version = 1u;
        CHECK(ch.hub_id.assign("openplaten-hub-main"));
        ch.session_id      = 42u;
        ch.negotiated_caps = 7u;
        ch.hub_nonce       = hub_nonce;
        ch.hub_mac         = hub_mac;

        CHECK(openplaten::encode_envelope(
                  {1u, 1u, static_cast<uint32_t>(openplaten::MsgType::AuthChallenge)}, ch, buf, len) ==
              openplaten::CborError::Ok);
        CHECK(bytes_eq_hex(
            std::span<const uint8_t>(buf.data(), len),
            "a400010101020803a6000101736f70656e706c6174656e2d6875622d6d61696e02182a0307045820a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc005582007801707b7c8371cdfe674e20d3c1b0ddac9cecaa81cc476eeec3ba538a0fc6e"));
        const auto ch_wlen = openplaten::usb_frame_encode(std::span<const uint8_t>(buf.data(), len), wire);
        CHECK(ch_wlen.has_value());
        CHECK(bytes_eq_hex(
            std::span<const uint8_t>(wire.data(), *ch_wlen),
            "02a408010101020803a6640101736f70656e706c6174656e2d6875622d6d61696e02182a0307045820a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc005582007801707b7c8371cdfe674e20d3c1b0ddac9cecaa81cc476eeec3ba538a0fc6e4e5f00"));

        openplaten::EnvelopeView v{};
        CHECK(openplaten::decode_envelope({buf.data(), len}, v) == openplaten::CborError::Ok);
        CHECK(v.header.typed() == openplaten::MsgType::AuthChallenge);
        openplaten::AuthChallenge ch_d{};
        CHECK(openplaten::decode_payload(v.payload_cbor, ch_d, 1u) == openplaten::CborError::Ok);
        CHECK(ch_d.hub_id.view() == "openplaten-hub-main" && ch_d.session_id == 42u &&
              openplaten::ct_eq_32(ch_d.hub_nonce, hub_nonce) && openplaten::ct_eq_32(ch_d.hub_mac, hub_mac));

        openplaten::AuthResponse resp{42u, device_mac};
        CHECK(openplaten::encode_envelope(
                  {2u, 1u, static_cast<uint32_t>(openplaten::MsgType::AuthResponse)}, resp, buf, len) ==
              openplaten::CborError::Ok);
        CHECK(bytes_eq_hex(
            std::span<const uint8_t>(buf.data(), len),
            "a400020101020903a200182a0158206b896cbd3f22a8fd1452da431c2b7c0b165acef05e1467809da148b8dc35ecd9"));
        const auto rp_wlen = openplaten::usb_frame_encode(std::span<const uint8_t>(buf.data(), len), wire);
        CHECK(rp_wlen.has_value());
        CHECK(bytes_eq_hex(
            std::span<const uint8_t>(wire.data(), *rp_wlen),
            "02a408020101020903a228182a0158206b896cbd3f22a8fd1452da431c2b7c0b165acef05e1467809da148b8dc35ecd9162500"));

        CHECK(openplaten::decode_envelope({buf.data(), len}, v) == openplaten::CborError::Ok);
        CHECK(v.header.typed() == openplaten::MsgType::AuthResponse);
        openplaten::AuthResponse resp_d{};
        CHECK(openplaten::decode_payload(v.payload_cbor, resp_d, 1u) == openplaten::CborError::Ok);
        CHECK(resp_d.session_id == 42u && openplaten::ct_eq_32(resp_d.device_mac, device_mac));

        // Reject all-zero auth_nonce in Hello and all-zero hub_nonce in AuthChallenge
        openplaten::Hello zero_hello{};
        CHECK(zero_hello.device_id.assign("openplaten-lcd5-001"));
        CHECK(zero_hello.fw_version.assign("0.1.0"));
        zero_hello.auth_nonce = std::array<uint8_t, 32>{};
        CHECK(openplaten::encode_envelope(
                  {1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::Hello)},
                  zero_hello, buf, len) == openplaten::CborError::OutOfRange);

        openplaten::AuthChallenge zero_ch = ch;
        zero_ch.hub_nonce.fill(0u);
        CHECK(openplaten::encode_envelope(
                  {1u, 1u, static_cast<uint32_t>(openplaten::MsgType::AuthChallenge)},
                  zero_ch, buf, len) == openplaten::CborError::OutOfRange);
    }
}

// ============================================================================
// 8. Transactional Scene Receiver, WireSceneDocument & WidgetPatch Tests
// ============================================================================
void test_scene_store() noexcept {
    static openplaten::WireSceneDocument slot_a{};
    static openplaten::WireSceneDocument slot_b{};
    static std::array<uint8_t, openplaten::kMaxSceneBytes> staging{};
    static std::array<uint8_t, openplaten::kMaxSceneBytes> encoded{};
    static openplaten::WireSceneDocument doc_src{};

    openplaten::TransactionalSceneReceiver rx{slot_a, slot_b, staging};
    CHECK(!rx.has_active_scene() && rx.active_revision() == 0u);

    // Build a realistic 1024x600 WireSceneDocument matching openplaten-hub/src/scene.rs
    doc_src                = openplaten::WireSceneDocument{};
    doc_src.schema_version = openplaten::kWireSceneSchemaVersion;
    doc_src.revision       = 1u;
    doc_src.screen_w       = 1024u;
    doc_src.screen_h       = 600u;
    doc_src.long_press_ms  = 500u;

    openplaten::WireTab tab{};
    CHECK(tab.id.assign("main"));
    CHECK(tab.title.assign("Deck"));
    tab.cols = 4u;
    tab.rows = 3u;

    openplaten::WireWidget w_btn{};
    CHECK(w_btn.id.assign("btn_mute"));
    w_btn.kind     = openplaten::WireWidgetKind::Button;
    w_btn.col      = 0u;
    w_btn.row      = 0u;
    w_btn.col_span = 1u;
    w_btn.row_span = 1u;
    CHECK(w_btn.label.assign("Mute"));
    w_btn.sublabel = openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated("Mic");
    w_btn.bg_rgb   = 0x1E293Bu;
    w_btn.fg_rgb   = 0xF8FAFCu;
    CHECK(tab.widgets.push_back(w_btn));

    openplaten::WireWidget w_slider{};
    CHECK(w_slider.id.assign("slider_vol"));
    w_slider.kind          = openplaten::WireWidgetKind::Slider;
    w_slider.col           = 1u;
    w_slider.row           = 0u;
    w_slider.col_span      = 3u;
    w_slider.row_span      = 1u;
    CHECK(w_slider.label.assign("Master"));
    w_slider.bg_rgb        = 0x0F172Au;
    w_slider.fg_rgb        = 0x38BDF8u;
    w_slider.initial_value = 500;
    w_slider.min_value     = 0;
    w_slider.max_value     = 1000;
    CHECK(tab.widgets.push_back(w_slider));

    openplaten::WireWidget w_clock{};
    CHECK(w_clock.id.assign("clock_utc"));
    w_clock.kind     = openplaten::WireWidgetKind::Clock;
    w_clock.col      = 0u;
    w_clock.row      = 2u;
    w_clock.col_span = 4u;
    w_clock.row_span = 1u;
    CHECK(w_clock.label.assign("Clock"));
    w_clock.bg_rgb   = 0x111827u;
    w_clock.fg_rgb   = 0xE5E7EBu;
    CHECK(tab.widgets.push_back(w_clock));

    CHECK(doc_src.tabs.push_back(tab));

    size_t enc_len = 0;
    CHECK(openplaten::encode_wire_scene_document(doc_src, encoded, enc_len) == openplaten::CborError::Ok);
    CHECK(enc_len > 64u);
    const auto digest = openplaten::sha256(std::span<const uint8_t>(encoded.data(), enc_len));

    // Multi-chunk transfer (64-byte chunks) -> SceneBegin -> SceneChunk* -> SceneCommit
    openplaten::SceneBegin begin{1u, static_cast<uint32_t>(enc_len), digest};
    CHECK(rx.on_scene_begin(begin) == openplaten::SceneResult::Ok);

    size_t offset = 0;
    static openplaten::SceneChunk chunk{};
    while (offset < enc_len) {
        const size_t n = (enc_len - offset > 64u) ? 64u : (enc_len - offset);
        chunk          = openplaten::SceneChunk{};
        chunk.rev      = 1u;
        chunk.offset   = static_cast<uint32_t>(offset);
        CHECK(chunk.data.assign(std::span<const uint8_t>(encoded.data() + offset, n)));
        CHECK(rx.on_scene_chunk(chunk) == openplaten::SceneResult::Ok);
        offset += n;
    }

    CHECK(rx.on_scene_commit(openplaten::SceneCommit{1u}) == openplaten::SceneResult::Ok);
    CHECK(rx.has_active_scene() && rx.active_revision() == 1u);
    CHECK(openplaten::ct_eq_32(rx.active_sha256(), digest));
    CHECK(rx.active_scene() != nullptr && rx.active_scene()->tabs.size() == 1u);
    CHECK(!rx.active_scene()->active_tab_index.has_value());
    CHECK(rx.active_scene()->tabs[0].widgets.size() == 3u);
    const openplaten::WireWidget* found_slider = rx.active_scene()->find_widget("slider_vol");
    CHECK(found_slider != nullptr && found_slider->initial_value == 500 &&
          found_slider->min_value == 0 && found_slider->max_value == 1000);

    // Transactional rollback test 1: corrupt SHA-256 on rev 2 MUST retain rev 1 untouched!
    {
        auto bad_digest = digest;
        bad_digest[0] ^= 0xFFu;
        CHECK(rx.on_scene_begin(openplaten::SceneBegin{2u, static_cast<uint32_t>(enc_len), bad_digest}) ==
              openplaten::SceneResult::Ok);
        chunk        = openplaten::SceneChunk{};
        chunk.rev    = 2u;
        chunk.offset = 0u;
        CHECK(chunk.data.assign(std::span<const uint8_t>(encoded.data(), enc_len)));
        CHECK(rx.on_scene_chunk(chunk) == openplaten::SceneResult::Ok);
        CHECK(rx.on_scene_commit(openplaten::SceneCommit{2u}) == openplaten::SceneResult::DigestMismatch);
        CHECK(rx.has_active_scene() && rx.active_revision() == 1u);
    }

    // Transactional rollback test 2: valid SHA-256 over invalid CBOR (out-of-bounds col_span)
    // MUST return DecodeFailed and retain rev 1 untouched!
    {
        // Minimal wire_scene_document (rev=3) where widget has col=3, col_span=2 on a 4-col tab
        openplaten::CborWriter w(encoded, openplaten::kMaxSceneBytes);
        CHECK(w.write_map_header(6) == openplaten::CborError::Ok);
        CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_uint(1) == openplaten::CborError::Ok);
        CHECK(w.write_uint(1) == openplaten::CborError::Ok && w.write_uint(3) == openplaten::CborError::Ok);
        CHECK(w.write_uint(2) == openplaten::CborError::Ok && w.write_uint(1024) == openplaten::CborError::Ok);
        CHECK(w.write_uint(3) == openplaten::CborError::Ok && w.write_uint(600) == openplaten::CborError::Ok);
        CHECK(w.write_uint(4) == openplaten::CborError::Ok && w.write_uint(500) == openplaten::CborError::Ok);
        CHECK(w.write_uint(5) == openplaten::CborError::Ok && w.write_array_header(1) == openplaten::CborError::Ok);
        CHECK(w.write_map_header(5) == openplaten::CborError::Ok);
        CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_text("t1") == openplaten::CborError::Ok);
        CHECK(w.write_uint(1) == openplaten::CborError::Ok && w.write_text("Tab") == openplaten::CborError::Ok);
        CHECK(w.write_uint(2) == openplaten::CborError::Ok && w.write_uint(4) == openplaten::CborError::Ok);
        CHECK(w.write_uint(3) == openplaten::CborError::Ok && w.write_uint(3) == openplaten::CborError::Ok);
        CHECK(w.write_uint(4) == openplaten::CborError::Ok && w.write_array_header(1) == openplaten::CborError::Ok);
        CHECK(w.write_map_header(9) == openplaten::CborError::Ok);
        CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_text("oob") == openplaten::CborError::Ok);
        CHECK(w.write_uint(1) == openplaten::CborError::Ok && w.write_uint(0) == openplaten::CborError::Ok);
        CHECK(w.write_uint(2) == openplaten::CborError::Ok && w.write_uint(3) == openplaten::CborError::Ok);  // col=3
        CHECK(w.write_uint(3) == openplaten::CborError::Ok && w.write_uint(0) == openplaten::CborError::Ok);  // row=0
        CHECK(w.write_uint(4) == openplaten::CborError::Ok && w.write_uint(2) == openplaten::CborError::Ok);  // col_span=2 (>4!)
        CHECK(w.write_uint(5) == openplaten::CborError::Ok && w.write_uint(1) == openplaten::CborError::Ok);
        CHECK(w.write_uint(6) == openplaten::CborError::Ok && w.write_text("Bad") == openplaten::CborError::Ok);
        CHECK(w.write_uint(8) == openplaten::CborError::Ok && w.write_uint(0x112233) == openplaten::CborError::Ok);
        CHECK(w.write_uint(9) == openplaten::CborError::Ok && w.write_uint(0xFFFFFF) == openplaten::CborError::Ok);

        const auto bad_cbor = w.written();
        const auto bad_sha  = openplaten::sha256(bad_cbor);
        CHECK(rx.on_scene_begin(openplaten::SceneBegin{3u, static_cast<uint32_t>(bad_cbor.size()), bad_sha}) ==
              openplaten::SceneResult::Ok);
        chunk        = openplaten::SceneChunk{};
        chunk.rev    = 3u;
        chunk.offset = 0u;
        CHECK(chunk.data.assign(bad_cbor));
        CHECK(rx.on_scene_chunk(chunk) == openplaten::SceneResult::Ok);
        CHECK(rx.on_scene_commit(openplaten::SceneCommit{3u}) == openplaten::SceneResult::DecodeFailed);
        CHECK(rx.has_active_scene() && rx.active_revision() == 1u);
    }

    // WidgetPatch tests: valid patch mutates committed scene; stale base_rev rejected!
    {
        static openplaten::WidgetPatch patch{};
        patch           = openplaten::WidgetPatch{};
        patch.base_rev  = 1u;
        patch.patch_seq = 5u;

        openplaten::WidgetDelta d{};
        CHECK(d.widget_id.assign("btn_mute"));
        d.label   = openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated("MUTED");
        d.bg_rgb  = 0xDC2626u;
        d.active  = true;
        d.enabled = false;
        CHECK(patch.deltas.push_back(d));

        size_t applied = 0;
        CHECK(rx.apply_widget_patch(patch, &applied) == openplaten::SceneResult::Ok);
        CHECK(applied == 1u);
        const openplaten::WireWidget* muted = rx.active_scene()->find_widget("btn_mute");
        CHECK(muted != nullptr && muted->label.view() == "MUTED" &&
              muted->bg_rgb == 0xDC2626u && muted->active == true && muted->enabled == false);

        // Stale base_rev -> StaleRevision
        patch.base_rev = 99u;
        CHECK(rx.apply_widget_patch(patch, &applied) == openplaten::SceneResult::StaleRevision);
        CHECK(applied == 0u);
    }

    // WireSceneDocument optional key 6 (active_tab_index) & WidgetPatch optional key 3 (active_tab_id)
    {
        // Build 2-tab scene with active_tab_index = 1
        openplaten::WireTab tab2{};
        CHECK(tab2.id.assign("media"));
        CHECK(tab2.title.assign("Media"));
        tab2.cols = 4u;
        tab2.rows = 3u;
        openplaten::WireWidget w_play{};
        CHECK(w_play.id.assign("btn_play"));
        w_play.kind     = openplaten::WireWidgetKind::Button;
        w_play.col      = 0u;
        w_play.row      = 0u;
        w_play.col_span = 2u;
        w_play.row_span = 1u;
        CHECK(w_play.label.assign("Play"));
        w_play.bg_rgb   = 0x0F172Au;
        w_play.fg_rgb   = 0xF8FAFCu;
        CHECK(tab2.widgets.push_back(w_play));

        doc_src.revision         = 4u;
        doc_src.active_tab_index = uint8_t{1};
        CHECK(doc_src.tabs.push_back(tab2));

        size_t len4 = 0;
        CHECK(openplaten::encode_wire_scene_document(doc_src, encoded, len4) == openplaten::CborError::Ok);
        static openplaten::WireSceneDocument decoded4{};
        CHECK(openplaten::decode_wire_scene_document(std::span<const uint8_t>(encoded.data(), len4),
                                              decoded4) == openplaten::CborError::Ok);
        CHECK(decoded4.tabs.size() == 2u);
        CHECK(decoded4.active_tab_index.has_value() && *decoded4.active_tab_index == 1u);
        CHECK(decoded4.find_tab_index("main") == std::optional<uint8_t>{uint8_t{0}});
        CHECK(decoded4.find_tab_index("media") == std::optional<uint8_t>{uint8_t{1}});
        CHECK(!decoded4.find_tab_index("missing").has_value());

        // Commit rev 4 into receiver
        const auto sha4 = openplaten::sha256(std::span<const uint8_t>(encoded.data(), len4));
        CHECK(rx.on_scene_begin(openplaten::SceneBegin{4u, static_cast<uint32_t>(len4), sha4}) ==
              openplaten::SceneResult::Ok);
        chunk        = openplaten::SceneChunk{};
        chunk.rev    = 4u;
        chunk.offset = 0u;
        CHECK(chunk.data.assign(std::span<const uint8_t>(encoded.data(), len4)));
        CHECK(rx.on_scene_chunk(chunk) == openplaten::SceneResult::Ok);
        CHECK(rx.on_scene_commit(openplaten::SceneCommit{4u}) == openplaten::SceneResult::Ok);
        CHECK(rx.active_scene()->active_tab_index == std::optional<uint8_t>{uint8_t{1}});

        // Out-of-range active_tab_index (2 on 2-tab doc) rejected on encode AND decode
        doc_src.active_tab_index = uint8_t{2};
        CHECK(openplaten::encode_wire_scene_document(doc_src, encoded, len4) == openplaten::CborError::OutOfRange);

        // Hand-craft CBOR with key 6 = 2 (out of range for 1-tab doc) placed BEFORE key 5
        {
            openplaten::CborWriter w(encoded, openplaten::kMaxSceneBytes);
            CHECK(w.write_map_header(7) == openplaten::CborError::Ok);
            CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_uint(1) == openplaten::CborError::Ok);
            CHECK(w.write_uint(1) == openplaten::CborError::Ok && w.write_uint(5) == openplaten::CborError::Ok);
            CHECK(w.write_uint(2) == openplaten::CborError::Ok && w.write_uint(1024) == openplaten::CborError::Ok);
            CHECK(w.write_uint(3) == openplaten::CborError::Ok && w.write_uint(600) == openplaten::CborError::Ok);
            CHECK(w.write_uint(4) == openplaten::CborError::Ok && w.write_uint(500) == openplaten::CborError::Ok);
            CHECK(w.write_uint(6) == openplaten::CborError::Ok && w.write_uint(1) == openplaten::CborError::Ok);
            CHECK(w.write_uint(5) == openplaten::CborError::Ok && w.write_array_header(1) == openplaten::CborError::Ok);
            CHECK(w.write_map_header(5) == openplaten::CborError::Ok);
            CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_text("only") == openplaten::CborError::Ok);
            CHECK(w.write_uint(1) == openplaten::CborError::Ok && w.write_text("Only") == openplaten::CborError::Ok);
            CHECK(w.write_uint(2) == openplaten::CborError::Ok && w.write_uint(2) == openplaten::CborError::Ok);
            CHECK(w.write_uint(3) == openplaten::CborError::Ok && w.write_uint(2) == openplaten::CborError::Ok);
            CHECK(w.write_uint(4) == openplaten::CborError::Ok && w.write_array_header(0) == openplaten::CborError::Ok);
            CHECK(openplaten::decode_wire_scene_document(w.written(), decoded4) == openplaten::CborError::OutOfRange);
        }

        // WidgetPatch with empty deltas + optional key 3 (active_tab_id = "main")
        static std::array<uint8_t, openplaten::kMaxCborPayload> wp_buf{};
        static openplaten::WidgetPatch wp_src{};
        static openplaten::WidgetPatch wp_dec{};
        wp_src.reset();
        wp_src.base_rev      = 4u;
        wp_src.patch_seq     = 10u;
        wp_src.active_tab_id = openplaten::FixedString<openplaten::kMaxWidgetIdLen>::from_truncated("main");

        size_t wp_len = 0;
        CHECK(openplaten::encode_envelope({10u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::WidgetPatch)},
                                   wp_src, wp_buf, wp_len) == openplaten::CborError::Ok);
        openplaten::EnvelopeView env{};
        CHECK(openplaten::decode_envelope(std::span<const uint8_t>(wp_buf.data(), wp_len), env) ==
              openplaten::CborError::Ok);
        CHECK(openplaten::decode_payload(env.payload_cbor, wp_dec, 1u) == openplaten::CborError::Ok);
        CHECK(wp_dec.base_rev == 4u && wp_dec.patch_seq == 10u && wp_dec.deltas.empty());
        CHECK(wp_dec.active_tab_id.has_value() && wp_dec.active_tab_id->view() == "main");

        size_t applied = 99u;
        std::optional<uint8_t> switched_tab{};
        CHECK(rx.apply_widget_patch(wp_dec, &applied, &switched_tab) == openplaten::SceneResult::Ok);
        CHECK(applied == 0u);
        CHECK(switched_tab == std::optional<uint8_t>{uint8_t{0}});
        CHECK(rx.active_scene()->active_tab_index == std::optional<uint8_t>{uint8_t{0}});

        // WidgetPatch WITHOUT key 3 stays backwards compatible (active_tab_id == nullopt)
        wp_src.reset();
        wp_src.base_rev  = 4u;
        wp_src.patch_seq = 11u;
        CHECK(openplaten::encode_envelope({11u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::WidgetPatch)},
                                   wp_src, wp_buf, wp_len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope(std::span<const uint8_t>(wp_buf.data(), wp_len), env) ==
              openplaten::CborError::Ok);
        CHECK(openplaten::decode_payload(env.payload_cbor, wp_dec, 1u) == openplaten::CborError::Ok);
        CHECK(!wp_dec.active_tab_id.has_value());

        // Empty active_tab_id ("") rejected with InvalidLength
        wp_src.active_tab_id.emplace();
        CHECK(openplaten::encode_envelope({12u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::WidgetPatch)},
                                   wp_src, wp_buf, wp_len) == openplaten::CborError::InvalidLength);
    }
}

// ============================================================================
// 9. Reference-Counted Asset Cache & Incremental AssetReceiver Tests
// ============================================================================
void test_asset_cache() noexcept {
    // 1024-byte pool (test also validates 4-byte alignment even on unaligned base!)
    static std::array<uint8_t, 1028> raw_pool{};
    const std::span<uint8_t> pool(raw_pool.data(), 1024u);
    openplaten::RefCountedAssetCache cache{pool};
    openplaten::AssetReceiver rx{cache};

    // Verify LVGL v9.3 minimum uncompressed size helper (12B header + w*h*bpp)
    CHECK(openplaten::min_lvgl_asset_bytes(openplaten::AssetFormat::Rgb565, 16u, 12u) == 12u + 16u * 12u * 2u);
    CHECK(openplaten::min_lvgl_asset_bytes(openplaten::AssetFormat::Rgb565A8, 8u, 8u) == 12u + 8u * 8u * 3u);
    CHECK(openplaten::min_lvgl_asset_bytes(openplaten::AssetFormat::Rgb565, 0u, 8u) == 0u);

    auto make_lvgl_payload = [](uint8_t fill_byte,
                                uint16_t w,
                                uint16_t h,
                                openplaten::AssetFormat fmt,
                                uint16_t stride,
                                size_t len,
                                std::array<uint8_t, 512>& out) noexcept {
        out.fill(0u);
        out[0] = openplaten::kLvglImageMagic;  // 0x19
        out[1] = (fmt == openplaten::AssetFormat::Rgb565A8) ? openplaten::kLvglCfRgb565A8 : openplaten::kLvglCfRgb565;
        // flags (bytes 2..3) = 0
        out[4] = static_cast<uint8_t>(w & 0xFFu);
        out[5] = static_cast<uint8_t>((w >> 8u) & 0xFFu);
        out[6] = static_cast<uint8_t>(h & 0xFFu);
        out[7] = static_cast<uint8_t>((h >> 8u) & 0xFFu);
        out[8] = static_cast<uint8_t>(stride & 0xFFu);
        out[9] = static_cast<uint8_t>((stride >> 8u) & 0xFFu);
        // reserved_2 (bytes 10..11) = 0
        for (size_t i = openplaten::kLvglImageHeaderSize; i < len; ++i) {
            out[i] = static_cast<uint8_t>(fill_byte + (i & 0x0Fu));
        }
    };

    auto upload_raw_asset = [&](std::span<const uint8_t> data,
                                uint16_t w,
                                uint16_t h,
                                openplaten::AssetFormat fmt,
                                std::array<uint8_t, 16>& out_h16,
                                std::array<uint8_t, 32>& out_sha,
                                bool corrupt_commit = false) -> openplaten::AssetError {
        out_sha = openplaten::sha256(data);
        std::memcpy(out_h16.data(), out_sha.data(), 16u);
        auto declared_sha = out_sha;
        if (corrupt_commit) {
            declared_sha[31] ^= 0x55u;  // Corrupt tail (first 16B still match hash16)
        }

        openplaten::AssetPutStart start{};
        start.hash16      = out_h16;
        start.fmt         = fmt;
        start.width       = w;
        start.height      = h;
        start.total_len   = static_cast<uint32_t>(data.size());
        start.target      = openplaten::AssetTarget::Psram;
        start.sha256_full = declared_sha;

        uint32_t next_off = 0;
        if (auto e = rx.on_put_start(start, next_off); e != openplaten::AssetError::Ok) {
            return e;
        }
        if (next_off < data.size()) {
            size_t off = 0;
            static openplaten::AssetPutChunk ch{};
            while (off < data.size()) {
                const size_t n = (data.size() - off > 128u) ? 128u : (data.size() - off);
                ch.reset();
                ch.hash16 = out_h16;
                ch.offset = static_cast<uint32_t>(off);
                CHECK(ch.data.assign(data.subspan(off, n)));
                if (auto e = rx.on_put_chunk(ch, next_off); e != openplaten::AssetError::Ok) {
                    return e;
                }
                off += n;
                CHECK(next_off == off);
            }
        }
        uint32_t committed_len = 0u;
        const auto commit_err  = rx.on_put_commit(openplaten::AssetPutCommit{out_h16}, committed_len);
        if (commit_err == openplaten::AssetError::Ok) {
            CHECK(committed_len == data.size());
        } else {
            CHECK(committed_len == 0u);
        }
        return commit_err;
    };

    auto upload_asset = [&](uint8_t fill_byte,
                            uint16_t w,
                            uint16_t h,
                            openplaten::AssetFormat fmt,
                            size_t len,
                            std::array<uint8_t, 16>& out_h16,
                            std::array<uint8_t, 32>& out_sha,
                            bool corrupt_commit = false) -> openplaten::AssetError {
        std::array<uint8_t, 512> data{};
        const uint16_t stride = static_cast<uint16_t>(w * 2u);
        make_lvgl_payload(fill_byte, w, h, fmt, stride, len, data);
        return upload_raw_asset(std::span<const uint8_t>(data.data(), len),
                                w, h, fmt, out_h16, out_sha, corrupt_commit);
    };

    std::array<uint8_t, 16> hA{}, hB{}, hC{}, hD{}, hAlpha{}, hBad{};
    std::array<uint8_t, 32> shaA{}, shaB{}, shaC{}, shaD{}, shaAlpha{}, shaBad{};

    // Undersized Rgb565 (< 12 + 16*12*2 = 396) and undersized Rgb565A8 (< 12 + 8*8*3 = 204) rejected!
    CHECK(upload_asset(0x01u, 16u, 12u, openplaten::AssetFormat::Rgb565, 395u, hBad, shaBad) ==
          openplaten::AssetError::InvalidArg);
    CHECK(upload_asset(0x02u, 8u, 8u, openplaten::AssetFormat::Rgb565A8, 203u, hBad, shaBad) ==
          openplaten::AssetError::InvalidArg);

    // Valid Rgb565A8 (8x8 = 12 + 192 = 204B) accepted!
    CHECK(upload_asset(0x05u, 8u, 8u, openplaten::AssetFormat::Rgb565A8, 204u, hAlpha, shaAlpha) ==
          openplaten::AssetError::Ok);
    CHECK(cache.find(hAlpha).has_value());

    // Upload A (16x12 Rgb565 = 396B) and pin it
    CHECK(upload_asset(0x10u, 16u, 12u, openplaten::AssetFormat::Rgb565, 396u, hA, shaA) ==
          openplaten::AssetError::Ok);
    const auto slotA = cache.pin(hA);
    CHECK(slotA.has_value() && cache.pinned_count() == 1u);
    CHECK(cache.slot_bytes(*slotA).size() == 396u &&
          cache.slot_bytes(*slotA)[0] == 0x19u &&
          cache.slot_bytes(*slotA)[12] == 0x1Cu);

    // Upload B (16x12 Rgb565 = 396B) and leave it unpinned
    CHECK(upload_asset(0x20u, 16u, 12u, openplaten::AssetFormat::Rgb565, 396u, hB, shaB) ==
          openplaten::AssetError::Ok);
    CHECK(cache.valid_count() == 3u && cache.pinned_count() == 1u);

    // Upload C (16x12 Rgb565 = 396B): total > 1024 -> evicts unpinned Alpha/B via LRU, keeps pinned A!
    CHECK(upload_asset(0x30u, 16u, 12u, openplaten::AssetFormat::Rgb565, 396u, hC, shaC) ==
          openplaten::AssetError::Ok);
    CHECK(cache.find(hA).has_value());
    CHECK(cache.find(hC).has_value());
    CHECK(cache.slot_bytes(*slotA)[12] == 0x1Cu);

    // Pin C too -> now both A (396B) & C (396B) are pinned (792B pinned, only 232B free)
    const auto slotC = cache.pin(hC);
    CHECK(slotC.has_value() && cache.pinned_count() == 2u);

    // Upload D (16x12 Rgb565 = 396B) MUST fail with OutOfMemory because both A & C are pinned!
    CHECK(upload_asset(0x40u, 16u, 12u, openplaten::AssetFormat::Rgb565, 396u, hD, shaD) ==
          openplaten::AssetError::OutOfMemory);
    CHECK(cache.find(hA).has_value() && cache.find(hC).has_value());

    // Unpin A (and verify double-unpin returns false) -> now D evicts unpinned A, keeps pinned C!
    CHECK(cache.unpin(*slotA));
    CHECK(!cache.unpin(*slotA));
    CHECK(upload_asset(0x40u, 16u, 12u, openplaten::AssetFormat::Rgb565, 396u, hD, shaD) ==
          openplaten::AssetError::Ok);
    CHECK(!cache.find(hA).has_value());
    CHECK(cache.find(hC).has_value() && cache.slot_bytes(*slotC)[12] == 0x3Cu);
    CHECK(cache.find(hD).has_value());

    // Dedup hit with exact sha256_full + matching metadata succeeds & bumps LRU tick!
    {
        const uint64_t prev_tick = cache.slot_info(*slotC)->last_used_tick;
        openplaten::AssetPutStart dup_ok{hC, openplaten::AssetFormat::Rgb565, 16u, 12u, 396u,
                                  openplaten::AssetTarget::Psram, shaC};
        uint32_t next_off = 0;
        CHECK(rx.on_put_start(dup_ok, next_off) == openplaten::AssetError::Ok);
        CHECK(next_off == 396u);
        CHECK(cache.slot_info(*slotC)->last_used_tick > prev_tick);
        uint32_t committed_len = 0u;
        CHECK(rx.on_put_commit(openplaten::AssetPutCommit{hC}, committed_len) == openplaten::AssetError::Ok);
        CHECK(committed_len == 396u);
    }

    // Dedup integrity: mismatched sha256_full tail OR mismatched dimensions MUST reject
    // with HashMismatch and NEVER create a shadowed duplicate hash16 slot!
    {
        const size_t valid_before = cache.valid_count();
        auto spoofed_sha          = shaC;
        spoofed_sha[31] ^= 0x01u;  // Same hash16 prefix, different full SHA-256!
        openplaten::AssetPutStart dup_bad_sha{hC, openplaten::AssetFormat::Rgb565, 16u, 12u, 396u,
                                       openplaten::AssetTarget::Psram, spoofed_sha};
        uint32_t next_off = 0;
        CHECK(rx.on_put_start(dup_bad_sha, next_off) == openplaten::AssetError::HashMismatch);

        // Same sha256_full but mismatched dimensions (12x16 instead of 16x12)
        openplaten::AssetPutStart dup_bad_dim{hC, openplaten::AssetFormat::Rgb565, 12u, 16u, 396u,
                                       openplaten::AssetTarget::Psram, shaC};
        CHECK(rx.on_put_start(dup_bad_dim, next_off) == openplaten::AssetError::HashMismatch);
        CHECK(cache.valid_count() == valid_before);
    }

    // Corrupt SHA-256 on commit MUST be rejected and NOT stored in cache
    CHECK(upload_asset(0x50u, 8u, 8u, openplaten::AssetFormat::Rgb565, 140u, hBad, shaBad,
                       /*corrupt_commit=*/true) == openplaten::AssetError::DigestMismatch);
    CHECK(!cache.find(hBad).has_value());

    // LVGL v9.3 12-byte header validation tests:
    //   corrupt magic, wrong cf, non-zero flags, mismatched w/h, bad stride -> InvalidFormat!
    {
        std::array<uint8_t, 512> hdr_buf{};
        std::array<uint8_t, 16> hTmp{};
        std::array<uint8_t, 32> shaTmp{};

        // 1. Corrupt magic (0x18 instead of 0x19)
        make_lvgl_payload(0x60u, 8u, 8u, openplaten::AssetFormat::Rgb565, 16u, 140u, hdr_buf);
        hdr_buf[0] = 0x18u;
        CHECK(upload_raw_asset(std::span<const uint8_t>(hdr_buf.data(), 140u),
                               8u, 8u, openplaten::AssetFormat::Rgb565, hTmp, shaTmp) ==
              openplaten::AssetError::InvalidFormat);
        CHECK(!cache.find(hTmp).has_value());

        // 2. Wrong cf (0x14 RGB565A8 when Rgb565 expected)
        make_lvgl_payload(0x61u, 8u, 8u, openplaten::AssetFormat::Rgb565, 16u, 140u, hdr_buf);
        hdr_buf[1] = openplaten::kLvglCfRgb565A8;
        CHECK(upload_raw_asset(std::span<const uint8_t>(hdr_buf.data(), 140u),
                               8u, 8u, openplaten::AssetFormat::Rgb565, hTmp, shaTmp) ==
              openplaten::AssetError::InvalidFormat);

        // 3. Non-zero flags (flags = 1)
        make_lvgl_payload(0x62u, 8u, 8u, openplaten::AssetFormat::Rgb565, 16u, 140u, hdr_buf);
        hdr_buf[2] = 0x01u;
        CHECK(upload_raw_asset(std::span<const uint8_t>(hdr_buf.data(), 140u),
                               8u, 8u, openplaten::AssetFormat::Rgb565, hTmp, shaTmp) ==
              openplaten::AssetError::InvalidFormat);

        // 4. Mismatched width in header (7 vs expected 8)
        make_lvgl_payload(0x63u, 7u, 8u, openplaten::AssetFormat::Rgb565, 16u, 140u, hdr_buf);
        CHECK(upload_raw_asset(std::span<const uint8_t>(hdr_buf.data(), 140u),
                               8u, 8u, openplaten::AssetFormat::Rgb565, hTmp, shaTmp) ==
              openplaten::AssetError::InvalidFormat);

        // 5. Bad stride (stride=14 < w*2=16, and stride=20 mismatching total_len=140)
        make_lvgl_payload(0x64u, 8u, 8u, openplaten::AssetFormat::Rgb565, 14u, 140u, hdr_buf);
        CHECK(upload_raw_asset(std::span<const uint8_t>(hdr_buf.data(), 140u),
                               8u, 8u, openplaten::AssetFormat::Rgb565, hTmp, shaTmp) ==
              openplaten::AssetError::InvalidFormat);
        make_lvgl_payload(0x65u, 8u, 8u, openplaten::AssetFormat::Rgb565, 20u, 140u, hdr_buf);
        CHECK(upload_raw_asset(std::span<const uint8_t>(hdr_buf.data(), 140u),
                               8u, 8u, openplaten::AssetFormat::Rgb565, hTmp, shaTmp) ==
              openplaten::AssetError::InvalidFormat);

        // 6. Odd stride for planar Rgb565A8 MUST be rejected (stride=17, w=8, h=4)
        make_lvgl_payload(0x66u, 8u, 4u, openplaten::AssetFormat::Rgb565A8, 17u, 12u + 4u * 25u, hdr_buf);
        CHECK(!openplaten::validate_lvgl_v9_header(
            std::span<const uint8_t>(hdr_buf.data(), 12u + 4u * 25u),
            openplaten::AssetFormat::Rgb565A8, 8u, 4u));

        // 7. Valid 4-byte padded stride (w=5, h=4, Rgb565, stride=12 -> 12 + 4*12 = 60B) ACCEPTED!
        make_lvgl_payload(0x67u, 5u, 4u, openplaten::AssetFormat::Rgb565, 12u, 60u, hdr_buf);
        CHECK(upload_raw_asset(std::span<const uint8_t>(hdr_buf.data(), 60u),
                               5u, 4u, openplaten::AssetFormat::Rgb565, hTmp, shaTmp) ==
              openplaten::AssetError::Ok);
        CHECK(cache.find(hTmp).has_value());
    }

    // Unaligned base pointer still aligns allocated slot bytes to 4-byte boundary!
    {
        const std::span<uint8_t> unaligned_pool(raw_pool.data() + 1u, 512u);
        openplaten::RefCountedAssetCache aligned_cache{unaligned_pool};
        openplaten::AssetReceiver aligned_rx{aligned_cache};

        std::array<uint8_t, 512> data{};
        make_lvgl_payload(0x77u, 8u, 8u, openplaten::AssetFormat::Rgb565, 16u, 140u, data);
        const auto sha = openplaten::sha256(std::span<const uint8_t>(data.data(), 140u));
        std::array<uint8_t, 16> h16{};
        std::memcpy(h16.data(), sha.data(), 16u);

        openplaten::AssetPutStart st{h16, openplaten::AssetFormat::Rgb565, 8u, 8u, 140u,
                              openplaten::AssetTarget::Psram, sha};
        uint32_t next_off = 0;
        CHECK(aligned_rx.on_put_start(st, next_off) == openplaten::AssetError::Ok);
        static openplaten::AssetPutChunk ch{};
        ch.reset();
        ch.hash16 = h16;
        ch.offset = 0u;
        CHECK(ch.data.assign(std::span<const uint8_t>(data.data(), 140u)));
        CHECK(aligned_rx.on_put_chunk(ch, next_off) == openplaten::AssetError::Ok);
        uint32_t committed_len = 0u;
        CHECK(aligned_rx.on_put_commit(openplaten::AssetPutCommit{h16}, committed_len) == openplaten::AssetError::Ok);
        CHECK(committed_len == 140u);

        const auto slot = aligned_cache.pin(h16);
        CHECK(slot.has_value());
        const auto bytes = aligned_cache.slot_bytes(*slot);
        CHECK((reinterpret_cast<uintptr_t>(bytes.data()) % openplaten::kAssetBufferAlign) == 0u);
    }

    // Verify full kMaxCachedAssets (64) concurrent slots fit without premature eviction!
    {
        CHECK(openplaten::kMaxCachedAssets == 64u);
        static std::array<uint8_t, openplaten::kMaxCachedAssets * 32u> multi_pool{};
        openplaten::RefCountedAssetCache multi_cache{multi_pool};
        openplaten::AssetReceiver multi_rx{multi_cache};
        std::array<std::array<uint8_t, 16>, openplaten::kMaxCachedAssets> hashes{};

        for (size_t idx = 0; idx < openplaten::kMaxCachedAssets; ++idx) {
            // 2x2 Rgb565 = 12B header + 8B pixels = 20B (aligned to 20B <= 32B/slot)
            std::array<uint8_t, 20> icon{};
            icon[0]  = openplaten::kLvglImageMagic;
            icon[1]  = openplaten::kLvglCfRgb565;
            icon[4]  = 2u;  // w = 2
            icon[6]  = 2u;  // h = 2
            icon[8]  = 4u;  // stride = 4
            icon[12] = static_cast<uint8_t>(idx);
            icon[13] = static_cast<uint8_t>(idx ^ 0xA5u);

            const auto sha = openplaten::sha256(icon);
            std::memcpy(hashes[idx].data(), sha.data(), 16u);
            openplaten::AssetPutStart st{hashes[idx], openplaten::AssetFormat::Rgb565, 2u, 2u,
                                  static_cast<uint32_t>(icon.size()),
                                  openplaten::AssetTarget::Psram, sha};
            uint32_t next_off = 0u;
            CHECK(multi_rx.on_put_start(st, next_off) == openplaten::AssetError::Ok);
            static openplaten::AssetPutChunk ch{};
            ch.reset();
            ch.hash16 = hashes[idx];
            ch.offset = 0u;
            CHECK(ch.data.assign(icon));
            CHECK(multi_rx.on_put_chunk(ch, next_off) == openplaten::AssetError::Ok);
            uint32_t committed = 0u;
            CHECK(multi_rx.on_put_commit(openplaten::AssetPutCommit{hashes[idx]}, committed) ==
                  openplaten::AssetError::Ok);
            CHECK(committed == icon.size());
        }
        CHECK(multi_cache.valid_count() == openplaten::kMaxCachedAssets);
        for (size_t idx = 0; idx < openplaten::kMaxCachedAssets; ++idx) {
            CHECK(multi_cache.find(hashes[idx]).has_value());
        }
    }
}

// ============================================================================
// 10. ProvisionNet (70) & ProvisionNetAck (71) CBOR Codec & Validation Tests
// ============================================================================
void test_provision_net_codec() noexcept {
    static std::array<uint8_t, openplaten::kMaxCborPayload> buf{};
    static openplaten::ProvisionNet src{};
    static openplaten::ProvisionNet dec{};

    CHECK(static_cast<uint32_t>(openplaten::MsgType::ProvisionNet) == 70u);
    CHECK(static_cast<uint32_t>(openplaten::MsgType::ProvisionNetAck) == 71u);

    // 10A. Full round-trip with all 6 ProvisionNet fields populated
    {
        src.reset();
        dec.reset();
        src.wifi_ssid.emplace();
        CHECK(src.wifi_ssid->assign("StudioWiFi-5G"));
        src.wifi_pass.emplace();
        CHECK(src.wifi_pass->assign("sup3r-s3cr3t-wifi-pass!"));
        src.hub_wss_url.emplace();
        CHECK(src.hub_wss_url->assign("wss://192.168.1.50:8443/ws"));
        src.hub_cert_pem.emplace();
        CHECK(src.hub_cert_pem->assign(
            "-----BEGIN CERTIFICATE-----\n"
            "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAtestcertbody\n"
            "-----END CERTIFICATE-----\n"));
        std::array<uint8_t, 32> fp{};
        for (size_t i = 0; i < fp.size(); ++i) fp[i] = static_cast<uint8_t>(0x30u + i);
        src.hub_cert_sha256 = fp;
        src.has_psk         = true;
        src.psk_len         = 32u;
        for (size_t i = 0; i < 32u; ++i) src.psk[i] = static_cast<uint8_t>(0xA0u + i);

        size_t len = 0;
        CHECK(openplaten::encode_envelope(
                  {77u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::ProvisionNet)},
                  src, buf, len) == openplaten::CborError::Ok);

        openplaten::EnvelopeView env{};
        CHECK(openplaten::decode_envelope(std::span<const uint8_t>(buf.data(), len), env) ==
              openplaten::CborError::Ok);
        CHECK(env.header.seq == 77u && env.header.typed() == openplaten::MsgType::ProvisionNet);
        CHECK(openplaten::decode_payload(env.payload_cbor, dec, 1u) == openplaten::CborError::Ok);

        CHECK(dec.wifi_ssid.has_value() && dec.wifi_ssid->view() == "StudioWiFi-5G");
        CHECK(dec.wifi_pass.has_value() && dec.wifi_pass->view() == "sup3r-s3cr3t-wifi-pass!");
        CHECK(dec.hub_wss_url.has_value() &&
              dec.hub_wss_url->view() == "wss://192.168.1.50:8443/ws");
        CHECK(dec.hub_cert_pem.has_value() &&
              dec.hub_cert_pem->view() == src.hub_cert_pem->view());
        CHECK(dec.hub_cert_sha256.has_value() && openplaten::ct_eq_32(*dec.hub_cert_sha256, fp));
        CHECK(dec.has_psk && dec.psk_len == 32u &&
              std::memcmp(dec.psk.data(), src.psk.data(), 32u) == 0);

        // Verify reset() zeroizes psk and clears wifi_pass
        dec.reset();
        CHECK(!dec.wifi_ssid.has_value() && !dec.wifi_pass.has_value() &&
              !dec.hub_wss_url.has_value() && !dec.hub_cert_pem.has_value() &&
              !dec.hub_cert_sha256.has_value() && !dec.has_psk && dec.psk_len == 0u);
        bool all_psk_zero = true;
        for (uint8_t b : dec.psk) {
            if (b != 0u) all_psk_zero = false;
        }
        CHECK(all_psk_zero);
    }

    // 10B. Destructor zeroizes wifi_pass and psk in raw backing memory
    {
        static alignas(openplaten::ProvisionNet) std::array<uint8_t, sizeof(openplaten::ProvisionNet)> raw{};
        raw.fill(0xCCu);
        auto* p = ::new (raw.data()) openplaten::ProvisionNet{};
        p->wifi_pass.emplace();
        CHECK(p->wifi_pass->assign("SecretPassPhrase123456"));
        p->has_psk = true;
        p->psk_len = 24u;
        p->psk.fill(0x5Au);

        const uint8_t* pass_ptr = reinterpret_cast<const uint8_t*>(p->wifi_pass->data.data());
        const size_t pass_cap   = p->wifi_pass->data.size();
        const uint8_t* psk_ptr  = p->psk.data();
        const size_t psk_cap    = p->psk.size();

        p->~ProvisionNet();

        bool pass_zeroed = true;
        for (size_t i = 0; i < pass_cap; ++i) {
            if (pass_ptr[i] != 0u) pass_zeroed = false;
        }
        bool psk_zeroed = true;
        for (size_t i = 0; i < psk_cap; ++i) {
            if (psk_ptr[i] != 0u) psk_zeroed = false;
        }
        CHECK(pass_zeroed);
        CHECK(psk_zeroed);
    }

    // 10C. Open Wi-Fi (empty wifi_pass = ""), empty map {}, and exact max boundaries
    {
        src.reset();
        src.wifi_ssid.emplace();
        CHECK(src.wifi_ssid->assign("OpenCafe"));
        src.wifi_pass.emplace();  // length 0 allowed for open networks

        size_t len = 0;
        CHECK(openplaten::encode_envelope(
                  {78u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::ProvisionNet)},
                  src, buf, len) == openplaten::CborError::Ok);
        openplaten::EnvelopeView env{};
        CHECK(openplaten::decode_envelope({buf.data(), len}, env) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_payload(env.payload_cbor, dec, 1u) == openplaten::CborError::Ok);
        CHECK(dec.wifi_ssid.has_value() && dec.wifi_ssid->view() == "OpenCafe");
        CHECK(dec.wifi_pass.has_value() && dec.wifi_pass->empty());

        // Empty map {} decodes at codec level (semantic layer in main.cpp requires >= 1 field)
        src.reset();
        CHECK(openplaten::encode_envelope(
                  {79u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::ProvisionNet)},
                  src, buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({buf.data(), len}, env) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_payload(env.payload_cbor, dec, 1u) == openplaten::CborError::Ok);
        CHECK(!dec.wifi_ssid.has_value() && !dec.wifi_pass.has_value() &&
              !dec.hub_wss_url.has_value() && !dec.hub_cert_pem.has_value() &&
              !dec.hub_cert_sha256.has_value() && !dec.has_psk);

        // Exact max boundaries: 32B SSID, 64B pass, 192B URL, 2048B PEM, 64B PSK
        static std::array<char, 2049> big_str{};
        big_str.fill('A');
        src.reset();
        src.wifi_ssid.emplace();
        CHECK(src.wifi_ssid->assign(std::string_view(big_str.data(), 32u)));
        src.wifi_pass.emplace();
        CHECK(src.wifi_pass->assign(std::string_view(big_str.data(), 64u)));
        src.hub_wss_url.emplace();
        CHECK(src.hub_wss_url->assign(std::string_view(big_str.data(), 192u)));
        src.hub_cert_pem.emplace();
        CHECK(src.hub_cert_pem->assign(std::string_view(big_str.data(), 2048u)));
        src.has_psk = true;
        src.psk_len = 64u;
        src.psk.fill(0x77u);

        CHECK(openplaten::encode_envelope(
                  {80u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::ProvisionNet)},
                  src, buf, len) == openplaten::CborError::Ok);
        CHECK(len <= openplaten::kMaxCborPayload);
        CHECK(openplaten::decode_envelope({buf.data(), len}, env) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_payload(env.payload_cbor, dec, 1u) == openplaten::CborError::Ok);
        CHECK(dec.wifi_ssid->size() == 32u && dec.wifi_pass->size() == 64u &&
              dec.hub_wss_url->size() == 192u && dec.hub_cert_pem->size() == 2048u &&
              dec.has_psk && dec.psk_len == 64u);

        // Exact min PSK boundary: 16B
        src.reset();
        src.has_psk = true;
        src.psk_len = 16u;
        src.psk.fill(0x42u);
        CHECK(openplaten::encode_envelope(
                  {81u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::ProvisionNet)},
                  src, buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({buf.data(), len}, env) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_payload(env.payload_cbor, dec, 1u) == openplaten::CborError::Ok);
        CHECK(dec.has_psk && dec.psk_len == 16u && dec.psk[0] == 0x42u && dec.psk[15] == 0x42u);
    }

    // 10D. Negative validation on ProvisionNet (NUL bytes, oversized fields, bad PSK/SHA256, cleanup)
    {
        size_t len = 0;

        // NUL byte in wifi_ssid, wifi_pass, hub_wss_url, hub_cert_pem rejected on encode AND decode
        const char with_nul[] = {'a', 'b', '\0', 'c'};
        const std::string_view nul_sv(with_nul, sizeof(with_nul));

        src.reset();
        src.wifi_ssid.emplace();
        CHECK(src.wifi_ssid->assign(nul_sv));
        CHECK(openplaten::encode_envelope(
                  {1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::ProvisionNet)},
                  src, buf, len) == openplaten::CborError::OutOfRange);

        src.reset();
        src.wifi_pass.emplace();
        CHECK(src.wifi_pass->assign(nul_sv));
        CHECK(openplaten::encode_envelope(
                  {1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::ProvisionNet)},
                  src, buf, len) == openplaten::CborError::OutOfRange);

        src.reset();
        src.hub_wss_url.emplace();
        CHECK(src.hub_wss_url->assign(nul_sv));
        CHECK(openplaten::encode_envelope(
                  {1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::ProvisionNet)},
                  src, buf, len) == openplaten::CborError::OutOfRange);

        src.reset();
        src.hub_cert_pem.emplace();
        CHECK(src.hub_cert_pem->assign(nul_sv));
        CHECK(openplaten::encode_envelope(
                  {1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::ProvisionNet)},
                  src, buf, len) == openplaten::CborError::OutOfRange);

        // Decode raw CBOR with NUL byte in each string key (0, 1, 2, 3)
        for (uint64_t key : {0ull, 1ull, 2ull, 3ull}) {
            openplaten::CborWriter w(buf);
            CHECK(w.write_map_header(1) == openplaten::CborError::Ok);
            CHECK(w.write_uint(key) == openplaten::CborError::Ok);
            CHECK(w.write_text(nul_sv) == openplaten::CborError::Ok);
            CHECK(openplaten::decode_payload(w.written(), dec, 1u) == openplaten::CborError::OutOfRange);
        }

        // Empty wifi_ssid / hub_wss_url / hub_cert_pem rejected
        for (uint64_t key : {0ull, 2ull, 3ull}) {
            openplaten::CborWriter w(buf);
            CHECK(w.write_map_header(1) == openplaten::CborError::Ok);
            CHECK(w.write_uint(key) == openplaten::CborError::Ok);
            CHECK(w.write_text("") == openplaten::CborError::Ok);
            CHECK(openplaten::decode_payload(w.written(), dec, 1u) == openplaten::CborError::InvalidLength);
        }

        // Oversized SSID (33B), pass (65B), URL (193B), PEM (2049B) rejected on decode
        static std::array<char, 2049> over_str{};
        over_str.fill('X');
        const std::pair<uint64_t, size_t> oversize_cases[] = {
            {0ull, 33u},
            {1ull, 65u},
            {2ull, 193u},
            {3ull, 2049u},
        };
        for (const auto& [key, bad_len] : oversize_cases) {
            openplaten::CborWriter w(buf);
            CHECK(w.write_map_header(1) == openplaten::CborError::Ok);
            CHECK(w.write_uint(key) == openplaten::CborError::Ok);
            CHECK(w.write_text(std::string_view(over_str.data(), bad_len)) == openplaten::CborError::Ok);
            CHECK(openplaten::decode_payload(w.written(), dec, 1u) == openplaten::CborError::InvalidLength);
        }

        // Invalid hub_cert_sha256 lengths (31B and 33B) rejected
        std::array<uint8_t, 65> bbuf{};
        bbuf.fill(0x55u);
        for (size_t bad_fp_len : {0u, 31u, 33u}) {
            openplaten::CborWriter w(buf);
            CHECK(w.write_map_header(1) == openplaten::CborError::Ok);
            CHECK(w.write_uint(4) == openplaten::CborError::Ok);
            CHECK(w.write_bytes(std::span<const uint8_t>(bbuf.data(), bad_fp_len)) ==
                  openplaten::CborError::Ok);
            CHECK(openplaten::decode_payload(w.written(), dec, 1u) == openplaten::CborError::InvalidLength);
        }

        // Invalid PSK length (< 16 or > 64) rejected on encode AND decode
        for (size_t bad_psk_len : {0u, 15u, 65u}) {
            src.reset();
            src.has_psk = true;
            src.psk_len = bad_psk_len;
            CHECK(openplaten::encode_envelope(
                      {1u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::ProvisionNet)},
                      src, buf, len) == openplaten::CborError::InvalidLength);

            openplaten::CborWriter w(buf);
            CHECK(w.write_map_header(1) == openplaten::CborError::Ok);
            CHECK(w.write_uint(5) == openplaten::CborError::Ok);
            CHECK(w.write_bytes(std::span<const uint8_t>(bbuf.data(), bad_psk_len)) ==
                  openplaten::CborError::Ok);
            CHECK(openplaten::decode_payload(w.written(), dec, 1u) == openplaten::CborError::InvalidLength);
        }

        // Failed decode after parsing valid wifi_pass & psk MUST zeroize secrets in `dec`!
        {
            openplaten::CborWriter w(buf);
            CHECK(w.write_map_header(3) == openplaten::CborError::Ok);
            CHECK(w.write_uint(1) == openplaten::CborError::Ok &&
                  w.write_text("LeakedPass?") == openplaten::CborError::Ok);
            CHECK(w.write_uint(5) == openplaten::CborError::Ok &&
                  w.write_bytes(std::span<const uint8_t>(bbuf.data(), 32u)) == openplaten::CborError::Ok);
            CHECK(w.write_uint(0) == openplaten::CborError::Ok &&
                  w.write_text("") == openplaten::CborError::Ok);  // Empty SSID forces failure
            CHECK(openplaten::decode_payload(w.written(), dec, 1u) == openplaten::CborError::InvalidLength);
            CHECK(!dec.wifi_pass.has_value() && !dec.has_psk && dec.psk_len == 0u);
            bool zeroed = true;
            for (uint8_t b : dec.psk) {
                if (b != 0u) zeroed = false;
            }
            CHECK(zeroed);
        }

        // Duplicate key & unknown key forward-compat
        {
            openplaten::CborWriter w(buf);
            CHECK(w.write_map_header(2) == openplaten::CborError::Ok);
            CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_text("A") == openplaten::CborError::Ok);
            CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_text("B") == openplaten::CborError::Ok);
            CHECK(openplaten::decode_payload(w.written(), dec, 1u) == openplaten::CborError::DuplicateKey);
        }
        {
            openplaten::CborWriter w(buf);
            CHECK(w.write_map_header(2) == openplaten::CborError::Ok);
            CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_text("MyNet") == openplaten::CborError::Ok);
            CHECK(w.write_uint(99) == openplaten::CborError::Ok && w.write_uint(1234) == openplaten::CborError::Ok);
            CHECK(openplaten::decode_payload(w.written(), dec, 1u) == openplaten::CborError::Ok);
            CHECK(dec.wifi_ssid.has_value() && dec.wifi_ssid->view() == "MyNet");
        }
    }

    // 10E. ProvisionNetAck (71) round-trips (without/with err & wifi_ip) + negative validation
    {
        size_t len = 0;
        openplaten::EnvelopeView env{};
        openplaten::ProvisionNetAck ack_dec{};

        // Minimal ack: no err, no wifi_ip
        openplaten::ProvisionNetAck ack_min{true, true, false, std::nullopt, std::nullopt};
        CHECK(openplaten::encode_envelope(
                  {90u, 77u, static_cast<uint32_t>(openplaten::MsgType::ProvisionNetAck)},
                  ack_min, buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({buf.data(), len}, env) == openplaten::CborError::Ok);
        CHECK(env.header.seq == 90u && env.header.ack == std::optional<uint64_t>{77u} &&
              env.header.typed() == openplaten::MsgType::ProvisionNetAck);
        CHECK(openplaten::decode_payload(env.payload_cbor, ack_dec, 1u) == openplaten::CborError::Ok);
        CHECK(ack_dec.ok && ack_dec.wifi_configured && !ack_dec.wss_configured &&
              !ack_dec.err.has_value() && !ack_dec.wifi_ip.has_value());

        // Error ack with err only
        openplaten::ProvisionNetAck ack_err{};
        ack_err.ok              = false;
        ack_err.wifi_configured = false;
        ack_err.wss_configured  = false;
        ack_err.err             = openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated(
            "wifi_pass requires wifi_ssid");
        CHECK(openplaten::encode_envelope(
                  {91u, 78u, static_cast<uint32_t>(openplaten::MsgType::ProvisionNetAck)},
                  ack_err, buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({buf.data(), len}, env) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_payload(env.payload_cbor, ack_dec, 1u) == openplaten::CborError::Ok);
        CHECK(!ack_dec.ok && !ack_dec.wifi_configured && !ack_dec.wss_configured &&
              ack_dec.err.has_value() && ack_dec.err->view() == "wifi_pass requires wifi_ssid" &&
              !ack_dec.wifi_ip.has_value());

        // Full ack with err AND max 45-byte IPv6 wifi_ip
        openplaten::ProvisionNetAck ack_full{};
        ack_full.ok              = true;
        ack_full.wifi_configured = true;
        ack_full.wss_configured  = true;
        ack_full.err             = openplaten::FixedString<openplaten::kMaxLabelLen>::from_truncated("warn");
        ack_full.wifi_ip.emplace();
        CHECK(ack_full.wifi_ip->assign("0000:0000:0000:0000:0000:ffff:192.168.100.228"));
        CHECK(ack_full.wifi_ip->size() == 45u);
        CHECK(openplaten::encode_envelope(
                  {92u, 79u, static_cast<uint32_t>(openplaten::MsgType::ProvisionNetAck)},
                  ack_full, buf, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_envelope({buf.data(), len}, env) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_payload(env.payload_cbor, ack_dec, 1u) == openplaten::CborError::Ok);
        CHECK(ack_dec.ok && ack_dec.wifi_configured && ack_dec.wss_configured &&
              ack_dec.err.has_value() && ack_dec.err->view() == "warn" &&
              ack_dec.wifi_ip.has_value() &&
              ack_dec.wifi_ip->view() == "0000:0000:0000:0000:0000:ffff:192.168.100.228");

        // Negative: empty err / empty wifi_ip rejected on encode
        openplaten::ProvisionNetAck bad_ack = ack_min;
        bad_ack.err.emplace();
        CHECK(openplaten::encode_envelope(
                  {93u, 80u, static_cast<uint32_t>(openplaten::MsgType::ProvisionNetAck)},
                  bad_ack, buf, len) == openplaten::CborError::InvalidLength);
        bad_ack = ack_min;
        bad_ack.wifi_ip.emplace();
        CHECK(openplaten::encode_envelope(
                  {94u, 81u, static_cast<uint32_t>(openplaten::MsgType::ProvisionNetAck)},
                  bad_ack, buf, len) == openplaten::CborError::InvalidLength);

        // Negative: missing required key 2 on decode -> MissingRequiredField
        {
            openplaten::CborWriter w(buf);
            CHECK(w.write_map_header(2) == openplaten::CborError::Ok);
            CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_bool(true) == openplaten::CborError::Ok);
            CHECK(w.write_uint(1) == openplaten::CborError::Ok && w.write_bool(true) == openplaten::CborError::Ok);
            CHECK(openplaten::decode_payload(w.written(), ack_dec, 1u) ==
                  openplaten::CborError::MissingRequiredField);
        }

        // Negative: oversized wifi_ip (46B) and oversized err (129B) on decode -> InvalidLength
        {
            std::array<char, 130> long_s{};
            long_s.fill('9');
            openplaten::CborWriter w(buf);
            CHECK(w.write_map_header(4) == openplaten::CborError::Ok);
            CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_bool(true) == openplaten::CborError::Ok);
            CHECK(w.write_uint(1) == openplaten::CborError::Ok && w.write_bool(true) == openplaten::CborError::Ok);
            CHECK(w.write_uint(2) == openplaten::CborError::Ok && w.write_bool(true) == openplaten::CborError::Ok);
            CHECK(w.write_uint(4) == openplaten::CborError::Ok &&
                  w.write_text(std::string_view(long_s.data(), 46u)) == openplaten::CborError::Ok);
            CHECK(openplaten::decode_payload(w.written(), ack_dec, 1u) == openplaten::CborError::InvalidLength);
        }
        {
            std::array<char, 130> long_s{};
            long_s.fill('e');
            openplaten::CborWriter w(buf);
            CHECK(w.write_map_header(4) == openplaten::CborError::Ok);
            CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_bool(false) == openplaten::CborError::Ok);
            CHECK(w.write_uint(1) == openplaten::CborError::Ok && w.write_bool(false) == openplaten::CborError::Ok);
            CHECK(w.write_uint(2) == openplaten::CborError::Ok && w.write_bool(false) == openplaten::CborError::Ok);
            CHECK(w.write_uint(3) == openplaten::CborError::Ok &&
                  w.write_text(std::string_view(long_s.data(), 129u)) == openplaten::CborError::Ok);
            CHECK(openplaten::decode_payload(w.written(), ack_dec, 1u) == openplaten::CborError::InvalidLength);
        }
    }

    // 10F. UsbFrameDecoder::secure_zero_buffers() scrubs secrets & preserves back-to-back streaming
    {
        static openplaten::UsbFrameDecoder usb_dec{};
        static std::array<uint8_t, openplaten::kMaxWireUsbFrame> wire1{};
        static std::array<uint8_t, openplaten::kMaxWireUsbFrame> wire2{};
        static std::array<uint8_t, 2u * openplaten::kMaxWireUsbFrame> combined{};

        usb_dec.reset(true);
        src.reset();
        src.wifi_ssid.emplace();
        CHECK(src.wifi_ssid->assign("ScrubSSID"));
        src.wifi_pass.emplace();
        CHECK(src.wifi_pass->assign("ScrubSecretPass999!"));

        size_t cbor1_len = 0;
        CHECK(openplaten::encode_envelope(
                  {101u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::ProvisionNet)},
                  src, buf, cbor1_len) == openplaten::CborError::Ok);
        const auto w1_len =
            openplaten::usb_frame_encode(std::span<const uint8_t>(buf.data(), cbor1_len), wire1);
        CHECK(w1_len.has_value());

        size_t cbor2_len = 0;
        CHECK(openplaten::encode_envelope(
                  {102u, std::nullopt, static_cast<uint32_t>(openplaten::MsgType::Ping)},
                  openplaten::PingPong{54321u}, buf, cbor2_len) == openplaten::CborError::Ok);
        const auto w2_len =
            openplaten::usb_frame_encode(std::span<const uint8_t>(buf.data(), cbor2_len), wire2);
        CHECK(w2_len.has_value());

        std::memcpy(combined.data(), wire1.data(), *w1_len);
        std::memcpy(combined.data() + *w1_len, wire2.data(), *w2_len);

        size_t frames_seen    = 0;
        bool scrubbed_ok      = false;
        bool second_frame_ok  = false;
        for (size_t i = 0; i < *w1_len + *w2_len; ++i) {
            std::span<const uint8_t> frame{};
            if (usb_dec.feed_byte(combined[i], frame) == openplaten::UsbDecodeEvent::FrameReady) {
                ++frames_seen;
                openplaten::EnvelopeView env{};
                CHECK(openplaten::decode_envelope(frame, env) == openplaten::CborError::Ok);
                if (frames_seen == 1u) {
                    CHECK(env.header.typed() == openplaten::MsgType::ProvisionNet);
                    CHECK(openplaten::decode_payload(env.payload_cbor, dec, 1u) == openplaten::CborError::Ok);
                    CHECK(dec.wifi_pass.has_value() &&
                          dec.wifi_pass->view() == "ScrubSecretPass999!");
                    // Scrub decoder buffers immediately after handling ProvisionNet
                    const uint8_t* ptr = frame.data();
                    const size_t n     = frame.size();
                    usb_dec.secure_zero_buffers();
                    scrubbed_ok = true;
                    for (size_t j = 0; j < n; ++j) {
                        if (ptr[j] != 0u) scrubbed_ok = false;
                    }
                } else if (frames_seen == 2u) {
                    CHECK(env.header.typed() == openplaten::MsgType::Ping);
                    openplaten::PingPong ping{};
                    CHECK(openplaten::decode_payload(env.payload_cbor, ping, 1u) == openplaten::CborError::Ok);
                    second_frame_ok = (ping.ts_ms == 54321u);
                }
            }
        }
        CHECK(frames_seen == 2u);
        CHECK(scrubbed_ok);
        CHECK(second_frame_ok);
        CHECK(usb_dec.stats().frames_ok == 2u);
    }

    src.reset();
    dec.reset();
}

// ============================================================================
// 11. Phase 2 Composite Layout, Alignment, Image Fit & Styling Wire Tests
// ============================================================================
void test_phase2_layout_and_styling_wire() noexcept {
    static openplaten::WireSceneDocument doc_src{};
    static openplaten::WireSceneDocument doc_dec{};
    static std::array<uint8_t, openplaten::kMaxSceneBytes> encoded{};

    CHECK(openplaten::kMaxCompositeDepth == 6u);

    auto make_minimal_scene = [&](openplaten::WireSceneDocument& doc) noexcept {
        doc.reset();
        doc.schema_version = openplaten::kWireSceneSchemaVersion;
        doc.revision       = 10u;
        doc.screen_w       = 1024u;
        doc.screen_h       = 600u;
        doc.long_press_ms  = 500u;

        openplaten::WireTab tab{};
        CHECK(tab.id.assign("p2"));
        CHECK(tab.title.assign("Phase2"));
        tab.cols = 4u;
        tab.rows = 3u;
        CHECK(doc.tabs.push_back(tab));
    };

    // 11A. Depth-6 composite tree accepted; depth-7 rejected on encode & raw CBOR decode
    {
        make_minimal_scene(doc_src);
        openplaten::WireTab& tab = doc_src.tabs[0];
        openplaten::WireWidget comp{};
        CHECK(comp.id.assign("comp_d6"));
        comp.kind        = openplaten::WireWidgetKind::Composite;
        comp.col         = 0u;
        comp.row         = 0u;
        comp.col_span    = 4u;
        comp.row_span    = 3u;
        comp.bg_rgb      = 0x0F172Au;
        comp.fg_rgb      = 0xF8FAFCu;
        comp.node_offset = 0u;
        comp.node_count  = 7u;  // depths 0..6

        for (uint16_t i = 0; i < 7u; ++i) {
            openplaten::WireNode& n = tab.composite_nodes[i];
            n.reset();
            n.kind       = (i < 6u) ? ((i & 1u) == 0u ? openplaten::WireNodeKind::Row : openplaten::WireNodeKind::Col)
                                    : openplaten::WireNodeKind::Label;
            n.parent_idx = static_cast<int16_t>(static_cast<int>(i) - 1);
            if (i == 6u) {
                CHECK(n.text.assign("Depth 6 Leaf"));
            }
        }
        tab.composite_node_count = 7u;
        CHECK(tab.widgets.push_back(comp));

        size_t len = 0;
        CHECK(openplaten::encode_wire_scene_document(doc_src, encoded, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_wire_scene_document(std::span<const uint8_t>(encoded.data(), len),
                                              doc_dec) == openplaten::CborError::Ok);
        CHECK(doc_dec.tabs[0].composite_node_count == 7u);
        CHECK(doc_dec.tabs[0].composite_nodes[6].text.view() == "Depth 6 Leaf");

        // Verify omitted optional styling keys decode to exact legacy defaults
        const openplaten::WireWidget& dw = doc_dec.tabs[0].widgets[0];
        CHECK(dw.radius_px == openplaten::kRadiusDefault &&
              dw.border_px == openplaten::kBorderDefault &&
              dw.border_rgb == openplaten::kBorderRgbDefault);
        const openplaten::WireNode& dn = doc_dec.tabs[0].composite_nodes[0];
        CHECK(dn.align_main == 0u && dn.align_cross == 0u &&
              dn.text_align == 0u && dn.image_fit == 0u &&
              dn.radius_px == openplaten::kRadiusDefault &&
              dn.border_px == openplaten::kBorderDefault &&
              dn.border_rgb == openplaten::kBorderRgbDefault &&
              dn.pad_x_px == openplaten::kPadAxisDefault &&
              dn.pad_y_px == openplaten::kPadAxisDefault &&
              dn.layout_flags == 0u);

        // Depth 7 (8 nodes chained) MUST fail encode
        tab.composite_nodes[6].kind = openplaten::WireNodeKind::Row;
        tab.composite_nodes[7].reset();
        tab.composite_nodes[7].kind       = openplaten::WireNodeKind::Label;
        tab.composite_nodes[7].parent_idx = 6;
        tab.composite_node_count          = 8u;
        tab.widgets[0].node_count         = 8u;
        CHECK(openplaten::encode_wire_scene_document(doc_src, encoded, len) == openplaten::CborError::OutOfRange);

        // Hand-craft raw CBOR with depth-7 chain -> decode MUST reject with OutOfRange
        openplaten::CborWriter w(encoded, openplaten::kMaxSceneBytes);
        CHECK(w.write_map_header(6) == openplaten::CborError::Ok);
        CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_uint(1) == openplaten::CborError::Ok);
        CHECK(w.write_uint(1) == openplaten::CborError::Ok && w.write_uint(11) == openplaten::CborError::Ok);
        CHECK(w.write_uint(2) == openplaten::CborError::Ok && w.write_uint(1024) == openplaten::CborError::Ok);
        CHECK(w.write_uint(3) == openplaten::CborError::Ok && w.write_uint(600) == openplaten::CborError::Ok);
        CHECK(w.write_uint(4) == openplaten::CborError::Ok && w.write_uint(500) == openplaten::CborError::Ok);
        CHECK(w.write_uint(5) == openplaten::CborError::Ok && w.write_array_header(1) == openplaten::CborError::Ok);
        CHECK(w.write_map_header(5) == openplaten::CborError::Ok);
        CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_text("t") == openplaten::CborError::Ok);
        CHECK(w.write_uint(1) == openplaten::CborError::Ok && w.write_text("T") == openplaten::CborError::Ok);
        CHECK(w.write_uint(2) == openplaten::CborError::Ok && w.write_uint(4) == openplaten::CborError::Ok);
        CHECK(w.write_uint(3) == openplaten::CborError::Ok && w.write_uint(3) == openplaten::CborError::Ok);
        CHECK(w.write_uint(4) == openplaten::CborError::Ok && w.write_array_header(1) == openplaten::CborError::Ok);
        CHECK(w.write_map_header(10) == openplaten::CborError::Ok);
        CHECK(w.write_uint(0) == openplaten::CborError::Ok && w.write_text("d7") == openplaten::CborError::Ok);
        CHECK(w.write_uint(1) == openplaten::CborError::Ok && w.write_uint(5) == openplaten::CborError::Ok);
        CHECK(w.write_uint(2) == openplaten::CborError::Ok && w.write_uint(0) == openplaten::CborError::Ok);
        CHECK(w.write_uint(3) == openplaten::CborError::Ok && w.write_uint(0) == openplaten::CborError::Ok);
        CHECK(w.write_uint(4) == openplaten::CborError::Ok && w.write_uint(1) == openplaten::CborError::Ok);
        CHECK(w.write_uint(5) == openplaten::CborError::Ok && w.write_uint(1) == openplaten::CborError::Ok);
        CHECK(w.write_uint(6) == openplaten::CborError::Ok && w.write_text("") == openplaten::CborError::Ok);
        CHECK(w.write_uint(8) == openplaten::CborError::Ok && w.write_uint(0x112233) == openplaten::CborError::Ok);
        CHECK(w.write_uint(9) == openplaten::CborError::Ok && w.write_uint(0xFFFFFF) == openplaten::CborError::Ok);
        CHECK(w.write_uint(14) == openplaten::CborError::Ok && w.write_array_header(8) == openplaten::CborError::Ok);
        for (int i = 0; i < 8; ++i) {
            CHECK(w.write_map_header(i == 0 ? 1u : 2u) == openplaten::CborError::Ok);
            CHECK(w.write_uint(0) == openplaten::CborError::Ok &&
                  w.write_uint(i < 7 ? 0u : 4u) == openplaten::CborError::Ok);
            if (i > 0) {
                CHECK(w.write_uint(1) == openplaten::CborError::Ok &&
                      w.write_int(i - 1) == openplaten::CborError::Ok);
            }
        }
        CHECK(openplaten::decode_wire_scene_document(w.written(), doc_dec) == openplaten::CborError::OutOfRange);
    }

    // 11B. Full round-trip of wire_widget keys 15..17 and wire_node keys 17..26 (including boundaries)
    {
        make_minimal_scene(doc_src);
        openplaten::WireTab& tab = doc_src.tabs[0];

        // Styled standard Button widget (widget keys 15..17 at boundaries: 0 / 0 / 0x000000)
        openplaten::WireWidget w_btn{};
        CHECK(w_btn.id.assign("btn_flat"));
        w_btn.kind       = openplaten::WireWidgetKind::Button;
        w_btn.col        = 0u;
        w_btn.row        = 0u;
        w_btn.col_span   = 1u;
        w_btn.row_span   = 1u;
        CHECK(w_btn.label.assign("Flat"));
        w_btn.bg_rgb     = 0x1E293Bu;
        w_btn.fg_rgb     = 0xF8FAFCu;
        w_btn.radius_px  = 0u;
        w_btn.border_px  = 0u;
        w_btn.border_rgb = 0x000000u;
        CHECK(tab.widgets.push_back(w_btn));

        // Styled Composite widget (widget keys 15..17 at upper boundaries: 64 / 8 / 0x00FFFFFF)
        openplaten::WireWidget w_comp{};
        CHECK(w_comp.id.assign("comp_styled"));
        w_comp.kind        = openplaten::WireWidgetKind::Composite;
        w_comp.col         = 1u;
        w_comp.row         = 0u;
        w_comp.col_span    = 3u;
        w_comp.row_span    = 3u;
        w_comp.bg_rgb      = 0x0F172Au;
        w_comp.fg_rgb      = 0xF8FAFCu;
        w_comp.radius_px   = 64u;
        w_comp.border_px   = 8u;
        w_comp.border_rgb  = 0x00FFFFFFu;
        w_comp.node_offset = 0u;
        w_comp.node_count  = 4u;

        // Node 0: Row with align_main=5 (space_around), align_cross=3 (stretch), pad_x=16, pad_y=8,
        //         radius_px=24, border_px=2, border_rgb=0x38BDF8
        openplaten::WireNode& n0 = tab.composite_nodes[0];
        n0.reset();
        n0.kind        = openplaten::WireNodeKind::Row;
        n0.parent_idx  = -1;
        n0.align_main  = 5u;
        n0.align_cross = 3u;
        n0.radius_px   = 24u;
        n0.border_px   = 2u;
        n0.border_rgb  = 0x38BDF8u;
        n0.pad_x_px    = 16u;
        n0.pad_y_px    = 8u;

        // Node 1: Image with grow=1, image_fit=3 (cover), radius_px=64, border_px=0, square flag
        openplaten::WireNode& n1 = tab.composite_nodes[1];
        n1.reset();
        n1.kind         = openplaten::WireNodeKind::Image;
        n1.parent_idx   = 0;
        CHECK(n1.id.assign("art_sq"));
        n1.grow         = 1u;
        n1.image_fit    = 3u;
        n1.radius_px    = 64u;
        n1.border_px    = 0u;
        n1.border_rgb   = 0x10B981u;
        n1.layout_flags = openplaten::kLayoutFlagSquare;

        // Node 2: Label with text_align=2 (right), scroll_text + max_lines_mode=2, pad_x=0, pad_y=64
        openplaten::WireNode& n2 = tab.composite_nodes[2];
        n2.reset();
        n2.kind         = openplaten::WireNodeKind::Label;
        n2.parent_idx   = 0;
        CHECK(n2.id.assign("lbl_marquee"));
        CHECK(n2.text.assign("Long Track Title Scrolling"));
        n2.text_align   = 2u;
        n2.pad_x_px     = 0u;
        n2.pad_y_px     = 64u;
        n2.layout_flags = static_cast<uint16_t>(openplaten::kLayoutFlagScrollText | (2u << 2u));

        // Node 3: Button with icon_pos=3 (bottom), align_main=3 (space_between), align_cross=2 (end)
        openplaten::WireNode& n3 = tab.composite_nodes[3];
        n3.reset();
        n3.kind         = openplaten::WireNodeKind::Button;
        n3.parent_idx   = 0;
        CHECK(n3.id.assign("btn_icon_bot"));
        CHECK(n3.text.assign("Play"));
        n3.align_main   = 3u;
        n3.align_cross  = 2u;
        n3.text_align   = 1u;
        n3.image_fit    = 1u;
        n3.radius_px    = 64u;
        n3.border_px    = 8u;
        n3.border_rgb   = 0xF59E0Bu;
        n3.layout_flags = static_cast<uint16_t>(openplaten::kLayoutFlagSquare | (3u << 4u));

        tab.composite_node_count = 4u;
        CHECK(tab.widgets.push_back(w_comp));

        size_t len = 0;
        CHECK(openplaten::encode_wire_scene_document(doc_src, encoded, len) == openplaten::CborError::Ok);
        CHECK(openplaten::decode_wire_scene_document(std::span<const uint8_t>(encoded.data(), len),
                                              doc_dec) == openplaten::CborError::Ok);

        const openplaten::WireWidget& db = doc_dec.tabs[0].widgets[0];
        CHECK(db.radius_px == 0u && db.border_px == 0u && db.border_rgb == 0x000000u);

        const openplaten::WireWidget& dc = doc_dec.tabs[0].widgets[1];
        CHECK(dc.radius_px == 64u && dc.border_px == 8u && dc.border_rgb == 0x00FFFFFFu);

        const openplaten::WireNode& d0 = doc_dec.tabs[0].composite_nodes[0];
        CHECK(d0.align_main == 5u && d0.align_cross == 3u &&
              d0.radius_px == 24u && d0.border_px == 2u && d0.border_rgb == 0x38BDF8u &&
              d0.pad_x_px == 16u && d0.pad_y_px == 8u && d0.layout_flags == 0u);

        const openplaten::WireNode& d1 = doc_dec.tabs[0].composite_nodes[1];
        CHECK(d1.image_fit == 3u && d1.radius_px == 64u && d1.border_px == 0u &&
              d1.border_rgb == 0x10B981u && d1.layout_flags == openplaten::kLayoutFlagSquare);

        const openplaten::WireNode& d2 = doc_dec.tabs[0].composite_nodes[2];
        CHECK(d2.text_align == 2u && d2.pad_x_px == 0u && d2.pad_y_px == 64u &&
              d2.layout_flags == static_cast<uint16_t>(openplaten::kLayoutFlagScrollText | (2u << 2u)));

        const openplaten::WireNode& d3 = doc_dec.tabs[0].composite_nodes[3];
        CHECK(d3.align_main == 3u && d3.align_cross == 2u && d3.text_align == 1u &&
              d3.image_fit == 1u && d3.radius_px == 64u && d3.border_px == 8u &&
              d3.border_rgb == 0xF59E0Bu &&
              d3.layout_flags == static_cast<uint16_t>(openplaten::kLayoutFlagSquare | (3u << 4u)));
    }

    // 11C. Out-of-range raw CBOR rejection for wire_node keys 17..26 and wire_widget keys 15..17
    auto decode_with_bad_node_key = [&](uint64_t bad_key, uint64_t bad_val) noexcept -> openplaten::CborError {
        openplaten::CborWriter w(encoded, openplaten::kMaxSceneBytes);
        if (w.write_map_header(6) != openplaten::CborError::Ok) return openplaten::CborError::BufferTooSmall;
        (void)w.write_uint(0); (void)w.write_uint(1);
        (void)w.write_uint(1); (void)w.write_uint(12);
        (void)w.write_uint(2); (void)w.write_uint(1024);
        (void)w.write_uint(3); (void)w.write_uint(600);
        (void)w.write_uint(4); (void)w.write_uint(500);
        (void)w.write_uint(5); (void)w.write_array_header(1);
        (void)w.write_map_header(5);
        (void)w.write_uint(0); (void)w.write_text("t");
        (void)w.write_uint(1); (void)w.write_text("T");
        (void)w.write_uint(2); (void)w.write_uint(4);
        (void)w.write_uint(3); (void)w.write_uint(3);
        (void)w.write_uint(4); (void)w.write_array_header(1);
        (void)w.write_map_header(10);
        (void)w.write_uint(0); (void)w.write_text("c");
        (void)w.write_uint(1); (void)w.write_uint(5);
        (void)w.write_uint(2); (void)w.write_uint(0);
        (void)w.write_uint(3); (void)w.write_uint(0);
        (void)w.write_uint(4); (void)w.write_uint(1);
        (void)w.write_uint(5); (void)w.write_uint(1);
        (void)w.write_uint(6); (void)w.write_text("");
        (void)w.write_uint(8); (void)w.write_uint(0x112233);
        (void)w.write_uint(9); (void)w.write_uint(0xFFFFFF);
        (void)w.write_uint(14); (void)w.write_array_header(1);
        (void)w.write_map_header(2);
        (void)w.write_uint(0); (void)w.write_uint(0);  // Row
        (void)w.write_uint(bad_key); (void)w.write_uint(bad_val);
        return openplaten::decode_wire_scene_document(w.written(), doc_dec);
    };

    auto decode_with_bad_widget_key = [&](uint64_t bad_key, uint64_t bad_val) noexcept -> openplaten::CborError {
        openplaten::CborWriter w(encoded, openplaten::kMaxSceneBytes);
        if (w.write_map_header(6) != openplaten::CborError::Ok) return openplaten::CborError::BufferTooSmall;
        (void)w.write_uint(0); (void)w.write_uint(1);
        (void)w.write_uint(1); (void)w.write_uint(13);
        (void)w.write_uint(2); (void)w.write_uint(1024);
        (void)w.write_uint(3); (void)w.write_uint(600);
        (void)w.write_uint(4); (void)w.write_uint(500);
        (void)w.write_uint(5); (void)w.write_array_header(1);
        (void)w.write_map_header(5);
        (void)w.write_uint(0); (void)w.write_text("t");
        (void)w.write_uint(1); (void)w.write_text("T");
        (void)w.write_uint(2); (void)w.write_uint(4);
        (void)w.write_uint(3); (void)w.write_uint(3);
        (void)w.write_uint(4); (void)w.write_array_header(1);
        (void)w.write_map_header(10);
        (void)w.write_uint(0); (void)w.write_text("b");
        (void)w.write_uint(1); (void)w.write_uint(0);
        (void)w.write_uint(2); (void)w.write_uint(0);
        (void)w.write_uint(3); (void)w.write_uint(0);
        (void)w.write_uint(4); (void)w.write_uint(1);
        (void)w.write_uint(5); (void)w.write_uint(1);
        (void)w.write_uint(6); (void)w.write_text("B");
        (void)w.write_uint(8); (void)w.write_uint(0x112233);
        (void)w.write_uint(9); (void)w.write_uint(0xFFFFFF);
        (void)w.write_uint(bad_key); (void)w.write_uint(bad_val);
        return openplaten::decode_wire_scene_document(w.written(), doc_dec);
    };

    // wire_node out-of-range checks (keys 17..26)
    CHECK(decode_with_bad_node_key(17u, 6u) == openplaten::CborError::OutOfRange);            // align_main > 5
    CHECK(decode_with_bad_node_key(18u, 4u) == openplaten::CborError::OutOfRange);            // align_cross > 3
    CHECK(decode_with_bad_node_key(19u, 3u) == openplaten::CborError::OutOfRange);            // text_align > 2
    CHECK(decode_with_bad_node_key(20u, 4u) == openplaten::CborError::OutOfRange);            // image_fit > 3
    CHECK(decode_with_bad_node_key(21u, 65u) == openplaten::CborError::OutOfRange);           // radius_px > 64
    CHECK(decode_with_bad_node_key(21u, 0xFFu) == openplaten::CborError::OutOfRange);         // sentinel rejected on wire
    CHECK(decode_with_bad_node_key(22u, 9u) == openplaten::CborError::OutOfRange);            // border_px > 8
    CHECK(decode_with_bad_node_key(22u, 0xFFu) == openplaten::CborError::OutOfRange);         // sentinel rejected on wire
    CHECK(decode_with_bad_node_key(23u, 0x01000000u) == openplaten::CborError::OutOfRange);   // border_rgb > 0xFFFFFF
    CHECK(decode_with_bad_node_key(23u, 0xFF000000u) == openplaten::CborError::OutOfRange);   // sentinel rejected on wire
    CHECK(decode_with_bad_node_key(24u, 65u) == openplaten::CborError::OutOfRange);           // pad_x_px > 64
    CHECK(decode_with_bad_node_key(24u, 0xFFu) == openplaten::CborError::OutOfRange);
    CHECK(decode_with_bad_node_key(25u, 65u) == openplaten::CborError::OutOfRange);           // pad_y_px > 64
    CHECK(decode_with_bad_node_key(25u, 0xFFu) == openplaten::CborError::OutOfRange);
    CHECK(decode_with_bad_node_key(26u, 0x10000u) == openplaten::CborError::OutOfRange);      // layout_flags > uint16_t

    // wire_widget out-of-range checks (keys 15..17)
    CHECK(decode_with_bad_widget_key(15u, 65u) == openplaten::CborError::OutOfRange);         // radius_px > 64
    CHECK(decode_with_bad_widget_key(15u, 0xFFu) == openplaten::CborError::OutOfRange);
    CHECK(decode_with_bad_widget_key(16u, 9u) == openplaten::CborError::OutOfRange);          // border_px > 8
    CHECK(decode_with_bad_widget_key(16u, 0xFFu) == openplaten::CborError::OutOfRange);
    CHECK(decode_with_bad_widget_key(17u, 0x01000000u) == openplaten::CborError::OutOfRange); // border_rgb > 0xFFFFFF
    CHECK(decode_with_bad_widget_key(17u, 0xFF000000u) == openplaten::CborError::OutOfRange);

    // Encode-side rejection of invalid in-memory values
    {
        make_minimal_scene(doc_src);
        openplaten::WireWidget w_bad{};
        CHECK(w_bad.id.assign("wb"));
        w_bad.kind       = openplaten::WireWidgetKind::Button;
        w_bad.bg_rgb     = 0x112233u;
        w_bad.fg_rgb     = 0xFFFFFFu;
        w_bad.radius_px  = 65u;
        CHECK(doc_src.tabs[0].widgets.push_back(w_bad));
        size_t len = 0;
        CHECK(openplaten::encode_wire_scene_document(doc_src, encoded, len) == openplaten::CborError::OutOfRange);

        doc_src.tabs[0].widgets[0].radius_px  = openplaten::kRadiusDefault;
        doc_src.tabs[0].widgets[0].border_px  = 9u;
        CHECK(openplaten::encode_wire_scene_document(doc_src, encoded, len) == openplaten::CborError::OutOfRange);

        doc_src.tabs[0].widgets[0].border_px  = openplaten::kBorderDefault;
        doc_src.tabs[0].widgets[0].border_rgb = 0x01000000u;
        CHECK(openplaten::encode_wire_scene_document(doc_src, encoded, len) == openplaten::CborError::OutOfRange);
    }
}

}  // namespace

int main() {
    test_crc16();
    test_cobs_and_usb_framing();
    test_cbor_and_golden_vectors();
    test_ch422g_shadow();
    test_state_machines();
    test_board_profile_constants();
    test_sha256_hmac_and_mutual_auth();
    test_scene_store();
    test_asset_cache();
    test_provision_net_codec();
    test_phase2_layout_and_styling_wire();

    std::printf("\nSummary: %d checks executed, %d failures.\n", g_checks, g_failures);
    return g_failures == 0 ? 0 : 1;
}
