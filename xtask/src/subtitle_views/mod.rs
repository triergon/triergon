//! Inputs and reference pins for the subtitle views worker, and the strict
//! Big5 profile's tables.

mod charset_tables;
mod inputs;

use std::path::Path;
use std::process::Command;

pub(crate) use inputs::private_input;

pub(crate) fn prepare(root: &Path) -> Result<(), String> {
    inputs::prepare(root)
}

pub(crate) fn charset(root: &Path, args: &[String]) -> Result<(), String> {
    charset_tables::main(root, args)
}

pub(crate) fn extraction(root: &Path, output: &str) -> Result<(), String> {
    let status = Command::new(crate::python::interpreter())
        .args([
            "-m",
            "harness.features.text-extraction.fixtures",
            "--output",
            output,
        ])
        .current_dir(root)
        .status()
        .map_err(|error| format!("cannot run the subtitle fixture author: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("subtitle fixture author failed: {status}"))
    }
}
