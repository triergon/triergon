//! Differential worker for play views.
#![deny(unsafe_code)]
#![cfg_attr(not(test), no_main)]

mod facade;
#[path = "../../fixture.rs"]
mod fixture;
mod pipeline;
#[path = "../../playback_fixture.rs"]
mod playback_fixture;
mod raw;

use std::process::ExitCode;
use triergon::playback;

use triergon_harness_runner::{Prepare, smoke};

const OPERATIONS: &[(&str, Prepare)] = &[
    ("views-smoke-", smoke),
    ("play-", raw::operation),
    ("facade-probe-", facade::operation),
    ("any-ts-au-", facade::operation),
    ("any-ts-controls-", facade::operation),
    ("ts-au-", facade::operation),
    ("any-seek-", facade::operation),
    ("any-source-control-", facade::operation),
    ("ts-seek-", facade::operation),
];

#[cfg_attr(test, allow(dead_code))]
fn worker_main() -> ExitCode {
    views_worker::run(OPERATIONS, |name, args| {
        (name == "play-raw").then(|| raw::command(args))
    })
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
