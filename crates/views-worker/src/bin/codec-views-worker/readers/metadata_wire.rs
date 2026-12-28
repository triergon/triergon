//! The headers, metadata blocks and tags an elementary reader keeps, field by field.

use std::sync::atomic::AtomicBool;

use triergon::elementary::{Ac3, Adts, Flac, FlacBlockKind, Format, MpegAudio, TagKind};
use triergon::framing::mpeg_audio::{MpegInfoKind, MpegVersion};
use triergon_harness_runner::records::ABSENT;
use views_worker::{Result, Rows, words};

use super::metadata::opened;

/// The facts a format keeps beside its packets.
pub(super) trait Facts: Format {
    fn report(&self, rows: &mut Rows<'_>) -> Result;
}

pub(super) fn run<F: Facts>(input: &[u8], rows: &mut Rows<'_>) -> Result {
    let mut reader = match opened::<F>(input) {
        Ok((reader, _)) => reader,
        Err(error) => return rows.refusal(&[], error),
    };
    // The trailing tag is discovered during the last read.
    let cancel = AtomicBool::new(false);
    let error = loop {
        match reader.next_packet(&cancel) {
            Ok(Some(_)) => {}
            Ok(None) => break None,
            Err(error) => break Some(error),
        }
    };
    reader.reader().format().report(rows)?;
    for tag in reader.reader().tags() {
        let kind = match tag.kind {
            TagKind::Id3v2 => 2,
            TagKind::Id3v1 => 1,
            TagKind::Ape => 3,
        };
        let bytes = tag.bytes.as_deref().unwrap_or_default();
        rows.row_with(5, &words![kind, tag.offset, tag.len, bytes.len()], bytes)?;
    }
    if let Some(track) = reader.reader().stream() {
        let channels = track.channels().unwrap_or(0);
        let duration = track.duration().unwrap_or(ABSENT);
        rows.row(2, &words![track.sample_rate(), channels, duration])?;
    }
    match error {
        Some(error) => rows.refusal(&[], error),
        None => rows.row(7, &[]),
    }
}

impl Facts for Flac {
    fn report(&self, rows: &mut Rows<'_>) -> Result {
        if let Some(info) = self.stream_info() {
            rows.row_with(
                3,
                &words![
                    info.min_block_size,
                    info.max_block_size,
                    info.min_frame_size,
                    info.max_frame_size,
                    info.sample_rate,
                    info.channels,
                    info.bits_per_sample,
                    info.total_samples,
                ],
                &info.md5,
            )?;
        }
        for block in self.metadata() {
            let kind = match block.kind {
                FlacBlockKind::StreamInfo => 0,
                FlacBlockKind::Padding => 1,
                FlacBlockKind::Application => 2,
                FlacBlockKind::SeekTable => 3,
                FlacBlockKind::VorbisComment => 4,
                FlacBlockKind::CueSheet => 5,
                FlacBlockKind::Picture => 6,
                FlacBlockKind::Reserved(kind) => kind,
            };
            let body = block.body.as_deref().unwrap_or_default();
            rows.row_with(6, &words![kind, block.len, body.len()], body)?;
        }
        for point in self.seek_points() {
            rows.row(4, &words![point.sample, point.offset, point.samples])?;
        }
        Ok(())
    }
}

impl Facts for MpegAudio {
    fn report(&self, rows: &mut Rows<'_>) -> Result {
        if let Some(header) = self.header() {
            let version = match header.version {
                MpegVersion::Mpeg1 => 3,
                MpegVersion::Mpeg2 => 2,
                MpegVersion::Mpeg25 => 0,
            };
            rows.row(
                3,
                &words![
                    version,
                    header.layer as u64 + 1,
                    header.crc,
                    header.bitrate_kbps,
                    header.sample_rate,
                    header.padding,
                    header.channel_mode as u64,
                    header.mode_extension,
                    header.copyright,
                    header.original,
                    header.emphasis as u64,
                ],
            )?;
        }
        if let Some(info) = self.info_frame() {
            let kind = match info.frame.kind {
                MpegInfoKind::Xing => 1,
                MpegInfoKind::Info => 2,
                MpegInfoKind::Vbri => 3,
            };
            let toc: &[u8] = info.frame.toc.as_ref().map_or(&[], |value| value);
            rows.row_with(
                6,
                &words![
                    kind,
                    info.offset,
                    info.len,
                    info.consistent,
                    info.frame.frames.map_or(ABSENT, u64::from),
                    info.frame.bytes.map_or(ABSENT, u64::from),
                    toc.len(),
                ],
                toc,
            )?;
        }
        if let Some(lame) = self.lame() {
            rows.row_with(
                4,
                &words![lame.encoder_delay, lame.encoder_padding,],
                &lame.encoder,
            )?;
        }
        Ok(())
    }
}

impl Facts for Adts {
    fn report(&self, rows: &mut Rows<'_>) -> Result {
        if let Some(h) = self.header() {
            rows.row_with(
                3,
                &words![
                    h.mpeg2_id(),
                    h.layer(),
                    h.protection_absent(),
                    h.profile_code(),
                    h.frequency_index(),
                    h.private_bit(),
                    h.channel_configuration(),
                    h.original_copy(),
                    h.home(),
                    h.copyright_id_bit(),
                    h.copyright_id_start(),
                    h.frame_length(),
                    h.buffer_fullness(),
                    h.raw_blocks_minus_one(),
                ],
                &h.raw_prefix(),
            )?;
        }
        Ok(())
    }
}

impl Facts for Ac3 {
    fn report(&self, rows: &mut Rows<'_>) -> Result {
        if let Some(h) = self.header() {
            rows.row(
                3,
                &words![
                    h.frame_bytes,
                    h.sample_rate_hz,
                    h.blocks,
                    h.bsid,
                    h.acmod,
                    h.lfe_on,
                ],
            )?;
        }
        Ok(())
    }
}
