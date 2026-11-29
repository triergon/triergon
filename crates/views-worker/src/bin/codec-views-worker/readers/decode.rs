//! Read ADTS and AC-3-family access units through the elementary reader before decoding.

use std::ffi::OsString;
use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use triergon::PacketInfo;
use triergon::elementary::{Ac3, Adts, BlockingReader, Format, Limits};
use triergon_codec::{AudioDecoder, AudioFrame};
use triergon_harness_runner::Mode;
use triergon_session::mix::Downmix;

use crate::decoded_output::Output;

fn decode<F: Format>(
    input: &[u8],
    mut decoder: impl AudioDecoder<Error: std::fmt::Debug>,
    out: &mut Output,
) -> Result<(), String> {
    let mut reader = BlockingReader::<F, _>::open_seekable(Cursor::new(input), Limits::default())
        .map_err(|error| error.to_string())?;
    let cancel = AtomicBool::new(false);
    let mut downmix = Downmix::default();
    let mut frame = AudioFrame::default();
    let mut pcm = Vec::new();
    let mut bytes = Vec::new();
    while let Some(packet) = reader
        .next_packet(&cancel)
        .map_err(|error| error.to_string())?
    {
        let decoded = decoder
            .decode(packet.payload(), &mut frame)
            .map_err(|error| format!("{error:?}"))?;
        if frame.samples_per_channel == 0 {
            continue;
        }
        pcm.clear();
        downmix.mix(&frame, decoded.downmix.unwrap_or_default(), &mut pcm);
        bytes.clear();
        bytes.extend(pcm.iter().flat_map(|sample| sample.to_le_bytes()));
        out.write(&bytes).map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub(super) fn run(command: &str, args: &[OsString]) -> Result<(), String> {
    let (operation, mode) = command
        .rsplit_once('-')
        .ok_or("missing decoder worker mode")?;
    let (input, extra) = args.split_first().ok_or("missing elementary input")?;
    let input = triergon_harness_runner::read_input(input).map_err(|error| error.to_string())?;
    let run = match operation {
        "audio-aac" => |input: &[u8], out: &mut Output| {
            decode::<Adts>(input, triergon_codec_aac::Decoder::new(), out)
        },
        "audio-ac3" | "audio-eac3" => |input: &[u8], out: &mut Output| {
            decode::<Ac3>(input, triergon_codec_ac3::Decoder::new(), out)
        },
        _ => return Err("unknown elementary decode operation".into()),
    };
    let (mode, iterations, raw) = match (mode, extra) {
        ("bench", [iterations]) => {
            let iterations = iterations
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
                .filter(|&n| n != 0)
                .ok_or("invalid iteration count")?;
            (Mode::Bench, u64::from(iterations), None)
        }
        ("raw", [path]) => (Mode::Fold, 1, Some(Path::new(path))),
        ("memory", []) => (Mode::Memory, 1, None),
        ("fold", []) => (Mode::Fold, 1, None),
        _ => return Err("invalid elementary decode arguments".into()),
    };
    Output::start(raw)
        .map_err(|error| error.to_string())?
        .run(mode, iterations, |out| run(&input, out))
}
