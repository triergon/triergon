#![forbid(unsafe_code)]
//! Writes a synthetic core stream and its optional probe sidecar.
//!
//! Usage: `write_stream SCENARIO OUTPUT.dts`.

#![allow(
    clippy::expect_used,
    unreachable_pub,
    reason = "fixture writer shares the integration targets' syntax tables"
)]

#[path = "../tests/support/scenarios.rs"]
mod scenarios;
#[path = "../tests/support/synth.rs"]
mod synth;

#[allow(dead_code, reason = "the fixture writer uses only the codec tables it emits")]
#[rustfmt::skip]
#[path = "../src/tables.rs"]
mod tables;
#[allow(dead_code, reason = "the fixture writer uses only the ADPCM codebook")]
#[rustfmt::skip]
#[path = "../src/vq.rs"]
mod vq;

use triergon_codec_dca::Packing;

fn main() {
    let mut args = std::env::args_os().skip(1);
    let name = args
        .next()
        .expect("scenario")
        .into_string()
        .expect("UTF-8 scenario");
    let path = args.next().expect("output path");
    assert!(
        args.next().is_none(),
        "usage: write_stream SCENARIO OUTPUT.dts"
    );
    let mut meta = String::new();
    let bytes = scenarios::scenarios(&name, &mut meta).expect("known scenario");
    std::fs::write(&path, bytes).expect("write stream");
    if !meta.is_empty() {
        let mut sidecar = path;
        sidecar.push(".meta");
        std::fs::write(sidecar, meta).expect("write sidecar");
    }
}
