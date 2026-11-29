//! One ADTS frame per PES for exact, independent timestamp controls.
use std::fs;
use std::path::Path;

use super::write;

use crate::fixtures::ts::{CLOCK_MODULUS as PERIOD, Mux, Pes};
const CARRIER: usize = 188;
const AUDIO: &str = "crates/matroska/tests/fixtures/cue-ties/aac-packet.bin";
const TABLES: &str = "crates/mpegts/tests/data/carriage-aac-adts-direct.ts";

pub(super) fn fixtures(root: &Path, dir: &Path) -> Result<(), String> {
    let read = |path| fs::read(root.join(path)).map_err(|error| format!("{path}: {error}"));
    let frame = read(AUDIO)?;
    let tables = read(TABLES)?;
    let tables = tables.get(..2 * CARRIER).ok_or("missing PAT and PMT")?;
    let length = frame.len() + 7;
    if length > 0x1fff {
        return Err("AAC packet exceeds one ADTS frame".into());
    }
    let mut adts = vec![
        0xff,
        0xf1,
        0x4c,
        0x80 | (length >> 11) as u8,
        (length >> 3) as u8,
        ((length & 7) << 5) as u8 | 0x1f,
        0xfc,
    ];
    adts.extend(frame);
    for (name, pts_dts) in [
        ("clock-crossing.ts", &[(PERIOD - 7, PERIOD - 9), (4, 2)][..]),
        ("clock-half-period.ts", &[(PERIOD / 2, PERIOD / 2 - 1)][..]),
        ("clock-linear.ts", &[(90_002, 90_000), (91_922, 91_920)][..]),
    ] {
        let mut ts = Mux::new();
        ts.bytes.extend_from_slice(tables);
        for &(pts, dts) in pts_dts {
            ts.append_pes(
                0x101,
                0xc0,
                &Pes {
                    body: &adts,
                    pts: Some(pts),
                    dts: Some(dts),
                    aligned: true,
                    unbounded: false,
                },
                184,
            )?;
        }
        write(dir, name, &ts.bytes)?;
    }
    Ok(())
}
