//! The generators whose features commit only their pins: fonts, shaping, rasterising
//! and ASS parsing. Each generates its features' case rows from committed inputs
//! and seeds (`harness/fonts/corpus.json`, authored texts and fixtures, seeded
//! random cases), and
//! takes each case's expected work from `harness/features/<id>/pins.json`: the
//! reference's folds, written only by [`Generator::record`] and never edited by hand,
//! and, as `candidate_pins`, the candidate's folds of the cases the contract lists as
//! differing in any list of its registry, so a listed case pins both outputs. The
//! harness reads a generated manifest at `harness/features/<id>/corpus.json`; its
//! identity is the SHA-256 of the canonical JSON the generator writes. Each
//! feature's contract names when it runs ([`Gate`]).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::harness::features::{Gate, gate};
use crate::harness::manifest::canonical;
use crate::json::{self, Value};

type R<T> = Result<T, String>;

/// A generator of generated-manifest features.
pub struct Generator {
    /// The `cargo xtask` command of the generator.
    pub command: &'static str,
    /// `cargo xtask COMMAND ARGS` for the generator's own subcommands: every one but
    /// `compare`, which runs [`Generator::reports`].
    pub main: fn(&Path, &[String]) -> R<()>,
    /// Candidate worker named by this generator's feature contracts.
    pub candidate: &'static str,
    /// The original reference and the note used for its pin files.
    pub pin_note: (&'static str, &'static str),
    /// Where `COMMAND compare` reports and `COMMAND manifest` writes by default.
    pub report_directory: &'static str,
    pub manifest_directory: &'static str,
    /// The files case rows are generated from, besides the pins.
    pub row_sources: &'static [&'static str],
    /// The case rows of a feature, without expected work, in case order.
    pub rows: fn(&Path, &str) -> R<Vec<Value>>,
    /// The manifest's note of a feature.
    pub note: fn(&str) -> &'static str,
    /// The directory, relative to the root, that a feature's case files are in.
    pub directory: fn(&str) -> &'static str,
    /// Writes generated input files that differ from what is on disk.
    pub write_inputs: fn(&Path) -> R<()>,
    /// Checks of the generator's generator inputs beyond the pins.
    pub check_inputs: fn(&Path) -> Vec<String>,
    /// The cases `cargo xtask check` mutates for one fuzz round, by feature.
    pub smoke: &'static [(&'static str, &'static [&'static str])],
}

pub const GENERATORS: [&Generator; 4] = [
    &crate::fonts::GENERATOR,
    &crate::shape::GENERATOR,
    &crate::raster::GENERATOR,
    &crate::ass::GENERATOR,
];

/// No generated input files, or nothing more to check.
pub fn no_inputs(_root: &Path) -> R<()> {
    Ok(())
}

pub fn no_checks(_root: &Path) -> Vec<String> {
    Vec::new()
}

/// The generator selected by a registered feature's candidate worker.
pub fn for_contract(contract: &Value) -> Option<&'static Generator> {
    let candidate = contract.get("candidate").and_then(Value::as_str)?;
    GENERATORS
        .into_iter()
        .find(|generator| generator.candidate == candidate)
}

/// The manifest `COMMAND manifest` writes at `path` (its manifest directory's
/// `<id>/corpus.json`), built as it builds it; none when no generator writes there.
pub fn written(root: &Path, path: &Path) -> Option<R<Value>> {
    GENERATORS.into_iter().find_map(|generator| {
        let rest = path
            .strip_prefix(root.join(generator.manifest_directory))
            .ok()?;
        let mut parts = rest.iter();
        let id = parts.next()?.to_str()?;
        (parts.next()? == "corpus.json" && parts.next().is_none())
            .then(|| generator.manifest(root, id))
    })
}

fn pins_path(root: &Path, id: &str) -> PathBuf {
    root.join("harness/features").join(id).join("pins.json")
}

fn contract_path(root: &Path, id: &str) -> PathBuf {
    root.join("harness/features").join(id).join("contract.json")
}

/// The contract of feature `id`.
fn contract(root: &Path, id: &str) -> R<Value> {
    json::read(&contract_path(root, id))
}

fn required_gate(root: &Path, id: &str) -> R<Gate> {
    gate(id, &contract(root, id)?)?.ok_or_else(|| format!("{id}: missing gate"))
}

fn reference_name<'a>(document: &'a Value, feature: &str) -> R<&'a str> {
    document
        .get("reference")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{feature}: no reference worker"))
}

/// The candidate pins of `id`: case id to the candidate's work (per target in a
/// feature pinned per target), for the cases its contract lists as open.
fn candidate_pins(root: &Path, id: &str) -> R<Vec<(String, Value)>> {
    match json::read(&pins_path(root, id))?.get(CANDIDATE_PINS) {
        None => Ok(Vec::new()),
        Some(Value::Object(pins)) => Ok(pins.clone()),
        Some(_) => Err(format!("{id}: {CANDIDATE_PINS} is not keyed by case")),
    }
}

/// The pin file's key for the candidate's folds of the listed cases.
const CANDIDATE_PINS: &str = "candidate_pins";

/// The pins of `id`: case id to expected work.
fn pins(root: &Path, id: &str) -> R<Vec<(String, Value)>> {
    let path = pins_path(root, id);
    let document = json::read(&path)?;
    let contract = contract(root, id)?;
    if document.get("reference").and_then(Value::as_str) != Some(reference_name(&contract, id)?) {
        return Err(format!(
            "{}: pin reference differs from the feature contract",
            path.display()
        ));
    }
    match document.get("pins") {
        Some(Value::Object(pins)) => Ok(pins.clone()),
        _ => Err(format!("{}: no pins", path.display())),
    }
}

impl Generator {
    pub fn features(&self, root: &Path) -> R<Vec<String>> {
        let mut contracts = crate::harness::features::discover(root)?;
        contracts.sort_by_key(|contract| contract.compare_order);
        Ok(contracts
            .into_iter()
            .filter(|contract| contract.generated() && contract.candidate() == Some(self.candidate))
            .map(|contract| contract.id)
            .collect())
    }

    /// The feature's case and pin sources, in the order its contract gives.
    fn sources(&self, root: &Path, id: &str) -> R<Vec<String>> {
        let document = contract(root, id)?;
        if for_contract(&document).map(|generator| generator.candidate) != Some(self.candidate) {
            return Err(format!("{id}: not a {} feature", self.command));
        }
        let Some(named) = document.get("cases_from") else {
            return Ok(vec![id.to_owned()]);
        };
        let named = named
            .as_array()
            .filter(|named| !named.is_empty())
            .ok_or_else(|| format!("{id}: cases_from is not a list of features"))?;
        named
            .iter()
            .map(|name| {
                let source = name
                    .as_str()
                    .filter(|name| {
                        !name.is_empty()
                            && name
                                .bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    })
                    .ok_or_else(|| format!("{id}: invalid cases_from feature"))?;
                let document = contract(root, source)?;
                if source == id
                    || for_contract(&document).map(|generator| generator.candidate)
                        != Some(self.candidate)
                {
                    return Err(format!(
                        "{id}: cases_from: {source} is not another {} feature",
                        self.command
                    ));
                }
                if document.get("cases_from").is_some() {
                    return Err(format!(
                        "{id}: cases_from: {source} takes its cases from other features"
                    ));
                }
                if (self.directory)(source) != (self.directory)(id) {
                    return Err(format!(
                        "{id}: cases_from: {source} has another case directory"
                    ));
                }
                Ok(source.to_owned())
            })
            .collect()
    }

    /// The files feature `id`'s manifest is generated from besides its contract:
    /// the pins it takes and the generator's row sources, relative to the root. A
    /// feature whose contract cannot be read is listed with its own pins.
    pub fn inputs(&self, root: &Path, id: &str) -> Vec<String> {
        let pinned = self
            .sources(root, id)
            .unwrap_or_else(|_| vec![id.to_owned()]);
        let mut files: Vec<String> = pinned
            .into_iter()
            .map(|feature| format!("harness/features/{feature}/pins.json"))
            .collect();
        files.extend(self.row_sources.iter().map(|&source| source.to_owned()));
        files
    }

    /// The generated manifest of feature `id`: the rows of its sources with their
    /// pinned work (see [`Generator::sources`]). The case ids and the pinned ids must
    /// match exactly.
    pub fn manifest(&self, root: &Path, id: &str) -> R<Value> {
        let (expected, candidate) = if pinned_per_target(&contract(root, id)?) {
            (EXPECTED_BY_TARGET, "candidate_expected_by_target")
        } else {
            ("expected", "candidate_expected")
        };
        let (mut rows, mut pinned, mut candidates) = (Vec::new(), Vec::new(), Vec::new());
        for source in self.sources(root, id)? {
            rows.extend((self.rows)(root, &source)?);
            pinned.extend(pins(root, &source)?);
            candidates.extend(candidate_pins(root, &source)?);
        }
        if rows.len() != pinned.len() {
            return Err(format!(
                "{id}: {} cases but {} pins; re-record them",
                rows.len(),
                pinned.len()
            ));
        }
        let mut cases = Vec::new();
        for (row, (pin, work)) in rows.into_iter().zip(pinned) {
            let case = row.get("id").and_then(Value::as_str).unwrap_or_default();
            if case != pin {
                return Err(format!(
                    "{id}: case {case} is pinned as {pin}; re-record them"
                ));
            }
            let Value::Object(mut fields) = row else {
                return Err(format!("{id}: a case row is not an object"));
            };
            fields.push((expected.into(), work));
            if let Some((_, work)) = candidates.iter().find(|(listed, _)| *listed == pin) {
                fields.push((candidate.into(), work.clone()));
            }
            cases.push(Value::Object(fields));
        }
        Ok(Value::object([
            ("schema", Value::int(1)),
            ("note", Value::str((self.note)(id))),
            ("directory", Value::str((self.directory)(id))),
            ("cases", Value::Array(cases)),
        ]))
    }

    /// The pin file holding `pins` and the listed cases' `candidates` in case order.
    fn pin_file(
        &self,
        reference: &str,
        document: &Value,
        pins: Vec<(String, Value)>,
        candidates: Vec<(String, Value)>,
    ) -> Value {
        let (original_reference, original_note) = self.pin_note;
        let note = match document.get("pin_note").and_then(Value::as_str) {
            Some(note) => note.to_owned(),
            None if reference == original_reference => original_note.to_owned(),
            None => format!(
                "Folds recorded with {reference} by `cargo xtask {} manifest --record`.",
                self.command
            ),
        };
        let mut file = vec![
            ("schema", Value::int(1)),
            ("reference", Value::str(reference)),
            ("note", Value::str(note)),
            ("pins", Value::Object(pins)),
        ];
        if !candidates.is_empty() {
            file.push((CANDIDATE_PINS, Value::Object(candidates)));
        }
        Value::object(file)
    }

    /// Every registered feature has a gate and its generated manifest builds. A
    /// feature with its own cases has a pin file exactly as [`Generator::record`]
    /// writes it; one that takes another's (`cases_from`) is diagnostic and has
    /// none. Pins are always recorded with the `worker_operation` the harness
    /// runs, so no contract names another operation for them.
    pub fn check(&self, root: &Path) -> Vec<String> {
        let features = match self.features(root) {
            Ok(features) if features.is_empty() => return Vec::new(),
            Ok(features) => features,
            Err(error) => return vec![error],
        };
        let mut errors = (self.check_inputs)(root);
        for id in features {
            let feature = id.as_str();
            let document = match contract(root, feature) {
                Ok(document) => document,
                Err(error) => {
                    errors.push(error);
                    continue;
                }
            };
            let gate = gate(feature, &document)
                .and_then(|value| value.ok_or_else(|| format!("{feature}: missing gate")));
            if let Err(error) = &gate {
                errors.push(error.clone());
            }
            if document.get("pin_operation").is_some() {
                errors.push(format!(
                    "{feature}: pins are recorded with worker_operation; \
                     name the features whose pins apply in cases_from"
                ));
            }
            let manifest = match self.manifest(root, feature) {
                Ok(manifest) => manifest,
                Err(error) => {
                    errors.push(error);
                    continue;
                }
            };
            errors.extend(target_pins(root, feature));
            let path = pins_path(root, feature);
            if self.sources(root, feature).is_ok_and(|s| s != [feature]) {
                if gate.is_ok_and(|gate| gate != Gate::Diagnostic) {
                    errors.push(format!(
                        "{feature}: it takes its cases and pins from cases_from, \
                         so its gate is diagnostic"
                    ));
                }
                if path.exists() {
                    errors.push(format!(
                        "{}: {feature} takes its pins from cases_from",
                        path.display()
                    ));
                }
                continue;
            }
            let reference = match reference_name(&document, feature) {
                Ok(reference) => reference,
                Err(error) => {
                    errors.push(error);
                    continue;
                }
            };
            let committed = std::fs::read_to_string(&path).unwrap_or_default();
            errors.extend(candidate_pin_errors(root, feature, &document, &manifest));
            match pins(root, feature).and_then(|pins| {
                let candidates = candidate_pins(root, feature)?;
                Ok(canonical(
                    &self.pin_file(reference, &document, pins, candidates),
                ))
            }) {
                Ok(text) if text == committed => {}
                _ => errors.push(format!(
                    "{}: not in the form `cargo xtask {} manifest --record` writes",
                    path.display(),
                    self.command
                )),
            }
        }
        errors
    }

    /// Re-records the pins of every feature with its own cases from the built
    /// reference, running each case's `worker_operation` fold. A feature pinned
    /// per target gets this host's entries, if the host's target is one of its
    /// `required_targets`, and keeps the other targets'.
    pub fn record(&self, root: &Path) -> R<()> {
        let identity = json::read(&root.join("target/harness/identity.json"))?;
        let candidate = std::cell::OnceCell::new();
        self.record_with(
            root,
            &crate::harness::report::gate_target()?,
            false,
            || {
                candidate
                    .get_or_init(|| built_candidate(root, &identity, self.candidate))
                    .clone()
                    .map(Some)
            },
            |name| {
                let reference = crate::harness::comparison::reference_named(&identity, name)?;
                let path = reference
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("{name}: no built reference path"))?;
                let worker = root.join(path);
                let built = crate::sha256::file_hex(&worker)
                    .map_err(|e| format!("{}: {e}", worker.display()))?;
                if reference.get("sha256").and_then(Value::as_str) != Some(built.as_str()) {
                    return Err(format!(
                        "the {name} reference changed since build-workers; rebuild"
                    ));
                }
                Ok(worker)
            },
        )
    }

    /// Resolve each selected feature's reference before recording any pins. The
    /// candidate, resolved only when a feature lists a case open on `target`, folds
    /// those cases; without one (`None`) the earlier candidate pins of `target` stay.
    fn record_with(
        &self,
        root: &Path,
        target: &str,
        per_target_only: bool,
        mut candidate_for: impl FnMut() -> R<Option<PathBuf>>,
        mut worker_for: impl FnMut(&str) -> R<PathBuf>,
    ) -> R<()> {
        (self.write_inputs)(root)?;
        let mut selected = Vec::new();
        for id in self.features(root)? {
            let feature = id.as_str();
            let sources = self.sources(root, feature)?;
            if sources != [feature] {
                println!("{feature}: the pins of {}", sources.join(", "));
                continue;
            }
            let contract = contract(root, feature)?;
            let per_target = pinned_per_target(&contract);
            if per_target_only && !per_target {
                println!("{feature}: pinned for every target; recorded with the build identity");
                continue;
            }
            if per_target && !targets(&contract, "required_targets").contains(&target) {
                println!("{feature}: pinned per target, and {target} is not one of its targets");
                continue;
            }
            let worker = worker_for(reference_name(&contract, feature)?)?;
            selected.push((id, contract, per_target, worker));
        }
        for (id, contract, per_target, worker) in selected {
            let feature = id.as_str();
            let reference = reference_name(&contract, feature)?;
            let prefix = contract
                .get("worker_operation")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("{feature}: no worker_operation"))?;
            let rows = (self.rows)(root, feature)?;
            let directory = root.join((self.directory)(feature));
            let folds = fold_all(&worker, &format!("{prefix}fold"), &directory, &rows)?;
            let listing = Value::object([("cases", Value::Array(rows.clone()))]);
            let open = crate::harness::report::open_cases(&contract, &listing, target)?;
            let listed: Vec<Value> = rows
                .iter()
                .filter(|row| {
                    let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
                    open.iter().any(|open| open == id)
                })
                .cloned()
                .collect();
            let candidate = if listed.is_empty() {
                None
            } else {
                candidate_for()?
            };
            let observed = match &candidate {
                Some(candidate) => {
                    fold_all(candidate, &format!("{prefix}fold"), &directory, &listed)?
                }
                None => Vec::new(),
            };
            // A feature pinned per target keeps the other targets' pins, so a
            // pin file it cannot read is an error, not an empty one.
            let earlier = if per_target && pins_path(root, feature).exists() {
                pins(root, feature)?
            } else {
                Vec::new()
            };
            let mut pinned = Vec::new();
            for (row, fold) in rows.iter().zip(folds) {
                let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
                if !per_target {
                    pinned.push((id.to_owned(), fold));
                    continue;
                }
                let mut by_target: Vec<(String, Value)> =
                    match earlier.iter().find(|(case, _)| case == id) {
                        None => Vec::new(),
                        Some((_, Value::Object(pins)))
                            if pins
                                .iter()
                                .all(|(_, fold)| matches!(fold, Value::Object(_))) =>
                        {
                            pins.clone()
                        }
                        Some(_) => {
                            return Err(format!("{feature}: {id} is not pinned per target"));
                        }
                    };
                by_target.retain(|(t, _)| t != target);
                if !unpinned(&contract, id).iter().any(|(t, _)| *t == target) {
                    by_target.push((target.to_owned(), fold));
                }
                by_target.sort_by(|a, b| a.0.cmp(&b.0));
                pinned.push((id.to_owned(), Value::Object(by_target)));
            }
            let earlier_candidates = if pins_path(root, feature).exists() {
                candidate_pins(root, feature)?
            } else {
                Vec::new()
            };
            let candidates = candidate_folds(
                &rows,
                (&pinned, per_target.then_some(target)),
                (&listed, &observed, candidate.is_some()),
                earlier_candidates,
            )
            .map_err(|error| format!("{feature}: {error}"))?;
            json::write(
                &pins_path(root, feature),
                &self.pin_file(reference, &contract, pinned, candidates),
            )?;
            let scope = if per_target {
                format!(" for {target}")
            } else {
                String::new()
            };
            println!("{feature}: {} pins recorded{scope}", rows.len());
        }
        Ok(())
    }

    /// Records the candidate's side of listed comparisons against existing reference pins.
    fn record_candidate(&self, root: &Path, feature: &str, target: &str, worker: &Path) -> R<()> {
        if !self.features(root)?.iter().any(|id| id == feature)
            || self.sources(root, feature)? != [feature]
        {
            return Err(format!("{feature}: no independent pins for this generator"));
        }
        let contract = contract(root, feature)?;
        if !targets(&contract, "required_targets").contains(&target) {
            return Err(format!("{feature}: {target} is not a required target"));
        }
        (self.write_inputs)(root)?;
        let rows = (self.rows)(root, feature)?;
        let listing = Value::object([("cases", Value::Array(rows.clone()))]);
        let open = crate::harness::report::open_cases(&contract, &listing, target)?;
        if open.is_empty() {
            return Err(format!("{feature}: no listed cases on {target}"));
        }
        let per_target = pinned_per_target(&contract).then_some(target);
        let reference = pins(root, feature)?;
        for case in &open {
            let pin = reference.iter().find(|(id, _)| id == case);
            if pin
                .and_then(|(_, pin)| per_target.map_or(Some(pin), |t| pin.get(t)))
                .is_none()
            {
                return Err(format!(
                    "{feature}: {case} has no reference pin on {target}"
                ));
            }
        }
        let listed: Vec<Value> = rows
            .into_iter()
            .filter(|row| {
                row.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| open.iter().any(|case| case == id))
            })
            .collect();
        let prefix = contract
            .get("worker_operation")
            .and_then(Value::as_str)
            .ok_or("no worker_operation")?;
        let observed = fold_all(
            worker,
            &format!("{prefix}fold"),
            &root.join((self.directory)(feature)),
            &listed,
        )?;
        let earlier = candidate_pins(root, feature)?;
        let recorded = candidate_folds(
            &listed,
            (&reference, per_target),
            (&listed, &observed, true),
            earlier.clone(),
        )?;
        let mut candidates: std::collections::BTreeMap<_, _> = earlier.into_iter().collect();
        candidates.extend(recorded);
        json::write(
            &pins_path(root, feature),
            &self.pin_file(
                reference_name(&contract, feature)?,
                &contract,
                reference,
                candidates.into_iter().collect(),
            ),
        )?;
        println!(
            "{feature}: {} candidate pins recorded for {target}",
            listed.len()
        );
        Ok(())
    }

    /// Writes the generated inputs and every manifest to
    /// `directory/<id>/corpus.json` for reading.
    pub fn write(&self, root: &Path, directory: &Path) -> R<()> {
        (self.write_inputs)(root)?;
        for id in self.features(root)? {
            let feature = id.as_str();
            let path = directory.join(feature).join("corpus.json");
            let manifest = self.manifest(root, feature)?;
            let cases = manifest
                .get("cases")
                .and_then(Value::as_array)
                .map_or(0, <[_]>::len);
            json::write(&path, &manifest)?;
            println!("{}: {cases} cases", path.display());
        }
        Ok(())
    }

    /// `COMMAND manifest [--record [--target TARGET --reference-worker PATH]]
    /// [--output DIR]`. With a target and a worker, only the features pinned per
    /// target are recorded, on a target where `build-workers` cannot run.
    pub fn manifest_command(&self, root: &Path, args: &[String], usage: &str) -> R<()> {
        if let [mode, feature, target_flag, target, worker_flag, worker] = args
            && mode == "--record-candidate"
            && target_flag == "--target"
            && worker_flag == "--candidate-worker"
        {
            return self.record_candidate(root, feature, target, Path::new(worker));
        }
        let (mut record, mut output) = (false, root.join(self.manifest_directory));
        let (mut target, mut worker, mut candidate) = (None, None, None);
        let mut rest = args.iter();
        while let Some(flag) = rest.next() {
            match flag.as_str() {
                "--record" => record = true,
                "--output" => output = PathBuf::from(rest.next().ok_or(usage)?),
                "--target" => target = Some(rest.next().ok_or(usage)?.clone()),
                "--reference-worker" => worker = Some(PathBuf::from(rest.next().ok_or(usage)?)),
                "--candidate-worker" => {
                    candidate = Some(PathBuf::from(rest.next().ok_or(usage)?));
                }
                _ => return Err(usage.into()),
            }
        }
        match (record, target, worker) {
            (true, None, None) => self.record(root)?,
            (true, Some(target), Some(worker)) => {
                let mut reference = None;
                let candidate: R<Option<PathBuf>> = Ok(candidate);
                self.record_with(
                    root,
                    &target,
                    true,
                    || candidate.clone(),
                    |name| {
                        if reference.get_or_insert_with(|| name.to_owned()) != name {
                            return Err(
                                "the selected features use different reference workers".into()
                            );
                        }
                        Ok(worker.clone())
                    },
                )?;
            }
            (false, None, None) => {}
            _ => return Err(usage.into()),
        }
        self.write(root, &output)
    }

    /// The `cargo xtask report` arguments `COMMAND compare ARGS` stands for, one
    /// list per feature selected by its contract's gate: the required features,
    /// with `--all` also those run on demand, with `--diagnostic` the diagnostic
    /// ones only, and with both every feature, in either order.
    pub fn reports(&self, root: &Path, args: &[String]) -> R<Vec<Vec<String>>> {
        let (mut all, mut diagnostic) = (false, false);
        let mut output = PathBuf::from(self.report_directory);
        let mut options = Vec::new();
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            match (arg.as_str(), rest.clone().next()) {
                ("--all", _) => all = true,
                ("--diagnostic", _) => diagnostic = true,
                ("--output", Some(value)) => {
                    output = PathBuf::from(value);
                    rest.next();
                }
                _ => options.push(arg.clone()),
            }
        }
        let selected = |gate| match gate {
            Gate::Required => all || !diagnostic,
            Gate::OnDemand => all,
            Gate::Diagnostic => diagnostic,
        };
        let mut reports = Vec::new();
        for id in self.features(root)? {
            let feature = id.as_str();
            if !selected(required_gate(root, feature)?) {
                continue;
            }
            let path = |file: &str| format!("harness/features/{feature}/{file}.json");
            let mut list = vec![
                "--contract".to_owned(),
                path("contract"),
                "--manifest".to_owned(),
                path("corpus"),
                "--output".to_owned(),
                output.join(feature).display().to_string(),
            ];
            list.extend(options.iter().cloned());
            reports.push(list);
        }
        if reports.is_empty() && !diagnostic {
            return Err(format!("{}: no required feature contracts", self.command));
        }
        Ok(reports)
    }
}

/// The build identity's candidate worker `name`, checked by its hash alone: a recorder
/// runs right after `build-workers` and then rewrites the manifests and pins the
/// identity's source graph binds, so the next `build-workers` binds the new pins.
pub(crate) fn built_candidate(root: &Path, identity: &Value, name: &str) -> R<PathBuf> {
    let record = identity
        .get("additional_candidates")
        .and_then(|candidates| candidates.get(name))
        .ok_or_else(|| format!("{name} is not in the build identity; build it"))?;
    let path = root
        .join(crate::harness::gate_build::release_dir()?)
        .join(name);
    let built = crate::files::sha256(&path)?;
    if record.get("sha256").and_then(Value::as_str) != Some(built.as_str()) {
        return Err(format!("{name} changed since build-workers; rebuild"));
    }
    Ok(path)
}

/// The candidate pins after one recording on a target: for each listed row its
/// `observed` fold (per target, keeping the other targets' entries), for every other
/// row none (per target, this target's entry dropped). Without a candidate run
/// (`ran` false) this target's earlier entries stay. A listed fold equal to the
/// reference's is an error: the case must leave the list.
fn candidate_folds(
    rows: &[Value],
    (pinned, target): (&[(String, Value)], Option<&str>),
    (listed, observed, ran): (&[Value], &[Value], bool),
    earlier: Vec<(String, Value)>,
) -> R<Vec<(String, Value)>> {
    let id = |row: &Value| {
        row.get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let mut candidates = Vec::new();
    for row in rows {
        let case = id(row);
        let fold = listed
            .iter()
            .position(|listed| id(listed) == case)
            .and_then(|at| observed.get(at));
        let reference = pinned
            .iter()
            .find(|(pinned, _)| *pinned == case)
            .map(|(_, work)| match target {
                Some(target) => work.get(target),
                None => Some(work),
            });
        if let (Some(fold), Some(Some(reference))) = (fold, reference) {
            let mut reference = reference.clone();
            if let Value::Object(fields) = &mut reference {
                fields.retain(|(key, _)| key != HOST_DEPENDENT);
            }
            if crate::harness::diff::equal(fold, &reference) {
                return Err(format!(
                    "{case} is listed as open, but the candidate's fold equals the reference's"
                ));
            }
        }
        let Some(target) = target else {
            if let Some(fold) = fold {
                candidates.push((case, fold.clone()));
            }
            continue;
        };
        let mut by_target = match earlier.iter().find(|(earlier, _)| *earlier == case) {
            Some((_, Value::Object(by_target))) => by_target.clone(),
            Some(_) => return Err(format!("{case}: its candidate pin is not keyed by target")),
            None => Vec::new(),
        };
        if ran {
            by_target.retain(|(t, _)| t != target);
            if let Some(fold) = fold {
                by_target.push((target.to_owned(), fold.clone()));
            }
        }
        by_target.sort_by(|a, b| a.0.cmp(&b.0));
        if !by_target.is_empty() {
            candidates.push((case, Value::Object(by_target)));
        }
    }
    Ok(candidates)
}

/// A candidate pin is only for a case the contract lists as open on each target it
/// is recorded for, among the cases of the feature's generated `manifest`.
fn candidate_pin_errors(
    root: &Path,
    feature: &str,
    document: &Value,
    manifest: &Value,
) -> Vec<String> {
    let Ok(candidates) = candidate_pins(root, feature) else {
        return vec![format!("{feature}: unreadable {CANDIDATE_PINS}")];
    };
    let open_on = |case: &str, target: &str| {
        crate::harness::report::open_cases(document, manifest, target)
            .is_ok_and(|open| open.iter().any(|open| open == case))
    };
    let mut errors = Vec::new();
    for (case, pin) in &candidates {
        let listed = match (pinned_per_target(document), pin) {
            (true, Value::Object(by_target)) => {
                by_target.iter().all(|(target, _)| open_on(case, target))
            }
            (true, _) => false,
            (false, _) => crate::gate::TARGETS
                .iter()
                .any(|target| open_on(case, target)),
        };
        if !listed {
            errors.push(format!(
                "{feature}: {case} has a candidate pin where it is not listed as open"
            ));
        }
    }
    errors
}

/// The reference's `{packets, bytes, digest}` for every row, run in parallel.
fn fold_all(worker: &Path, mode: &str, directory: &Path, rows: &[Value]) -> R<Vec<Value>> {
    let results: Mutex<Vec<Option<R<Value>>>> = Mutex::new(vec![None; rows.len()]);
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    let Some(row) = rows.get(at) else { break };
                    let result = fold(worker, mode, directory, row);
                    results.lock().expect("results")[at] = Some(result);
                }
            });
        }
    });
    results
        .into_inner()
        .expect("results")
        .into_iter()
        .map(|r| r.unwrap_or_else(|| Err("not run".into())))
        .collect()
}

fn fold(worker: &Path, mode: &str, directory: &Path, row: &Value) -> R<Value> {
    let file = row.get("file").and_then(Value::as_str).unwrap_or_default();
    let arguments = row
        .get("arguments")
        .and_then(Value::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str);
    let output = Command::new(worker)
        .arg(mode)
        .arg(directory.join(file))
        .args(arguments)
        .output()
        .map_err(|e| format!("{}: {e}", worker.display()))?;
    let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    if !output.status.success() {
        return Err(format!("{id}: the reference failed: {}", output.status));
    }
    let data =
        json::parse(&String::from_utf8_lossy(&output.stdout)).map_err(|e| format!("{id}: {e}"))?;
    let mut pin: Vec<(&str, Value)> = ["packets", "bytes", "digest"]
        .map(|key| (key, data.get(key).cloned().unwrap_or(Value::Null)))
        .into();
    if host_dependent(&data) {
        pin.push((HOST_DEPENDENT, Value::Bool(true)));
    }
    Ok(Value::object(pin))
}

/// The flag a reference adds to a fold, and its pin keeps, when the case's
/// result went through a step C leaves to the host; a contract declares it
/// when its feature holds such cases.
pub const HOST_DEPENDENT: &str = "host_dependent";

/// Whether a fold, pin or contract carries [`HOST_DEPENDENT`].
pub fn host_dependent(value: &Value) -> bool {
    value.get(HOST_DEPENDENT) == Some(&Value::Bool(true))
}

/// The manifest field of a case pinned per target: its pins keyed by target.
pub const EXPECTED_BY_TARGET: &str = "expected_by_target";

/// Whether a contract pins its cases per target (`pinned_per_target`).
pub fn pinned_per_target(contract: &Value) -> bool {
    contract.get("pinned_per_target") == Some(&Value::Bool(true))
}

/// The target triples a contract lists under `key`.
fn targets<'a>(contract: &'a Value, key: &str) -> Vec<&'a str> {
    contract
        .get(key)
        .and_then(Value::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .collect()
}

/// The targets case `id` is not pinned for, each with its contract's reason
/// (`unpinned_targets`).
pub fn unpinned<'a>(contract: &'a Value, id: &str) -> Vec<(&'a str, &'a str)> {
    let entries = contract
        .get("unpinned_targets")
        .and_then(Value::as_array)
        .unwrap_or_default();
    entries
        .iter()
        .filter(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
        .flat_map(|entry| {
            let reason = entry
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default();
            targets(entry, "targets")
                .into_iter()
                .map(move |t| (t, reason))
        })
        .collect()
}

/// A feature pinned per target has, for each case, a pin on each of its
/// `required_targets` but those `unpinned_targets` names, and holds only cases
/// whose result differs by target: unpinned somewhere, flagged by the reference
/// ([`HOST_DEPENDENT`]), or pinned differently. Every other feature has one pin
/// per case, which no reference flags.
fn target_pins(root: &Path, feature: &str) -> Vec<String> {
    let Ok(document) = contract(root, feature) else {
        return Vec::new();
    };
    let per_target = pinned_per_target(&document);
    let required = targets(&document, "required_targets");
    let pinned = pins(root, feature).unwrap_or_default();
    let mut errors = Vec::new();
    if !per_target && document.get("unpinned_targets").is_some() {
        errors.push(format!(
            "{feature}: unpinned_targets needs pinned_per_target"
        ));
    }
    for entry in document
        .get("unpinned_targets")
        .and_then(Value::as_array)
        .unwrap_or_default()
    {
        let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
        let listed = targets(entry, "targets");
        if !pinned.iter().any(|(case, _)| case == id)
            || listed.is_empty()
            || listed.iter().any(|t| !required.contains(t))
            || entry
                .get("reason")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
        {
            errors.push(format!(
                "{feature}: unpinned_targets: {id} needs a case, required targets and a reason"
            ));
        }
    }
    // An open case scoped to targets is compared there: it names some of the
    // required targets, and in a feature pinned per target, ones it has pins for.
    for entry in document
        .get("open_cases")
        .and_then(Value::as_array)
        .unwrap_or_default()
    {
        let Some(listed) = entry.get("targets") else {
            continue;
        };
        let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
        let scope = targets(entry, "targets");
        let skipped = unpinned(&document, id);
        let compared = |t: &&str| required.contains(t) && !skipped.iter().any(|(u, _)| u == t);
        let complete = listed
            .as_array()
            .is_some_and(|all| all.len() == scope.len());
        if scope.is_empty() || !complete || !scope.iter().all(compared) {
            errors.push(format!(
                "{feature}: open case {id}: its targets must be required targets it is pinned for"
            ));
        }
    }
    for (case, pin) in &pinned {
        if !per_target {
            if pin.get("packets").is_none() {
                errors.push(format!(
                    "{feature}: {case} is pinned per target; its contract is not"
                ));
            } else if host_dependent(pin) {
                errors.push(format!(
                    "{feature}: the reference flags {case}; pin it per target in a feature \
                     whose contract says pinned_per_target"
                ));
            }
            continue;
        }
        let Value::Object(by_target) = pin else {
            errors.push(format!("{feature}: {case} is not pinned per target"));
            continue;
        };
        let skipped: Vec<&str> = unpinned(&document, case).iter().map(|(t, _)| *t).collect();
        let mut wanted: Vec<&str> = required
            .iter()
            .copied()
            .filter(|t| !skipped.contains(t))
            .collect();
        wanted.sort_unstable();
        let have: Vec<&str> = by_target.iter().map(|(t, _)| t.as_str()).collect();
        if have != wanted {
            errors.push(format!(
                "{feature}: {case} is pinned for {} but needs {}; record it on each target",
                have.join(", "),
                wanted.join(", ")
            ));
        }
        if by_target
            .iter()
            .any(|(_, fold)| fold.get("packets").is_none())
        {
            errors.push(format!(
                "{feature}: {case} has a target pin that is not a fold"
            ));
        }
        let folds: Vec<&Value> = by_target.iter().map(|(_, fold)| fold).collect();
        let alike = folds
            .windows(2)
            .all(|pair| crate::harness::diff::equal(pair[0], pair[1]));
        if skipped.is_empty() && alike && !folds.iter().any(|fold| host_dependent(fold)) {
            errors.push(format!(
                "{feature}: {case} is the same on every target; \
                 it belongs in a feature pinned for every target"
            ));
        }
    }
    errors
}

#[cfg(test)]
mod tests;
