//! Inputs and reference pins for the playback views worker.

mod probe;

use std::path::Path;

pub(crate) fn author(root: &Path) -> Result<(), String> {
    probe::author(root)
}
