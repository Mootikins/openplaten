//! CRC-16/IBM-3740 (CCITT-FALSE) implementation for USB frame integrity.
//!
//! Parameters:
//! - Polynomial: `0x1021`
//! - Initial value: `0xFFFF`
//! - Reflect input: `false`
//! - Reflect output: `false`
//! - XOR output: `0x0000`
//! - Check value (`b"123456789"`): `0x29B1`
//! - Wire encoding: 2-byte little-endian

const CRC16_POLY: u16 = 0x1021;
const CRC16_INIT: u16 = 0xFFFF;

/// Precomputed 256-entry lookup table for CRC-16/IBM-3740.
const CRC16_TABLE: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ CRC16_POLY;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Compute CRC-16/IBM-3740 over `data`.
#[must_use]
pub fn crc16(data: &[u8]) -> u16 {
    crc16_update(CRC16_INIT, data)
}

/// Update an in-progress CRC-16/IBM-3740 accumulator with `data`.
#[must_use]
pub fn crc16_update(mut crc: u16, data: &[u8]) -> u16 {
    for &byte in data {
        let idx = usize::from(((crc >> 8) as u8) ^ byte);
        crc = (crc << 8) ^ CRC16_TABLE[idx];
    }
    crc
}

/// Encode a CRC-16 value into wire format (2-byte little-endian).
#[must_use]
pub const fn crc16_to_le_bytes(crc: u16) -> [u8; 2] {
    crc.to_le_bytes()
}

/// Decode a CRC-16 value from wire format (2-byte little-endian).
#[must_use]
pub const fn crc16_from_le_bytes(bytes: [u8; 2]) -> u16 {
    u16::from_le_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crc16_bitwise(data: &[u8]) -> u16 {
        let mut crc = CRC16_INIT;
        for &byte in data {
            crc ^= u16::from(byte) << 8;
            for _ in 0..8 {
                if (crc & 0x8000) != 0 {
                    crc = (crc << 1) ^ CRC16_POLY;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    #[test]
    fn standard_check_value() {
        assert_eq!(crc16(b"123456789"), 0x29B1);
        assert_eq!(crc16_to_le_bytes(0x29B1), [0xB1, 0x29]);
        assert_eq!(crc16_from_le_bytes([0xB1, 0x29]), 0x29B1);
    }

    #[test]
    fn empty_input() {
        assert_eq!(crc16(b""), 0xFFFF);
    }

    #[test]
    fn table_matches_bitwise_across_inputs() {
        let samples: &[&[u8]] = &[
            b"",
            b"\x00",
            b"\xff",
            b"123456789",
            b"openplaten-protocol-v1",
            &[
                0xA3, 0x00, 0x01, 0x02, 0x02, 0x03, 0xA1, 0x00, 0x1A, 0x00, 0x01, 0xE2, 0x40,
            ],
        ];
        for sample in samples {
            assert_eq!(crc16(sample), crc16_bitwise(sample));
        }

        let all_bytes: Vec<u8> = (0u8..=255).collect();
        assert_eq!(crc16(&all_bytes), crc16_bitwise(&all_bytes));
    }

    #[test]
    fn incremental_matches_one_shot() {
        let first = crc16(b"1234");
        let combined = crc16_update(first, b"56789");
        assert_eq!(combined, 0x29B1);
    }
}
