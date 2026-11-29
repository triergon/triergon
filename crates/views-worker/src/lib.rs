//! Command-line support shared by the comparison binaries.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::process::ExitCode;

use triergon_harness_runner::{Prepare, dispatch, failed};

/// Serve a direct command when present, or dispatch a fold or trace operation.
pub fn run(
    operations: &[(&str, Prepare)],
    direct: impl Fn(&str, &[OsString]) -> Option<Result<(), String>>,
) -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let [name, tail @ ..] = args.as_slice()
        && let Some(name) = name.to_str()
        && let Some(result) = direct(name, tail)
    {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => failed(None, 2, error),
        };
    }
    match dispatch(&args, operations) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => failed(None, 2, error),
    }
}

/// Emit a refusal with the exact diagnostic of the operation that produced it.
///
/// # Errors
///
/// Returns the trace writer's error.
pub fn refusal(
    work: &mut triergon_harness_runner::Totals,
    trace: &mut Option<&mut dyn std::io::Write>,
    fields: &[u64],
    error: impl std::fmt::Debug,
) -> Result<(), String> {
    let detail = format!("{error:?}");
    if trace.is_some() {
        eprintln!("{detail}");
    }
    work.record_trace(trace, 8, fields, detail.as_bytes())
}
