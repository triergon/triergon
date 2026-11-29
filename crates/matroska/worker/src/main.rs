//! Comparison worker for Matroska views.
#![deny(unsafe_code)]
#![cfg_attr(not(test), no_main)]

#[cfg(test)]
#[path = "../../tests/support/ebml.rs"]
mod ebml_kit;
mod extensions;
mod metadata;
mod side_data;

use triergon_harness_runner::{Prepare, serve, smoke};

const OPERATIONS: &[(&str, Prepare)] = &[
    ("views-smoke-", smoke),
    ("mkv-side-data-", side_data::operation),
    ("mkv-codec-state-", side_data::operation),
    ("mkv-track-extensions-", extensions::operation),
    ("mkv-attachments-", metadata::operation),
    ("mkv-metadata-", metadata::operation),
];

#[cfg_attr(test, allow(dead_code, reason = "the test harness supplies main"))]
fn worker_main() -> std::process::ExitCode {
    serve(std::env::args_os(), OPERATIONS)
}

/// C's entry point, the worker's one exception to `deny(unsafe_code)`.
#[cfg(not(test))]
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
extern "C" fn main(
    _argc: std::ffi::c_int,
    _argv: *const *const std::ffi::c_char,
) -> std::ffi::c_int {
    triergon_worker_entry::enter(worker_main)
}
