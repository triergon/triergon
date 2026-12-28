//! Differential worker for play views.
#![deny(unsafe_code)]
#![cfg_attr(not(test), no_main)]

mod facade;
mod pipeline;
#[path = "../../playback_fixture.rs"]
mod playback_fixture;
mod raw;

use std::process::ExitCode;
use triergon::playback;
use views_worker::{Command, View, Worker};

struct PlayViews;

impl Worker for PlayViews {
    const VIEWS: &'static [(&'static str, View)] = &[
        ("play-", raw::play),
        ("facade-probe-", facade::probe),
        ("any-ts-au-", facade::access_units),
        ("any-ts-controls-", facade::ts_controls),
        ("ts-au-", facade::access_units),
        ("any-seek-", facade::any_seek),
        ("any-source-control-", facade::source_control),
        ("ts-seek-", facade::transport_seek),
    ];

    fn command(name: &str) -> Option<Command> {
        (name == "play-raw").then_some(raw::command)
    }
}

#[cfg_attr(test, allow(dead_code))]
fn worker_main() -> ExitCode {
    views_worker::run::<PlayViews>()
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
