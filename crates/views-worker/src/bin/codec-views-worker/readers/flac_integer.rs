//! The integer samples of the FLAC decoder.

use std::sync::atomic::AtomicBool;

use triergon::{
    Budget, PacketInfo, TrackInfo,
    codec::flac::{DecodeError, Decoder, IntegerFrame, compat::ffmpeg::CrcPolicy},
    elementary::Flac,
};
use triergon_harness_protocol::md5;
use triergon_harness_runner::Operation;
use views_worker::{Failure, Result, Rows, require, view, words};

use super::metadata::opened;

// Fixed-block frame, 16 mono samples at 32 kHz, constant signed value -32767.
const MONO_FRAME: &[u8] = b"\xff\xf8\x68\x08\x00\x0f\x26\x00\x80\x01\x6e\x8c";

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Configured,
    Bare,
    Crc,
}

pub(crate) fn prepare<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let mode = match arguments {
        [] => Mode::Configured,
        ["bare"] => Mode::Bare,
        ["crc"] => Mode::Crc,
        _ => return Err("expected configured, bare or CRC FLAC comparison".into()),
    };
    view("flac-integer", move |rows| run(input, mode, rows))
}

fn pack(frame: &IntegerFrame, pcm: &mut Vec<u8>) -> Result {
    let block = frame.samples_per_channel();
    let width = usize::from(frame.bits_per_sample()).div_ceil(8);
    let bytes = block
        .checked_mul(frame.layout().channels())
        .and_then(|count| count.checked_mul(width))
        .ok_or("FLAC integer output size overflow")?;
    require(
        bytes <= (32 << 20) - pcm.len(),
        "FLAC integer comparison exceeds 32 MiB",
    )?;
    pcm.try_reserve(bytes)?;
    let mut planes: Vec<_> = frame.planes().map(|plane| plane.iter()).collect();
    for _ in 0..block {
        for plane in &mut planes {
            let value = plane.next().ok_or("short FLAC integer plane")?;
            pcm.extend_from_slice(&value.to_le_bytes()[..width]);
        }
    }
    Ok(())
}

fn decode(decoder: &mut Decoder, packet: &[u8], frame: &mut IntegerFrame) -> Result {
    let decoded = decoder
        .decode_integer(packet, frame)
        .map_err(Failure::debug)?;
    require(
        decoded.sample_rate == frame.sample_rate()
            && &decoded.layout == frame.layout()
            && decoded.bits_per_sample == frame.bits_per_sample()
            && decoded.samples_per_channel == frame.samples_per_channel()
            && frame.plane(frame.layout().channels()).is_empty(),
        "inconsistent FLAC integer output",
    )
}

fn is_cleared(frame: &IntegerFrame) -> bool {
    frame.samples_per_channel() == 0 && frame.planes().all(<[i32]>::is_empty)
}

/// The format of a frame, which a checksum span may not change.
fn format(frame: &IntegerFrame) -> [u64; 3] {
    words![
        frame.sample_rate(),
        frame.layout().channels(),
        frame.bits_per_sample()
    ]
}

fn run(input: &[u8], mode: Mode, rows: &mut Rows<'_>) -> Result {
    let budget = Budget::new(64 << 20)?;
    let (mut source, mut next) = opened::<Flac>(input).map_err(Failure::debug)?;
    let track = source.reader().stream().ok_or("missing FLAC track")?;
    let configuration = match mode {
        Mode::Bare => &[],
        Mode::Configured | Mode::Crc => track.configuration(),
    };
    let mut decoder = Decoder::new_in(configuration, &budget).map_err(Failure::debug)?;
    let mut integer = decoder.integer_frame();
    let mut pcm = Vec::new();
    let mut coded = None;
    let mut samples = 0;
    let cancel = AtomicBool::new(false);
    while let Some(packet) = next {
        decode(&mut decoder, packet.payload(), &mut integer)?;
        let observed = format(&integer);
        require(
            *coded.get_or_insert(observed) == observed,
            "FLAC stream changed format within the checksum span",
        )?;
        pack(&integer, &mut pcm)?;
        samples += integer.samples_per_channel() as u64;
        next = source.next_packet(&cancel).map_err(Failure::debug)?;
    }
    let [rate, channels, bits] = coded.ok_or("no decoded FLAC frames")?;
    rows.row_with(3, &[rate, channels, bits, samples], &md5::digest(&pcm))?;
    match mode {
        Mode::Crc => return check_crc(&budget, rows),
        Mode::Bare => {
            decode(&mut decoder, MONO_FRAME, &mut integer)?;
            pcm.clear();
            pack(&integer, &mut pcm)?;
            let [rate, channels, bits] = format(&integer);
            let fields = words![rate, channels, bits, integer.samples_per_channel()];
            rows.row_with(3, &fields, &md5::digest(&pcm))?;
        }
        Mode::Configured => {}
    }
    require(
        decoder.decode_integer(&[], &mut integer).is_err() && is_cleared(&integer),
        "failed FLAC frame retained integer samples",
    )
}

fn check_crc(budget: &Budget, rows: &mut Rows<'_>) -> Result {
    let mut bad_footer = MONO_FRAME.to_vec();
    let last = bad_footer.last_mut().ok_or("missing FLAC CRC footer")?;
    *last ^= 1;
    for (mode, policy) in [None, Some(CrcPolicy::Ignore), Some(CrcPolicy::Reject)]
        .into_iter()
        .enumerate()
    {
        let mut decoder = Decoder::new_in(&[], budget).map_err(Failure::debug)?;
        if let Some(policy) = policy {
            decoder = decoder.with_crc_policy(policy);
        }
        let mut integer = decoder.integer_frame();
        for (index, packet) in [MONO_FRAME, &bad_footer, MONO_FRAME]
            .into_iter()
            .enumerate()
        {
            let result = decoder.decode_integer(packet, &mut integer);
            let rejected = policy == Some(CrcPolicy::Reject) && index == 1;
            let mut pcm = Vec::new();
            if rejected {
                require(
                    matches!(result, Err(DecodeError::CrcMismatch)) && is_cleared(&integer),
                    "FLAC CRC rejection did not clear the decoded frame",
                )?;
            } else {
                result.map_err(Failure::debug)?;
                pack(&integer, &mut pcm)?;
            }
            let fields = words![mode, index, rejected, integer.samples_per_channel()];
            rows.row_with(4, &fields, &md5::digest(&pcm))?;
        }
    }
    Ok(())
}
