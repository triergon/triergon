//! Read the observations that become reference and candidate pins.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use crate::json::{self, Value};

use super::{oracle_compare, report, worker};

type Result<T, E = String> = std::result::Result<T, E>;

/// Runs one fold and reads its observation, preserving the input in failures.
pub(crate) fn observation(
    command: &[OsString],
    root: Option<&Path>,
    timeout: Duration,
) -> Result<Value> {
    let binary = Path::new(&command[0]);
    let result = worker::run_in(command, &[], root, timeout)?
        .ok_or_else(|| format!("{} timed out", binary.display()))?;
    if result.code != 0 {
        return Err(format!(
            "{} {}: {}",
            binary.display(),
            command[2].to_string_lossy(),
            String::from_utf8_lossy(&result.stderr)
        ));
    }
    let text = std::str::from_utf8(&result.stdout).map_err(|error| error.to_string())?;
    json::parse_observations(text).map_err(|error| error.to_string())
}

/// Records each case's reference fold as `expected` and, for every case the contract
/// lists on this target in any list of its registry, the candidate's fold as
/// `candidate_expected`, so that a listed case pins both outputs of its difference
/// and not only that one exists. A case that is not listed keeps no candidate pin;
/// a refusal, or a case not comparable with the reference, keeps no reference pin
/// and its reference is not run. A contract pinned per target records this host's entries of
/// `expected_by_target` and `candidate_expected_by_target` and keeps the other
/// targets'; a reference fold that went through a step C leaves to the target keeps
/// its flag.
pub(crate) fn reference_pins(
    root: &Path,
    contract_path: &Path,
    manifest_path: &Path,
    contract: &Value,
    listing: &mut Value,
    selected: &[String],
) -> Result<(), String> {
    let target = report::gate_target()?;
    let per_target = crate::generators::pinned_per_target(contract).then_some(target.as_str());
    let directory = oracle_compare::corpus_directory(root, contract, listing);
    let feature =
        report::PrefixFeature::load(root, contract_path, manifest_path, directory.as_deref())?;
    let identity = json::read(&root.join("target/harness/identity.json"))?;
    let reference = feature.reference_worker(root, &identity)?;
    let open = report::open(contract, listing, &target)?;
    let candidate = if open.ids().is_empty() {
        None
    } else {
        Some(crate::generators::built_candidate(
            root,
            &identity,
            &feature.candidate,
        )?)
    };
    let operation = contract.text("operation")?;
    let timeout = worker::contract_parity_timeout(contract)?;
    let fold = |binary: &Path,
                prefix: &str,
                case: &Value,
                listed: Option<&crate::harness::registry::Case>|
     -> Result<Value> {
        use crate::harness::fold_refusal::{DIAGNOSTICS, REQUEST, diagnostics, result_diagnostic};

        let input = feature.verified_input(case)?;
        let mut command = vec![
            binary.as_os_str().to_owned(),
            format!("{prefix}fold").into(),
            input.into(),
        ];
        command.extend(report::resolved_case_arguments(
            &feature.corpus,
            case,
            report::case_arguments(case),
        )?);
        let asks_refusal = listed
            .and_then(|case| case.named.as_ref())
            .is_some_and(|named| !named.trace);
        if asks_refusal {
            command.push(REQUEST.into());
        }
        let observed = observation(&command, Some(root), timeout)?;
        if observed.get("operation").and_then(Value::as_str) != Some(operation)
            || observed.get("eof") != Some(&Value::Bool(true))
            || observed.get("iterations") != Some(&Value::int(1))
        {
            return Err(format!(
                "{}: incomplete or incorrect operation",
                binary.display()
            ));
        }
        let mut summary =
            crate::harness::comparison::work_summary(&observed, &feature.work_fields)?;
        if per_target.is_some() && crate::generators::host_dependent(&observed) {
            crate::harness::validation::put(
                &mut summary,
                crate::generators::HOST_DEPENDENT,
                Value::Bool(true),
            )?;
        }
        let trace_refusal = listed
            .and_then(|case| case.named.as_ref())
            .is_some_and(|named| named.trace);
        let empty_listed_fold = listed.is_some()
            && observed.get("bytes") == Some(&Value::int(0))
            && [(0, 0), (1, 8), (1, 279)]
                .into_iter()
                .any(|(packets, digest)| {
                    observed.get("packets") == Some(&Value::int(packets))
                        && observed.get("digest") == Some(&Value::int(digest))
                });
        if trace_refusal || empty_listed_fold {
            if asks_refusal {
                command.pop();
            }
            command[1] = format!("{prefix}trace").into();
            let trace = worker::run_in(&command, &[], Some(root), timeout)?
                .filter(|run| run.code == 0)
                .ok_or_else(|| {
                    format!("{}: candidate diagnostic trace failed", binary.display())
                })?;
            if let Some(found) = diagnostics(
                &String::from_utf8_lossy(&trace.stdout),
                &String::from_utf8_lossy(&trace.stderr),
            )
            .or_else(|| result_diagnostic(&observed))
            {
                crate::harness::validation::put(&mut summary, DIAGNOSTICS, found)?;
            }
        }
        Ok(summary)
    };
    let reference_prefix = feature
        .reference_prefix
        .as_deref()
        .unwrap_or(&feature.prefix);
    let mut cases = Vec::new();
    let mut pending: std::collections::BTreeSet<_> = selected.iter().map(String::as_str).collect();
    for mut case in feature.cases.clone() {
        let id = case.get("id").and_then(Value::as_str).unwrap_or_default();
        if !selected.is_empty() && !pending.remove(id) {
            cases.push(case);
            continue;
        }
        let listed = open.get(id);
        let expected = match listed {
            Some(listed) if listed.candidate_only => None,
            _ => Some(fold(reference.as_path(), reference_prefix, &case, None)?),
        };
        let observed = match (&candidate, listed) {
            (Some(candidate), Some(listed)) => Some(fold(
                candidate.as_path(),
                &feature.prefix,
                &case,
                Some(listed),
            )?),
            _ => None,
        };
        if let (Some(candidate), Some(reference)) = (&observed, &expected)
            && crate::harness::comparison::work_summary(candidate, &feature.work_fields)?
                == crate::harness::comparison::work_summary(reference, &feature.work_fields)?
            && !crate::generators::host_dependent(reference)
        {
            return Err(format!(
                "{id}: listed as open, but the candidate's fold equals the reference's"
            ));
        }
        let (reference_key, candidate_key) = match per_target {
            Some(_) => (
                crate::generators::EXPECTED_BY_TARGET,
                "candidate_expected_by_target",
            ),
            None => ("expected", "candidate_expected"),
        };
        set_pin(&mut case, reference_key, per_target, expected)?;
        set_pin(&mut case, candidate_key, per_target, observed)?;
        cases.push(case);
    }
    if !pending.is_empty() {
        return Err(format!("unknown selected case IDs: {pending:?}"));
    }
    crate::harness::validation::put(listing, "cases", Value::Array(cases))
}

/// Sets `case`'s `key` to `fold`, or removes it for `None`; with a target, sets or
/// removes that target's entry of `key` and keeps the other targets'.
pub(crate) fn set_pin(
    case: &mut Value,
    key: &str,
    target: Option<&str>,
    fold: Option<Value>,
) -> Result<()> {
    let Value::Object(fields) = case else {
        return Err("a case is not an object".into());
    };
    let Some(target) = target else {
        fields.retain(|(name, _)| name != key);
        fields.extend(fold.map(|fold| (key.to_owned(), fold)));
        return Ok(());
    };
    let mut targets = match fields.iter().find(|(name, _)| name == key) {
        Some((_, Value::Object(targets))) => targets.clone(),
        Some(_) => return Err(format!("{key} is not keyed by target")),
        None => Vec::new(),
    };
    targets.retain(|(name, _)| name != target);
    targets.extend(fold.map(|fold| (target.to_owned(), fold)));
    targets.sort_by(|a, b| a.0.cmp(&b.0));
    fields.retain(|(name, _)| name != key);
    if !targets.is_empty() {
        fields.push((key.to_owned(), Value::Object(targets)));
    }
    Ok(())
}
