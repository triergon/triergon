//! Authored case grids joined to the reference and candidate observations keyed by case ID.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::json::{self, Value};
use crate::{files, process, sha256};

use super::validation;

const AUTHORS: &str = "harness/view-corpora";
const PYTHON_FEATURES: &[&str] = &[
    "bridge-access-units",
    "bridge-av1-low-overhead",
    "bridge-matroska-discovery",
    "bridge-mp4-packets",
    "carriage-trace",
    "charset-packets",
    "charset-streams",
    "elementary-metadata-wire",
    "facade-mpegts",
    "facade-probe",
    "hls-aac-clocks",
    "hls-compact-push",
    "hls-push-input",
    "hls-segments",
    "hls-unit-packets",
    "isobmff-dts-entry-source",
    "libass-rotations",
    "matroska-audio-clocks",
    "matroska-legacy-aac",
    "media-probe",
    "mov-pcm-packets",
    "mp4-forward",
    "mp4-source-clock",
    "ogg-pages",
    "ogg-tracks",
    "playback-catalogue-replacement",
    "playback-delivery",
    "playback-mov-index",
    "playback-mp4-seek",
    "playback-probe",
    "playback-source-view",
    "playback-track-selection",
    "playback-ts-open",
    "quicktime-sound-description",
    "renderer-context",
    "text-extraction-oracle",
    "ts-bounded-time",
    "ts-bounded-time-oracle",
    "ts-catalogue",
    "ts-epoch-index-seek",
    "ts-fault-facts",
    "ts-observer-forms",
    "ts-packet-fields",
    "ts-packets",
    "ts-pes-assembler",
    "ts-psi-readers",
    "ts-reader-container",
    "ts-reader-views",
    "ts-recovery-trace",
    "ts-source-poll",
    "tx3g-config-oracle",
    "tx3g-configuration",
    "vobsub-index",
];
const SCHEMA: &str = "triergon.views.pins.v1";
const FOLDS: &[&str] = &[
    "expected",
    "candidate_expected",
    "expected_by_target",
    "candidate_expected_by_target",
    "expected_time_outputs",
    "expected_memory_outputs",
];

type R<T> = Result<T, String>;

enum Author {
    Python,
    Nal,
    Configuration,
    Checksum,
    Audio,
    CodecControls,
    Streams,
    Matroska,
    BmffIndex,
    BmffPackets,
    BmffSeek,
    BmffSuite,
}

impl Author {
    fn for_feature(id: &str) -> Option<Self> {
        use crate::{framing_views, isobmff_views, matroska_views};

        Some(if framing_views::nal::IDS.contains(&id) {
            Self::Nal
        } else if framing_views::config::IDS.contains(&id) {
            Self::Configuration
        } else if framing_views::stream_feature(id) {
            Self::Streams
        } else if matroska_views::IDS.contains(&id) {
            Self::Matroska
        } else if isobmff_views::index::IDS.contains(&id) {
            Self::BmffIndex
        } else {
            match id {
                "crc-values" => Self::Checksum,
                "ac3-frame-info" | "codec-layouts" => Self::Audio,
                "ac3-features" | "bit-readers" | "core-budgets" | "dsp-divide"
                | "rbsp-unescape" | "time-rescale" => Self::CodecControls,
                "mov-run-recovery" => Self::BmffPackets,
                "isobmff-seek" | "isobmff-open-index" => Self::BmffSuite,
                "mov-track-seek" | "isobmff-source-seek" => Self::BmffSeek,
                _ if PYTHON_FEATURES.contains(&id) => Self::Python,
                _ => return None,
            }
        })
    }

    fn rows(&self, root: &Path, id: &str) -> R<Value> {
        use crate::{corpus::Paths, framing_views, isobmff_views, matroska_views};

        let author: fn(&Paths, &str) -> R<Value> = match self {
            Self::Python | Self::BmffSuite => return python_rows(root, id),
            Self::Checksum => return crate::codec_views::checksum_manifest(root),
            Self::Audio => return crate::codec_views::audio_manifest(root, id),
            Self::Matroska => return matroska_views::manifest(root, id),
            Self::Nal => framing_views::nal::manifest,
            Self::Configuration => framing_views::config::manifest,
            Self::CodecControls => crate::codec_views::control_manifest,
            Self::Streams => framing_views::stream_manifest,
            Self::BmffIndex => isobmff_views::index::manifest,
            Self::BmffPackets => |paths, _| isobmff_views::packets::recovery_manifest(paths),
            Self::BmffSeek => isobmff_views::seek::manifest,
        };
        let overlay = process::TempDir::new(None)?;
        author(
            &Paths {
                root: root.to_path_buf(),
                out: overlay.0.clone(),
            },
            id,
        )
    }

    fn inputs(&self) -> &[&str] {
        match self {
            Self::Python | Self::BmffSuite => &[AUTHORS],
            Self::Nal | Self::Configuration | Self::Streams => &[
                "xtask/src/framing_views",
                "xtask/src/framing_bench.rs",
                "harness/features/packet-framing/inputs.json",
                "harness/features/codec-config-views/reference-written",
                "harness/codecs/derived-streams.json",
                "harness/features/av1-obu-reading/sources.json",
                "harness/codecs/aac/ps/vectors",
                "crates/framing/fixtures",
                "crates/framing/tests/aac-fixtures",
            ],
            Self::Checksum => &[
                "xtask/src/codec_views/blocks.rs",
                "xtask/src/pyrandom.rs",
                "harness/fate/samples.json",
                "harness/view-corpora/crc-sizes.json",
                "harness/evidence/sets/codec-derived-streams.json",
                "harness/evidence/sets/ogg-reader-inputs.json",
                "harness/features/crc-values/authored",
            ],
            Self::Audio => &[
                "xtask/src/codec_views/audio.rs",
                "xtask/src/codec_views/blocks.rs",
                "harness/codecs/correctness-manifest.json",
                "harness/codecs/workloads.json",
                "harness/evidence/sets/codec-layout-inputs.json",
            ],
            Self::CodecControls => &[
                "xtask/src/codec_views",
                "xtask/src/pyrandom.rs",
                "crates/framing/fixtures/raw-annex-b",
                "harness/codecs/correctness-manifest.json",
                "harness/features/ac3-features/authored",
                "harness/features/time-rescale/inputs",
            ],
            Self::Matroska => &[
                "xtask/src/matroska_views",
                "xtask/src/ebml.rs",
                "crates/playback/tests/fixtures/mkv-feed/hevc-dolby.mkv",
                "harness/features/matroska-segment-metadata/corpus.json",
            ],
            Self::BmffIndex | Self::BmffPackets | Self::BmffSeek => &[
                "xtask/src/isobmff_views",
                "xtask/src/fixtures/bmff.rs",
                "harness/fixtures/isobmff-open-index",
                "harness/fixtures/isobmff-seek",
                "crates/isobmff/tests/fixtures",
            ],
        }
    }
}

fn python_rows(root: &Path, id: &str) -> R<Value> {
    let script = root.join(AUTHORS).join("generate.py");
    let text = process::output(
        Command::new(crate::python::interpreter())
            .arg("-B")
            .arg(script)
            .arg(id)
            .current_dir(root),
    )?;
    json::parse(&text).map_err(|error| format!("{id}: {error}"))
}

pub(super) fn read(root: &Path, id: &str, path: &Path) -> R<Value> {
    let author =
        Author::for_feature(id).ok_or_else(|| format!("{id}: no registered corpus author"))?;
    apply_pins(id, path, author.rows(root, id)?)
}

/// Write the generated draft or check the same rows against their seal.
pub(crate) fn publish(root: &Path, dir: &Path, id: &str, rows: Value, draft: bool) -> R<()> {
    if draft {
        json::write(&dir.join(format!("{id}-draft.json")), &rows)
    } else {
        verify(root, id, rows)
    }
}

/// Check the same expanded digest during fixture preparation without authoring the rows again.
pub(crate) fn verify(root: &Path, id: &str, manifest: Value) -> R<()> {
    apply_pins(
        id,
        &root.join("harness/features").join(id).join("pins.json"),
        manifest,
    )
    .map(drop)
}

fn apply_pins(id: &str, path: &Path, mut manifest: Value) -> R<Value> {
    let document = json::read(path)?;
    if document.get("schema").and_then(Value::as_str) != Some(SCHEMA) {
        return Err(format!("{}: unknown corpus pin format", path.display()));
    }
    let Some(Value::Object(pins)) = document.get("pins") else {
        return Err(format!("{}: no case pins", path.display()));
    };
    let Value::Object(fields) = &mut manifest else {
        return Err(format!(
            "{id}: the author did not produce a manifest object"
        ));
    };
    let Some((_, Value::Array(cases))) = fields.iter_mut().find(|(key, _)| key == "cases") else {
        return Err(format!("{id}: the author did not produce cases"));
    };
    if pins.len() != cases.len() {
        return Err(format!(
            "{id}: the case inventory differs from the pin file"
        ));
    }
    for (case, (expected, pin)) in cases.iter_mut().zip(pins) {
        let actual = validation::text(case, "id")?;
        if actual != expected {
            return Err(format!("{id}: generated {actual}, expected {expected}"));
        }
        let (Value::Object(case), Value::Object(pin)) = (case, pin) else {
            return Err(format!("{id}: expected case and pin objects"));
        };
        for (field, value) in pin {
            if !FOLDS.contains(&field.as_str()) || case.iter().any(|(key, _)| key == field) {
                return Err(format!("{id}/{expected}: unexpected pin field {field}"));
            }
            case.push((field.clone(), value.clone()));
        }
    }
    let expected = validation::hash(&document, "manifest_sha256")?;
    if sha256::hex(canonical(id, &manifest).as_bytes()) != expected {
        return Err(format!("{id}: authored manifest differs from its pin file"));
    }
    Ok(manifest)
}

pub(super) fn sources(root: &Path, pins: PathBuf) -> Vec<PathBuf> {
    let feature = pins
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let author = Author::for_feature(feature);
    let suite = pins.with_file_name("suite.json");
    let mut sources = vec![
        pins,
        root.join("xtask/src/harness/view_corpus.rs"),
        root.join("xtask/src/fixtures.rs"),
    ];
    if matches!(author, Some(Author::BmffSuite)) {
        sources.push(suite);
    }
    if matches!(author, Some(Author::BmffSeek)) {
        sources.extend(super::manifest::sources(
            root,
            &root.join("harness/features/isobmff-seek/corpus.json"),
        ));
    }
    for name in author.iter().flat_map(Author::inputs) {
        let path = root.join(name);
        if path.is_dir() {
            sources.extend(files::walk(&path, &|_| true));
        } else {
            sources.push(path);
        }
    }
    sources
}

/// Open/index writes its ordered cases one per line in the sealed manifest.
pub(super) fn canonical(id: &str, manifest: &Value) -> String {
    if id != "isobmff-open-index" {
        return super::manifest::canonical(manifest);
    }
    let Value::Object(fields) = manifest else {
        return super::manifest::canonical(manifest);
    };
    let header = Value::object(fields.iter().filter(|(key, _)| key != "cases").cloned());
    let mut text = json::to_python(&header, Some(2));
    text.truncate(text.len() - 2);
    text.push_str(",\n  \"cases\": [\n");
    let mut rows = manifest
        .get("cases")
        .and_then(Value::as_array)
        .unwrap_or_default()
        .iter();
    if let Some(first) = rows.next() {
        text.push_str("    ");
        text.push_str(&json::to_python(first, None));
    }
    for row in rows {
        text.push_str(",\n    ");
        text.push_str(&json::to_python(row, None));
    }
    text.push_str("\n  ]\n}\n");
    text
}

pub(super) fn save(path: &Path, manifest: &Value) -> R<()> {
    let cases = manifest.list("cases")?;
    let pins = cases
        .iter()
        .map(|case| {
            let id = validation::text(case, "id")?;
            let Value::Object(fields) = case else {
                return Err(format!("{id}: expected a case object"));
            };
            let fields = fields
                .iter()
                .filter(|(key, _)| FOLDS.contains(&key.as_str()))
                .cloned();
            Ok((id, Value::object(fields)))
        })
        .collect::<R<Vec<_>>>()?;
    let id = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let digest = sha256::hex(canonical(id, manifest).as_bytes());
    let mut text = format!(
        "{{\n  \"schema\": \"{SCHEMA}\",\n  \"manifest_sha256\": \"{digest}\",\n  \"pins\": {{\n"
    );
    for (index, (name, row)) in pins.into_iter().enumerate() {
        if index != 0 {
            text.push_str(",\n");
        }
        write!(
            text,
            "    {}: {}",
            json::to_python(&Value::str(name), None),
            json::to_python(&row, None)
        )
        .expect("writing a string cannot fail");
    }
    text.push_str("\n  }\n}\n");
    files::write_if_changed(path, text.as_bytes()).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unregistered_feature_reports_its_missing_author() {
        let id = "unregistered-view";
        let root = crate::root();
        let result = read(&root, id, &root.join("unused-pins.json"));
        assert_eq!(
            result.unwrap_err(),
            format!("{id}: no registered corpus author")
        );
    }

    #[test]
    fn case_authors_reproduce_the_committed_manifests() {
        let root = crate::root();
        let mut checked = 0;
        for contract in super::super::features::discover(&root).unwrap() {
            let path = contract.path.with_file_name("pins.json");
            if !path.is_file()
                || json::read(&path)
                    .unwrap()
                    .get("schema")
                    .and_then(Value::as_str)
                    != Some(SCHEMA)
            {
                continue;
            }
            let generated = read(&root, &contract.id, &path).unwrap();
            let original = contract.manifest();
            if original.is_file() {
                assert_eq!(
                    canonical(&contract.id, &generated).as_bytes(),
                    files::read(&original).unwrap()
                );
            }
            checked += 1;
        }
        assert!(checked > 0);
    }
}
