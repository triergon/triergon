//! Inputs and reference pins for the transport views worker.

mod catalogue;
mod mux;
mod packets;
mod signatures;
mod time;

use std::path::Path;

pub fn main(root: &Path, args: &[String]) -> Result<(), String> {
    if args == ["fixtures", "--write-manifest", "source-signatures"] {
        return signatures::write_manifest(root);
    }
    if args == ["fixtures", "catalogue-packets"] {
        let paths = crate::corpus::Paths::at(root);
        println!("{}", fixtures(&paths)?);
        return Ok(());
    }
    if args.first().is_some_and(|arg| arg == "fixtures") {
        fixtures(&crate::corpus::Paths::at(root))?;
    }
    crate::framing_views::command(root, args, "transport-views")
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
