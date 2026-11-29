//! Inputs and reference pins for the codec views worker.

mod audio;
mod audio_inputs;
mod bits;
mod blocks;
mod budget;
mod inputs;
mod time;
mod video;

use std::path::Path;

use crate::corpus::Paths;
use crate::fixtures::Rows;
use crate::harness::{manifest, view_corpus};
use crate::json::Value;

pub(crate) use audio::manifest as audio_manifest;
#[cfg(test)]
pub(crate) use bits::directory as bits_directory;
pub(crate) use bits::{fetch_opus, generate as generate_bits};
pub(crate) use blocks::manifest as checksum_manifest;

pub(crate) fn prepare_audio(root: &Path) -> Result<(), String> {
    audio_inputs::prepare(root)
}

pub(crate) fn prepare_media(root: &Path) -> Result<(), String> {
    inputs::prepare(root)
}

pub(crate) fn control_manifest(paths: &Paths, id: &str) -> Result<Value, String> {
    let root = &paths.root;
    Ok(match id {
        "ac3-features" => audio::audblk_cases(root, false)?.manifest(),
        "core-budgets" => budget::cases(&paths.out)?.manifest(),
        "time-rescale" => time::cases(root, false)?.manifest(),
        _ => bits::cases(paths, id)?.manifest(),
    })
}

/// Draft the authored rows or verify them against the registered corpus.
fn finish(root: &Path, id: &str, directory: &str, rows: Rows, draft: bool) -> Result<(), String> {
    let path = root.join("harness/features").join(id).join("corpus.json");
    if draft {
        return rows.draft(&path, directory);
    }
    if !path.exists() {
        return view_corpus::verify(root, id, rows.manifest(directory));
    }
    let (listed, _) = manifest::read(root, &path)?;
    if listed.get("directory").and_then(Value::as_str) != Some(directory) {
        return Err(format!("{}: corpus directory changed", path.display()));
    }
    let contract = crate::json::read(&path.with_file_name("contract.json"))?;
    if !rows.verify(&listed, &contract)? {
        return Err(format!("{}: generated cases changed", path.display()));
    }
    Ok(())
}

pub(crate) fn prepare(root: &Path, id: &str, write: bool) -> Result<(), String> {
    let id = Path::new(id)
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .filter(|_| id.ends_with("/contract.json"))
        .unwrap_or(id);
    if bits::IDS.contains(&id) {
        bits::fixtures(root, id, write)?;
    } else {
        match id {
            "core-budgets" => budget::fixtures(root, write)?,
            "crc-values" => blocks::fixtures(root, write)?,
            "time-rescale" => time::fixtures(root, write)?,
            "adts-sync" => audio::adts_fixtures(root, write)?,
            "ac3-features" => audio::audblk_fixtures(root, write)?,
            "ac3-frame-header" | "ac3-frame-info" | "codec-layouts" => {
                audio::fixtures(root, id, write)?;
            }
            "hevc-access-units"
            | "picture-properties"
            | "video-nal-input"
            | "h264-stream-inspection" => {
                video::fixtures(root, id, write)?;
            }
            _ => {}
        }
    }
    Ok(())
}
