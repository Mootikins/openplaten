//! End-to-end verification of `protocol/vectors/golden.json` interoperability vectors.

use std::collections::HashMap;
use std::path::PathBuf;

use bytes::BytesMut;
use openplaten_protocol::cobs::CobsError;
use openplaten_protocol::crc16::{crc16, crc16_to_le_bytes};
use openplaten_protocol::framing::{FrameError, UsbCobsCodec, decode_usb_frame, encode_usb_frame};
use openplaten_protocol::types::{
    ProtocolError, decode_envelope, encode_envelope, validate_cbor_strict,
};
use openplaten_protocol::vectors::{
    canonical_envelopes, generate_golden_suite, parse_golden_suite_json,
};
use openplaten_protocol::{
    HandshakeTranscript, compute_auth_mac, compute_transcript_mac, verify_auth_mac,
    verify_transcript_mac,
};
use tokio_util::codec::{Decoder, Encoder};

fn load_golden_json() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("protocol")
        .join("vectors")
        .join("golden.json");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

#[test]
fn golden_json_matches_deterministic_generator() {
    let raw = load_golden_json();
    let parsed = parse_golden_suite_json(&raw).expect("golden.json must parse");
    let generated = generate_golden_suite().expect("generator must succeed");
    assert_eq!(
        parsed, generated,
        "protocol/vectors/golden.json is out of sync with generate_golden_suite()"
    );
}

#[test]
fn golden_crc16_and_auth_vector() {
    let suite = parse_golden_suite_json(&load_golden_json()).expect("parse golden.json");

    assert_eq!(suite.crc16_check_123456789_hex, "29b1");
    assert_eq!(
        format!("{:04x}", crc16(b"123456789")),
        suite.crc16_check_123456789_hex
    );

    let av = &suite.auth_vector;
    let nonce_bytes = hex::decode(&av.nonce_hex).expect("valid nonce hex");
    let nonce: [u8; 32] = nonce_bytes.try_into().expect("32-byte nonce");
    let expected_mac_bytes = hex::decode(&av.expected_mac_hex).expect("valid mac hex");
    let expected_mac: [u8; 32] = expected_mac_bytes.try_into().expect("32-byte mac");

    let computed = compute_auth_mac(
        av.psk_ascii.as_bytes(),
        av.domain_ascii.as_bytes(),
        &nonce,
        av.peer_id_ascii.as_bytes(),
    )
    .expect("compute_auth_mac");
    assert_eq!(computed, expected_mac);
    verify_auth_mac(
        av.psk_ascii.as_bytes(),
        av.domain_ascii.as_bytes(),
        &nonce,
        av.peer_id_ascii.as_bytes(),
        &expected_mac,
    )
    .expect("verify_auth_mac");

    let tv = &suite.transcript_auth_vector;
    let dev_nonce: [u8; 32] = hex::decode(&tv.device_nonce_hex)
        .expect("dev nonce hex")
        .try_into()
        .expect("32-byte dev nonce");
    let hub_nonce: [u8; 32] = hex::decode(&tv.hub_nonce_hex)
        .expect("hub nonce hex")
        .try_into()
        .expect("32-byte hub nonce");
    let expected_hub_mac: [u8; 32] = hex::decode(&tv.expected_hub_mac_hex)
        .expect("hub mac hex")
        .try_into()
        .expect("32-byte hub mac");
    let expected_dev_mac: [u8; 32] = hex::decode(&tv.expected_device_mac_hex)
        .expect("dev mac hex")
        .try_into()
        .expect("32-byte dev mac");

    let transcript = HandshakeTranscript {
        protocol_version: tv.protocol_version,
        device_id: &tv.device_id_ascii,
        hub_id: &tv.hub_id_ascii,
        boot_id: tv.boot_id,
        session_id: tv.session_id,
        device_caps: tv.device_caps,
        negotiated_caps: tv.negotiated_caps,
        device_nonce: &dev_nonce,
        hub_nonce: &hub_nonce,
    };

    assert_eq!(
        compute_transcript_mac(
            tv.psk_ascii.as_bytes(),
            tv.hub_domain_ascii.as_bytes(),
            &transcript,
        )
        .expect("compute hub transcript mac"),
        expected_hub_mac
    );
    verify_transcript_mac(
        tv.psk_ascii.as_bytes(),
        tv.hub_domain_ascii.as_bytes(),
        &transcript,
        &expected_hub_mac,
    )
    .expect("verify hub transcript mac");

    assert_eq!(
        compute_transcript_mac(
            tv.psk_ascii.as_bytes(),
            tv.device_domain_ascii.as_bytes(),
            &transcript,
        )
        .expect("compute device transcript mac"),
        expected_dev_mac
    );
    verify_transcript_mac(
        tv.psk_ascii.as_bytes(),
        tv.device_domain_ascii.as_bytes(),
        &transcript,
        &expected_dev_mac,
    )
    .expect("verify device transcript mac");
}

#[test]
fn golden_valid_vectors_round_trip_and_stream_decode() {
    let suite = parse_golden_suite_json(&load_golden_json()).expect("parse golden.json");
    assert!(suite.valid.len() >= 9, "expected at least 9 valid vectors");

    // Verify scene_chunk_260b actually exercises the COBS 0xFF 254-byte block boundary
    let chunk_vec = suite
        .valid
        .iter()
        .find(|v| v.name == "scene_chunk_260b")
        .expect("scene_chunk_260b vector must be present");
    let chunk_wire = hex::decode(&chunk_vec.usb_wire_hex).expect("chunk wire hex");
    assert!(
        chunk_wire.contains(&0xFF),
        "scene_chunk_260b wire frame must contain a 0xFF COBS block code"
    );

    let canonical_map: HashMap<&str, _> = canonical_envelopes()
        .into_iter()
        .map(|(name, _, env)| (name, env))
        .collect();

    for v in &suite.valid {
        // Ensure hex is strictly lowercase
        assert_eq!(v.cbor_hex, v.cbor_hex.to_ascii_lowercase());
        assert_eq!(v.crc16_le_hex, v.crc16_le_hex.to_ascii_lowercase());
        assert_eq!(v.usb_wire_hex, v.usb_wire_hex.to_ascii_lowercase());

        let cbor = hex::decode(&v.cbor_hex).expect("cbor hex");
        let wire = hex::decode(&v.usb_wire_hex).expect("wire hex");
        assert_eq!(
            wire.last(),
            Some(&0x00),
            "vector {} missing trailing 0x00",
            v.name
        );

        // Verify CRC-16 LE
        let crc_le = crc16_to_le_bytes(crc16(&cbor));
        assert_eq!(
            hex::encode(crc_le),
            v.crc16_le_hex,
            "vector {} crc16",
            v.name
        );

        // Direct USB frame decode
        let decoded_cbor =
            decode_usb_frame(&wire[..wire.len() - 1]).expect("decode_usb_frame must succeed");
        assert_eq!(decoded_cbor, cbor, "vector {} usb decode mismatch", v.name);

        // Stream codec decode (byte-by-byte to stress framing boundaries)
        let mut codec = UsbCobsCodec::new();
        let mut rx = BytesMut::new();
        let mut stream_item = None;
        for &b in &wire {
            rx.extend_from_slice(&[b]);
            if let Some(frame) = codec.decode(&mut rx).expect("stream decode") {
                assert!(stream_item.is_none(), "unexpected duplicate frame");
                stream_item = Some(frame);
            }
        }
        assert_eq!(
            stream_item.expect("stream produced frame").as_ref(),
            cbor.as_slice(),
            "vector {} stream decode mismatch",
            v.name
        );

        // Strict CBOR validation + Envelope decode
        validate_cbor_strict(&cbor).expect("strict CBOR validation");
        let env = decode_envelope(&cbor).expect("envelope decode");
        assert_eq!(env.seq, v.seq, "vector {} seq", v.name);
        assert_eq!(env.ack, v.ack, "vector {} ack", v.name);
        assert_eq!(
            env.msg_type().as_u32(),
            v.msg_type,
            "vector {} msg_type",
            v.name
        );

        if let Some(expected_env) = canonical_map.get(v.name.as_str()) {
            assert_eq!(
                &env, expected_env,
                "vector {} canonical struct mismatch",
                v.name
            );
        }

        // Re-encode CBOR and USB wire frame and verify byte-for-byte identity
        let re_cbor = encode_envelope(&env).expect("re-encode envelope");
        assert_eq!(
            hex::encode(&re_cbor),
            v.cbor_hex,
            "vector {} cbor re-encode",
            v.name
        );

        let re_wire = encode_usb_frame(&re_cbor).expect("re-encode usb frame");
        assert_eq!(
            hex::encode(&re_wire),
            v.usb_wire_hex,
            "vector {} wire re-encode",
            v.name
        );

        // Also check Encoder trait on UsbCobsCodec
        let mut tx = BytesMut::new();
        codec
            .encode(re_cbor.as_slice(), &mut tx)
            .expect("codec encode");
        assert_eq!(
            tx.as_ref(),
            wire.as_slice(),
            "vector {} codec encode",
            v.name
        );
    }
}

fn assert_usb_frame_negative(name: &str, expected_error: &str, input: &[u8]) {
    assert_eq!(input.last(), Some(&0x00));
    let err = decode_usb_frame(&input[..input.len() - 1]).expect_err("usb_frame must fail");
    let mut codec = UsbCobsCodec::new();
    let mut buf = BytesMut::from(input);

    match expected_error {
        "crc_mismatch" => {
            assert!(
                matches!(err, FrameError::CrcMismatch { .. }),
                "vector {name} unexpected err: {err:?}"
            );
            assert!(matches!(
                codec.decode(&mut buf),
                Err(FrameError::CrcMismatch { .. })
            ));
            assert!(buf.is_empty(), "stream must advance past bad_crc delimiter");
        }
        "truncated_cobs" => {
            assert!(
                matches!(err, FrameError::Cobs(CobsError::TruncatedFrame)),
                "vector {name} unexpected err: {err:?}"
            );
        }
        "frame_too_large" => {
            assert!(
                matches!(err, FrameError::FrameTooLarge { .. }),
                "vector {name} unexpected err: {err:?}"
            );
            assert!(matches!(
                codec.decode(&mut buf),
                Err(FrameError::FrameTooLarge { .. })
            ));
            assert!(
                buf.is_empty(),
                "stream must advance past oversized delimiter"
            );
        }
        other => panic!("unhandled usb_frame error: {other}"),
    }
}

#[test]
fn golden_negative_vectors_fail_or_resync_as_specified() {
    let suite = parse_golden_suite_json(&load_golden_json()).expect("parse golden.json");
    assert!(
        suite.negative.len() >= 9,
        "expected at least 9 negative vectors"
    );

    for neg in &suite.negative {
        let input = hex::decode(&neg.input_hex).expect("negative input hex");

        match (neg.layer.as_str(), neg.expected_error.as_str()) {
            ("usb_frame", expected) => assert_usb_frame_negative(&neg.name, expected, &input),
            ("usb_stream", "resync_then_valid") => {
                let expected_cbor = hex::decode(
                    neg.expected_cbor_hex
                        .as_deref()
                        .expect("expected_cbor_hex required"),
                )
                .expect("expected cbor hex");

                let mut codec = UsbCobsCodec::new();
                let mut buf = BytesMut::from(input.as_slice());
                assert!(
                    codec.decode(&mut buf).is_err(),
                    "boot garbage before delimiter should produce typed FrameError"
                );
                let second = codec
                    .decode(&mut buf)
                    .expect("stream must resync cleanly")
                    .expect("expected valid ping frame");
                assert_eq!(second.as_ref(), expected_cbor.as_slice());
                let env = decode_envelope(&second).expect("decoded resynced ping envelope");
                assert_eq!(env.seq, 1);
            }
            ("cbor", "duplicate_map_key") => {
                assert!(matches!(
                    validate_cbor_strict(&input),
                    Err(ProtocolError::DuplicateMapKey)
                ));
                assert!(matches!(
                    decode_envelope(&input),
                    Err(ProtocolError::DuplicateMapKey)
                ));
            }
            ("cbor", "nesting_too_deep") => {
                assert!(matches!(
                    validate_cbor_strict(&input),
                    Err(ProtocolError::NestingTooDeep { max: 8 })
                ));
                assert!(matches!(
                    decode_envelope(&input),
                    Err(ProtocolError::NestingTooDeep { max: 8 })
                ));
            }
            ("cbor", "indefinite_length") => {
                assert!(matches!(
                    validate_cbor_strict(&input),
                    Err(ProtocolError::IndefiniteLengthNotAllowed)
                ));
                assert!(matches!(
                    decode_envelope(&input),
                    Err(ProtocolError::IndefiniteLengthNotAllowed)
                ));
            }
            ("cbor", "trailing_bytes") => {
                assert!(matches!(
                    validate_cbor_strict(&input),
                    Err(ProtocolError::TrailingBytes { count: 1 })
                ));
                assert!(matches!(
                    decode_envelope(&input),
                    Err(ProtocolError::TrailingBytes { count: 1 })
                ));
            }
            (layer, expected) => {
                panic!("unhandled negative vector case: ({layer}, {expected})");
            }
        }
    }
}
