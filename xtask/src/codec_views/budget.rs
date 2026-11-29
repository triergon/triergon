//! Authored ownership, storage limit and work limit fixtures.

use std::path::Path;

use crate::files;
use crate::fixtures::{Row, Rows};
use crate::json::Value;

const DIRECTORY: &str = "harness/features/core-budgets/inputs";

pub(super) fn fixtures(root: &Path, write: bool) -> Result<(), String> {
    super::finish(root, "core-budgets", DIRECTORY, rows(root)?, write)
}

pub(super) fn manifest(root: &Path) -> Result<Value, String> {
    Ok(rows(root)?.manifest(DIRECTORY))
}

fn rows(root: &Path) -> Result<Rows, String> {
    let directory = root.join(DIRECTORY);
    let mut rows = Rows::default();
    for (id, profile) in [
        ("no-control-space", "storage"),
        ("empty-pool", "storage"),
        ("until-release", "storage"),
        ("room-to-spare", "storage"),
        ("shared-storage", "owner"),
        ("freeze-retains-storage", "owner"),
        ("vector-replacement", "storage"),
        ("zero-work", "work"),
        ("work-exhaustion", "work"),
        ("full-width-work", "work"),
    ] {
        let file = format!("{id}.case");
        rows.push(
            Row {
                id,
                profile,
                sha256: &files::sha256(&directory.join(&file))?,
                file: &file,
                rights: "authored-synthetic",
                required: None,
            },
            std::iter::empty::<String>(),
        );
    }
    Ok(rows)
}
