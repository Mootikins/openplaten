//! Utility example to emit `protocol/vectors/golden.json` deterministically.

use std::path::PathBuf;

use openplaten_protocol::vectors::{generate_golden_suite, to_golden_suite_json};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let suite = generate_golden_suite()?;
    let json = to_golden_suite_json(&suite)?;

    let out_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("protocol")
        .join("vectors")
        .join("golden.json");

    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out_path, format!("{json}\n"))?;

    println!("Wrote {}", out_path.display());
    for v in &suite.valid {
        println!(
            "  {} (t={}): cbor={} ({}B) usb_wire={} ({}B)",
            v.name,
            v.msg_type,
            v.cbor_hex,
            v.cbor_hex.len() / 2,
            v.usb_wire_hex,
            v.usb_wire_hex.len() / 2
        );
    }
    Ok(())
}
