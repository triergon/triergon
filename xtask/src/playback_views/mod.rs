//! Inputs and reference pins for the playback views worker.

mod probe;

use std::path::Path;

use crate::corpus::Paths;

pub(crate) use probe::generate;

pub(crate) fn author(root: &Path) -> Result<(), String> {
    generate(&Paths::at(root)).map(|message| println!("{message}"))
}
