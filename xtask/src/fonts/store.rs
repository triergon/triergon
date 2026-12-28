//! Authored scripts, seeded scripts and independently recorded font store pins.

use std::num::NonZeroU32;
use std::path::Path;
use std::process::Command;

use crate::corpus::Paths;
use crate::fixtures::font_store;
use crate::harness::{build, oracle_compare, report};
use crate::json::{self, Value};
use crate::{process, sha256};

const FEATURE: &str = "harness/features/font-store";
const USAGE: &str = "usage: cargo xtask fonts store fixtures | manifest --record";

fn case(id: &str, profile: &str, data: &[u8], overhead: &str) -> Value {
    Value::object([
        ("id", Value::str(id)),
        ("profile", Value::str(profile)),
        ("file", Value::str(format!("{id}.txt"))),
        ("sha256", Value::str(sha256::hex(data))),
        ("rights", Value::str("authored-synthetic")),
        ("arguments", Value::strings([overhead.to_owned()])),
    ])
}

/// Reproduce the seeded scripts and record the oracle's trace pins.
pub(super) fn main(root: &Path, args: &[String]) -> Result<(), String> {
    let fixtures = match args {
        [cmd] if cmd == "fixtures" => true,
        [cmd, flag] if cmd == "manifest" && flag == "--record" => false,
        _ => return Err(USAGE.into()),
    };
    let feature = root.join(FEATURE);
    let scripts = font_store::generate(&Paths::at(root))?;
    if fixtures {
        println!("Generated {} font store scripts", scripts.len());
        return Ok(());
    }

    let identity = json::read(&root.join("target/harness/identity.json"))?;
    let worker = build::candidate_worker(root, &identity, "font-worker")?;
    let reported = process::output(Command::new(worker).arg("store-overhead"))?;
    let overhead = reported.trim();
    overhead
        .parse::<NonZeroU32>()
        .map_err(|_| "font-worker returned an invalid entry charge")?;

    let mut listing = Value::object([
        ("schema", Value::int(1)),
        ("directory", Value::str(font_store::INPUTS)),
        (
            "cases",
            Value::Array(
                scripts
                    .iter()
                    .map(|script| case(script.id, script.profile, &script.data, overhead))
                    .collect(),
            ),
        ),
    ]);
    let contract = json::read(&feature.join("contract.json"))?;
    oracle_compare::record(root, &contract, &mut listing)?;
    report::save_checkpoint(&feature.join("corpus.json"), &listing)?;
    println!("recorded {} store trace pins", scripts.len());
    Ok(())
}
