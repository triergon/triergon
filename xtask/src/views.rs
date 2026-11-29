//! Author, verify and record view corpora.

use std::path::{Path, PathBuf};

use crate::corpus::Paths;
use crate::harness::{features, manifest, oracle_compare, record, report};
use crate::json::{self, Value};
use crate::{
    codec_views, framing_views, isobmff_views, matroska_views, play_views, playback_views,
    subtitle_views, transport_views,
};

type R<T> = Result<T, String>;

pub const USAGE: &str = "usage: cargo xtask views FAMILY fixtures [FEATURE]
       cargo xtask views FAMILY manifest --record [FEATURE [--cases ID...]]
       cargo xtask views FAMILY author NAME [ARG...]
families: codec, framing, isobmff, matroska, play, playback, subtitle, transport
authors:
  codec      media | audio | corpus FEATURE
  framing    config | nal | streams
  isobmff    indexes | packets DIR | seek DIR
  matroska   fixtures | draft DIR
  play       seek WORKER OUTPUT | seek --record WORKER [--cases ID...]
  playback   probes
  subtitle   corpus | charset-tables ARGS | charset-differences CANDIDATE REFERENCE OUT | extraction DIR
  transport  catalogue-packets | source-signatures";

#[derive(Clone, Copy)]
pub enum Family {
    Codec,
    Framing,
    IsoBmff,
    Matroska,
    Play,
    Playback,
    Subtitle,
    Transport,
}

impl Family {
    fn parse(name: &str) -> R<Self> {
        match name {
            "codec" => Ok(Self::Codec),
            "framing" => Ok(Self::Framing),
            "isobmff" => Ok(Self::IsoBmff),
            "matroska" => Ok(Self::Matroska),
            "play" => Ok(Self::Play),
            "playback" => Ok(Self::Playback),
            "subtitle" => Ok(Self::Subtitle),
            "transport" => Ok(Self::Transport),
            _ => Err(USAGE.into()),
        }
    }

    fn candidate(self) -> &'static str {
        match self {
            Self::Codec => "codec-views-worker",
            Self::Framing => "framing-views-worker",
            Self::IsoBmff => "isobmff-views-worker",
            Self::Matroska => "matroska-views-worker",
            Self::Play => "play-views-worker",
            Self::Playback => "playback-views-worker",
            Self::Subtitle => "subtitle-views-worker",
            Self::Transport => "transport-views-worker",
        }
    }
}

pub fn main(root: &Path, args: &[String]) -> R<()> {
    let (family, args) = args.split_first().ok_or(USAGE)?;
    let family = Family::parse(family)?;
    match args {
        [command, rest @ ..] if command == "fixtures" && rest.len() <= 1 => {
            fixtures(root, family, rest.first().map(String::as_str))
        }
        [command, flag, rest @ ..] if command == "manifest" && flag == "--record" => {
            let (feature, selected) = match rest {
                [] => (None, &[][..]),
                [feature] => (Some(feature.as_str()), &[][..]),
                [feature, flag, cases @ ..] if flag == "--cases" && !cases.is_empty() => {
                    (Some(feature.as_str()), cases)
                }
                _ => return Err(USAGE.into()),
            };
            record(root, family, feature, selected)
        }
        [command, name, arguments @ ..] if command == "author" => {
            author(root, family, name, arguments)
        }
        _ => Err(USAGE.into()),
    }
}

pub(crate) fn fixtures(root: &Path, family: Family, feature: Option<&str>) -> R<()> {
    match family {
        Family::Codec => {
            if let Some(id) = feature {
                codec_views::prepare(root, id, false)?;
            }
        }
        Family::Framing => {
            if let Some(ids) = framing_views::prepare(root, feature)? {
                for id in ids {
                    compare_inputs(root, family.candidate(), Some(id), false, &[])?;
                }
                return Ok(());
            }
        }
        Family::IsoBmff => isobmff_views::prepare(root, feature)?,
        Family::Matroska => {
            matroska_views::generate(root)?;
        }
        Family::Transport => {
            transport_views::fixtures(&Paths::at(root))?;
        }
        _ => {}
    }
    compare_inputs(root, family.candidate(), feature, false, &[])
}

fn record(root: &Path, family: Family, feature: Option<&str>, selected: &[String]) -> R<()> {
    if matches!(family, Family::Framing) && feature == Some("dts") && selected.is_empty() {
        for id in framing_views::record_dts_order() {
            compare_inputs(root, family.candidate(), Some(id), true, &[])?;
        }
        return Ok(());
    }
    compare_inputs(root, family.candidate(), feature, true, selected)
}

fn author(root: &Path, family: Family, name: &str, args: &[String]) -> R<()> {
    match (family, name, args) {
        (Family::Codec, "media", []) => codec_views::prepare_media(root),
        (Family::Codec, "audio", []) => codec_views::prepare_audio(root),
        (Family::Codec, "corpus", [feature]) => codec_views::prepare(root, feature, true),
        (Family::Framing, name, []) => framing_views::author(root, name),
        (Family::IsoBmff, name, args) => isobmff_views::author(root, name, args),
        (Family::Matroska, "fixtures", []) => {
            matroska_views::generate(root).map(|s| println!("{s}"))
        }
        (Family::Matroska, "draft", [output]) => matroska_views::draft(root, &root.join(output)),
        (Family::Play, "seek", args) => play_views::seek(root, args),
        (Family::Playback, "probes", []) => playback_views::author(root),
        (Family::Subtitle, "corpus", []) => subtitle_views::prepare(root),
        (Family::Subtitle, "charset-tables", args) => subtitle_views::charset(root, args),
        (Family::Subtitle, "charset-differences", [candidate, reference, out]) => {
            crate::process::run(
                std::process::Command::new(crate::python::interpreter())
                    .arg(root.join("harness/subtitles/charset_differences.py"))
                    .args([candidate, reference, out]),
            )
        }
        (Family::Subtitle, "extraction", [output]) => subtitle_views::extraction(root, output),
        (Family::Transport, "source-signatures", []) => transport_views::author_signatures(root),
        (Family::Transport, "catalogue-packets", []) => {
            transport_views::fixtures(&Paths::at(root)).map(|s| println!("{s}"))
        }
        _ => Err(USAGE.into()),
    }
}

fn compare_inputs(
    root: &Path,
    candidate: &str,
    id: Option<&str>,
    record: bool,
    selected: &[String],
) -> R<()> {
    // A contract named by its path may use any prefix worker: the recorder serves the
    // contracts whose workers have no family command of their own.
    let named = id.filter(|id| id.ends_with("/contract.json"));
    let contracts: Vec<PathBuf> = if let Some(path) = named {
        vec![root.join(path)]
    } else {
        features::discover(root)?
            .into_iter()
            .filter(|contract| {
                contract.candidate() == Some(candidate) && id.is_none_or(|id| id == contract.id)
            })
            .map(|contract| contract.path)
            .collect()
    };
    if contracts.is_empty() {
        return Err(format!("{candidate} has no matching contract"));
    }
    for path in contracts {
        let contract = json::read(&path)?;
        if named.is_none() && contract.get("candidate").and_then(Value::as_str) != Some(candidate) {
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
                    framing_views::dts::decode_pins(root, &mut listing, true)?;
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
            manifest::save(&corpus_path, &listing)?;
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

/// Command spellings still used by the gate plan and published fixture instructions.
pub fn legacy(root: &Path, name: &str, args: &[String]) -> Option<R<()>> {
    match (name, args) {
        ("play-views", [verb, rest @ ..]) if verb == "seek" => Some(play_views::seek(root, rest)),
        ("subtitle-views", [verb, rest @ ..]) if verb == "charset-tables" => {
            Some(subtitle_views::charset(root, rest))
        }
        ("framing-views" | "transport-views", [verb, ..]) if verb == "manifest" => {
            let mut command = vec![name.trim_end_matches("-views").to_owned()];
            command.extend_from_slice(args);
            Some(main(root, &command))
        }
        _ => None,
    }
}
