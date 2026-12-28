//! Inputs and reference pins for the ISO BMFF views worker.

use std::path::Path;

pub(crate) mod index;
pub(crate) mod packets;
pub(crate) mod seek;

pub(crate) fn prepare(root: &Path, feature: Option<&str>) -> Result<(), String> {
    if feature.is_none_or(|id| index::IDS.contains(&id)) {
        println!(
            "{}",
            index::fixtures(&crate::corpus::Paths::at(root), false)?
        );
    }
    Ok(())
}

pub(crate) fn author(root: &Path, name: &str, args: &[String]) -> Result<(), String> {
    match (name, args) {
        ("indexes", []) => {
            println!(
                "{}",
                index::fixtures(&crate::corpus::Paths::at(root), true)?
            );
            Ok(())
        }
        ("packets", [destination]) => packets::author(root, &root.join(destination)),
        ("seek", [destination]) => seek::author(root, &root.join(destination)),
        _ => Err(crate::views::USAGE.into()),
    }
}
