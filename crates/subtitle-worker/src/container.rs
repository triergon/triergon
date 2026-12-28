//! Preparation: one subtitle track's packets in demux order, read through the
//! Triergon container readers before any timed interval.
//!
//! The file is read in bounded windows, and only
//! the selected track's packets are kept, so preparation holds little more
//! than those packets. Matroska and ISO BMFF go through [`AnyReader`], MPEG-TS
//! and M2TS through [`ts`].

pub mod ts;

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use triergon::isobmff::CursorStatus;
use triergon::isobmff::compat::mov::edits::{EditCursor, EditLimits};
use triergon::source::InputReceiver;
use triergon::{
    AnyReader, Budget, Bytes, CodecId, ContainerReader, Event, InputWindow, MediaKind, PacketInfo,
    SourceCapabilities, SourceId, Step, TimeBase, TrackId, TrackInfo, WorkBudget,
};
use triergon_mpegts::PacketFormat;

pub use triergon_harness_runner::Result;

/// One demuxed packet, copied out of the reader.
#[derive(Clone, Debug)]
pub struct Packet {
    pub pts: Option<i64>,
    pub dts: Option<i64>,
    pub duration: Option<i64>,
    pub data: Vec<u8>,
}

/// One selected track: its configuration, packet clock and packets.
#[derive(Clone, Debug)]
pub struct Track {
    pub configuration: Vec<u8>,
    pub time_base: TimeBase,
    pub packets: Vec<Packet>,
}

impl Track {
    /// Each packet's PTS in microseconds.
    pub fn pts_microseconds(&self) -> Vec<Option<i64>> {
        self.packets
            .iter()
            .map(|packet| microseconds(packet.pts?, self.time_base))
            .collect()
    }
}

/// The largest window handed to a reader at once: small enough that the
/// window and its copy reuse the same heap pages from request to request.
const WINDOW: usize = 64 * 1024;

/// Reads into `buffer` until it is full or the input ends.
pub fn fill(input: &mut impl Read, buffer: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match input.read(&mut buffer[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// Fills `buffer` from `offset`, stopping at the end of the file.
fn read_at(file: &mut File, offset: u64, buffer: &mut [u8]) -> Result<usize> {
    file.seek(SeekFrom::Start(offset))?;
    fill(file, buffer)
}

/// What a Matroska file starts with: the identifier of its EBML header.
pub const EBML: [u8; 4] = [0x1a, 0x45, 0xdf, 0xa3];

/// The first bytes of `file`, enough to tell its format.
pub fn head(file: &Path) -> Result<Vec<u8>> {
    let mut head = Vec::with_capacity(1024);
    File::open(file)?.take(1024).read_to_end(&mut head)?;
    Ok(head)
}

/// The `ordinal`th track (from 0) whose codec is `codec` in a Matroska, ISO
/// BMFF or transport stream file, on the reference demuxer's clock: Matroska
/// packets in ticks of the segment's TimestampScale with the DTS equal to the
/// PTS, ISO BMFF subtitle tracks through their edit list ([`edited_packets`]),
/// transport streams as [`ts`] reads them.
pub fn read_file_track(file: &Path, codec: CodecId, ordinal: usize) -> Result<Track> {
    let selection = Selection::Codec(codec);
    if let Some(format) = PacketFormat::detect(&head(file)?) {
        return ts::read(file, format, selection, ordinal);
    }
    Ok(read(File::open(file)?, selection, ordinal)?.0)
}

/// The `ordinal`th video track (from 0, whatever its codec) of a Matroska or
/// ISO BMFF file, on the clock [`read_file_track`] reads it with (an ISO BMFF
/// video track's edit list is not applied), with its codec when it is H.264 or
/// HEVC. A transport stream's video is read packet by packet with
/// [`ts::for_each_packet`].
pub fn read_file_video_track(file: &Path, ordinal: usize) -> Result<(Track, Option<CodecId>)> {
    read(File::open(file)?, Selection::Video, ordinal)
}

/// Which tracks a reader counts.
#[derive(Clone, Copy)]
pub enum Selection {
    Codec(CodecId),
    Video,
}

/// The track on the reference demuxer's clock, and its codec when it is H.264
/// or HEVC.
fn read(mut input: File, selection: Selection, ordinal: usize) -> Result<(Track, Option<CodecId>)> {
    let pool = Budget::new(1 << 30)?;
    let length = input.metadata().map_or(0, |metadata| metadata.len());
    let capabilities = SourceCapabilities {
        length: Some(length),
        random_access: true,
    };
    let mut head = [0; 64];
    let n = read_at(&mut input, 0, &mut head)?;
    let mut reader = AnyReader::open(&head[..n], &pool, SourceId(1), capabilities)?;
    let cancel = AtomicBool::new(false);
    let mut selected: Option<TrackId> = None;
    let mut packets = Vec::new();
    let mut time_base = None;
    let mut window = Vec::new();
    loop {
        match reader.step(&mut WorkBudget::new(1 << 20), &cancel)? {
            Step::Ready(Event::Packet(p)) => {
                let id = match selected {
                    Some(id) => id,
                    None => *selected.insert(select(&reader, selection, ordinal)?),
                };
                if p.track() == id {
                    time_base = Some(p.time_base());
                    packets.push(Packet {
                        pts: p.pts(),
                        dts: p.dts(),
                        duration: p.duration(),
                        data: p.payload().to_vec(),
                    });
                }
            }
            Step::Ready(_) | Step::Yield => {}
            Step::NeedInput(r) => {
                if r.offset >= length {
                    reader.finish(r.source, r.token)?;
                } else {
                    let size =
                        usize::try_from((length - r.offset).min(r.maximum as u64))?.min(WINDOW);
                    window.resize(size, 0);
                    let got = read_at(&mut input, r.offset, &mut window)?;
                    let bytes = Bytes::copy_from_slice(&pool, &window[..got])?;
                    reader.provide(&InputWindow::new(r.source, r.token, r.offset, bytes)?)?;
                }
            }
            Step::Backpressure(p) => return Err(format!("reader backpressure {p:?}").into()),
            Step::End(_) => break,
        }
    }
    let id = match selected {
        Some(id) => id,
        None => select(&reader, selection, ordinal)?,
    };
    let track = (0..reader.track_count())
        .filter_map(|i| reader.track(i))
        .find(|t| t.id() == id)
        .ok_or("no such track")?;
    let configuration = track.configuration().to_vec();
    let kind = track.kind();
    let codec = match track.codec() {
        CodecId::H264 => Some(CodecId::H264),
        CodecId::Hevc => Some(CodecId::Hevc),
        _ => None,
    };
    let mut track = Track {
        configuration,
        time_base: time_base.unwrap_or(TimeBase::NANOSECONDS),
        packets,
    };
    match &reader {
        AnyReader::Matroska(mkv) => matroska_clock(&mut track, mkv.timestamp_scale_ns())?,
        AnyReader::Isobmff(mp4) if kind == MediaKind::Subtitle => {
            if let Some((time_base, packets)) = edited_packets(mp4, id, &mut input)? {
                track.time_base = time_base;
                track.packets = packets;
            }
        }
        // The reader's variants depend on the facade's features in the build.
        _ => {}
    }
    Ok((track, codec))
}

/// The id of the `ordinal`th track the selection counts.
fn select(reader: &AnyReader, selection: Selection, ordinal: usize) -> Result<TrackId> {
    Ok((0..reader.track_count())
        .filter_map(|i| reader.track(i))
        .filter(|t| match selection {
            Selection::Codec(codec) => t.codec() == codec,
            Selection::Video => t.kind() == MediaKind::Video,
        })
        .nth(ordinal)
        .ok_or("no such track")?
        .id())
}

/// The packets of an ISO BMFF track with an edit list, repeated, trimmed and
/// shifted as FFmpeg's MOV demuxer emits them, with the track's media clock
/// they are on; `None` without an edit list.
fn edited_packets(
    reader: &triergon::isobmff::Reader,
    id: TrackId,
    input: &mut File,
) -> Result<Option<(TimeBase, Vec<Packet>)>> {
    let track = reader
        .tracks()
        .iter()
        .find(|t| t.id() == id)
        .ok_or("no such track")?;
    let Some(edits) = track.edits() else {
        return Ok(None);
    };
    let media = track.header().time_base()?;
    let movie = reader
        .movie_header()
        .ok_or("no movie header")?
        .time_base()?;
    let mut cursor = EditCursor::new(track.table(), edits, media, movie, EditLimits::default())?;
    let mut packets = Vec::new();
    loop {
        match cursor.poll(&mut WorkBudget::new(1 << 20))? {
            CursorStatus::Yield => {}
            CursorStatus::End => break,
            CursorStatus::Ready => {
                let view = cursor.take_occurrence()?.demux;
                let mut data =
                    vec![0; usize::try_from(view.source_range.end - view.source_range.start)?];
                if read_at(input, view.source_range.start, &mut data)? != data.len() {
                    return Err("sample beyond the file".into());
                }
                packets.push(Packet {
                    pts: view.pts,
                    dts: view.dts,
                    duration: Some(view.duration),
                    data,
                });
            }
        }
    }
    Ok(Some((media, packets)))
}

/// Puts Matroska packets on the reference's clock: ticks of the segment's
/// TimestampScale (`scale` nanoseconds) rather than nanoseconds, the DTS equal
/// to the PTS and durations in ticks.
fn matroska_clock(track: &mut Track, scale: u64) -> Result<()> {
    if track.time_base != TimeBase::NANOSECONDS {
        return Err("unexpected Matroska packet clock".into());
    }
    let nanoseconds = i64::try_from(scale)?;
    let ticks = |ns: i64| ns.div_euclid(nanoseconds);
    for packet in &mut track.packets {
        packet.pts = packet.pts.map(ticks);
        packet.dts = packet.pts;
        packet.duration = packet.duration.map(ticks);
    }
    track.time_base = TimeBase::new(scale, 1_000_000_000)?;
    Ok(())
}

/// `value` in `base` units as microseconds, rounded to nearest with ties away
/// from zero, as the reference's packet-time rescale does.
pub fn microseconds(value: i64, base: TimeBase) -> Option<i64> {
    i64::try_from(rounded(value, base, 1_000_000)).ok()
}

/// `value` ticks of `base` times `scale`, over the base's denominator, rounded
/// to nearest with ties away from zero, exactly. It divides in 64 bits when the
/// product and its rounding fit there, and in 128 bits otherwise: without a
/// divide instruction, as on 32-bit ARM, a 128-bit division is a loop of 128
/// steps and a 64-bit one a short library call.
pub fn rounded(value: i64, base: TimeBase, scale: i64) -> i128 {
    let narrow = || {
        let num = value
            .checked_mul(i64::try_from(base.numerator()).ok()?)?
            .checked_mul(scale)?;
        let den = i64::try_from(base.denominator()).ok()?;
        let half = den / 2;
        Some(if num >= 0 {
            num.checked_add(half)? / den
        } else {
            num.checked_sub(half)? / den
        })
    };
    narrow().map_or_else(|| wide_rounded(value, base, scale), i128::from)
}

fn wide_rounded(value: i64, base: TimeBase, scale: i64) -> i128 {
    let num = i128::from(value) * i128::from(base.numerator()) * i128::from(scale);
    let den = i128::from(base.denominator());
    let half = den / 2;
    if num >= 0 {
        (num + half) / den
    } else {
        (num - half) / den
    }
}

/// The `sub-input` lines for `track`, byte for byte as the reference prints them.
pub fn write_input(out: &mut impl std::io::Write, track: &Track) -> std::io::Result<()> {
    let hex = triergon_harness_protocol::hex;
    writeln!(
        out,
        "{{\"schema\":1,\"operation\":\"subtitle-input\",\"time_base\":[{},{}],\"configuration\":\"{}\",\"packets\":{}}}",
        track.time_base.numerator(),
        track.time_base.denominator(),
        hex(&track.configuration),
        track.packets.len()
    )?;
    let value = |v: Option<i64>| v.map_or("null".to_owned(), |v| v.to_string());
    for (i, p) in track.packets.iter().enumerate() {
        writeln!(
            out,
            "{{\"input\":{i},\"pts\":{},\"dts\":{},\"duration\":{},\"data\":\"{}\"}}",
            value(p.pts),
            value(p.dts),
            p.duration.unwrap_or(0),
            hex(&p.data)
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Packet, TimeBase, Track, matroska_clock, rounded, wide_rounded};

    /// A TimestampScale that does not divide a second keeps its exact length:
    /// 1001 ticks of 3 ms are 3.003 s.
    #[test]
    fn matroska_ticks_last_the_timestamp_scale() {
        for (scale, time_base) in [
            (1_000_000, (1, 1000)),
            (3_000_000, (3, 1000)),
            (2_000_000_000, (2, 1)),
        ] {
            let mut track = Track {
                configuration: Vec::new(),
                time_base: TimeBase::NANOSECONDS,
                packets: vec![Packet {
                    pts: Some(1001 * scale),
                    dts: None,
                    duration: Some(2 * scale),
                    data: Vec::new(),
                }],
            };
            matroska_clock(&mut track, scale.cast_unsigned()).unwrap();
            assert_eq!(
                track.time_base,
                TimeBase::new(time_base.0, time_base.1).unwrap()
            );
            assert_eq!(track.packets[0].pts, Some(1001));
            assert_eq!(track.packets[0].dts, Some(1001));
            assert_eq!(track.packets[0].duration, Some(2));
            assert_eq!(track.pts_microseconds(), [Some(1001 * scale / 1000)]);
        }
    }

    #[test]
    fn rounding_in_64_bits_gives_the_128_bit_result() {
        let values = [
            0,
            1,
            -1,
            44,
            -45,
            90_000,
            -90_001,
            i64::from(i32::MAX),
            i64::from(i32::MIN),
            1 << 40,
            -(1 << 40),
            9_223_372_036_854,
            -9_223_372_036_855,
            i64::MAX / 1000,
            i64::MIN / 1000,
            i64::MAX,
            i64::MIN,
        ];
        let bases = [
            (1, 90_000),
            (1, 1000),
            (1, 1_000_000_000),
            (1001, 30_000),
            (1, 2),
            (3, 7),
            (1, u64::MAX),
            (u64::from(u32::MAX), 1),
            (1 << 40, 3),
        ];
        for (num, den) in bases {
            let base = TimeBase::new(num, den).unwrap();
            for value in values {
                for scale in [1, 1000, 1_000_000] {
                    assert_eq!(
                        rounded(value, base, scale),
                        wide_rounded(value, base, scale),
                        "{value} * {num}/{den} * {scale}"
                    );
                }
            }
        }
    }
}
