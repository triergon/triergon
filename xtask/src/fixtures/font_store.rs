//! Controls for comparing font-store traces.

use std::fmt::Write as _;

use crate::corpus::Paths;
use crate::fetch;
use crate::pyrandom::PyRandom;

pub(crate) struct Script {
    pub(crate) id: &'static str,
    pub(crate) profile: &'static str,
    pub(crate) data: Vec<u8>,
}

const SOURCES: &str = "harness/features/font-store/inputs";
pub(crate) const INPUTS: &str = ".research/font-store-inputs";
const AUTHORED: &[&str] = &[
    "oversized",
    "all-held",
    "access-order",
    "rebuild",
    "zero-size",
    "bookkeeping-only",
    "multiple-victims",
];
const SEEDED: &[(&str, u32, u32, u64)] = &[
    ("seeded-zero", 0, 0, 1951),
    ("seeded-one", 1, 2, 280),
    ("seeded-two", 2, 6, 7408),
    ("seeded-four", 4, 14, 15419),
    ("seeded-eight", 8, 48, 9559),
    ("seeded-spare", 12, 48, 11345),
];

fn seeded(slots: u32, extra: u32, seed: u64) -> String {
    let mut text = format!("budget {slots} {extra}\n");
    let mut rng = PyRandom::new(seed);
    for _ in 0..96 {
        let key = rng.below(8);
        match rng.below(8) {
            0 | 1 => writeln!(text, "hold {key}").unwrap(),
            2 | 3 => writeln!(text, "release {key}").unwrap(),
            _ => writeln!(text, "get {key} {}", rng.below(7)).unwrap(),
        }
    }
    text
}

/// Reproduce the authored and seeded scripts and return their bytes in corpus order.
pub(crate) fn generate(paths: &Paths) -> Result<Vec<Script>, String> {
    let inputs = paths.out.join(INPUTS);
    std::fs::create_dir_all(&inputs).map_err(|error| format!("{}: {error}", inputs.display()))?;
    let mut scripts = Vec::with_capacity(AUTHORED.len() + SEEDED.len());
    for &id in AUTHORED {
        let name = format!("{id}.txt");
        let data = fetch::read_bounded(&paths.root.join(SOURCES).join(&name), 64 << 10)?;
        scripts.push(Script {
            id,
            profile: id,
            data,
        });
    }
    for &(id, slots, extra, seed) in SEEDED {
        scripts.push(Script {
            id,
            profile: "seeded",
            data: seeded(slots, extra, seed).into_bytes(),
        });
    }
    for script in &scripts {
        crate::files::write_if_changed(&inputs.join(format!("{}.txt", script.id)), &script.data)?;
    }
    Ok(scripts)
}
