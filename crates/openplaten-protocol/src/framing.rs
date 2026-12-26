//! USB Serial COBS + CRC-16/IBM-3740 framing and `tokio_util::codec` stream adapter.
//!
//! Wire format:
//! `COBS(cbor_payload || crc16_le(cbor_payload)) || 0x00`

use bytes::{Buf, Bytes, BytesMut};
use thiserror::Error;
use tokio_util::codec::{Decoder, Encoder};

use crate::cobs::{self, CobsError, MAX_ENCODED_COBS};
use crate::crc16::{crc16, crc16_from_le_bytes, crc16_to_le_bytes};
use crate::{CRC16_LEN, MAX_CBOR_PAYLOAD, MAX_WIRE_USB_FRAME};

/// Wire frame delimiter byte (`0x00`).
pub const FRAME_DELIMITER: u8 = 0x00;

/// Minimum decoded frame length: 1 byte CBOR payload + 2 bytes CRC-16.
pub const MIN_UNENCODED_USB_FRAME: usize = 1 + CRC16_LEN;

/// Errors produced while encoding or decoding USB COBS frames.
#[derive(Debug, Error)]
pub enum FrameError {
    /// CBOR payload was empty.
    #[error("CBOR payload cannot be empty")]
    EmptyPayload,

    /// CBOR payload exceeds `MAX_CBOR_PAYLOAD` (4096 bytes).
    #[error("CBOR payload length {len} exceeds maximum {max} bytes")]
    PayloadTooLarge { len: usize, max: usize },

    /// Wire frame exceeds `MAX_WIRE_USB_FRAME` (4120 bytes including delimiter).
    #[error("USB wire frame length {len} exceeds maximum {max} bytes")]
    FrameTooLarge { len: usize, max: usize },

    /// Unencoded frame after COBS decode is shorter than 3 bytes (payload + 2B CRC).
    #[error(
        "decoded USB frame length {len} is shorter than minimum {MIN_UNENCODED_USB_FRAME} bytes"
    )]
    FrameTooShort { len: usize },

    /// Underlying COBS codec error.
    #[error("COBS framing error: {0}")]
    Cobs(#[from] CobsError),

    /// CRC-16 mismatch on decoded payload.
    #[error("CRC-16 mismatch: expected 0x{expected:04x}, computed 0x{actual:04x}")]
    CrcMismatch { expected: u16, actual: u16 },

    /// Underlying I/O error from framed transport.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Encode a CBOR payload into a complete USB wire frame including trailing `0x00` delimiter.
///
/// Validates `1 <= cbor_payload.len() <= MAX_CBOR_PAYLOAD`, appends little-endian
/// CRC-16/IBM-3740, COBS-encodes the result, and appends `0x00`.
pub fn encode_usb_frame(cbor_payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    if cbor_payload.is_empty() {
        return Err(FrameError::EmptyPayload);
    }
    if cbor_payload.len() > MAX_CBOR_PAYLOAD {
        return Err(FrameError::PayloadTooLarge {
            len: cbor_payload.len(),
            max: MAX_CBOR_PAYLOAD,
        });
    }

    let crc = crc16(cbor_payload);
    let mut unencoded = Vec::with_capacity(cbor_payload.len() + CRC16_LEN);
    unencoded.extend_from_slice(cbor_payload);
    unencoded.extend_from_slice(&crc16_to_le_bytes(crc));

    let mut encoded = cobs::encode(&unencoded)?;
    encoded.push(FRAME_DELIMITER);

    if encoded.len() > MAX_WIRE_USB_FRAME {
        return Err(FrameError::FrameTooLarge {
            len: encoded.len(),
            max: MAX_WIRE_USB_FRAME,
        });
    }

    Ok(encoded)
}

/// Decode a single COBS-encoded USB frame (excluding the trailing `0x00` delimiter).
///
/// COBS-decodes, validates minimum length (`>= 3`), verifies little-endian CRC-16/IBM-3740,
/// and returns the raw CBOR payload bytes.
pub fn decode_usb_frame(encoded_without_delim: &[u8]) -> Result<Vec<u8>, FrameError> {
    if encoded_without_delim.is_empty() {
        return Err(FrameError::Cobs(CobsError::EmptyInput));
    }
    if encoded_without_delim.len() > MAX_ENCODED_COBS {
        return Err(FrameError::FrameTooLarge {
            len: encoded_without_delim.len() + 1,
            max: MAX_WIRE_USB_FRAME,
        });
    }

    let mut raw = cobs::decode(encoded_without_delim)?;
    if raw.len() < MIN_UNENCODED_USB_FRAME {
        return Err(FrameError::FrameTooShort { len: raw.len() });
    }

    let payload_len = raw.len() - CRC16_LEN;
    if payload_len > MAX_CBOR_PAYLOAD {
        return Err(FrameError::PayloadTooLarge {
            len: payload_len,
            max: MAX_CBOR_PAYLOAD,
        });
    }

    let expected = crc16_from_le_bytes([raw[payload_len], raw[payload_len + 1]]);
    let actual = crc16(&raw[..payload_len]);
    if expected != actual {
        return Err(FrameError::CrcMismatch { expected, actual });
    }

    raw.truncate(payload_len);
    Ok(raw)
}

/// `tokio_util::codec` framing codec for USB Serial COBS streams.
///
/// Tolerates boot banners, corrupt frames, consecutive `0x00` sync bytes, and
/// oversized non-zero floods without wedging or growing unbounded memory.
/// On corrupt or oversized frames, the decoder advances past the `0x00` delimiter
/// and returns a typed [`FrameError`] so the caller can log/count the error and
/// immediately continue reading subsequent valid frames.
#[derive(Debug, Default, Clone)]
pub struct UsbCobsCodec {
    discarding_oversized: bool,
    discarded_len: usize,
}

impl UsbCobsCodec {
    /// Create a new USB COBS stream codec.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            discarding_oversized: false,
            discarded_len: 0,
        }
    }

    fn encode_slice(payload: &[u8], dst: &mut BytesMut) -> Result<(), FrameError> {
        let wire = encode_usb_frame(payload)?;
        dst.reserve(wire.len());
        dst.extend_from_slice(&wire);
        Ok(())
    }
}

impl Decoder for UsbCobsCodec {
    type Item = Bytes;
    type Error = FrameError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        loop {
            if self.discarding_oversized {
                if let Some(pos) = src.iter().position(|&b| b == FRAME_DELIMITER) {
                    let total = self.discarded_len.saturating_add(pos + 1);
                    src.advance(pos + 1);
                    self.discarding_oversized = false;
                    self.discarded_len = 0;
                    return Err(FrameError::FrameTooLarge {
                        len: total,
                        max: MAX_WIRE_USB_FRAME,
                    });
                }
                self.discarded_len = self.discarded_len.saturating_add(src.len());
                src.clear();
                return Ok(None);
            }

            if let Some(pos) = src.iter().position(|&b| b == FRAME_DELIMITER) {
                let frame = src.split_to(pos + 1);
                let encoded = &frame[..pos];

                if encoded.is_empty() {
                    // Empty delimiter (leading/repeated 0x00 sync byte); skip cleanly.
                    continue;
                }

                if pos + 1 > MAX_WIRE_USB_FRAME {
                    return Err(FrameError::FrameTooLarge {
                        len: pos + 1,
                        max: MAX_WIRE_USB_FRAME,
                    });
                }

                let payload = decode_usb_frame(encoded)?;
                return Ok(Some(Bytes::from(payload)));
            }

            // No delimiter yet. If buffered bytes already equal or exceed MAX_WIRE_USB_FRAME,
            // even an immediate trailing 0x00 would exceed MAX_WIRE_USB_FRAME.
            if src.len() >= MAX_WIRE_USB_FRAME {
                self.discarding_oversized = true;
                self.discarded_len = src.len();
                src.clear();
            }

            return Ok(None);
        }
    }

    fn decode_eof(&mut self, buf: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if let Some(item) = self.decode(buf)? {
            return Ok(Some(item));
        }

        if self.discarding_oversized {
            let total = self.discarded_len;
            self.discarding_oversized = false;
            self.discarded_len = 0;
            return Err(FrameError::FrameTooLarge {
                len: total,
                max: MAX_ENCODED_COBS,
            });
        }

        if !buf.is_empty() {
            buf.clear();
            return Err(FrameError::Cobs(CobsError::TruncatedFrame));
        }

        Ok(None)
    }
}

impl Encoder<&[u8]> for UsbCobsCodec {
    type Error = FrameError;

    fn encode(&mut self, item: &[u8], dst: &mut BytesMut) -> Result<(), Self::Error> {
        Self::encode_slice(item, dst)
    }
}

impl Encoder<Bytes> for UsbCobsCodec {
    type Error = FrameError;

    fn encode(&mut self, item: Bytes, dst: &mut BytesMut) -> Result<(), Self::Error> {
        Self::encode_slice(&item, dst)
    }
}

impl Encoder<Vec<u8>> for UsbCobsCodec {
    type Error = FrameError;

    fn encode(&mut self, item: Vec<u8>, dst: &mut BytesMut) -> Result<(), Self::Error> {
        Self::encode_slice(&item, dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_small_and_max_payloads() {
        for payload in [
            vec![0xA0],
            vec![0x00],
            vec![0x00, 0x00, 0x00, 0xFF, 0x00],
            vec![0x42; 254],
            vec![0x42; 255],
            vec![0xAB; MAX_CBOR_PAYLOAD],
            vec![0x00; MAX_CBOR_PAYLOAD],
        ] {
            let wire = encode_usb_frame(&payload).expect("encode must succeed");
            assert_eq!(wire.last(), Some(&0x00));
            assert!(wire.len() <= MAX_WIRE_USB_FRAME);
            assert!(!wire[..wire.len() - 1].contains(&0x00));

            let decoded = decode_usb_frame(&wire[..wire.len() - 1]).expect("decode must succeed");
            assert_eq!(decoded, payload);
        }
    }

    #[test]
    fn rejects_empty_and_oversized_payloads() {
        assert!(matches!(
            encode_usb_frame(&[]),
            Err(FrameError::EmptyPayload)
        ));

        let too_big = vec![0x01u8; MAX_CBOR_PAYLOAD + 1];
        assert!(matches!(
            encode_usb_frame(&too_big),
            Err(FrameError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn rejects_corrupt_crc_and_short_frame() {
        let mut wire = encode_usb_frame(&[0xA1, 0x00, 0x01]).expect("encode");
        let len = wire.len();
        // Flip a non-zero byte inside the COBS frame (avoid creating 0x00)
        let idx = len - 2;
        wire[idx] = if wire[idx] == 0xFF {
            0xFE
        } else {
            wire[idx] ^ 0x01
        };
        if wire[idx] == 0 {
            wire[idx] = 0x02;
        }
        let err = decode_usb_frame(&wire[..len - 1]).expect_err("must fail CRC");
        assert!(matches!(err, FrameError::CrcMismatch { .. }));

        // Decoded length < 3 (e.g. 2 bytes [0x01, 0x02])
        let short_cobs = cobs::encode(&[0x01, 0x02]).expect("cobs encode");
        assert!(matches!(
            decode_usb_frame(&short_cobs),
            Err(FrameError::FrameTooShort { len: 2 })
        ));
    }

    #[test]
    fn codec_resyncs_after_boot_garbage_and_multiple_delimiters() {
        let mut codec = UsbCobsCodec::new();
        let mut buf = BytesMut::new();

        let payload1 = b"\xA1\x00\x01".as_slice();
        let payload2 = b"\xA1\x00\x02".as_slice();
        let frame1 = encode_usb_frame(payload1).expect("frame1");
        let frame2 = encode_usb_frame(payload2).expect("frame2");

        // Leading 0x00 syncs + ESP32 ROM boot text + 0x00 + valid frame1 + repeated 0x00 + frame2
        buf.extend_from_slice(b"\x00\x00ESP-ROM:esp32s3-20210327\r\nboot:0x8\r\n\x00");
        buf.extend_from_slice(&frame1);
        buf.extend_from_slice(b"\x00\x00\x00");
        buf.extend_from_slice(&frame2);

        // First decode reports error on boot banner and advances past its 0x00 delimiter
        let err = codec
            .decode(&mut buf)
            .expect_err("boot garbage should error");
        assert!(matches!(
            err,
            FrameError::Cobs(_) | FrameError::CrcMismatch { .. }
        ));

        // Stream is immediately resynchronized for frame1 and frame2
        let got1 = codec.decode(&mut buf).expect("frame1 ok").expect("some");
        assert_eq!(got1.as_ref(), payload1);

        let got2 = codec.decode(&mut buf).expect("frame2 ok").expect("some");
        assert_eq!(got2.as_ref(), payload2);

        assert_eq!(codec.decode(&mut buf).expect("empty"), None);
    }

    #[test]
    fn codec_handles_oversized_flood_with_bounded_memory_then_resyncs() {
        let mut codec = UsbCobsCodec::new();
        let mut buf = BytesMut::new();

        // Feed 10 KiB of non-zero garbage in chunks without any 0x00
        for _ in 0..10 {
            buf.extend_from_slice(&vec![0x41u8; 1024]);
            let res = codec.decode(&mut buf).expect("still waiting for delimiter");
            assert!(res.is_none());
            // Once oversized is detected, internal buffer is cleared so memory stays bounded.
            assert!(buf.len() < MAX_WIRE_USB_FRAME);
        }

        // Now send a 0x00 delimiter followed by a valid frame
        let valid_payload = b"\xA1\x00\x07".as_slice();
        let valid_frame = encode_usb_frame(valid_payload).expect("valid");
        buf.extend_from_slice(&[0x00]);
        buf.extend_from_slice(&valid_frame);

        let err = codec.decode(&mut buf).expect_err("oversized must error");
        assert!(matches!(err, FrameError::FrameTooLarge { len: 10241, .. }));

        // Next decode recovers cleanly
        let got = codec.decode(&mut buf).expect("resync ok").expect("some");
        assert_eq!(got.as_ref(), valid_payload);
    }

    #[test]
    fn codec_handles_chunked_byte_by_byte_delivery() {
        let mut codec = UsbCobsCodec::new();
        let mut out = BytesMut::new();
        let payload = b"\xA3\x00\x01\x02\x02\x03\xA1\x00\x18\x2A";
        codec.encode(payload.as_slice(), &mut out).expect("encode");

        let mut rx = BytesMut::new();
        let mut decoded = None;
        for &byte in &out {
            rx.extend_from_slice(&[byte]);
            if let Some(frame) = codec.decode(&mut rx).expect("chunk decode") {
                decoded = Some(frame);
            }
        }
        assert_eq!(decoded.expect("should decode").as_ref(), payload);
    }

    #[test]
    fn codec_decode_eof_reports_accurate_max_for_exact_delimiterless_oversized_frame() {
        let mut codec = UsbCobsCodec::new();
        let mut buf = BytesMut::from(vec![0x01u8; MAX_WIRE_USB_FRAME].as_slice());

        let err = codec
            .decode_eof(&mut buf)
            .expect_err("4120 non-zero bytes without delimiter must error at EOF");
        assert!(matches!(
            err,
            FrameError::FrameTooLarge {
                len,
                max
            } if len == MAX_WIRE_USB_FRAME && max == MAX_ENCODED_COBS && len > max
        ));
    }
}
