//! Cross-language hash vectors (milestone M0).
//!
//! Every client that mints or checks a track identity (the Android app in
//! particular) must reproduce `bvault-hash` exactly. This test pins the values
//! in `fixtures/hash_vectors.json`; the Android test suite regenerates the same
//! inputs and checks them against a copy of that file.
//!
//! Inputs are produced by a tiny LCG so any language can rebuild them without
//! shipping megabytes of fixtures:
//!
//! ```text
//! state = 0x9e3779b97f4a7c15
//! per byte: state = state * 6364136223846793005 + 1442695040888963407 (mod 2^64)
//!           byte  = state >> 56
//! ```
//!
//! Two values per input:
//! - `sample_hash`: the track identity (`hash_bytes` — first 1 MiB + LE u64 length).
//! - `full_hash`:   xxh3-64 of the whole input, used for small rendered export files.
//!
//! Regenerate (only if the formula deliberately changes):
//! `BVAULT_REGEN_VECTORS=1 cargo test -p bvault-hash --test vectors`

use std::path::PathBuf;

use bvault_hash::{hash_bytes, hash_hex, SAMPLE_BYTES};
use xxhash_rust::xxh3::xxh3_64;

const SIZES: &[usize] = &[
    0,
    1,
    1023,
    SAMPLE_BYTES - 1,
    SAMPLE_BYTES,
    SAMPLE_BYTES + 1,
    3 * SAMPLE_BYTES + 17,
];

fn lcg_bytes(len: usize) -> Vec<u8> {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..len)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 56) as u8
        })
        .collect()
}

/// Render the fixture by hand: stable formatting, no serde dependency.
fn render() -> String {
    let mut out = String::from("{\n  \"generator\": \"lcg-v1\",\n  \"vectors\": [\n");
    for (i, &size) in SIZES.iter().enumerate() {
        let data = lcg_bytes(size);
        out.push_str(&format!(
            "    {{\"size\": {size}, \"sample_hash\": \"{}\", \"full_hash\": \"{}\"}}{}\n",
            hash_hex(hash_bytes(&data)),
            hash_hex(xxh3_64(&data)),
            if i + 1 < SIZES.len() { "," } else { "" }
        ));
    }
    out.push_str("  ]\n}\n");
    out
}

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/hash_vectors.json")
}

#[test]
fn hash_vectors_match_fixture() {
    let rendered = render();
    let path = fixture_path();

    if std::env::var_os("BVAULT_REGEN_VECTORS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &rendered).unwrap();
        return;
    }

    let on_disk = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing {}: {e}; regenerate with BVAULT_REGEN_VECTORS=1", path.display()))
        .replace("\r\n", "\n");
    assert_eq!(
        on_disk, rendered,
        "hash vectors changed — the track identity formula must never drift"
    );
}
