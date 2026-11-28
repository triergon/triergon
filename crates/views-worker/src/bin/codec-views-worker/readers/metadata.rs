use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io::{Cursor, Write};
use std::sync::atomic::AtomicBool;

use triergon::elementary::{self, Ac3, Adts, Flac, Format, MpegAudio};
use triergon::framing::{flac, vorbis::VorbisHeaders};
use triergon::ogg;
use triergon::{CodecId, PacketInfo, TrackInfo};

use super::{Totals, tags};

mod ogg_wire;

const ABSENT: u64 = u64::MAX;

fn codec(codec: CodecId) -> u64 {
    match codec {
        CodecId::Flac => 1,
        CodecId::MpegAudio => 2,
        CodecId::Aac => 3,
        CodecId::Ac3 => 4,
        CodecId::Eac3 => 5,
        CodecId::Vorbis => 8,
        CodecId::Opus => 9,
        CodecId::Theora => 10,
        CodecId::Speex => 11,
        _ => 0,
    }
}

fn theora_headers(mut data: &[u8]) -> Option<(&[u8], &[u8])> {
    data = data.strip_prefix(&[2])?;
    let read = |data: &mut &[u8]| {
        let count = data.iter().position(|&byte| byte < 255)?;
        let len = count * 255 + usize::from(data[count]);
        *data = &data[count + 1..];
        Some(len)
    };
    let identification = read(&mut data)?;
    let comments = read(&mut data)?;
    Some((
        data.get(..identification)?,
        data.get(identification + comments..)?,
    ))
}

fn streaminfo(config: &[u8]) -> &[u8] {
    flac::metadata_blocks(config)
        .ok()
        .and_then(|mut blocks| blocks.next()?.ok())
        .filter(|block| {
            block.kind == flac::STREAMINFO && block.body.len() == flac::FlacStreamInfo::BYTES
        })
        .map_or(&[], |block| block.body)
}

fn comments(mut data: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let Some((size, rest)) = data.split_first_chunk::<4>() else {
        return Vec::new();
    };
    let vendor = u32::from_le_bytes(*size) as usize;
    let Some(rest) = rest.get(vendor..) else {
        return Vec::new();
    };
    data = rest;
    let Some((count, rest)) = data.split_first_chunk::<4>() else {
        return Vec::new();
    };
    let count = u32::from_le_bytes(*count);
    data = rest;
    let mut entries = Vec::new();
    for _ in 0..count {
        let Some((size, rest)) = data.split_first_chunk::<4>() else {
            break;
        };
        let size = u32::from_le_bytes(*size) as usize;
        let Some((entry, rest)) = rest.split_at_checked(size) else {
            break;
        };
        data = rest;
        let Some(eq) = entry.iter().position(|&b| b == b'=') else {
            continue;
        };
        let mut key = entry[..eq].to_ascii_lowercase();
        let value = &entry[eq + 1..];
        key = match key.as_slice() {
            b"albumartist" => b"album_artist".to_vec(),
            b"tracknumber" => b"track".to_vec(),
            b"discnumber" => b"disc".to_vec(),
            b"description" => b"comment".to_vec(),
            _ => key,
        };
        entries.push((key, value.to_vec()));
    }
    entries
}

fn emit_comments(
    pairs: &[(Vec<u8>, Vec<u8>)],
    work: &mut Totals,
    trace: &mut Option<&mut dyn Write>,
) -> Result<(), String> {
    for (key, value) in pairs {
        let payload = [key.as_slice(), value.as_slice()].concat();
        work.record_trace(trace, 5, &[key.len() as u64, value.len() as u64], &payload)?;
    }
    Ok(())
}

fn cover_art(encoded: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut bits, mut count) = (0_u32, 0);
    for &char in encoded.iter().take_while(|&&char| char != b'=') {
        let sextet = alphabet.iter().position(|&value| value == char)? as u32;
        bits = (bits << 6) | sextet;
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
        }
    }
    // FLAC PICTURE: kind, two length-prefixed strings, four dimensions,
    // and a length-prefixed image (RFC 9639 §8.8).
    let take_length_prefixed = |data: &[u8]| -> Option<usize> {
        (u32::from_be_bytes(data.get(..4)?.try_into().ok()?) as usize).checked_add(4)
    };
    let mime = 4_usize;
    let desc = mime.checked_add(take_length_prefixed(bytes.get(mime..)?)?)?;
    let image = desc
        .checked_add(take_length_prefixed(bytes.get(desc..)?)?)?
        .checked_add(16)?;
    let remaining = bytes.get(image..)?;
    let end = image.checked_add(take_length_prefixed(remaining)?)?;
    let payload = bytes.get(image + 4..end)?;
    (!payload.is_empty()).then(|| payload.to_vec())
}

pub(super) fn ogg_tracks(
    input: &[u8],
    work: &mut Totals,
    mut trace: Option<&mut dyn Write>,
) -> Result<(), String> {
    let reader =
        match ogg::BlockingReader::open_seekable(Cursor::new(input), ogg::Limits::default()) {
            Ok(reader) => reader,
            Err(error) => return views_worker::refusal(work, &mut trace, &[], error),
        };
    if reader.tracks().is_empty() {
        return work.record_trace(&mut trace, 8, &[], &[]);
    }
    let mut attachments = Vec::new();
    for track in reader.tracks() {
        ogg_wire::check(input, track)?;
        let code = codec(track.codec());
        let config = track.configuration();
        let (identification, setup) = match track.codec() {
            CodecId::Vorbis if !config.is_empty() => {
                let headers =
                    VorbisHeaders::from_laced(config).map_err(|error| error.to_string())?;
                (headers.identification, headers.setup)
            }
            CodecId::Theora => theora_headers(config).unwrap_or((config, &[])),
            CodecId::Flac => (streaminfo(config), &[][..]),
            _ => (config, &[][..]),
        };
        let frame = track
            .frame_rate()
            .and_then(|(num, den)| triergon::TimeBase::new(u64::from(den), u64::from(num)).ok());
        let fields = [
            code,
            u64::from(track.sample_rate().unwrap_or(0)),
            u64::from(track.channels().unwrap_or(0)),
            frame.map_or(0, triergon::TimeBase::denominator),
            frame.map_or(0, triergon::TimeBase::numerator),
            track.end().map_or(ABSENT, |end| end as u64),
            u64::from(track.header_error().is_some()),
            u64::from(track.is_configured()),
            track.codec_tag().len() as u64,
        ];
        work.record_trace(&mut trace, 2, &fields, track.codec_tag())?;
        for block in [identification, setup] {
            work.record_trace(&mut trace, 3, &[block.len() as u64], block)?;
        }
        let prefix = match track.codec() {
            CodecId::Vorbis => b"\x03vorbis".as_slice(),
            CodecId::Theora => b"\x81theora",
            CodecId::Opus => b"OpusTags",
            _ => b"",
        };
        let mut pairs = track
            .comments()
            .and_then(|data| data.strip_prefix(prefix))
            .map_or_else(Vec::new, comments);
        pairs.sort();
        pairs.retain(|(key, value)| {
            if key == b"metadata_block_picture" {
                if let Some(image) = cover_art(value) {
                    attachments.push(image);
                }
                false
            } else {
                true
            }
        });
        emit_comments(&pairs, work, &mut trace)?;
        work.record_trace(&mut trace, 7, &[pairs.len() as u64], &[])?;
        if let Some(error) = track.header_error() {
            views_worker::refusal(work, &mut trace, &[u64::from(track.serial())], error)?;
        }
    }
    attachments.sort();
    for image in attachments {
        work.record_trace(&mut trace, 6, &[image.len() as u64], &image)?;
    }
    Ok(())
}

type Opened<'a, F> = (
    elementary::BlockingReader<F, Cursor<&'a [u8]>>,
    Option<elementary::Packet>,
);

pub(super) fn opened<F: Format>(input: &[u8]) -> triergon::Result<Opened<'_, F>> {
    let mut reader = elementary::BlockingReader::<F, _>::open_seekable(
        Cursor::new(input),
        elementary::Limits::default(),
    )?;
    let first = reader.next_packet(&AtomicBool::new(false))?;
    Ok((reader, first))
}

fn elementary_fields<F: Format>(
    input: &[u8],
    family: &str,
    work: &mut Totals,
    mut trace: Option<&mut dyn Write>,
) -> Result<(), String> {
    let (mut reader, first) = match opened::<F>(input) {
        Ok(opened) => opened,
        Err(error) => return views_worker::refusal(work, &mut trace, &[], error),
    };
    let Some(track) = reader.reader().stream() else {
        return work.record_trace(&mut trace, 8, &[], &[]);
    };
    if matches!(family, "aac" | "eac3") {
        let first = first
            .as_ref()
            .ok_or("audio track has no first source packet")?;
        check_audio_properties(input, family, track, first)?;
    }
    let config = streaminfo(track.configuration());
    let fields = [
        match track.codec_tag() {
            b"mp1" => 6,
            b"mp2" => 7,
            _ => codec(track.codec()),
        },
        if family == "aac" {
            0
        } else {
            u64::from(track.sample_rate())
        },
        if matches!(family, "aac" | "eac3") {
            0
        } else {
            u64::from(track.channels().unwrap_or(0))
        },
        track.duration().unwrap_or(ABSENT),
        first
            .as_ref()
            .and_then(|packet| packet.trim().start)
            .unwrap_or(0) as u64,
        config.len() as u64,
    ];
    work.record_trace(&mut trace, 2, &fields, config)?;
    // The push reader can only discover footer tags by reaching them.
    if family == "mp3" {
        let cancel = AtomicBool::new(false);
        loop {
            match reader.next_packet(&cancel) {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(error) => {
                    views_worker::refusal(work, &mut trace, &[], error)?;
                    break;
                }
            }
        }
    }
    let metadata = reader.reader();
    let mut pairs = tags::collect(metadata.tags());
    if let Ok(blocks) =
        flac::metadata_blocks(metadata.stream().map_or(&[], TrackInfo::configuration))
    {
        let mut flac_comments: BTreeMap<_, Vec<u8>> = BTreeMap::new();
        for block in blocks {
            let block = block.map_err(|error| error.to_string())?;
            if block.kind != flac::VORBIS_COMMENT {
                continue;
            }
            for (key, value) in comments(block.body)
                .into_iter()
                .filter(|(key, _)| tags::selected(key))
            {
                match flac_comments.entry(key) {
                    Entry::Occupied(mut entry) => {
                        entry.get_mut().push(b';');
                        entry.get_mut().extend(value);
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(value);
                    }
                }
            }
        }
        if !flac_comments.is_empty() {
            pairs = flac_comments;
        }
    }
    let pairs: Vec<_> = pairs.into_iter().collect();
    emit_comments(&pairs, work, &mut trace)?;
    work.record_trace(&mut trace, 7, &[pairs.len() as u64], &[])
}

fn check_audio_properties(
    input: &[u8],
    family: &str,
    track: &elementary::Track,
    first: &elementary::Packet,
) -> Result<(), String> {
    let start = usize::try_from(first.offset()).map_err(|error| error.to_string())?;
    let end = start
        .checked_add(first.payload().len())
        .ok_or("audio extent overflow")?;
    let payload = input
        .get(start..end)
        .ok_or("audio extent lies outside the original source")?;
    if payload != first.payload() {
        return Err("first audio packet differs from its raw source extent".into());
    }
    let (rate, channels) = if family == "aac" {
        let [0xff, sync, mode, flags, ..] = payload else {
            return Err("ADTS metadata has no complete identification prefix".into());
        };
        if sync & 0xf6 != 0xf0 {
            return Err("ADTS metadata did not use a valid sync and layer".into());
        }
        let rates = [
            96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
        ];
        let rate = *rates
            .get(usize::from((mode >> 2) & 15))
            .ok_or("reserved ADTS frequency")?;
        let channels = [
            None,
            Some(1),
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
            Some(8),
        ];
        let channel = usize::from((mode & 1) << 2 | flags >> 6);
        (rate, channels[channel])
    } else {
        let [0x0b, 0x77, _, _, coding, _, ..] = payload else {
            return Err("E-AC-3 metadata has no complete identification prefix".into());
        };
        let rates = [48000, 44100, 32000];
        let rate = match coding >> 6 {
            3 => {
                *rates
                    .get(usize::from((coding >> 4) & 3))
                    .ok_or("reserved E-AC-3 half-rate code")?
                    / 2
            }
            code => rates[usize::from(code)],
        };
        let channels = [2, 1, 2, 3, 3, 4, 4, 5];
        (
            rate,
            Some(channels[usize::from((coding >> 1) & 7)] + (coding & 1)),
        )
    };
    if track.sample_rate() != rate || track.channels() != channels {
        return Err("elementary track rate or channels differ from the source bits".into());
    }
    Ok(())
}

pub(super) fn elementary(
    input: &[u8],
    format: &str,
    work: &mut Totals,
    trace: Option<&mut dyn Write>,
) -> Result<(), String> {
    match format {
        "flac" => elementary_fields::<Flac>(input, format, work, trace),
        "mp3" => elementary_fields::<MpegAudio>(input, format, work, trace),
        "aac" => elementary_fields::<Adts>(input, format, work, trace),
        "ac3" | "eac3" => elementary_fields::<Ac3>(input, format, work, trace),
        _ => Err("unknown elementary format".into()),
    }
}
