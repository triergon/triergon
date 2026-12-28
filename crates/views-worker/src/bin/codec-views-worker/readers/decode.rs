//! Read ADTS and AC-3-family access units through the elementary reader before decoding.

use std::fmt::Debug;
use std::io::Cursor;
use std::sync::atomic::AtomicBool;

use triergon::PacketInfo;
use triergon::elementary::{Ac3, Adts, BlockingReader, Format, Limits};
use triergon_codec::{AudioDecoder, AudioFrame};
use triergon_session::mix::Downmix;
use views_worker::{Failure, Result};

use crate::decoded_output::{Output, serve};

/// `audio-aac-MODE`, `audio-ac3-MODE` and `audio-eac3-MODE`: the stereo PCM of a stream.
pub(crate) fn command(command: &str, arguments: &[&str]) -> Result {
    match command
        .strip_prefix("audio-")
        .and_then(|name| name.split_once('-'))
    {
        Some(("aac", mode)) => serve(mode, arguments, |input, out| {
            decode::<Adts>(input, triergon_codec_aac::Decoder::new(), out)
        }),
        Some(("ac3" | "eac3", mode)) => serve(mode, arguments, |input, out| {
            decode::<Ac3>(input, triergon_codec_ac3::Decoder::new(), out)
        }),
        _ => Err("unknown elementary decode operation".into()),
    }
}

fn decode<F: Format>(
    input: &[u8],
    mut decoder: impl AudioDecoder<Error: Debug>,
    out: &mut Output,
) -> Result {
    let mut reader = BlockingReader::<F, _>::open_seekable(Cursor::new(input), Limits::default())?;
    let cancel = AtomicBool::new(false);
    let mut downmix = Downmix::default();
    let mut frame = AudioFrame::default();
    let mut pcm = Vec::new();
    let mut bytes = Vec::new();
    while let Some(packet) = reader.next_packet(&cancel)? {
        let decoded = decoder
            .decode(packet.payload(), &mut frame)
            .map_err(Failure::debug)?;
        if frame.samples_per_channel == 0 {
            continue;
        }
        pcm.clear();
        downmix.mix(&frame, decoded.downmix.unwrap_or_default(), &mut pcm);
        bytes.clear();
        bytes.extend(pcm.iter().flat_map(|sample| sample.to_le_bytes()));
        out.write(&bytes)?;
    }
    Ok(())
}
