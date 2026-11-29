//! Evidence reuse: a gate command takes the result of an evidence set `main`
//! cites instead of measuring again when everything that can change its
//! measurement is the same.
//!
//! Every gate command ([`super::report`]'s timing and memory collections, `grade`,
//! `isobmff-bench`, `isobmff-seek`, `codecs time`, `capture qualify` and
//! `external-vector`) derives a [`Key`] before it measures: its command and settings, the files that define its
//! cases, the bytes of every worker it runs and of their shared libraries, the
//! allocation observer and probe, the measuring and grading code, the
//! toolchains, the gate target and the host class. It records the key and its
//! exit status in `gate-result.json` in its output directory. `evidence upload`
//! lists those results in the set's index entry, and a set's results count once
//! the set is kept, which happens when a result of it is cited. A later run of
//! the same command with the same key prints the cited set, records a
//! `gate-result.json` that names it as reused, and exits with its status;
//! `--full` measures instead. A step whose outputs a later step reads (a capture
//! timing stage, whose records its memory stage reads) also restores them from
//! the cited set ([`restoring_step`]).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::json::{self, Value};
use crate::sha256;

type R<T> = Result<T, String>;

const KEY_SCHEMA: &str = "gate-measurement-key-v1";
const RESULT_SCHEMA: &str = "gate-result-v1";
/// The file each gate command writes in its output directory.
pub const RESULT: &str = "gate-result.json";

/// Everything a gate command's result depends on beyond its own settings and
/// the build's shared inputs ([`super::provenance::shared_inputs`]): the code
/// that measures, records and grades, the oracles, the reviewed input lists and
/// the observers it loads. Any change re-measures every feature.
const CODE: [&str; 15] = [
    "xtask/src",
    "crates/harness-protocol/test-support",
    "harness/oracles.py",
    "harness/fate/samples.json",
    "harness/fonts/corpus.json",
    "xtask/Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "harness/policy.json",
    "harness/allocations.c",
    "harness/allocations-linux.c",
    "harness/memory-check.c",
    "harness/portable-memory-check.c",
    "harness/rss-bound",
    "harness/rss-bound-api.h",
];

/// What a gate command's result depends on, and its SHA-256.
pub struct Key {
    pub sha256: String,
    pub components: Value,
}

impl Key {
    /// The key of `command` run with `settings` over `files` (contracts,
    /// manifests and other documents that define its cases) and `workers`.
    pub fn new(
        root: &Path,
        command: &str,
        settings: Value,
        files: &[&Path],
        workers: &[(&str, &Path)],
    ) -> R<Self> {
        let files = files
            .iter()
            .map(|path| {
                let digest = if !path.is_file()
                    && path.file_name().is_some_and(|name| name == "corpus.json")
                {
                    super::manifest::read(root, path)?.1
                } else {
                    crate::files::sha256(path)?
                };
                Ok((relative(root, path), Value::str(digest)))
            })
            .collect::<R<Vec<_>>>()?;
        let workers = workers
            .iter()
            .map(|(role, path)| Ok(((*role).to_owned(), worker(path)?)))
            .collect::<R<Vec<_>>>()?;
        let harness = root.join("target/harness");
        let observer = ["allocations.so", "allocations.dylib"]
            .into_iter()
            .map(|name| harness.join(name))
            .find(|path| path.is_file());
        let components = Value::object([
            ("schema", Value::str(KEY_SCHEMA)),
            ("command", Value::str(command)),
            ("settings", settings),
            ("files", Value::Object(files)),
            ("workers", Value::Object(workers)),
            (
                "instrumentation",
                Value::object([
                    (
                        "observer_sha256",
                        observer.map_or(Ok(Value::Null), |p| {
                            crate::files::sha256(&p).map(Value::str)
                        })?,
                    ),
                    ("probe_sha256", optional_sha(&harness.join("memory-check"))?),
                ]),
            ),
            ("code", code(root)?),
            (
                "toolchain",
                Value::object([
                    ("rustc", Value::str(output("rustc", &["-vV"])?)),
                    ("cc", Value::str(output("cc", &["--version"])?)),
                    ("python", python()?),
                ]),
            ),
            ("target", Value::str(super::report::gate_target()?)),
            ("environment", build_environment()),
            ("host", host()?),
        ]);
        Ok(Self {
            sha256: sha256::hex(json::canonical(&components).as_bytes()),
            components,
        })
    }

    /// The key without the CPUs this process may use, for a step that is not
    /// timed (`grade`).
    pub fn untimed(mut self) -> Self {
        if let Value::Object(fields) = &mut self.components
            && let Some((_, Value::Object(host))) = fields.iter_mut().find(|(k, _)| k == "host")
        {
            host.retain(|(k, _)| k != "cpus");
        }
        self.sha256 = sha256::hex(json::canonical(&self.components).as_bytes());
        self
    }

    /// A key that also binds the reports it reads, each with the gate result
    /// recorded beside it: `grade` binds the collections it joins. A measured
    /// report is bound by its bytes, so measuring again with `--full` changes the
    /// key; a reused collection, which has no report, by the cited report's hash.
    pub fn with_inputs(mut self, reports: &[&Path]) -> R<Self> {
        let inputs = reports
            .iter()
            .map(|report| {
                let result = read(report.parent().unwrap_or(Path::new(".")))?;
                let bytes = if report.is_file() {
                    Value::str(crate::files::sha256(report)?)
                } else {
                    result.get("report_sha256").cloned().unwrap_or(Value::Null)
                };
                Ok(Value::object([
                    ("key", result.get("key").cloned().unwrap_or(Value::Null)),
                    ("report_sha256", bytes),
                ]))
            })
            .collect::<R<Vec<_>>>()?;
        if let Value::Object(fields) = &mut self.components {
            fields.push(("inputs".into(), Value::Array(inputs)));
        }
        self.sha256 = sha256::hex(json::canonical(&self.components).as_bytes());
        Ok(self)
    }
}

/// The result a cited set holds for `key`: the kept set whose index entry lists a
/// result with this key. The index lists each result in one kept set at most.
pub fn cited(root: &Path, key: &Key) -> R<Option<Value>> {
    let sets = crate::evidence::sets(root)?;
    Ok(sets.iter().find_map(|set| {
        if set.get("retention").and_then(Value::as_str) != Some("retained") {
            return None;
        }
        let result = set
            .get("results")
            .and_then(Value::as_array)
            .unwrap_or_default()
            .iter()
            .find(|result| result.get("key").and_then(Value::as_str) == Some(&key.sha256))?;
        Some(Value::object([
            ("set", set.get("name").cloned().unwrap_or(Value::Null)),
            (
                "set_sha256",
                set.get("sha256").cloned().unwrap_or(Value::Null),
            ),
            (
                "source_revisions",
                set.get("source_revisions").cloned().unwrap_or(Value::Null),
            ),
            ("path", result.get("path").cloned().unwrap_or(Value::Null)),
            (
                "status",
                result.get("status").cloned().unwrap_or(Value::Null),
            ),
            (
                "report_sha256",
                result.get("report_sha256").cloned().unwrap_or(Value::Null),
            ),
            (
                "cases_checked",
                result.get("cases_checked").cloned().unwrap_or(Value::Null),
            ),
        ]))
    }))
}

/// Run a gate step: take the cited result for `key` unless `full`, else run it
/// and record its status.
pub fn step(
    root: &Path,
    output: &Path,
    key: &Key,
    full: bool,
    run: impl FnOnce() -> R<i32>,
) -> R<i32> {
    reused_or_run(root, output, key, full, false, run)
}

/// [`step`] for a step whose outputs a later step reads: taking the cited result
/// also restores the cited step's directory from its kept set into `output`, so
/// the step leaves what a measurement leaves. A step whose set cannot be fetched
/// or restored is measured.
pub fn restoring_step(
    root: &Path,
    output: &Path,
    key: &Key,
    full: bool,
    run: impl FnOnce() -> R<i32>,
) -> R<i32> {
    reused_or_run(root, output, key, full, true, run)
}

fn reused_or_run(
    root: &Path,
    output: &Path,
    key: &Key,
    full: bool,
    restore: bool,
    run: impl FnOnce() -> R<i32>,
) -> R<i32> {
    if let Some(status) = take_cited(root, output, key, full, restore)? {
        return Ok(status);
    }
    let status = run()?;
    record(output, key, status, None)?;
    Ok(status)
}

/// Take the cited result for `key` unless `full`, recording it in `output`, and
/// return its status; `None` when the step is to be measured, as [`step`] does
/// for a step that runs elsewhere.
pub fn reused(root: &Path, output: &Path, key: &Key, full: bool) -> R<Option<i32>> {
    take_cited(root, output, key, full, false)
}

/// [`reused`], and with `restore` the cited step's directory restored too; a step
/// whose set cannot be restored is measured.
fn take_cited(root: &Path, output: &Path, key: &Key, full: bool, restore: bool) -> R<Option<i32>> {
    if !full && let Some(cited) = cited(root, key)? {
        let status = cited
            .get("status")
            .and_then(Value::as_f64)
            .ok_or("cited result without a status")? as i32;
        let field = |name| cited.get(name).and_then(Value::as_str).unwrap_or_default();
        let (path, set) = (field("path"), field("set"));
        let restored = if restore {
            restore_outputs(root, set, path, output)
        } else {
            Ok(())
        };
        match restored {
            Ok(()) => {
                println!(
                    "reused {path} from evidence set {set} (status {status}); --full measures it again"
                );
                record(output, key, status, Some(cited))?;
                return Ok(Some(status));
            }
            Err(error) => {
                println!("cannot restore {path} from evidence set {set}: {error}; measuring it");
            }
        }
    }
    Ok(None)
}

/// Whether a result an index entry lists is one a gate run restores when it
/// reuses it ([`restoring_step`]): a capture timing stage, in the directory the
/// gate names `capture-ID-timing`, whose records its memory stage reads.
pub fn restored(result: &Value) -> bool {
    result.get("command").and_then(Value::as_str) == Some("capture qualify")
        && result
            .get("path")
            .and_then(Value::as_str)
            .and_then(|path| Path::new(path).parent()?.file_name()?.to_str())
            .is_some_and(|directory| directory.ends_with("-timing"))
}

/// Restore the directory of the result at `path` in kept set `set` into `output`:
/// unpacked beside it first, then moved in, so a failed restore leaves nothing.
fn restore_outputs(root: &Path, set: &str, path: &str, output: &Path) -> R<()> {
    let directory = Path::new(path)
        .parent()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut staging = output.as_os_str().to_owned();
    staging.push(format!(".restoring-{}", std::process::id()));
    let staging = PathBuf::from(staging);
    let _ = fs::remove_dir_all(&staging);
    let restored = crate::evidence::restore(root, set, &directory, &staging).and_then(|_| {
        fs::create_dir_all(output).map_err(|e| format!("{}: {e}", output.display()))?;
        for entry in fs::read_dir(&staging).map_err(|e| format!("{}: {e}", staging.display()))? {
            let entry = entry.map_err(|e| e.to_string())?;
            let to = output.join(entry.file_name());
            if to.is_dir() {
                fs::remove_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
            }
            fs::rename(entry.path(), &to).map_err(|e| format!("{}: {e}", to.display()))?;
        }
        Ok(())
    });
    let _ = fs::remove_dir_all(&staging);
    restored
}

/// Record the result of a gate command in `output`. A measured result binds the
/// report it wrote (`report.json`), if any; a reused one, the cited report's.
pub fn record(output: &Path, key: &Key, status: i32, reused: Option<Value>) -> R<()> {
    let report = output.join("report.json");
    let report_sha256 = match &reused {
        Some(cited) => cited.get("report_sha256").cloned().unwrap_or(Value::Null),
        None if report.is_file() => Value::str(crate::files::sha256(&report)?),
        None => Value::Null,
    };
    let result = Value::object([
        ("schema", Value::str(RESULT_SCHEMA)),
        ("key", Value::str(&key.sha256)),
        ("status", Value::int(status)),
        ("report_sha256", report_sha256),
        ("reused", reused.unwrap_or(Value::Null)),
        ("components", key.components.clone()),
    ]);
    fs::create_dir_all(output).map_err(|e| format!("{}: {e}", output.display()))?;
    json::write(&output.join(RESULT), &result)
}

/// The gate result recorded in `directory`.
pub fn read(directory: &Path) -> R<Value> {
    json::read(&directory.join(RESULT))
}

/// Whether `directory` holds a reused result rather than a measurement.
pub fn was_reused(directory: &Path) -> bool {
    read(directory).is_ok_and(|result| result.get("reused").is_some_and(|r| *r != Value::Null))
}

/// Record in the measured result in `directory` that `gate run` checked every case
/// of it was measured, with the step's verdict as its status: a later run that
/// reuses the result takes that verdict.
pub fn checked(directory: &Path, status: i32) -> R<()> {
    let Value::Object(mut fields) = read(directory)? else {
        return Err(format!(
            "{}: not a gate result",
            directory.join(RESULT).display()
        ));
    };
    fields.retain(|(key, _)| key != "status" && key != "cases_checked");
    fields.push(("status".into(), Value::int(status)));
    fields.push(("cases_checked".into(), Value::Bool(true)));
    json::write(&directory.join(RESULT), &Value::Object(fields))
}

/// Whether the reused result in `directory` is one whose cases a gate run checked.
pub fn reused_checked(directory: &Path) -> bool {
    read(directory).is_ok_and(|result| {
        result
            .get("reused")
            .and_then(|cited| cited.get("cases_checked"))
            == Some(&Value::Bool(true))
    })
}

/// The fresh gate results among an evidence set's files, as its index entry
/// lists them.
pub fn listed(entries: &[(String, Vec<u8>)]) -> R<Vec<Value>> {
    let mut results = Vec::new();
    for (path, data) in entries {
        if path.rsplit('/').next() != Some(RESULT) {
            continue;
        }
        let text = std::str::from_utf8(data).map_err(|_| format!("{path}: not UTF-8"))?;
        let result = json::parse_strict(text).map_err(|e| format!("{path}: {e}"))?;
        if result.get("schema").and_then(Value::as_str) != Some(RESULT_SCHEMA) {
            return Err(format!("{path}: not a gate result"));
        }
        if result.get("reused").is_some_and(|r| *r != Value::Null) {
            continue;
        }
        let component = |name: &str| {
            result
                .get("components")
                .and_then(|c| c.get(name))
                .cloned()
                .unwrap_or(Value::Null)
        };
        results.push(Value::object([
            ("path", Value::str(path)),
            ("command", component("command")),
            ("target", component("target")),
            ("key", result.get("key").cloned().unwrap_or(Value::Null)),
            (
                "status",
                result.get("status").cloned().unwrap_or(Value::Null),
            ),
            (
                "report_sha256",
                result.get("report_sha256").cloned().unwrap_or(Value::Null),
            ),
        ]));
        if result.get("cases_checked") == Some(&Value::Bool(true))
            && let Some(Value::Object(fields)) = results.last_mut()
        {
            fields.push(("cases_checked".into(), Value::Bool(true)));
        }
    }
    Ok(results)
}

fn optional_sha(path: &Path) -> R<Value> {
    if path.is_file() {
        crate::files::sha256(path).map(Value::str)
    } else {
        Ok(Value::Null)
    }
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// A probe's output; a probe that cannot run or fails is an error.
fn output(program: &str, args: &[&str]) -> R<String> {
    let probe = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if !probe.status.success() {
        return Err(format!("{program} {}: {}", args.join(" "), probe.status));
    }
    Ok(String::from_utf8_lossy(&probe.stdout).trim().to_owned())
}

/// The Python that runs the oracles and the capture input generator
/// ([`crate::python::interpreter`]), with numpy's version where it has one,
/// probed as they run it.
pub fn python() -> R<Value> {
    let version = output(
        &crate::python::interpreter(),
        &[
            "-c",
            "import sys\ntry:\n import numpy; n = numpy.__version__\nexcept ImportError:\n n = None\nprint(sys.version.split()[0], n)",
        ],
    )?;
    Ok(Value::str(version))
}

/// A worker's bytes and, on Linux, every shared library its loader resolves.
fn worker(path: &Path) -> R<Value> {
    let mut fields = vec![("sha256", Value::str(crate::files::sha256(path)?))];
    #[cfg(unix)]
    if cfg!(target_os = "linux") {
        let linked = super::linux::linked_libraries(path, None)?;
        let libraries = linked
            .get("libraries")
            .and_then(Value::as_array)
            .unwrap_or_default()
            .iter()
            .map(|library| {
                (
                    library
                        .get("realpath")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    library.get("sha256").cloned().unwrap_or(Value::Null),
                )
            })
            .collect();
        fields.push(("libraries", Value::Object(libraries)));
    }
    Ok(Value::object(fields))
}

/// The SHA-256 of every file under [`CODE`] and every shared build input, by
/// path, and of them all.
fn code(root: &Path) -> R<Value> {
    let mut files: Vec<PathBuf> = super::provenance::shared_inputs(root)?
        .iter()
        .map(|name| root.join(name))
        .collect();
    let oracles = fs::read_dir(root.join("harness")).map_err(|e| format!("harness: {e}"))?;
    for entry in oracles {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|e| e == "py") {
            files.push(path);
        }
    }
    for entry in CODE {
        let path = root.join(entry);
        if path.is_dir() {
            files.extend(
                crate::evidence::files(&path)?
                    .into_iter()
                    .map(|(_, file)| file),
            );
        } else if path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    files.dedup();
    let mut all = sha256::Sha256::default();
    for file in &files {
        let line = format!(
            "{}  {}\n",
            crate::files::sha256(file)?,
            relative(root, file)
        );
        all.update(line.as_bytes());
    }
    Ok(Value::object([
        ("files", Value::int(files.len() as i64)),
        ("sha256", Value::str(all.finish_hex())),
    ]))
}

/// The environment variables that change how cargo, rustc or the C compiler build
/// what a gate command runs, as they are set.
fn build_environment() -> Value {
    const NAMES: [&str; 12] = [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTDOCFLAGS",
        "RUSTC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_INCREMENTAL",
        "CC",
        "CXX",
        "CFLAGS",
        "CXXFLAGS",
        "LDFLAGS",
    ];
    const PREFIXES: [&str; 3] = ["CARGO_PROFILE_", "CARGO_BUILD_", "CARGO_TARGET_"];
    // How many jobs build it changes nothing that is built.
    let mut set: Vec<(String, Value)> = std::env::vars()
        .filter(|(name, _)| {
            (NAMES.contains(&name.as_str()) || PREFIXES.iter().any(|p| name.starts_with(p)))
                && name != "CARGO_BUILD_JOBS"
        })
        .map(|(name, value)| (name, Value::str(value)))
        .collect();
    set.sort_by(|a, b| a.0.cmp(&b.0));
    Value::Object(set)
}

/// The host class: architecture and personality, kernel, CPU model, machine
/// type, page size, CPUs online and the CPUs this process may use.
fn host() -> R<Value> {
    let read = |path: &str| fs::read_to_string(path).map_or(Value::Null, |t| Value::str(t.trim()));
    let cpu: Vec<String> = fs::read_to_string("/proc/cpuinfo")
        .unwrap_or_default()
        .lines()
        .filter(|line| {
            [
                "model name",
                "CPU implementer",
                "CPU architecture",
                "CPU variant",
                "CPU part",
                "CPU revision",
                "Features",
                "flags",
            ]
            .iter()
            .any(|key| line.starts_with(key))
        })
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .fold(Vec::new(), |mut lines, line| {
            if !lines.contains(&line) {
                lines.push(line);
            }
            lines
        });
    Ok(Value::object([
        ("architecture", Value::str(std::env::consts::ARCH)),
        ("machine", Value::str(output("uname", &["-m"])?)),
        ("kernel_release", Value::str(output("uname", &["-r"])?)),
        ("cpu", Value::strings(cpu)),
        ("product", read("/sys/devices/virtual/dmi/id/product_name")),
        ("cpus", super::gate_build::cpus()),
        ("page_size", Value::str(output("getconf", &["PAGESIZE"])?)),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(root: &Path, retention: &str, key: &str) {
        let set = Value::object([
            ("name", Value::str("run")),
            ("retention", Value::str(retention)),
            ("sha256", Value::str("ab")),
            (
                "results",
                Value::Array(vec![Value::object([
                    ("path", Value::str("benchmark/f/gate-result.json")),
                    ("key", Value::str(key)),
                    ("status", Value::int(1)),
                ])]),
            ),
        ]);
        let file = root.join(crate::evidence::SETS).join("run.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        json::write(&file, &set).unwrap();
    }

    #[test]
    fn only_kept_sets_are_reused_and_full_measures() {
        let root = crate::files::scratch("gate-reuse");
        let key = Key {
            sha256: "k".repeat(64),
            components: Value::object([("command", Value::str("report --benchmark"))]),
        };
        let output = root.join("out");
        index(&root, "90 days", &key.sha256);
        let measured = || Ok(7);
        assert_eq!(step(&root, &output, &key, false, measured).unwrap(), 7);
        assert!(!was_reused(&output));
        index(&root, "retained", &key.sha256);
        assert_eq!(
            step(&root, &root.join("full"), &key, true, measured).unwrap(),
            7
        );
        assert!(!was_reused(&root.join("full")));
        assert_eq!(step(&root, &output, &key, false, measured).unwrap(), 1);
        assert!(was_reused(&output));
        let recorded = read(&output).unwrap();
        assert_eq!(
            recorded.get("reused").and_then(|r| r.get("set")),
            Some(&Value::str("run"))
        );
        index(&root, "retained", &"m".repeat(64));
        assert_eq!(
            step(&root, &root.join("other"), &key, false, measured).unwrap(),
            7
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_reused_step_whose_set_cannot_be_restored_is_measured() {
        let root = crate::files::scratch("gate-unrestorable");
        let key = Key {
            sha256: "u".repeat(64),
            components: Value::object([("command", Value::str("capture qualify"))]),
        };
        let set = Value::object([
            ("name", Value::str("gone")),
            ("retention", Value::str("retained")),
            // A pack this host cannot unpack, so nothing reaches the archive.
            ("key", Value::str("evidence/gone/pack.zip")),
            ("sha256", Value::str("0".repeat(64))),
            (
                "results",
                Value::Array(vec![Value::object([
                    ("path", Value::str("capture-c01-timing/gate-result.json")),
                    ("command", Value::str("capture qualify")),
                    ("key", Value::str(&key.sha256)),
                    ("status", Value::int(0)),
                ])]),
            ),
        ]);
        let index = root.join(crate::evidence::SETS).join("gone.json");
        fs::create_dir_all(index.parent().unwrap()).unwrap();
        json::write(&index, &set).unwrap();
        let output = root.join("timing");
        let measured = std::cell::Cell::new(false);
        let status = restoring_step(&root, &output, &key, false, || {
            measured.set(true);
            Ok(1)
        });
        assert_eq!(status.unwrap(), 1);
        assert!(measured.get());
        assert!(!was_reused(&output));
        assert!(fs::read_dir(&root).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("restoring")
        }));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_capture_timing_results_are_restored() {
        let result = |command: &str, path: &str| {
            Value::object([("command", Value::str(command)), ("path", Value::str(path))])
        };
        assert!(restored(&result(
            "capture qualify",
            "capture-c01-ui-static-960-timing/gate-result.json"
        )));
        assert!(!restored(&result(
            "capture qualify",
            "capture-c01-ui-static-960/gate-result.json"
        )));
        assert!(!restored(&result(
            "report --benchmark",
            "benchmark-timing/gate-result.json"
        )));
    }

    #[test]
    fn a_grade_key_binds_the_reports_it_joins() {
        let root = crate::files::scratch("gate-grade-key");
        let collection = root.join("timing");
        let key = |sha: &str| Key {
            sha256: sha.repeat(64),
            components: Value::object([("command", Value::str("grade"))]),
        };
        fs::create_dir_all(&collection).unwrap();
        fs::write(collection.join("report.json"), b"{\"pairs\": 30}").unwrap();
        record(&collection, &key("t"), 0, None).unwrap();
        let report = collection.join("report.json");
        let first = key("g").with_inputs(&[&report]).unwrap().sha256;
        assert_eq!(first, key("g").with_inputs(&[&report]).unwrap().sha256);
        // Measuring again (--full) writes other samples under the same key.
        fs::write(&report, b"{\"pairs\": 30, \"again\": true}").unwrap();
        record(&collection, &key("t"), 0, None).unwrap();
        assert_ne!(first, key("g").with_inputs(&[&report]).unwrap().sha256);
        // A reused collection has no report and binds the cited report's hash.
        let reused = root.join("reused");
        let cited = Value::object([(
            "report_sha256",
            Value::str(crate::files::sha256(&report).unwrap()),
        )]);
        record(&reused, &key("t"), 0, Some(cited)).unwrap();
        assert_eq!(
            key("g")
                .with_inputs(&[&reused.join("report.json")])
                .unwrap()
                .sha256,
            key("g").with_inputs(&[&report]).unwrap().sha256
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sets_list_their_fresh_results() {
        let root = crate::files::scratch("gate-results");
        let key = Key {
            sha256: "k".repeat(64),
            components: Value::object([("command", Value::str("grade"))]),
        };
        record(&root.join("fresh"), &key, 0, None).unwrap();
        record(&root.join("reused"), &key, 0, Some(Value::Object(vec![]))).unwrap();
        let entries: Vec<(String, Vec<u8>)> = ["fresh", "reused"]
            .iter()
            .map(|d| {
                (
                    format!("{d}/{RESULT}"),
                    fs::read(root.join(d).join(RESULT)).unwrap(),
                )
            })
            .chain([("notes.json".to_owned(), b"{}".to_vec())])
            .collect();
        let listed = listed(&entries).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].get("command"), Some(&Value::str("grade")));
        assert_eq!(listed[0].get("status"), Some(&Value::int(0)));
        assert_eq!(listed[0].get("cases_checked"), None);
        // A result whose cases a gate run checked lists that, with the verdict.
        checked(&root.join("fresh"), 1).unwrap();
        let entry = [(
            format!("fresh/{RESULT}"),
            fs::read(root.join("fresh").join(RESULT)).unwrap(),
        )];
        let listed = super::listed(&entry).unwrap();
        assert_eq!(listed[0].get("status"), Some(&Value::int(1)));
        assert_eq!(listed[0].get("cases_checked"), Some(&Value::Bool(true)));
        fs::remove_dir_all(root).unwrap();
    }
}
