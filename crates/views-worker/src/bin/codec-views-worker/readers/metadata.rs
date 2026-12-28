//! The track properties and tags that a general-purpose demuxer publishes.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::atomic::AtomicBool;

use triergon::elementary::{self, Format};
use triergon::framing::{flac, vorbis::VorbisHeaders};
use triergon::ogg;
use triergon::{CodecId, PacketInfo, TimeBase, TrackInfo};
use triergon_harness_runner::{Operation, records::ABSENT};
use views_worker::{Result, Rows, Word, no_arguments, require, view, words};

use super::tags;

mod ogg_wire;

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

/// Take a length and that many bytes from the front of `data`.
fn sized<'a>(data: &mut &'a [u8], length: impl Fn([u8; 4]) -> u32) -> Option<&'a [u8]> {
    let (size, rest) = data.split_first_chunk::<4>()?;
    let (value, rest) = rest.split_at_checked(length(*size) as usize)?;
    *data = rest;
    Some(value)
}

/// The entries of a Vorbis comment block up to its first truncated one, with lowercase
/// keys under the names other containers give them.
fn comments(mut data: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut entries = Vec::new();
    let Some(_vendor) = sized(&mut data, u32::from_le_bytes) else {
        return entries;
    };
    let Some((count, mut data)) = data.split_first_chunk::<4>() else {
        return entries;
    };
    for _ in 0..u32::from_le_bytes(*count) {
        let Some(entry) = sized(&mut data, u32::from_le_bytes) else {
            break;
        };
        let Some(equals) = entry.iter().position(|&byte| byte == b'=') else {
            continue;
        };
        let key = match entry[..equals].to_ascii_lowercase().as_slice() {
            b"albumartist" => b"album_artist".to_vec(),
            b"tracknumber" => b"track".to_vec(),
            b"discnumber" => b"disc".to_vec(),
            b"description" => b"comment".to_vec(),
            key => key.to_vec(),
        };
        entries.push((key, entry[equals + 1..].to_vec()));
    }
    entries
}

/// A row for each tag, then one with their number.
fn report_comments(pairs: &[(Vec<u8>, Vec<u8>)], rows: &mut Rows<'_>) -> Result {
    for (key, value) in pairs {
        let payload = [key.as_slice(), value.as_slice()].concat();
        rows.row_with(5, &words![key.len(), value.len()], &payload)?;
    }
    rows.row(7, &words![pairs.len()])
}

/// The image of a base64 FLAC PICTURE block.
fn cover_art(encoded: &[u8]) -> Option<Vec<u8>> {
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = Vec::new();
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
    // The kind, two length-prefixed strings, four dimensions and a length-prefixed image
    // (RFC 9639 §8.8).
    let mut block = bytes.get(4..)?;
    let _media_type = sized(&mut block, u32::from_be_bytes)?;
    let _description = sized(&mut block, u32::from_be_bytes)?;
    block = block.get(16..)?;
    let image = sized(&mut block, u32::from_be_bytes)?;
    (!image.is_empty()).then(|| image.to_vec())
}

pub(crate) fn ogg_tracks<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    no_arguments(arguments)?;
    view("ogg-tracks", move |rows| {
        let reader =
            match ogg::BlockingReader::open_seekable(Cursor::new(input), ogg::Limits::default()) {
                Ok(reader) => reader,
                Err(error) => return rows.refusal(&[], error),
            };
        if reader.tracks().is_empty() {
            return rows.row(8, &[]);
        }
        let mut attachments = Vec::new();
        for track in reader.tracks() {
            ogg_wire::check(input, track)?;
            let config = track.configuration();
            let (identification, setup) = match track.codec() {
                CodecId::Vorbis if !config.is_empty() => {
                    let headers = VorbisHeaders::from_laced(config)?;
                    (headers.identification, headers.setup)
                }
                CodecId::Theora => theora_headers(config).unwrap_or((config, &[])),
                CodecId::Flac => (streaminfo(config), &[][..]),
                _ => (config, &[][..]),
            };
            let frame = track
                .frame_rate()
                .and_then(|(num, den)| TimeBase::new(u64::from(den), u64::from(num)).ok());
            let fields = words![
                codec(track.codec()),
                track.sample_rate().unwrap_or(0),
                track.channels().unwrap_or(0),
                frame.map_or(0, TimeBase::denominator),
                frame.map_or(0, TimeBase::numerator),
                track.end().map_or(ABSENT, Word::word),
                track.header_error().is_some(),
                track.is_configured(),
                track.codec_tag().len()
            ];
            rows.row_with(2, &fields, track.codec_tag())?;
            for block in [identification, setup] {
                rows.row_with(3, &words![block.len()], block)?;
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
            for (_, value) in pairs.extract_if(.., |(key, _)| key == b"metadata_block_picture") {
                attachments.extend(cover_art(&value));
            }
            report_comments(&pairs, rows)?;
            if let Some(error) = track.header_error() {
                rows.refusal(&words![track.serial()], error)?;
            }
        }
        attachments.sort();
        for image in attachments {
            rows.row_with(6, &words![image.len()], &image)?;
        }
        Ok(())
    })
}

type Reader<'a, F> = elementary::BlockingReader<F, Cursor<&'a [u8]>>;

/// A reader of `input` and its first packet.
pub(super) fn opened<F: Format>(
    input: &[u8],
) -> triergon::Result<(Reader<'_, F>, Option<elementary::Packet>)> {
    let mut reader = elementary::BlockingReader::<F, _>::open_seekable(
        Cursor::new(input),
        elementary::Limits::default(),
    )?;
    let first = reader.next_packet(&AtomicBool::new(false))?;
    Ok((reader, first))
}

/// Read the remaining packets, after which the reader knows its trailing tags.
pub(super) fn read_to_end<F: Format>(reader: &mut Reader<'_, F>) -> triergon::Result<()> {
    let cancel = AtomicBool::new(false);
    while reader.next_packet(&cancel)?.is_some() {}
    Ok(())
}

pub(super) fn elementary<F: Format>(input: &[u8], family: &str, rows: &mut Rows<'_>) -> Result {
    let (mut reader, first) = match opened::<F>(input) {
        Ok(opened) => opened,
        Err(error) => return rows.refusal(&[], error),
    };
    let Some(track) = reader.reader().stream() else {
        return rows.row(8, &[]);
    };
    // Rate and channels of these families are checked against the source bits instead.
    let (rate, channels) = match family {
        "aac" => (0, 0),
        "eac3" => (track.sample_rate(), 0),
        _ => (track.sample_rate(), track.channels().unwrap_or(0)),
    };
    if matches!(family, "aac" | "eac3") {
        let first = first
            .as_ref()
            .ok_or("audio track has no first source packet")?;
        check_audio_properties(input, family, track, first)?;
    }
    let config = streaminfo(track.configuration());
    let fields = words![
        match track.codec_tag() {
            b"mp1" => 6,
            b"mp2" => 7,
            _ => codec(track.codec()),
        },
        rate,
        channels,
        track.duration().unwrap_or(ABSENT),
        first
            .as_ref()
            .and_then(|packet| packet.trim().start)
            .unwrap_or(0),
        config.len()
    ];
    rows.row_with(2, &fields, config)?;
    if family == "mp3"
        && let Err(error) = read_to_end(&mut reader)
    {
        rows.refusal(&[], error)?;
    }
    let metadata = reader.reader();
    let mut pairs = flac_comments(metadata.stream().map_or(&[], TrackInfo::configuration))?;
    if pairs.is_empty() {
        pairs = tags::collect(metadata.tags());
    }
    report_comments(&pairs.into_iter().collect::<Vec<_>>(), rows)
}

/// The published comments of a FLAC configuration, the values of a repeated key joined.
fn flac_comments(configuration: &[u8]) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
    let mut joined = BTreeMap::<_, Vec<u8>>::new();
    let Ok(blocks) = flac::metadata_blocks(configuration) else {
        return Ok(joined);
    };
    for block in blocks {
        let block = block?;
        if block.kind != flac::VORBIS_COMMENT {
            continue;
        }
        for (key, value) in comments(block.body) {
            if !tags::selected(&key) {
                continue;
            }
            joined
                .entry(key)
                .and_modify(|joined| {
                    joined.push(b';');
                    joined.extend(&value);
                })
                .or_insert(value);
        }
    }
    Ok(joined)
}

fn check_audio_properties(
    input: &[u8],
    family: &str,
    track: &elementary::Track,
    first: &elementary::Packet,
) -> Result {
    let start = usize::try_from(first.offset())?;
    let end = start
        .checked_add(first.payload().len())
        .ok_or("audio extent overflow")?;
    let payload = input
        .get(start..end)
        .ok_or("audio extent lies outside the original source")?;
    require(
        payload == first.payload(),
        "first audio packet differs from its raw source extent",
    )?;
    let (rate, channels) = if family == "aac" {
        let [0xff, sync, mode, flags, ..] = payload else {
            return Err("ADTS metadata has no complete identification prefix".into());
        };
        require(
            sync & 0xf6 == 0xf0,
            "ADTS metadata did not use a valid sync and layer",
        )?;
        let rates = [
            96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
        ];
        let rate = *rates
            .get(usize::from((mode >> 2) & 15))
            .ok_or("reserved ADTS frequency")?;
        let channels = match (mode & 1) << 2 | flags >> 6 {
            0 => None,
            7 => Some(8),
            code => Some(code),
        };
        (rate, channels)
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
    require(
        track.sample_rate() == rate && track.channels() == channels,
        "elementary track rate or channels differ from the source bits",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(vendor: u32, entries: &[&[u8]]) -> Vec<u8> {
        let mut block = [&vendor.to_le_bytes()[..], b"abc", &3_u32.to_le_bytes()].concat();
        for entry in entries {
            block.extend((entry.len() as u32).to_le_bytes());
            block.extend(*entry);
        }
        block
    }

    #[test]
    fn comments_end_at_the_first_truncated_entry() {
        let block = block(3, &[b"TrackNumber=7", b"no separator", b"TITLE=a=b"]);
        let track = (b"track".to_vec(), b"7".to_vec());
        let title = (b"title".to_vec(), b"a=b".to_vec());
        assert_eq!(comments(&block), [track.clone(), title]);
        assert_eq!(comments(&block[..block.len() - 1]), [track]);
    }

    #[test]
    fn a_truncated_vendor_leaves_no_comments() {
        assert!(comments(&block(1000, &[b"a=b"])).is_empty());
        assert!(comments(&[1, 0]).is_empty());
    }

    #[test]
    fn cover_art_is_the_image_of_the_picture_block() {
        // Kind 3, type "a", no description, four empty dimensions, image "hi".
        let encoded = b"AAAAAwAAAAFhAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACaGk=";
        assert_eq!(cover_art(encoded).as_deref(), Some(&b"hi"[..]));
        assert_eq!(cover_art(&encoded[..40]), None);
        assert_eq!(cover_art(b"****"), None);
    }
}
