//! Inputs and reference pins for the transport views worker.

mod catalogue;
mod mux;
mod packets;
mod signatures;
mod time;

use std::path::Path;

pub(crate) fn author_signatures(root: &Path) -> Result<(), String> {
    signatures::write_manifest(root)
}

pub(crate) fn fixtures(paths: &crate::corpus::Paths) -> Result<String, String> {
    let dir = paths.fixtures("fixtures-transport-views")?;
    catalogue::fixtures(&dir)?;
    catalogue::recovery_rebind(&paths.root, &dir)?;
    packets::fixtures(&dir)?;
    time::fixtures(&paths.root, &dir)?;
    signatures::fixtures(&dir)?;
    mux::fixtures(paths)?;
    Ok("Generated MPEG-TS catalogue, carrier and mux fixtures".into())
}

fn write(dir: &Path, name: &str, data: &[u8]) -> Result<(), String> {
    crate::files::write_if_changed(&dir.join(name), data).map(|_| ())
}
