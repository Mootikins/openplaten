#include "openplaten/improv.hpp"

#include <cstring>

#include "openplaten/auth.hpp"

namespace openplaten {

namespace {

[[nodiscard]] bool is_valid_packet_type(uint8_t t) noexcept {
    return t >= static_cast<uint8_t>(ImprovPacketType::CurrentState) &&
           t <= static_cast<uint8_t>(ImprovPacketType::RpcResult);
}

[[nodiscard]] bool is_valid_state(uint8_t s) noexcept {
    return s <= static_cast<uint8_t>(ImprovState::Provisioned);
}

[[nodiscard]] bool is_valid_error(uint8_t e) noexcept {
    return e <= static_cast<uint8_t>(ImprovError::NotAuthorized) ||
           e == static_cast<uint8_t>(ImprovError::UnknownError);
}

[[nodiscard]] bool has_nul_byte(std::string_view sv) noexcept {
    for (char c : sv) {
        if (c == '\0') {
            return true;
        }
    }
    return false;
}

[[nodiscard]] ImprovStatus finalize_packet(ImprovPacketType type,
                                           size_t payload_len,
                                           std::span<uint8_t> out_buf,
                                           size_t& out_len) noexcept {
    if (payload_len > kImprovMaxPayloadBytes) {
        return ImprovStatus::LengthTooLarge;
    }
    const size_t total = kImprovHeaderSize + payload_len + kImprovChecksumSize;
    if (total > kImprovMaxPacketBytes) {
        return ImprovStatus::LengthTooLarge;
    }
    if (out_buf.size() < total) {
        return ImprovStatus::BufferTooSmall;
    }

    std::memcpy(out_buf.data(), kImprovMagic.data(), kImprovMagic.size());
    out_buf[6] = kImprovVersion;
    out_buf[7] = static_cast<uint8_t>(type);
    out_buf[8] = static_cast<uint8_t>(payload_len);
    out_buf[kImprovHeaderSize + payload_len] =
        improv_checksum(out_buf.subspan(0u, kImprovHeaderSize + payload_len));
    out_len = total;
    return ImprovStatus::Ok;
}

}  // namespace

void ImprovWifiSettings::clear_sensitive() noexcept {
    secure_zero(ssid.data.data(), ssid.data.size());
    ssid.len = 0;
    secure_zero(password.data.data(), password.data.size());
    password.len = 0;
}

void ImprovPacket::reset() noexcept {
    type    = ImprovPacketType::CurrentState;
    state   = ImprovState::Ready;
    error   = ImprovError::NoError;
    command = ImprovRpcCommand::RequestCurrentState;
    wifi.clear_sensitive();
    result_strings.len = 0;
}

uint8_t improv_checksum(std::span<const uint8_t> bytes) noexcept {
    uint32_t sum = 0;
    for (uint8_t b : bytes) {
        sum += b;
    }
    return static_cast<uint8_t>(sum & 0xFFu);
}

ImprovStatus parse_improv_packet(std::span<const uint8_t> frame,
                                 ImprovPacket& out) noexcept {
    out.reset();

    if (frame.size() < kImprovHeaderSize + kImprovChecksumSize) {
        return ImprovStatus::Truncated;
    }
    if (frame.size() > kImprovMaxPacketBytes) {
        return ImprovStatus::LengthTooLarge;
    }
    if (std::memcmp(frame.data(), kImprovMagic.data(), kImprovMagic.size()) != 0) {
        return ImprovStatus::InvalidMagic;
    }
    if (frame[6] != kImprovVersion) {
        return ImprovStatus::UnsupportedVersion;
    }
    if (!is_valid_packet_type(frame[7])) {
        return ImprovStatus::InvalidType;
    }

    const size_t payload_len = frame[8];
    if (payload_len > kImprovMaxPayloadBytes) {
        return ImprovStatus::LengthTooLarge;
    }

    const size_t expected_total = kImprovHeaderSize + payload_len + kImprovChecksumSize;
    if (frame.size() < expected_total) {
        return ImprovStatus::Truncated;
    }
    if (frame.size() > expected_total) {
        return ImprovStatus::TrailingBytes;
    }

    const uint8_t expected_cksum = improv_checksum(frame.subspan(0u, kImprovHeaderSize + payload_len));
    if (frame[kImprovHeaderSize + payload_len] != expected_cksum) {
        return ImprovStatus::ChecksumMismatch;
    }

    const std::span<const uint8_t> payload = frame.subspan(kImprovHeaderSize, payload_len);
    out.type = static_cast<ImprovPacketType>(frame[7]);

    switch (out.type) {
        case ImprovPacketType::CurrentState: {
            if (payload.size() != 1u || !is_valid_state(payload[0])) {
                return ImprovStatus::InvalidPayload;
            }
            out.state = static_cast<ImprovState>(payload[0]);
            return ImprovStatus::Ok;
        }
        case ImprovPacketType::ErrorState: {
            if (payload.size() != 1u || !is_valid_error(payload[0])) {
                return ImprovStatus::InvalidPayload;
            }
            out.error = static_cast<ImprovError>(payload[0]);
            return ImprovStatus::Ok;
        }
        case ImprovPacketType::RpcCommand: {
            if (payload.size() < 2u) {
                return ImprovStatus::InvalidPayload;
            }
            const uint8_t cmd_raw = payload[0];
            const size_t cmd_len  = payload[1];
            if (2u + cmd_len != payload.size()) {
                return ImprovStatus::InvalidPayload;
            }
            const std::span<const uint8_t> cmd_data = payload.subspan(2u, cmd_len);

            switch (static_cast<ImprovRpcCommand>(cmd_raw)) {
                case ImprovRpcCommand::SendWifiSettings: {
                    if (cmd_data.size() < 2u) {
                        return ImprovStatus::InvalidPayload;
                    }
                    const size_t ssid_len = cmd_data[0];
                    if (ssid_len == 0u || ssid_len > kImprovMaxSsidLen) {
                        return ImprovStatus::InvalidPayload;
                    }
                    if (1u + ssid_len + 1u > cmd_data.size()) {
                        return ImprovStatus::InvalidPayload;
                    }
                    const size_t pass_len = cmd_data[1u + ssid_len];
                    if (pass_len > kImprovMaxPasswordLen) {
                        return ImprovStatus::InvalidPayload;
                    }
                    if (1u + ssid_len + 1u + pass_len != cmd_data.size()) {
                        return ImprovStatus::InvalidPayload;
                    }

                    const std::string_view ssid_sv(
                        reinterpret_cast<const char*>(cmd_data.data() + 1u), ssid_len);
                    const std::string_view pass_sv(
                        reinterpret_cast<const char*>(cmd_data.data() + 2u + ssid_len), pass_len);
                    if (has_nul_byte(ssid_sv) || has_nul_byte(pass_sv)) {
                        return ImprovStatus::InvalidPayload;
                    }

                    out.command = ImprovRpcCommand::SendWifiSettings;
                    if (!out.wifi.ssid.assign(ssid_sv) || !out.wifi.password.assign(pass_sv)) {
                        out.wifi.clear_sensitive();
                        return ImprovStatus::InvalidPayload;
                    }
                    return ImprovStatus::Ok;
                }
                case ImprovRpcCommand::RequestCurrentState:
                case ImprovRpcCommand::RequestDeviceInfo:
                case ImprovRpcCommand::RequestScan: {
                    if (cmd_len != 0u) {
                        return ImprovStatus::InvalidPayload;
                    }
                    out.command = static_cast<ImprovRpcCommand>(cmd_raw);
                    return ImprovStatus::Ok;
                }
                default:
                    return ImprovStatus::UnknownCommand;
            }
        }
        case ImprovPacketType::RpcResult: {
            if (payload.size() < 2u) {
                return ImprovStatus::InvalidPayload;
            }
            const uint8_t cmd_raw = payload[0];
            if (cmd_raw < static_cast<uint8_t>(ImprovRpcCommand::SendWifiSettings) ||
                cmd_raw > static_cast<uint8_t>(ImprovRpcCommand::RequestScan)) {
                return ImprovStatus::UnknownCommand;
            }
            const size_t data_len = payload[1];
            if (2u + data_len != payload.size()) {
                return ImprovStatus::InvalidPayload;
            }
            out.command = static_cast<ImprovRpcCommand>(cmd_raw);

            size_t pos = 2u;
            while (pos < payload.size()) {
                const size_t slen = payload[pos++];
                if (slen > payload.size() - pos || slen > kImprovMaxResultStrLen) {
                    return ImprovStatus::InvalidPayload;
                }
                FixedString<kImprovMaxResultStrLen> str{};
                const std::string_view sv(
                    reinterpret_cast<const char*>(payload.data() + pos), slen);
                if (!str.assign(sv) || !out.result_strings.push_back(str)) {
                    return ImprovStatus::InvalidPayload;
                }
                pos += slen;
            }
            return ImprovStatus::Ok;
        }
    }

    return ImprovStatus::InvalidType;
}

ImprovStatus encode_improv_current_state(ImprovState state,
                                         std::span<uint8_t> out_buf,
                                         size_t& out_len) noexcept {
    out_len = 0;
    if (!is_valid_state(static_cast<uint8_t>(state))) {
        return ImprovStatus::InvalidPayload;
    }
    if (out_buf.size() < kImprovHeaderSize + 1u + kImprovChecksumSize) {
        return ImprovStatus::BufferTooSmall;
    }
    out_buf[kImprovHeaderSize] = static_cast<uint8_t>(state);
    return finalize_packet(ImprovPacketType::CurrentState, 1u, out_buf, out_len);
}

ImprovStatus encode_improv_error_state(ImprovError err,
                                       std::span<uint8_t> out_buf,
                                       size_t& out_len) noexcept {
    out_len = 0;
    if (!is_valid_error(static_cast<uint8_t>(err))) {
        return ImprovStatus::InvalidPayload;
    }
    if (out_buf.size() < kImprovHeaderSize + 1u + kImprovChecksumSize) {
        return ImprovStatus::BufferTooSmall;
    }
    out_buf[kImprovHeaderSize] = static_cast<uint8_t>(err);
    return finalize_packet(ImprovPacketType::ErrorState, 1u, out_buf, out_len);
}

ImprovStatus encode_improv_rpc_send_wifi(std::string_view ssid,
                                         std::string_view password,
                                         std::span<uint8_t> out_buf,
                                         size_t& out_len) noexcept {
    out_len = 0;
    if (ssid.empty() || ssid.size() > kImprovMaxSsidLen ||
        password.size() > kImprovMaxPasswordLen ||
        has_nul_byte(ssid) || has_nul_byte(password)) {
        return ImprovStatus::InvalidPayload;
    }

    const size_t cmd_data_len = 1u + ssid.size() + 1u + password.size();
    const size_t payload_len  = 2u + cmd_data_len;
    if (payload_len > kImprovMaxPayloadBytes) {
        return ImprovStatus::LengthTooLarge;
    }
    if (out_buf.size() < kImprovHeaderSize + payload_len + kImprovChecksumSize) {
        return ImprovStatus::BufferTooSmall;
    }

    size_t p = kImprovHeaderSize;
    out_buf[p++] = static_cast<uint8_t>(ImprovRpcCommand::SendWifiSettings);
    out_buf[p++] = static_cast<uint8_t>(cmd_data_len);
    out_buf[p++] = static_cast<uint8_t>(ssid.size());
    std::memcpy(out_buf.data() + p, ssid.data(), ssid.size());
    p += ssid.size();
    out_buf[p++] = static_cast<uint8_t>(password.size());
    if (!password.empty()) {
        std::memcpy(out_buf.data() + p, password.data(), password.size());
    }
    return finalize_packet(ImprovPacketType::RpcCommand, payload_len, out_buf, out_len);
}

ImprovStatus encode_improv_rpc_command(ImprovRpcCommand cmd,
                                       std::span<uint8_t> out_buf,
                                       size_t& out_len) noexcept {
    out_len = 0;
    if (cmd != ImprovRpcCommand::RequestCurrentState &&
        cmd != ImprovRpcCommand::RequestDeviceInfo &&
        cmd != ImprovRpcCommand::RequestScan) {
        return ImprovStatus::InvalidPayload;
    }
    if (out_buf.size() < kImprovHeaderSize + 2u + kImprovChecksumSize) {
        return ImprovStatus::BufferTooSmall;
    }
    out_buf[kImprovHeaderSize]      = static_cast<uint8_t>(cmd);
    out_buf[kImprovHeaderSize + 1u] = 0u;
    return finalize_packet(ImprovPacketType::RpcCommand, 2u, out_buf, out_len);
}

ImprovStatus encode_improv_rpc_result(ImprovRpcCommand cmd,
                                      std::span<const std::string_view> strings,
                                      std::span<uint8_t> out_buf,
                                      size_t& out_len) noexcept {
    out_len = 0;
    if (strings.size() > kImprovMaxResultStrings) {
        return ImprovStatus::InvalidPayload;
    }

    size_t data_len = 0;
    for (std::string_view s : strings) {
        if (s.size() > kImprovMaxResultStrLen) {
            return ImprovStatus::InvalidPayload;
        }
        data_len += 1u + s.size();
    }

    const size_t payload_len = 2u + data_len;
    if (payload_len > kImprovMaxPayloadBytes) {
        return ImprovStatus::LengthTooLarge;
    }
    if (out_buf.size() < kImprovHeaderSize + payload_len + kImprovChecksumSize) {
        return ImprovStatus::BufferTooSmall;
    }

    size_t p = kImprovHeaderSize;
    out_buf[p++] = static_cast<uint8_t>(cmd);
    out_buf[p++] = static_cast<uint8_t>(data_len);
    for (std::string_view s : strings) {
        out_buf[p++] = static_cast<uint8_t>(s.size());
        if (!s.empty()) {
            std::memcpy(out_buf.data() + p, s.data(), s.size());
            p += s.size();
        }
    }
    return finalize_packet(ImprovPacketType::RpcResult, payload_len, out_buf, out_len);
}

// ============================================================================
// ImprovStreamDecoder
// ============================================================================

ImprovStreamDecoder::~ImprovStreamDecoder() noexcept {
    secure_zero(buf_.data(), buf_.size());
}

void ImprovStreamDecoder::reset() noexcept {
    secure_zero(buf_.data(), pos_);
    pos_          = 0;
    expected_len_ = 0;
}

ImprovDecodeEvent ImprovStreamDecoder::feed_byte(uint8_t byte, ImprovPacket& out_packet) noexcept {
    // Phase 1: Match 6-byte "IMPROV" magic header (all 6 chars are distinct!)
    if (pos_ < kImprovMagic.size()) {
        if (byte == kImprovMagic[pos_]) {
            buf_[pos_++] = byte;
        } else if (byte == kImprovMagic[0]) {
            buf_[0] = byte;
            pos_    = 1u;
        } else {
            pos_ = 0u;
        }
        return ImprovDecodeEvent::NeedMoreData;
    }

    // Phase 2: Accumulate version, type, length
    if (pos_ == 6u) {
        if (byte != kImprovVersion) {
            ++stats_.header_errors;
            reset();
            if (byte == kImprovMagic[0]) {
                buf_[0] = byte;
                pos_    = 1u;
            }
            return ImprovDecodeEvent::HeaderError;
        }
        buf_[pos_++] = byte;
        return ImprovDecodeEvent::NeedMoreData;
    }

    if (pos_ == 7u) {
        if (!is_valid_packet_type(byte)) {
            ++stats_.header_errors;
            reset();
            if (byte == kImprovMagic[0]) {
                buf_[0] = byte;
                pos_    = 1u;
            }
            return ImprovDecodeEvent::HeaderError;
        }
        buf_[pos_++] = byte;
        return ImprovDecodeEvent::NeedMoreData;
    }

    if (pos_ == 8u) {
        if (byte > kImprovMaxPayloadBytes) {
            ++stats_.header_errors;
            reset();
            if (byte == kImprovMagic[0]) {
                buf_[0] = byte;
                pos_    = 1u;
            }
            return ImprovDecodeEvent::HeaderError;
        }
        buf_[pos_++]  = byte;
        expected_len_ = kImprovHeaderSize + static_cast<size_t>(byte) + kImprovChecksumSize;
        return ImprovDecodeEvent::NeedMoreData;
    }

    // Phase 3: Accumulate payload + checksum up to expected_len_ (<= 256)
    buf_[pos_++] = byte;
    if (pos_ < expected_len_) {
        return ImprovDecodeEvent::NeedMoreData;
    }

    const ImprovStatus st =
        parse_improv_packet(std::span<const uint8_t>(buf_.data(), expected_len_), out_packet);
    reset();

    if (st == ImprovStatus::Ok) {
        ++stats_.packets_ok;
        return ImprovDecodeEvent::PacketReady;
    }
    if (st == ImprovStatus::ChecksumMismatch) {
        ++stats_.checksum_errors;
        return ImprovDecodeEvent::ChecksumError;
    }
    ++stats_.payload_errors;
    return ImprovDecodeEvent::PayloadError;
}

}  // namespace openplaten
