//! Shared rows and fixture encoding for authored comparison corpora.

pub(crate) mod font_probe;
pub(crate) mod font_store;
pub(crate) mod ts;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use crate::json::{self, Value};

/// The path, digest and rights recorded for a comparison input.
#[derive(Clone, PartialOrd, Ord, PartialEq, Eq)]
pub struct Input {
    pub file: String,
    pub sha256: String,
    pub rights: &'static str,
}

impl Input {
    pub fn authored(file: impl Into<String>, sha256: impl Into<String>) -> Self {
        Self {
            file: file.into(),
            sha256: sha256.into(),
            rights: "authored-synthetic",
        }
    }

    pub fn fetched(file: impl Into<String>, sha256: impl Into<String>) -> Self {
        Self {
            file: file.into(),
            sha256: sha256.into(),
            rights: "fetched-not-redistributed",
        }
    }

    pub fn committed(root: &Path, file: &str) -> Result<Self, String> {
        Ok(Self::authored(
            file,
            crate::files::sha256(&root.join(file))?,
        ))
    }
}

/// Writes authored files under `dir` and names them under `prefix` in rows.
#[derive(Clone)]
pub struct Writer {
    dir: PathBuf,
    prefix: String,
    check: bool,
}

impl Writer {
    pub fn new(dir: PathBuf, prefix: impl Into<String>) -> Self {
        Self {
            dir,
            prefix: prefix.into(),
            check: false,
        }
    }

    pub fn checking(mut self) -> Self {
        self.check = true;
        self
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub fn write(&self, name: &str, data: &[u8]) -> Result<Input, String> {
        let file = if self.prefix.is_empty() {
            name.into()
        } else {
            format!("{}/{name}", self.prefix)
        };
        let path = self.path(name);
        let sha256 = if self.check {
            if crate::files::read(&path)?.as_slice() != data {
                return Err(format!("{file}: fixture differs from its recipe"));
            }
            crate::sha256::hex(data)
        } else {
            crate::files::write_if_changed(&path, data)?
        };
        Ok(Input::authored(file, sha256))
    }
}

pub(crate) fn stage(root: &Path) -> Result<crate::process::TempDir, String> {
    let directory = root.join(".research");
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("{}: {error}", directory.display()))?;
    crate::process::TempDir::new(Some(&directory))
}

pub(crate) fn with_stage<T>(
    root: &Path,
    author: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<T, String> {
    let temporary = stage(root)?;
    let result = author(&temporary.0);
    let clean = std::fs::remove_dir_all(&temporary.0)
        .map_err(|error| format!("{}: {error}", temporary.0.display()));
    let value = result?;
    clean.map(|()| value)
}

pub(crate) fn publish_pinned(source: &Path, output: &Path, pin: &str) -> Result<(), String> {
    let bytes = crate::files::read(source)?;
    if crate::sha256::hex(&bytes) != pin {
        return Err(format!("{} differs from its pin", output.display()));
    }
    if source != output {
        let parent = output.parent().ok_or("fixture without a directory")?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("{}: {error}", parent.display()))?;
        crate::fetch::publish(output, &bytes)?;
    }
    Ok(())
}

pub struct Row<'a> {
    pub id: &'a str,
    pub profile: &'a str,
    pub file: &'a str,
    pub sha256: &'a str,
    pub rights: &'a str,
    pub required: Option<bool>,
}

impl Row<'_> {
    pub fn to_value(&self, args: impl IntoIterator<Item = impl Into<String>>) -> Value {
        let mut fields = vec![
            ("id", Value::str(self.id)),
            ("profile", Value::str(self.profile)),
            ("file", Value::str(self.file)),
            ("sha256", Value::str(self.sha256)),
            ("rights", Value::str(self.rights)),
        ];
        fields.extend(self.required.map(|value| ("required", Value::Bool(value))));
        fields.push(("arguments", Value::strings(args)));
        Value::object(fields)
    }
}

#[derive(Default)]
pub struct Rows(pub Vec<Value>, RowMode);

#[derive(Default)]
enum RowMode {
    #[default]
    Plain,
    Required,
}

impl From<Vec<Value>> for Rows {
    fn from(cases: Vec<Value>) -> Self {
        Self(cases, RowMode::Plain)
    }
}

impl Rows {
    pub fn required(mut self) -> Self {
        self.1 = RowMode::Required;
        self
    }

    pub fn case(
        &mut self,
        input: &Input,
        id: &str,
        profile: &str,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) {
        let row = Row {
            id,
            profile,
            file: &input.file,
            sha256: &input.sha256,
            rights: input.rights,
            required: matches!(self.1, RowMode::Required).then_some(true),
        };
        self.push(row, args);
    }

    pub fn push(&mut self, row: Row<'_>, args: impl IntoIterator<Item = impl Into<String>>) {
        self.0.push(row.to_value(args));
    }

    pub fn retain_distinct(&mut self) {
        let mut seen = BTreeSet::new();
        // Equal bytes may exercise different profiles or operation arguments.
        self.0.retain(|case| {
            let key = ["profile", "sha256", "arguments"]
                .map(|name| json::to_python(case.get(name).unwrap(), None));
            seen.insert(key)
        });
    }

    pub fn manifest(self, directory: &str) -> Value {
        Value::object([
            ("schema", Value::int(1)),
            ("directory", Value::str(directory)),
            ("cases", Value::Array(self.0)),
        ])
    }

    pub fn draft(self, path: &Path, directory: &str) -> Result<(), String> {
        json::write(path, &self.manifest(directory))
    }

    pub fn verify(&self, manifest: &Value, contract: &Value) -> Result<bool, String> {
        let cases = manifest.list("cases")?;
        if self.0.len() != cases.len()
            || !self.0.iter().zip(cases).all(|(made, listed)| {
                let (Value::Object(authored), Value::Object(recorded)) = (made, listed) else {
                    return false;
                };
                authored
                    .iter()
                    .all(|(key, value)| listed.get(key) == Some(value))
                    && recorded.iter().all(|(key, _)| {
                        made.get(key).is_some()
                            || matches!(
                                key.as_str(),
                                "expected"
                                    | "candidate_expected"
                                    | "expected_by_target"
                                    | "candidate_expected_by_target"
                                    | "expected_time_outputs"
                                    | "expected_memory_outputs"
                                    | "decode_md5"
                            )
                    })
            })
        {
            return Ok(false);
        }
        crate::harness::manifest::validate_required(contract, manifest)?;
        let errors = crate::checks::listed_case_errors(contract, manifest);
        if !errors.is_empty() {
            return Err(errors.join("\n"));
        }
        Ok(true)
    }
}

impl crate::fonts::CorpusFile {
    pub(crate) fn row(
        &self,
        id: &str,
        path: &str,
        rights: &[(&str, Value)],
        arguments: impl IntoIterator<Item = String>,
    ) -> Value {
        let mut fields = vec![
            ("id", Value::str(id)),
            ("profile", Value::str(&self.format)),
            ("file", Value::str(path)),
            ("sha256", Value::str(&self.sha256)),
        ];
        fields.extend_from_slice(rights);
        fields.push(("arguments", Value::strings(arguments)));
        Value::object(fields)
    }
}

/// The rights fields of a case whose file comes from corpus `source`.
pub(crate) fn font_rights(source: &Value) -> Result<Vec<(&'static str, Value)>, String> {
    if source.get("generator").and_then(Value::as_str) == Some("authored-fonts") {
        return Ok(vec![("rights", Value::str("authored-synthetic"))]);
    }
    let licence = source.text("licence")?;
    Ok(vec![
        ("rights", Value::str("reviewed-licence")),
        ("licence", Value::str(licence)),
    ])
}

/// A big-endian length or count in a four-byte fixture field.
pub fn be32(value: usize) -> Result<[u8; 4], String> {
    u32::try_from(value)
        .map(u32::to_be_bytes)
        .map_err(|error| error.to_string())
}

/// Writes fields most significant bit first, with zero padding in the last byte.
#[derive(Default)]
pub struct BitWriter {
    pub data: Vec<u8>,
    pub count: usize,
}

impl BitWriter {
    pub fn put(&mut self, value: u32, width: usize) {
        for bit in (0..width).rev() {
            if self.count / 8 == self.data.len() {
                self.data.push(0);
            }
            self.data[self.count / 8] |= ((value >> bit) as u8 & 1) << (7 - self.count % 8);
            self.count += 1;
        }
    }

    pub fn flag(&mut self, value: bool) {
        self.put(u32::from(value), 1);
    }

    pub fn pad_to(&mut self, count: usize) {
        assert!(count >= self.count);
        self.data.resize(count.div_ceil(8), 0);
        self.count = count;
    }

    pub fn fields(&mut self, list: &[(u32, usize)]) {
        for &(value, width) in list {
            self.put(value, width);
        }
    }

    pub fn align(&mut self) {
        self.put(0, (8 - self.count % 8) % 8);
    }
}

/// MSB-first CRC of a transport section.
pub fn crc32_mpeg(bytes: &[u8]) -> u32 {
    crc32_mpeg_from(bytes, u32::MAX)
}

/// The MPEG polynomial with the given initial state.
pub fn crc32_mpeg_from(bytes: &[u8], mut crc: u32) -> u32 {
    for &byte in bytes {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = (crc << 1) ^ ((crc >> 31) * 0x04c1_1db7);
        }
    }
    crc
}

/// MSB-first sixteen-bit CRC with the given initial state and polynomial.
pub fn crc16(bytes: &[u8], mut crc: u16, polynomial: u16) -> u16 {
    for &byte in bytes {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = (crc << 1) ^ ((crc >> 15) * polynomial);
        }
    }
    crc
}

pub mod bmff;

/// One digest per input selected from the required comparisons.
pub fn required_pins(
    root: &Path,
    select: impl Fn(&Path) -> Option<&Path>,
) -> Result<BTreeMap<PathBuf, String>, String> {
    let mut pins = BTreeMap::new();
    for input in crate::harness::features::required_inputs(root)? {
        let (Ok(path), Some(pin)) = (input.path.strip_prefix(root), input.sha256) else {
            continue;
        };
        let Some(path) = select(path) else { continue };
        if !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(format!("{} escapes its corpus", input.path.display()));
        }
        if pins
            .insert(path.to_path_buf(), pin.clone())
            .is_some_and(|previous| previous != pin)
        {
            return Err(format!("{}: conflicting corpus pins", input.path.display()));
        }
    }
    Ok(pins)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_requires_matching_rows_and_comparison_pins() {
        let contract = json::parse(r#"{"worker_operation":"test-"}"#).unwrap();
        let authored = json::parse(r#"{"id":"one","required":true}"#).unwrap();
        let rows = Rows::from(vec![authored]);
        let listed = json::parse(r#"{"cases":[{"id":"one","required":false}]}"#).unwrap();
        assert!(!rows.verify(&listed, &contract).unwrap());

        let unpinned = json::parse(r#"{"cases":[{"id":"one","required":true}]}"#).unwrap();
        assert_eq!(
            rows.verify(&unpinned, &contract).unwrap_err(),
            "one: missing expected fold"
        );

        let pinned = json::parse(
            r#"{"cases":[{"id":"one","required":true,"expected":{"packets":1,"bytes":0,"digest":1}}]}"#,
        )
        .unwrap();
        assert!(rows.verify(&pinned, &contract).unwrap());
    }
}
