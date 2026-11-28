//! Public regression samples used by the required views.

use std::fmt::Write as _;
use std::path::Path;

use crate::fetch::{self, Network, Source};
use crate::fixtures::required_pins;

const FATE: &str = ".research/fate-samples";
const SUBTITLE_FATE: &str = ".research/subtitle-corpus/fate";
const FLAC: &str = ".research/flac-test-files";
const FLAC_RELEASE: &str = "aa7b0c6cf32994c106ae517a08134c28a96ff5b2";

/// Fetch exactly the public files named by required contracts, using the
/// corpus pins for both the download cache and the upstream files.
pub(super) fn prepare(root: &Path) -> Result<(), String> {
    let files = required_pins(root, |path| {
        [FATE, SUBTITLE_FATE, FLAC]
            .into_iter()
            .any(|directory| path.starts_with(directory))
            .then_some(path)
    })?;
    let mut failures = Vec::new();
    for (path, pin) in &files {
        let (directory, name) = [FATE, SUBTITLE_FATE, FLAC]
            .into_iter()
            .find_map(|directory| {
                path.strip_prefix(directory)
                    .ok()
                    .map(|name| (directory, name))
            })
            .ok_or("input outside selected directories")?;
        let name = name.to_str().ok_or("non-UTF-8 corpus path")?;
        let directory_path = root.join(directory);
        let result = if directory == FLAC {
            flac(&directory_path, name, pin)
        } else {
            fetch::fate_sample_bounded(&directory_path, name, pin, 16 * 1024 * 1024)
        };
        if let Err(error) = result {
            failures.push(format!("{directory}/{name}: {error}"));
        }
    }
    if !failures.is_empty() {
        return Err(failures.join("\n"));
    }
    println!("Verified {} public media inputs", files.len());
    Ok(())
}

fn flac(directory: &Path, file: &str, pin: &str) -> Result<(), String> {
    let path = directory.join(file);
    if path.is_file() {
        return if crate::files::sha256(&path)? == pin {
            Ok(())
        } else {
            Err("input hash differs from its pin".into())
        };
    }
    let mut encoded = String::new();
    for byte in file.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            write!(&mut encoded, "%{byte:02X}").expect("writing to a string succeeds");
        }
    }
    let url = format!(
        "https://raw.githubusercontent.com/ietf-wg-cellar/flac-test-files/{FLAC_RELEASE}/{encoded}"
    );
    let bytes = fetch::pinned(
        &Network,
        &[Source::Url(&url)],
        pin,
        96 * 1024 * 1024,
        "triergon-required-test-vectors",
    )?;
    let parent = path.parent().ok_or("FLAC test file without a directory")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    fetch::publish(&path, &bytes)
}
