//! Pure, panic-free Consistent Overhead Byte Stuffing (COBS) codec.
//!
//! Enforces the strict wire bounds defined in `protocol/schema.cddl`:
//! - `MAX_UNENCODED_USB = 4098` bytes (4096B CBOR payload + 2B CRC-16)
//! - `MAX_WIRE_USB_FRAME = 4120` bytes (including trailing `0x00` delimiter)

use thiserror::Error;

use crate::{MAX_UNENCODED_USB, MAX_WIRE_USB_FRAME};

/// Maximum length of a COBS-encoded frame excluding the trailing `0x00` delimiter.
pub const MAX_ENCODED_COBS: usize = MAX_WIRE_USB_FRAME - 1;

/// Errors returned during COBS encoding or decoding.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CobsError {
    /// Input exceeds `MAX_UNENCODED_USB` bytes.
    #[error("COBS input length {len} exceeds maximum {max} bytes")]
    InputTooLarge { len: usize, max: usize },

    /// Encoded frame exceeds `MAX_ENCODED_COBS` bytes.
    #[error("COBS encoded length {len} exceeds maximum {max} bytes")]
    EncodedTooLarge { len: usize, max: usize },

    /// Decoded output would exceed `MAX_UNENCODED_USB` bytes.
    #[error("COBS decoded length exceeds maximum {max} bytes")]
    DecodedTooLarge { max: usize },

    /// Encoded COBS slice was empty.
    #[error("COBS encoded frame is empty")]
    EmptyInput,

    /// Unexpected `0x00` byte encountered inside a COBS-encoded frame.
    #[error("unexpected zero byte in COBS frame at offset {offset}")]
    UnexpectedZero { offset: usize },

    /// A COBS code byte claims more bytes than remain in the frame.
    #[error("truncated COBS frame")]
    TruncatedFrame,
}

/// Encode `input` with COBS (without appending the trailing `0x00` frame delimiter).
///
/// The returned buffer is guaranteed to contain no `0x00` bytes and to be at most
/// `MAX_ENCODED_COBS` bytes long.
pub fn encode(input: &[u8]) -> Result<Vec<u8>, CobsError> {
    if input.len() > MAX_UNENCODED_USB {
        return Err(CobsError::InputTooLarge {
            len: input.len(),
            max: MAX_UNENCODED_USB,
        });
    }

    if input.is_empty() {
        return Ok(vec![0x01]);
    }

    let capacity = input.len() + input.len() / 254 + 2;
    let mut out = Vec::with_capacity(capacity);
    let mut idx = 0usize;

    while idx < input.len() {
        if input[idx] == 0 {
            out.push(0x01);
            idx += 1;
            if idx == input.len() {
                // Final byte was 0x00: emit terminating 0x01 so decoder restores it.
                out.push(0x01);
            }
        } else {
            let start = idx;
            while idx < input.len() && input[idx] != 0 && (idx - start) < 254 {
                idx += 1;
            }
            let chunk_len = idx - start;
            out.push((chunk_len + 1) as u8);
            out.extend_from_slice(&input[start..idx]);

            if chunk_len < 254 && idx < input.len() {
                // Stopped because input[idx] == 0x00; consume it as the block's implicit zero.
                idx += 1;
                if idx == input.len() {
                    // Input ended on that 0x00: emit terminating 0x01 block.
                    out.push(0x01);
                }
            }
        }
    }

    if out.len() > MAX_ENCODED_COBS {
        return Err(CobsError::EncodedTooLarge {
            len: out.len(),
            max: MAX_ENCODED_COBS,
        });
    }

    Ok(out)
}

/// Decode a COBS-encoded slice (excluding the trailing `0x00` delimiter).
///
/// Enforces strict input (`<= MAX_ENCODED_COBS`) and output (`<= MAX_UNENCODED_USB`)
/// length bounds without panicking.
pub fn decode(encoded: &[u8]) -> Result<Vec<u8>, CobsError> {
    if encoded.is_empty() {
        return Err(CobsError::EmptyInput);
    }
    if encoded.len() > MAX_ENCODED_COBS {
        return Err(CobsError::EncodedTooLarge {
            len: encoded.len(),
            max: MAX_ENCODED_COBS,
        });
    }

    let mut out = Vec::with_capacity(encoded.len());
    let mut idx = 0usize;

    while idx < encoded.len() {
        let code = encoded[idx];
        if code == 0 {
            return Err(CobsError::UnexpectedZero { offset: idx });
        }
        idx += 1;

        let data_len = usize::from(code - 1);
        let Some(end) = idx.checked_add(data_len) else {
            return Err(CobsError::TruncatedFrame);
        };
        if end > encoded.len() {
            return Err(CobsError::TruncatedFrame);
        }

        let chunk = &encoded[idx..end];
        if let Some(rel_zero) = chunk.iter().position(|&b| b == 0) {
            return Err(CobsError::UnexpectedZero {
                offset: idx + rel_zero,
            });
        }

        if out.len() + data_len > MAX_UNENCODED_USB {
            return Err(CobsError::DecodedTooLarge {
                max: MAX_UNENCODED_USB,
            });
        }

        out.extend_from_slice(chunk);
        idx = end;

        if code < 0xFF && idx < encoded.len() {
            if out.len() + 1 > MAX_UNENCODED_USB {
                return Err(CobsError::DecodedTooLarge {
                    max: MAX_UNENCODED_USB,
                });
            }
            out.push(0x00);
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_cobs_vectors() {
        let cases: &[(&[u8], &[u8])] = &[
            (&[], &[0x01]),
            (&[0x00], &[0x01, 0x01]),
            (&[0x00, 0x00], &[0x01, 0x01, 0x01]),
            (&[0x00, 0x11, 0x00], &[0x01, 0x02, 0x11, 0x01]),
            (&[0x11, 0x22, 0x00, 0x33], &[0x03, 0x11, 0x22, 0x02, 0x33]),
            (&[0x11, 0x22, 0x33, 0x44], &[0x05, 0x11, 0x22, 0x33, 0x44]),
            (&[0x11, 0x00, 0x00, 0x00], &[0x02, 0x11, 0x01, 0x01, 0x01]),
        ];

        for &(plain, expected_encoded) in cases {
            let enc = encode(plain).expect("encode should succeed");
            assert_eq!(enc.as_slice(), expected_encoded);
            assert!(!enc.contains(&0x00));
            let dec = decode(&enc).expect("decode should succeed");
            assert_eq!(dec.as_slice(), plain);
        }
    }

    #[test]
    fn boundary_254_255_508_bytes() {
        // Exactly 254 non-zero bytes: 01..=FE -> FF 01..=FE
        let b254: Vec<u8> = (1u8..=254).collect();
        let enc254 = encode(&b254).expect("254 bytes");
        assert_eq!(enc254.len(), 255);
        assert_eq!(enc254[0], 0xFF);
        assert_eq!(&enc254[1..], b254.as_slice());
        assert_eq!(decode(&enc254).expect("decode 254"), b254);

        // Interop: trailing 0x01 after 0xFF block decodes to same 254 bytes
        let mut with_trailing_one = enc254.clone();
        with_trailing_one.push(0x01);
        assert_eq!(
            decode(&with_trailing_one).expect("decode trailing 01"),
            b254
        );

        // 255 non-zero bytes: 01..=FE FF -> FF 01..=FE 02 FF
        let b255: Vec<u8> = (1u8..=255).collect();
        let enc255 = encode(&b255).expect("255 bytes");
        assert_eq!(enc255.len(), 257);
        assert_eq!(enc255[0], 0xFF);
        assert_eq!(enc255[255], 0x02);
        assert_eq!(enc255[256], 0xFF);
        assert_eq!(decode(&enc255).expect("decode 255"), b255);

        // 254 non-zero bytes followed by 0x00
        let mut b254_zero: Vec<u8> = (2u8..=255).collect();
        b254_zero.push(0x00);
        let enc = encode(&b254_zero).expect("254+zero");
        assert_eq!(enc.len(), 257);
        assert_eq!(enc[255], 0x01);
        assert_eq!(enc[256], 0x01);
        assert_eq!(decode(&enc).expect("decode 254+zero"), b254_zero);

        // 508 non-zero bytes (2 * 254)
        let b508 = vec![0xAAu8; 508];
        let enc508 = encode(&b508).expect("508 bytes");
        assert_eq!(enc508.len(), 510);
        assert_eq!(decode(&enc508).expect("decode 508"), b508);
    }

    #[test]
    fn max_unencoded_and_overflow_bounds() {
        // Max allowed all-nonzero (4098 bytes)
        let max_nonzero = vec![0x5Au8; MAX_UNENCODED_USB];
        let enc = encode(&max_nonzero).expect("max nonzero should encode");
        assert!(enc.len() <= MAX_ENCODED_COBS);
        assert!(!enc.contains(&0));
        assert_eq!(decode(&enc).expect("max nonzero decode"), max_nonzero);

        // Max allowed all-zero (4098 zeros -> 4099 bytes encoded, well within 4119)
        let max_zero = vec![0x00u8; MAX_UNENCODED_USB];
        let enc_z = encode(&max_zero).expect("max zero should encode");
        assert_eq!(enc_z.len(), MAX_UNENCODED_USB + 1);
        assert!(enc_z.len() <= MAX_ENCODED_COBS);
        assert_eq!(decode(&enc_z).expect("max zero decode"), max_zero);

        // One byte over max unencoded -> error
        let too_large = vec![0x01u8; MAX_UNENCODED_USB + 1];
        assert_eq!(
            encode(&too_large),
            Err(CobsError::InputTooLarge {
                len: MAX_UNENCODED_USB + 1,
                max: MAX_UNENCODED_USB
            })
        );

        // Encoded buffer over MAX_ENCODED_COBS -> error
        let oversized_enc = vec![0x01u8; MAX_ENCODED_COBS + 1];
        assert_eq!(
            decode(&oversized_enc),
            Err(CobsError::EncodedTooLarge {
                len: MAX_ENCODED_COBS + 1,
                max: MAX_ENCODED_COBS
            })
        );

        // Decoded length > MAX_UNENCODED_USB (e.g. 4100 bytes of 0x01 decodes to 4099 zeros)
        let too_many_zeros = vec![0x01u8; MAX_UNENCODED_USB + 2];
        assert_eq!(
            decode(&too_many_zeros),
            Err(CobsError::DecodedTooLarge {
                max: MAX_UNENCODED_USB
            })
        );
    }

    #[test]
    fn rejects_malformed_cobs() {
        assert_eq!(decode(&[]), Err(CobsError::EmptyInput));
        assert_eq!(
            decode(&[0x00]),
            Err(CobsError::UnexpectedZero { offset: 0 })
        );
        assert_eq!(
            decode(&[0x03, 0x11, 0x00]),
            Err(CobsError::UnexpectedZero { offset: 2 })
        );
        assert_eq!(decode(&[0x05, 0x11, 0x22]), Err(CobsError::TruncatedFrame));
        assert_eq!(decode(&[0xFF, 0x01]), Err(CobsError::TruncatedFrame));
    }
}
