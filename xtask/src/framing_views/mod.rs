//! Inputs and reference pins for the framing and ISO BMFF views workers.

mod adts;
pub(crate) mod config;
pub(crate) mod dts;
pub(crate) mod nal;
mod obu;

use std::path::{Path, PathBuf};

use crate::fixtures::{Row, Rows};
use crate::harness::manifest;
use crate::json::Value;

pub(crate) fn prepare(
    root: &Path,
    feature: Option<&str>,
) -> Result<Option<&'static [&'static str]>> {
    use crate::corpus::Paths;
    let Some(id) = feature else {
        return Ok(None);
    };
    if id == "streams" || obu::IDS.contains(&id) || adts::IDS.contains(&id) {
        stream_fixtures(root, false)?;
        return Ok((id == "streams").then_some(&[]));
    }
    let paths = Paths::at(root);
    if id == "config" || config::IDS.contains(&id) {
        println!("{}", config::fixtures(&paths, false)?);
        config::ensure_fetched(root)?;
        return Ok((id == "config").then_some(&config::IDS));
    }
    if id == "nal" || nal::IDS.contains(&id) {
        println!("{}", nal::fixtures(&paths, false)?);
        return Ok((id == "nal").then_some(&nal::IDS));
    }
    if id == "dts" {
        dts::fixtures(root)?;
        return Ok(Some(&dts::IDS));
    }
    Ok(None)
}

pub(crate) fn author(root: &Path, name: &str) -> Result<()> {
    let paths = crate::corpus::Paths::at(root);
    match name {
        "config" => println!("{}", config::fixtures(&paths, true)?),
        "nal" => println!("{}", nal::fixtures(&paths, true)?),
        "streams" => stream_fixtures(root, true)?,
        _ => return Err(crate::views::USAGE.into()),
    }
    Ok(())
}

pub(crate) fn record_dts_order() -> impl Iterator<Item = &'static str> {
    ["dts-unpacking"]
        .into_iter()
        .chain(dts::IDS.into_iter().filter(|id| *id != "dts-unpacking"))
}

type Result<T, E = String> = std::result::Result<T, E>;
const STREAM_DIRECTORY: &str = "stream-parser-fixtures";
const DECODER: &str = ".research/reference-decode/install/bin/ffmpeg";

struct StreamCorpus {
    directory: PathBuf,
    cases: Rows,
}

impl StreamCorpus {
    fn write(&self, name: &str, bytes: &[u8]) -> Result<String> {
        crate::files::write_if_changed(&self.directory.join(name), bytes)
    }

    fn case(
        &mut self,
        id: &str,
        profile: &str,
        file: &str,
        pin: &str,
        rights: &str,
        args: &[&str],
    ) {
        self.cases.push(
            Row {
                id,
                profile,
                file,
                sha256: pin,
                rights,
                required: None,
            },
            args.iter().copied(),
        );
    }
}

fn verify_hash(path: &Path, pin: &str) -> Result<()> {
    let actual = crate::files::sha256(path)?;
    if actual != pin {
        return Err(format!(
            "{}: expected SHA-256 {pin}, found {actual}",
            path.display()
        ));
    }
    Ok(())
}

/// Author the stream parser input controls for static gate preflight.
pub(crate) fn stream_controls(paths: &crate::corpus::Paths) -> Result<()> {
    let mut corpus = StreamCorpus {
        directory: paths.fixtures(STREAM_DIRECTORY)?,
        cases: Rows::default(),
    };
    obu::authored(paths, &mut corpus)?;
    adts::authored(paths, &mut corpus)
}

pub(crate) fn stream_feature(id: &str) -> bool {
    obu::IDS.contains(&id) || adts::IDS.contains(&id)
}

fn stream_cases(paths: &crate::corpus::Paths, prepare: bool) -> Result<[StreamCorpus; 2]> {
    let directory = paths.fixtures(STREAM_DIRECTORY)?;
    let mut av1 = StreamCorpus {
        directory: directory.clone(),
        cases: Rows::default(),
    };
    obu::authored(paths, &mut av1)?;
    obu::encoded(&paths.root, &mut av1, prepare)?;
    let mut adts = StreamCorpus {
        directory,
        cases: Rows::default(),
    };
    adts::authored(paths, &mut adts)?;
    adts::fate(&paths.root, &mut adts, prepare)?;
    Ok([av1, adts])
}

fn stream_rows(id: &str, corpus: &StreamCorpus) -> Rows {
    let cases: Vec<_> = corpus
        .cases
        .0
        .iter()
        .filter(|case| {
            // The wire oracle exercises every authored OBU at all
            // three window sizes. The packet filter has no such input
            // boundary, so one representative suffices for each.
            id != obu::IDS[0]
                || !case
                    .get("profile")
                    .and_then(Value::as_str)
                    .is_some_and(|profile| profile.starts_with("authored-"))
                || case
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.ends_with("-w1"))
        })
        .cloned()
        .collect();
    Rows(cases)
}

pub(crate) fn stream_manifest(paths: &crate::corpus::Paths, id: &str) -> Result<Value> {
    let [av1, adts] = stream_cases(paths, false)?;
    let corpus = if obu::IDS.contains(&id) { &av1 } else { &adts };
    Ok(stream_rows(id, corpus).manifest(&format!(".research/{STREAM_DIRECTORY}")))
}

fn stream_fixtures(root: &Path, drafts: bool) -> Result<()> {
    let paths = crate::corpus::Paths::at(root);
    let [av1, adts] = stream_cases(&paths, true)?;
    for (ids, corpus) in [(obu::IDS, av1), (adts::IDS, adts)] {
        for id in ids {
            let cases = stream_rows(id, &corpus);
            if drafts {
                cases.draft(
                    &corpus.directory.join(format!("{id}-draft.json")),
                    &format!(".research/{STREAM_DIRECTORY}"),
                )?;
            } else {
                let path = root.join(format!("harness/features/{id}/corpus.json"));
                let (listing, _) = manifest::read(root, &path)?;
                if !cases.verify(&listing)? {
                    return Err(format!(
                        "{}: stream parser corpus membership changed",
                        path.display()
                    ));
                }
                println!("verified {} cases for {id}", cases.0.len());
            }
        }
    }
    Ok(())
}
