//! Inputs and reference pins for the framing and ISO BMFF views workers.

mod adts;
pub(crate) mod config;
pub(crate) mod dts;
pub(crate) mod nal;
mod obu;

use std::path::{Path, PathBuf};

use crate::fixtures::{Row, Rows};
use crate::harness::{features, manifest, oracle_compare, record, report};
use crate::json::{self, Value};

pub fn main(root: &Path, args: &[String]) -> Result<(), String> {
    match args {
        [cmd, flag, family]
            if cmd == "fixtures" && flag == "--write-manifests" && family == "config" =>
        {
            println!(
                "{}",
                config::fixtures(&crate::corpus::Paths::at(root), true)?
            );
            Ok(())
        }
        [cmd, family]
            if cmd == "fixtures"
                && (family == "config" || config::IDS.contains(&family.as_str())) =>
        {
            println!(
                "{}",
                config::fixtures(&crate::corpus::Paths::at(root), false)?
            );
            config::ensure_fetched(root)?;
            if family == "config" {
                for id in config::IDS {
                    command(root, &[cmd.clone(), id.into()], "framing-views")?;
                }
                Ok(())
            } else {
                command(root, args, "framing-views")
            }
        }
        [cmd, flag, family]
            if cmd == "fixtures" && flag == "--write-manifests" && family == "streams" =>
        {
            stream_fixtures(root, true)
        }
        [cmd, family] if cmd == "fixtures" && family == "streams" => stream_fixtures(root, false),
        [cmd, id]
            if cmd == "fixtures"
                && [obu::IDS, adts::IDS]
                    .into_iter()
                    .flatten()
                    .any(|name| name == id) =>
        {
            stream_fixtures(root, false)?;
            command(root, args, "framing-views")
        }
        [cmd, flag, id] if cmd == "fixtures" && flag == "--write-manifests" && id == "nal" => {
            println!("{}", nal::fixtures(&crate::corpus::Paths::at(root), true)?);
            Ok(())
        }
        [cmd, id] if cmd == "fixtures" && (id == "nal" || nal::IDS.contains(&id.as_str())) => {
            println!("{}", nal::fixtures(&crate::corpus::Paths::at(root), false)?);
            if id == "nal" {
                for id in nal::IDS {
                    command(root, &[cmd.clone(), id.into()], "framing-views")?;
                }
                return Ok(());
            }
            command(root, args, "framing-views")
        }
        [cmd, id] if cmd == "fixtures" && id == "dts" => {
            dts::fixtures(root)?;
            for id in dts::IDS {
                command(root, &[cmd.clone(), id.into()], "framing-views")?;
            }
            Ok(())
        }
        [cmd, flag, id] if cmd == "manifest" && flag == "--record" && id == "dts" => {
            let ordered = ["dts-unpacking"]
                .into_iter()
                .chain(dts::IDS.into_iter().filter(|id| *id != "dts-unpacking"));
            for id in ordered {
                command(
                    root,
                    &[cmd.clone(), flag.clone(), id.into()],
                    "framing-views",
                )?;
            }
            Ok(())
        }
        _ => command(root, args, "framing-views"),
    }
}

pub(super) fn command(root: &Path, args: &[String], family: &str) -> Result<(), String> {
    let usage = || {
        format!(
            "usage: cargo xtask {family} fixtures [FEATURE] | manifest --record [FEATURE [--cases ID...]]"
        )
    };
    let (record, id, selected) = match args {
        [cmd, flag, id, select, cases @ ..]
            if cmd == "manifest"
                && flag == "--record"
                && select == "--cases"
                && !cases.is_empty() =>
        {
            (true, Some(id), cases)
        }
        [cmd, flag, rest @ ..] if cmd == "manifest" && flag == "--record" && rest.len() <= 1 => {
            (true, rest.first(), &[][..])
        }
        [cmd, rest @ ..] if cmd == "fixtures" && rest.len() <= 1 => (false, rest.first(), &[][..]),
        _ => return Err(usage()),
    };
    let candidate = format!("{family}-worker");
    // A contract named by its path may use any prefix worker: the recorder serves the
    // contracts whose workers have no family command of their own.
    let named = id.filter(|id| id.ends_with("/contract.json"));
    let contracts: Vec<PathBuf> = if let Some(path) = named {
        vec![root.join(path)]
    } else {
        features::discover(root)?
            .into_iter()
            .filter(|contract| {
                contract.candidate() == Some(&candidate) && id.is_none_or(|id| *id == contract.id)
            })
            .map(|contract| contract.path)
            .collect()
    };
    if contracts.is_empty() {
        return Err(format!("{family} has no matching contract"));
    }
    for path in contracts {
        let contract = json::read(&path)?;
        if named.is_none()
            && contract.get("candidate").and_then(Value::as_str) != Some(candidate.as_str())
        {
            return Err(format!("{} does not use {candidate}", path.display()));
        }
        let corpus_path = path.with_file_name("corpus.json");
        let (mut listing, _) = manifest::read(root, &corpus_path)?;
        if record {
            if contract.get("oracle").is_some() {
                if !selected.is_empty() {
                    return Err("selected recording needs a reference worker".into());
                }
                oracle_compare::record(root, &contract, &mut listing)?;
                if contract.get("id").and_then(Value::as_str) == Some("dts-unpacking") {
                    dts::decode_pins(root, &mut listing, true)?;
                }
            } else {
                record::reference_pins(
                    root,
                    &path,
                    &corpus_path,
                    &contract,
                    &mut listing,
                    selected,
                )?;
            }
            report::save_checkpoint(&corpus_path, &listing)?;
            println!("recorded {}", corpus_path.display());
        } else {
            let directory = oracle_compare::corpus_directory(root, &contract, &listing);
            let directory = directory.as_deref().ok_or("no corpus directory")?;
            for case in listing
                .get("cases")
                .and_then(Value::as_array)
                .ok_or("manifest needs cases")?
            {
                if let Some(problem) = report::input_problem(
                    directory,
                    case,
                    contract.get("worker_operation").and_then(Value::as_str),
                )? {
                    return Err(format!("{}: {problem}", corpus_path.display()));
                }
            }
            println!("verified {}", corpus_path.display());
        }
    }
    Ok(())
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

fn stream_fixtures(root: &Path, drafts: bool) -> Result<()> {
    let paths = crate::corpus::Paths::at(root);
    let directory = paths.fixtures(STREAM_DIRECTORY)?;
    let mut av1 = StreamCorpus {
        directory: directory.clone(),
        cases: Rows::default(),
    };
    obu::authored(&paths, &mut av1)?;
    obu::encoded(root, &mut av1)?;
    let mut adts = StreamCorpus {
        directory,
        cases: Rows::default(),
    };
    adts::authored(&paths, &mut adts)?;
    adts::fate(root, &mut adts)?;
    for (ids, corpus) in [(obu::IDS, av1), (adts::IDS, adts)] {
        for id in ids {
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
            let cases = Rows(cases);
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
