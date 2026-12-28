//! Differential worker for codec views.
#![deny(unsafe_code)]
#![cfg_attr(not(test), no_main)]

mod audio;
mod audio_session_lifecycle;
mod blocks;
mod core_reader_protocol;
mod decoded_output;
mod mpeg1_budget;
mod oracles;
mod readers;
mod video;

use readers::{flac_integer, metadata, packets};
use views_worker::{Command, View, Worker};

struct CodecViews;

impl Worker for CodecViews {
    const VIEWS: &'static [(&'static str, View)] = &[
        ("media-probe-", readers::media_probe),
        ("elementary-metadata-", readers::elementary_metadata),
        ("flac-integer-", flac_integer::prepare),
        ("ogg-tracks-", metadata::ogg_tracks),
        ("ogg-pages-", readers::ogg_pages),
        ("picture-props-", video::picture_properties),
        ("h264-inspect-", video::inspect),
        ("video-session-clock-", video::session_clock::prepare),
        ("audio-session-lifecycle-", audio_session_lifecycle::prepare),
        ("hevc-access-units-", video::access_units),
        ("video-nal-", video::nal_input),
        ("adts-sync-", audio::adts_sync),
        ("ac3-header-", audio::ac3_header),
        ("ac3-frame-info-", audio::ac3_frame_info),
        ("ac3-features-", audio::ac3_features),
        ("layouts-", audio::layouts),
        ("crc-", blocks::crc),
        ("rescale-", blocks::rescale),
        ("bits-", oracles::bits::prepare),
        ("cabac-", oracles::cabac::prepare),
        ("palette-", oracles::palette::prepare),
        ("rotations-", oracles::rotations::prepare),
        ("rbsp-", oracles::rbsp),
        ("windows-", oracles::windows),
        ("divide-", oracles::division),
        ("budget-", oracles::storage::prepare),
        ("core-reader-protocol-", core_reader_protocol::prepare),
        ("mpeg1-budget-", mpeg1_budget::prepare),
        ("opus-range-", oracles::opus),
    ];

    fn command(name: &str) -> Option<Command> {
        match name {
            "packets-push" => Some(packets::push),
            "packets-stream" => Some(packets::stream),
            "seek" => Some(packets::seek),
            "dsp-raw" => Some(oracles::dsp),
            name => match name.rsplit_once('-')? {
                (_, "trace") => None,
                ("video-h264" | "video-hevc", _) => Some(video::command),
                ("audio-aac" | "audio-ac3" | "audio-eac3", _) => Some(readers::decode::command),
                _ => None,
            },
        }
    }
}

#[cfg_attr(test, allow(dead_code))]
fn worker_main() -> std::process::ExitCode {
    views_worker::run::<CodecViews>()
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
