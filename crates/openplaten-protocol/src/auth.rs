//! Constant-time HMAC-SHA256 challenge-response authentication helpers.
//!
//! Canonical MAC input layout (shared with C++ firmware):
//! ```text
//! HMAC-SHA256(
//!     key = psk,
//!     msg = u32_le(domain.len()) || domain || nonce[32] || u32_le(peer_id.len()) || peer_id
//! )
//! ```
//! Length-prefixing `domain` and `peer_id` prevents canonicalization or extension
//! ambiguities across variable-length fields.

use std::fmt;

use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop};

type HmacSha256 = Hmac<Sha256>;

/// Minimum allowed pre-shared key length in bytes (128-bit security floor).
pub const MIN_PSK_LEN: usize = 16;

/// Domain separator for legacy 1-RTT device-to-hub authentication proofs.
pub const DOMAIN_DEVICE_AUTH: &[u8] = b"openplaten-v1-device-auth";

/// Domain separator for legacy 1-RTT hub-to-device authentication proofs.
pub const DOMAIN_HUB_AUTH: &[u8] = b"openplaten-v1-hub-auth";

/// Domain separator for 2-round Hub `AuthChallenge` transcript MAC proof.
pub const DOMAIN_HUB_TRANSCRIPT: &[u8] = b"openplaten-v1-hub-transcript";

/// Domain separator for 2-round Device `AuthResponse` transcript MAC proof.
pub const DOMAIN_DEVICE_TRANSCRIPT: &[u8] = b"openplaten-v1-device-transcript";

/// Errors returned by authentication helpers.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// Pre-shared key cannot be empty.
    #[error("pre-shared key cannot be empty")]
    EmptyPsk,

    /// Pre-shared key is shorter than `MIN_PSK_LEN` (16 bytes).
    #[error("pre-shared key length {len} is shorter than minimum {min} bytes")]
    PskTooShort { len: usize, min: usize },

    /// Domain separator cannot be empty.
    #[error("authentication domain separator cannot be empty")]
    EmptyDomain,

    /// Peer identifier cannot be empty.
    #[error("peer identifier cannot be empty")]
    EmptyPeerId,

    /// Nonce must not be all-zero.
    #[error("authentication nonce must not be all-zero")]
    ZeroNonce,

    /// Length exceeded `u32::MAX`.
    #[error("authentication input field length exceeds u32::MAX")]
    InputTooLong,

    /// HMAC key initialization failed.
    #[error("HMAC key initialization failed")]
    InvalidKeyLength,

    /// Constant-time MAC verification failed.
    #[error("authentication MAC mismatch")]
    MacMismatch,
}

/// Full handshake transcript bound by the 2-round mutual challenge-response HMAC-SHA256.
///
/// Canonical byte serialization (all integers little-endian, strings `u32_le` length-prefixed):
/// ```text
/// u32_le(domain.len) || domain ||
/// u32_le(protocol_version) ||
/// u32_le(device_id.len) || device_id ||
/// u32_le(hub_id.len) || hub_id ||
/// u64_le(boot_id) ||
/// u64_le(session_id) ||
/// u32_le(device_caps) ||
/// u32_le(negotiated_caps) ||
/// device_nonce[32] ||
/// hub_nonce[32]
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeTranscript<'a> {
    pub protocol_version: u32,
    pub device_id: &'a str,
    pub hub_id: &'a str,
    pub boot_id: u64,
    pub session_id: u64,
    pub device_caps: u32,
    pub negotiated_caps: u32,
    pub device_nonce: &'a [u8; 32],
    pub hub_nonce: &'a [u8; 32],
}

/// Secret pre-shared key container that redacts `Debug` output and zeroizes memory on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct Psk {
    bytes: Vec<u8>,
}

impl Psk {
    /// Construct a validated [`Psk`], rejecting keys shorter than [`MIN_PSK_LEN`].
    pub fn new(bytes: impl Into<Vec<u8>>) -> Result<Self, AuthError> {
        let mut bytes = bytes.into();
        if let Err(err) = validate_psk_len(&bytes) {
            bytes.zeroize();
            return Err(err);
        }
        Ok(Self { bytes })
    }

    /// Borrow the raw secret key bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Length of the pre-shared key in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Always `false` for validated keys (`len >= MIN_PSK_LEN`).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

impl AsRef<[u8]> for Psk {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl fmt::Debug for Psk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Psk([REDACTED])")
    }
}

impl PartialEq for Psk {
    fn eq(&self, other: &Self) -> bool {
        bool::from(self.bytes.as_slice().ct_eq(other.bytes.as_slice()))
    }
}

impl Eq for Psk {}

fn validate_psk_len(psk: &[u8]) -> Result<(), AuthError> {
    if psk.is_empty() {
        return Err(AuthError::EmptyPsk);
    }
    if psk.len() < MIN_PSK_LEN {
        return Err(AuthError::PskTooShort {
            len: psk.len(),
            min: MIN_PSK_LEN,
        });
    }
    Ok(())
}

/// Compute a 32-byte HMAC-SHA256 authentication proof.
///
/// Accepts either `&Psk` or raw key slices (`&[u8]`), enforcing `len >= MIN_PSK_LEN`.
pub fn compute_auth_mac(
    psk: impl AsRef<[u8]>,
    domain: &[u8],
    nonce: &[u8; 32],
    peer_id: &[u8],
) -> Result<[u8; 32], AuthError> {
    let psk_bytes = psk.as_ref();
    validate_psk_len(psk_bytes)?;
    if domain.is_empty() {
        return Err(AuthError::EmptyDomain);
    }
    if peer_id.is_empty() {
        return Err(AuthError::EmptyPeerId);
    }

    let domain_len = u32::try_from(domain.len()).map_err(|_| AuthError::InputTooLong)?;
    let peer_len = u32::try_from(peer_id.len()).map_err(|_| AuthError::InputTooLong)?;

    let mut mac = HmacSha256::new_from_slice(psk_bytes).map_err(|_| AuthError::InvalidKeyLength)?;
    mac.update(&domain_len.to_le_bytes());
    mac.update(domain);
    mac.update(nonce);
    mac.update(&peer_len.to_le_bytes());
    mac.update(peer_id);

    let result: [u8; 32] = mac.finalize().into_bytes().into();
    Ok(result)
}

/// Verify an authentication proof in constant time using `subtle::ConstantTimeEq`.
///
/// Zeroizes the stack-local computed MAC immediately after comparison.
pub fn verify_auth_mac(
    psk: impl AsRef<[u8]>,
    domain: &[u8],
    nonce: &[u8; 32],
    peer_id: &[u8],
    expected_mac: &[u8; 32],
) -> Result<(), AuthError> {
    let mut computed = compute_auth_mac(psk, domain, nonce, peer_id)?;
    let matches = bool::from(computed.ct_eq(expected_mac));
    computed.zeroize();
    if matches {
        Ok(())
    } else {
        Err(AuthError::MacMismatch)
    }
}

/// Compute a 32-byte HMAC-SHA256 transcript authentication proof for the 2-round
/// mutual challenge-response handshake (`AuthChallenge` / `AuthResponse`).
///
/// Uses the exact canonical little-endian, length-prefixed layout in `protocol/schema.cddl`.
pub fn compute_transcript_mac(
    psk: impl AsRef<[u8]>,
    domain: &[u8],
    t: &HandshakeTranscript<'_>,
) -> Result<[u8; 32], AuthError> {
    let psk_bytes = psk.as_ref();
    validate_psk_len(psk_bytes)?;
    if domain.is_empty() {
        return Err(AuthError::EmptyDomain);
    }
    if t.device_id.is_empty() || t.hub_id.is_empty() {
        return Err(AuthError::EmptyPeerId);
    }
    if *t.device_nonce == [0u8; 32] || *t.hub_nonce == [0u8; 32] {
        return Err(AuthError::ZeroNonce);
    }

    let domain_len = u32::try_from(domain.len()).map_err(|_| AuthError::InputTooLong)?;
    let device_id_bytes = t.device_id.as_bytes();
    let hub_id_bytes = t.hub_id.as_bytes();
    let device_id_len =
        u32::try_from(device_id_bytes.len()).map_err(|_| AuthError::InputTooLong)?;
    let hub_id_len = u32::try_from(hub_id_bytes.len()).map_err(|_| AuthError::InputTooLong)?;

    let mut mac = HmacSha256::new_from_slice(psk_bytes).map_err(|_| AuthError::InvalidKeyLength)?;
    mac.update(&domain_len.to_le_bytes());
    mac.update(domain);
    mac.update(&t.protocol_version.to_le_bytes());
    mac.update(&device_id_len.to_le_bytes());
    mac.update(device_id_bytes);
    mac.update(&hub_id_len.to_le_bytes());
    mac.update(hub_id_bytes);
    mac.update(&t.boot_id.to_le_bytes());
    mac.update(&t.session_id.to_le_bytes());
    mac.update(&t.device_caps.to_le_bytes());
    mac.update(&t.negotiated_caps.to_le_bytes());
    mac.update(t.device_nonce);
    mac.update(t.hub_nonce);

    let result: [u8; 32] = mac.finalize().into_bytes().into();
    Ok(result)
}

/// Verify a 2-round handshake transcript MAC in constant time using `subtle::ConstantTimeEq`.
///
/// Zeroizes the stack-local computed MAC immediately after comparison.
pub fn verify_transcript_mac(
    psk: impl AsRef<[u8]>,
    domain: &[u8],
    t: &HandshakeTranscript<'_>,
    expected_mac: &[u8; 32],
) -> Result<(), AuthError> {
    let mut computed = compute_transcript_mac(psk, domain, t)?;
    let matches = bool::from(computed.ct_eq(expected_mac));
    computed.zeroize();
    if matches {
        Ok(())
    } else {
        Err(AuthError::MacMismatch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_and_verify_round_trip_with_psk_and_slice() {
        let psk = Psk::new(b"test-device-psk-32-bytes-0123456".to_vec()).expect("valid psk");
        assert_eq!(format!("{psk:?}"), "Psk([REDACTED])");
        assert_eq!(psk.len(), 32);
        assert!(!psk.is_empty());

        let nonce = [0x42u8; 32];
        let peer_id = b"deck-lcd5-01";

        let mac = compute_auth_mac(&psk, DOMAIN_DEVICE_AUTH, &nonce, peer_id)
            .expect("mac computation should succeed");
        verify_auth_mac(&psk, DOMAIN_DEVICE_AUTH, &nonce, peer_id, &mac)
            .expect("mac verification should succeed");
        verify_auth_mac(psk.as_bytes(), DOMAIN_DEVICE_AUTH, &nonce, peer_id, &mac)
            .expect("slice verification should succeed");
    }

    #[test]
    fn rejects_wrong_domain_nonce_peer_psk_or_bitflip() {
        let psk = b"super-secret-psk-1234567890abcdef";
        let other_psk = b"wrong-secret-psk-1234567890abcdef";
        let nonce = [0x11u8; 32];
        let peer_id = b"deck-01";

        let mac = compute_auth_mac(psk, DOMAIN_DEVICE_AUTH, &nonce, peer_id).expect("mac");

        // Wrong domain (prevents reflection attacks)
        assert_eq!(
            verify_auth_mac(psk, DOMAIN_HUB_AUTH, &nonce, peer_id, &mac),
            Err(AuthError::MacMismatch)
        );

        // Wrong nonce
        let mut other_nonce = nonce;
        other_nonce[31] ^= 0x01;
        assert_eq!(
            verify_auth_mac(psk, DOMAIN_DEVICE_AUTH, &other_nonce, peer_id, &mac),
            Err(AuthError::MacMismatch)
        );

        // Wrong peer_id
        assert_eq!(
            verify_auth_mac(psk, DOMAIN_DEVICE_AUTH, &nonce, b"deck-02", &mac),
            Err(AuthError::MacMismatch)
        );

        // Wrong PSK
        assert_eq!(
            verify_auth_mac(other_psk, DOMAIN_DEVICE_AUTH, &nonce, peer_id, &mac),
            Err(AuthError::MacMismatch)
        );

        // Single bit flip in MAC
        let mut bad_mac = mac;
        bad_mac[0] ^= 0x80;
        assert_eq!(
            verify_auth_mac(psk, DOMAIN_DEVICE_AUTH, &nonce, peer_id, &bad_mac),
            Err(AuthError::MacMismatch)
        );
    }

    #[test]
    fn rejects_empty_and_short_psk_inputs() {
        let nonce = [0u8; 32];
        let valid_psk = [0xAAu8; MIN_PSK_LEN];

        assert_eq!(Psk::new(Vec::new()), Err(AuthError::EmptyPsk));
        assert_eq!(
            Psk::new(vec![0xAAu8; MIN_PSK_LEN - 1]),
            Err(AuthError::PskTooShort {
                len: MIN_PSK_LEN - 1,
                min: MIN_PSK_LEN
            })
        );
        assert!(Psk::new(valid_psk.to_vec()).is_ok());

        assert_eq!(
            compute_auth_mac([], DOMAIN_DEVICE_AUTH, &nonce, b"deck"),
            Err(AuthError::EmptyPsk)
        );
        assert_eq!(
            compute_auth_mac([0x01u8; 15], DOMAIN_DEVICE_AUTH, &nonce, b"deck"),
            Err(AuthError::PskTooShort {
                len: 15,
                min: MIN_PSK_LEN
            })
        );
        assert_eq!(
            compute_auth_mac(valid_psk, &[], &nonce, b"deck"),
            Err(AuthError::EmptyDomain)
        );
        assert_eq!(
            compute_auth_mac(valid_psk, DOMAIN_DEVICE_AUTH, &nonce, &[]),
            Err(AuthError::EmptyPeerId)
        );
    }

    #[test]
    fn length_prefix_prevents_boundary_collision() {
        let psk = b"boundary-test-psk-0123456789abcd";
        let nonce = [0xAAu8; 32];
        let m1 = compute_auth_mac(psk, b"ab", &nonce, b"c").expect("m1");
        let m2 = compute_auth_mac(psk, b"a", &nonce, b"bc").expect("m2");
        assert_ne!(m1, m2);
    }

    #[test]
    fn transcript_mac_binds_every_field_and_prevents_reflection() {
        let psk = Psk::new(b"openplaten-golden-test-psk-01234".to_vec()).expect("valid psk");
        let dev_nonce = [0x11u8; 32];
        let hub_nonce = [0x22u8; 32];

        let base = HandshakeTranscript {
            protocol_version: 1,
            device_id: "openplaten-lcd5-001",
            hub_id: "openplaten-hub-main",
            boot_id: 0x0102_0304,
            session_id: 42,
            device_caps: 0x07,
            negotiated_caps: 0x07,
            device_nonce: &dev_nonce,
            hub_nonce: &hub_nonce,
        };

        let hub_mac = compute_transcript_mac(&psk, DOMAIN_HUB_TRANSCRIPT, &base).expect("hub mac");
        let dev_mac =
            compute_transcript_mac(&psk, DOMAIN_DEVICE_TRANSCRIPT, &base).expect("device mac");
        assert_ne!(hub_mac, dev_mac);

        verify_transcript_mac(&psk, DOMAIN_HUB_TRANSCRIPT, &base, &hub_mac).expect("hub ok");
        verify_transcript_mac(&psk, DOMAIN_DEVICE_TRANSCRIPT, &base, &dev_mac).expect("dev ok");

        // Cross-domain reflection rejected
        assert_eq!(
            verify_transcript_mac(&psk, DOMAIN_DEVICE_TRANSCRIPT, &base, &hub_mac),
            Err(AuthError::MacMismatch)
        );

        // Tampering with session_id, boot_id, caps, or nonces invalidates MAC
        let mut tampered = base;
        tampered.session_id = 43;
        assert_eq!(
            verify_transcript_mac(&psk, DOMAIN_HUB_TRANSCRIPT, &tampered, &hub_mac),
            Err(AuthError::MacMismatch)
        );

        let mut tampered_caps = base;
        tampered_caps.negotiated_caps = 0x03;
        assert_eq!(
            verify_transcript_mac(&psk, DOMAIN_HUB_TRANSCRIPT, &tampered_caps, &hub_mac),
            Err(AuthError::MacMismatch)
        );

        // Zero nonce rejected
        let zero = [0u8; 32];
        let zero_dev = HandshakeTranscript {
            device_nonce: &zero,
            ..base
        };
        assert_eq!(
            compute_transcript_mac(&psk, DOMAIN_HUB_TRANSCRIPT, &zero_dev),
            Err(AuthError::ZeroNonce)
        );
        let zero_hub = HandshakeTranscript {
            hub_nonce: &zero,
            ..base
        };
        assert_eq!(
            compute_transcript_mac(&psk, DOMAIN_HUB_TRANSCRIPT, &zero_hub),
            Err(AuthError::ZeroNonce)
        );
    }
}
