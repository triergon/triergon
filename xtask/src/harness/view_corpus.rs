//! Authored case grids joined to the reference and candidate observations keyed by case ID.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::json::{self, Value};
use crate::{files, process, sha256};

use super::{manifest::canonical, report::save_checkpoint, validation};

const AUTHORS: &str = "harness/view-corpora";
const SCHEMA: &str = "triergon.views.pins.v1";
const FOLDS: &[&str] = &[
    "expected",
    "candidate_expected",
    "expected_by_target",
    "candidate_expected_by_target",
];

type R<T> = Result<T, String>;

fn rows(root: &Path, id: &str) -> R<Value> {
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
    let document = json::read(path)?;
    if document.get("schema").and_then(Value::as_str) != Some(SCHEMA) {
        return Err(format!("{}: unknown corpus pin format", path.display()));
    }
    let Some(Value::Object(pins)) = document.get("pins") else {
        return Err(format!("{}: no case pins", path.display()));
    };
    let mut manifest = rows(root, id)?;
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
    if sha256::hex(canonical(&manifest).as_bytes()) != expected {
        return Err(format!("{id}: authored manifest differs from its pin file"));
    }
    Ok(manifest)
}

pub(super) fn sources(root: &Path, pins: PathBuf) -> Vec<PathBuf> {
    let dir = root.join(AUTHORS);
    let mut sources = vec![pins];
    sources.extend(files::walk(&dir, &|path| {
        matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("py" | "tsv" | "json")
        )
    }));
    sources.push(root.join("xtask/src/harness/view_corpus.rs"));
    sources
}

pub(super) fn save(path: &Path, manifest: &Value) -> R<()> {
    let cases = manifest
        .get("cases")
        .and_then(Value::as_array)
        .ok_or("manifest needs cases")?;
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
    let document = Value::object([
        ("schema", Value::str(SCHEMA)),
        (
            "manifest_sha256",
            Value::str(sha256::hex(canonical(manifest).as_bytes())),
        ),
        ("pins", Value::object(pins)),
    ]);
    save_checkpoint(path, &document)
}

#[cfg(test)]
mod tests {
    use super::*;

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
                    canonical(&generated).as_bytes(),
                    files::read(&original).unwrap()
                );
            }
            checked += 1;
        }
        assert!(checked > 0);
    }
}
