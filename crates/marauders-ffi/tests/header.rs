//! Checks that the committed header matches what cbindgen generates now .
//!
//! To regenerate after an ABI change:
//! `MARAUDERS_WRITE_HEADER=1 cargo test -p marauders-ffi --test header`.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "tests report failures by panic"
)]

use std::fs;
use std::path::PathBuf;

fn generated() -> String {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config = cbindgen::Config::from_file(dir.join("cbindgen.toml")).expect("cbindgen.toml");
    let bindings = cbindgen::Builder::new()
        .with_crate(&dir)
        .with_config(config)
        .generate()
        .expect("cbindgen generates the header");
    let mut out = Vec::new();
    bindings.write(&mut out);
    String::from_utf8(out).expect("header is UTF-8")
}

#[test]
fn header_is_up_to_date() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let path = dir.join("include/marauders.h");
    let fresh = generated();
    if std::env::var_os("MARAUDERS_WRITE_HEADER").is_some() {
        fs::write(&path, &fresh).expect("write header");
        return;
    }
    let committed = fs::read_to_string(&path).expect("include/marauders.h is committed");
    let normalize = |s: &str| s.replace("\r\n", "\n");
    assert_eq!(
        normalize(&committed),
        normalize(&fresh),
        "include/marauders.h is stale; regenerate with MARAUDERS_WRITE_HEADER=1 cargo test -p marauders-ffi --test header"
    );
}
