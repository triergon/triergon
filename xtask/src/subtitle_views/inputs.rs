//! Prepare the reproducible subtitle carriers without recording reference folds.

use std::path::Path;
use std::process::Command;

use crate::fixtures::{publish_pinned, required_pins, with_stage};

const CORPUS: &str = ".research/subtitle-corpus";

/// Carriers whose exact bytes require an archived authoring input or output.
pub(crate) fn private_input(path: &Path) -> bool {
    let Ok(path) = path.strip_prefix(CORPUS) else {
        return false;
    };
    path.starts_with("cc")
        || path.starts_with("dvb/research")
        || path == Path::new("pgs/fate-pgs_sub.mkv")
        || (path.starts_with("dvb")
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("recorded-")
                        && (name.ends_with("--matroska-segments.ts")
                            || name.ends_with("--pes-data-field.ts"))
                }))
}

const AUTHOR: &str = r"
from pathlib import Path
import shutil
import sys
from harness.subtitles import dvd_streams as dvd, dvb_streams as dvb
from harness.subtitles import pgs_streams as pgs, teletext_streams as teletext

stage = Path(sys.argv[1])
corpus = stage / '.research/subtitle-corpus'
for name in ('dvd', 'dvb', 'dvb/authored'):
    (corpus / name).mkdir(parents=True, exist_ok=True)
dvd.generate(str(corpus / 'dvd'))
dvb.main([str(corpus / 'dvb')])
for name, data in dvb.recorded(str(Path.cwd())).items():
    (corpus / 'dvb' / (name + '.ts')).write_bytes(data)
for source in map(Path, dvb.AUTHORED_INPUTS):
    shutil.copyfile(source, corpus / 'dvb/authored' / source.name)
teletext.write_streams(str(corpus / 'teletext'))

# The PGS author records a manifest as well. Keep it in the workspace
# used for generation, away from the committed pins.
(stage / 'harness/features/subtitle-pgs').mkdir(parents=True)
pgs.ROOT = str(stage)
pgs.REFERENCE = str(stage / 'no-reference-worker')
pgs.FATE = sys.argv[2]
pgs.main()
";

pub(super) fn prepare(root: &Path) -> Result<(), String> {
    let files = required_pins(root, |path| {
        (path.starts_with(CORPUS)
            && !path.starts_with(".research/subtitle-corpus/fate")
            && !private_input(path))
        .then_some(path)
    })?;
    if files.keys().all(|path| root.join(path).is_file()) {
        for (file, pin) in &files {
            let path = root.join(file);
            publish_pinned(&path, &path, pin)?;
        }
    } else {
        let decoder = root.join(crate::DECODER);
        let bin = decoder.parent().expect("decoder path has a parent");
        let path = std::env::join_paths(std::iter::once(bin.to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .map_err(|e| e.to_string())?;
        with_stage(root, |stage| {
            crate::process::run(
                Command::new(crate::python::interpreter())
                    .args(["-B", "-c", AUTHOR])
                    .arg(stage)
                    .arg(root.join(CORPUS).join("fate/sub/pgs_sub.sup"))
                    .env("PATH", path)
                    .current_dir(root),
            )?;
            for (file, pin) in &files {
                publish_pinned(&stage.join(file), &root.join(file), pin)?;
            }
            Ok(())
        })?;
    }
    println!("Verified {} authored subtitle inputs", files.len());
    Ok(())
}
