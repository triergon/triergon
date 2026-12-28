//! One independently addressable TS188 HLS segment through the playback engine:
//! open it from a preloaded forward-only source, select one video and one audio
//! stream, retain every unit through the end of the segment, resolve the
//! application audio clock, materialize each contiguous video feed, and fold
//! video units first and audio units second, followed by their presentation tails.

use crate::packet_fold::Work;
use crate::runner::{Invocation, MAX_INPUT, Result, measure};
use std::sync::atomic::AtomicBool;
use triergon_core::source::ByteSource;
use triergon_core::{Budget, Bytes, InputCursor, SourceCapabilities, SourceId, WorkBudget};
use triergon_harness_protocol::digest::{fold, fold_bytes};
use triergon_hls::segment::{
    HlsAudioCodec, HlsFeedUnit, HlsMediaProfile, HlsSegment, HlsSegmentLimits, HlsSegmentProgress,
    HlsSegmentReader, HlsSegmentTracks, HlsVideoCodec,
};

pub const PREFIX: &str = "hls-";
const OPERATION: &str = "hls-segment-feed";

fn avc_aac(profile: HlsMediaProfile) -> bool {
    profile.video == HlsVideoCodec::Avc && profile.audio == Some(HlsAudioCodec::Aac)
}

impl Work<()> {
    fn fields(&mut self, fields: &[u64]) {
        for &field in fields {
            fold(&mut self.digest, field);
        }
    }

    fn end_packet(&mut self, data: &[u8]) {
        fold_bytes(&mut self.digest, data);
        self.bytes += data.len() as u64;
        self.packets += 1;
    }

    fn video(&mut self, pts: i64, dts: i64, rap: bool, raster: (u32, u32), bytes: &[u8]) {
        let (width, height) = raster;
        let rap = u8::from(rap);
        self.fields(&[
            1,
            pts as u64,
            dts as u64,
            rap.into(),
            width.into(),
            height.into(),
            bytes.len() as u64,
        ]);
        self.end_packet(bytes);
    }

    fn audio(&mut self, pts: i64, duration: i64, bytes: &[u8]) {
        self.fields(&[2, pts as u64, duration as u64, bytes.len() as u64]);
        self.end_packet(bytes);
    }
}

fn open_segment(pool: &Budget, raw: &Bytes, profile: HlsMediaProfile) -> Result<HlsSegment> {
    let id = SourceId(1);
    let input = InputCursor::new(
        pool,
        id,
        SourceCapabilities {
            length: Some(raw.len() as u64),
            random_access: false,
        },
        32768,
    )?;
    let source = ByteSource::new(id, raw.clone(), 32768)?;
    let limits = HlsSegmentLimits::default();
    let mut reader = if avc_aac(profile) {
        HlsSegmentReader::new(input, source, HlsSegmentTracks::default(), limits)
            .map_err(|error| format!("open AVC/AAC segment: {error:?}"))?
    } else {
        HlsSegmentReader::new_media(input, source, profile, limits)
            .map_err(|error| format!("open family segment: {error:?}"))?
    };
    let cancel = AtomicBool::new(false);
    for _ in 0..2_000_000 {
        let progress = reader
            .advance(&mut WorkBudget::new(1 << 20), &cancel)
            .map_err(|error| format!("read segment: {error:?}"))?;
        match progress {
            HlsSegmentProgress::Ready(()) => {
                let segment = reader
                    .take_with_ns_clocks(&cancel)
                    .map_err(|error| format!("take sealed segment: {error:?}"))?;
                return segment.ok_or_else(|| "missing sealed segment".into());
            }
            HlsSegmentProgress::Yield | HlsSegmentProgress::NeedInput(_) => {}
            HlsSegmentProgress::Backpressure(pressure) => {
                return Err(format!(
                    "unexpected preloaded source state: Backpressure {{ requested: {}, available: {} }}",
                    pressure.requested, pressure.available,
                ).into());
            }
        }
    }
    Err("segment never reached logical EOF".into())
}

fn fold_segment(pool: &Budget, segment: HlsSegment, profile: HlsMediaProfile) -> Result<Work<()>> {
    let mut work = Work::default();
    let per_picture_raster = avc_aac(profile);
    for video_pass in [true, false] {
        for unit in segment.access_units() {
            match unit {
                HlsFeedUnit::Video(unit) if video_pass => {
                    let (missing_clock, missing_pts, missing_dts, raster) = if per_picture_raster {
                        (
                            "missing AVC PES clock",
                            "missing AVC PTS",
                            "missing AVC DTS",
                            unit.raster(),
                        )
                    } else {
                        (
                            "missing video PES clock",
                            "missing video PTS",
                            "missing video DTS",
                            segment.initial_raster(),
                        )
                    };
                    let clock = unit.clock().ok_or(missing_clock)?;
                    let bytes = unit.contiguous_feed(pool)?;
                    work.video(
                        clock.pts90.ok_or(missing_pts)?,
                        clock.dts90.ok_or(missing_dts)?,
                        unit.random_access(),
                        (raster.width, raster.height),
                        bytes.as_ref(),
                    );
                }
                HlsFeedUnit::Audio(unit, clock) if !video_pass => {
                    let (pts, duration) = clock
                        .nanoseconds()
                        .ok_or("missing audio nanosecond clock")?;
                    work.audio(pts, duration, unit.bytes());
                }
                _ => {}
            }
        }
    }
    if work.bytes != segment.feed_bytes() as u64
        || work.packets != segment.access_units().len() as u64
    {
        return Err("fold did not account for all sealed feed bytes and units".into());
    }
    work.fields(&[
        segment.video_tail90() as u64,
        segment.audio_tail_ns().ok_or("no selected audio")? as u64,
    ]);
    Ok(work)
}

/// `hls-fold FILE VIDEO AUDIO`, `hls-bench FILE ITERATIONS VIDEO AUDIO` or
/// `hls-memory FILE VIDEO AUDIO`; VIDEO is `avc` or `hevc`, AUDIO `aac`, `ac3` or `eac3`.
pub fn run(args: &[String]) -> Result<()> {
    let invocation = Invocation::parse(args, PREFIX, " VIDEO AUDIO", 2..=2, false)?;
    let [video, audio] = invocation.arguments else {
        return Err("expected VIDEO and AUDIO".into());
    };
    let profile = HlsMediaProfile {
        video: match video.as_str() {
            "avc" => HlsVideoCodec::Avc,
            "hevc" => HlsVideoCodec::Hevc,
            _ => return Err("expected avc or hevc".into()),
        },
        audio: Some(match audio.as_str() {
            "aac" => HlsAudioCodec::Aac,
            "ac3" => HlsAudioCodec::Ac3,
            "eac3" => HlsAudioCodec::Eac3,
            _ => return Err("expected aac, ac3 or eac3".into()),
        }),
    };
    let raw = invocation.input(MAX_INPUT)?;
    if raw.is_empty() || !raw.len().is_multiple_of(188) {
        return Err("input must be bounded TS188".into());
    }
    let pool = Budget::new(256 * 1024 * 1024)?;
    let raw = Bytes::try_from_vec(&pool, raw).map_err(|error| error.error)?;
    measure(&invocation, OPERATION, Some(&pool), || {
        let segment = open_segment(&pool, std::hint::black_box(&raw), profile)?;
        Ok(fold_segment(&pool, segment, profile)?.totals())
    })
}

#[cfg(test)]
mod tests {
    use super::{HlsAudioCodec, HlsMediaProfile, HlsVideoCodec, fold_segment, open_segment};
    use triergon_core::{Budget, Bytes, Error};

    #[test]
    fn measurement_materializes_video_with_the_source_pool() {
        for (fixture, video, audio) in [
            (
                "replay-avc-aac-00.ts",
                HlsVideoCodec::Avc,
                HlsAudioCodec::Aac,
            ),
            (
                "replay-avc-ac3-00.ts",
                HlsVideoCodec::Avc,
                HlsAudioCodec::Ac3,
            ),
            (
                "replay-hevc-ac3-00.ts",
                HlsVideoCodec::Hevc,
                HlsAudioCodec::Ac3,
            ),
        ] {
            let pool = Budget::new(256 * 1024 * 1024).unwrap();
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../harness/fixtures/hls")
                .join(fixture);
            let raw = Bytes::try_from_vec(&pool, std::fs::read(path).unwrap()).unwrap();
            let profile = HlsMediaProfile {
                video,
                audio: Some(audio),
            };
            let segment = open_segment(&pool, &raw, profile).unwrap();
            let foreign_pool = Budget::new(256 * 1024 * 1024).unwrap();
            let Err(error) = fold_segment(&foreign_pool, segment, profile) else {
                panic!("video measurement skipped contiguous_feed for {fixture}");
            };
            assert_eq!(error.downcast_ref::<Error>(), Some(&Error::ForeignPool));
        }
    }
}
