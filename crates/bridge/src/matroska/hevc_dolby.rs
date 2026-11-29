//! HEVC Annex B and AC-3 family feeds with borrowed packet storage.

mod clock;
pub use clock::MatroskaHevcClock;

use super::{check_limit, probe_clock::syncframe_duration_ns};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_bitstream::crc::Crc16A52;
use triergon_core::{Error, Result, WorkBudget};
use triergon_framing::{
    BuildStep,
    ac3::{self, Ac3Family, Ac3FrameDetails, Ac3FrameHeader},
};

/// Bounds of one AC-3 or E-AC-3 packet.
#[derive(Clone, Copy, Debug)]
pub struct MatroskaDolbyLimits {
    /// The largest packet accepted, in bytes.
    pub maximum_packet_bytes: usize,
    /// The most syncframes accepted in one packet. Exceeding it is `Policy`.
    pub maximum_syncframes: usize,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum DolbyCodec {
    Ac3,
    Ac3Bsid(u8),
    Eac3,
}

impl DolbyCodec {
    pub(super) fn family(self) -> Ac3Family {
        match self {
            Self::Ac3 | Self::Ac3Bsid(_) => Ac3Family::Ac3,
            Self::Eac3 => Ac3Family::Eac3,
        }
    }
}

#[cfg(any(test, feature = "reference-trace"))]
pub(super) fn dolby_duration_ns(family: Ac3Family, raw: &[u8], scale_ns: u64) -> Option<u64> {
    let frame = dolby_final_syncframe(family, raw)?;
    syncframe_duration_ns(frame.coded_samples(), frame.sample_rate_hz, scale_ns)
}

pub(super) fn dolby_final_syncframe(family: Ac3Family, mut raw: &[u8]) -> Option<Ac3FrameHeader> {
    for _ in 0..32 {
        let header = ac3::probe_header(raw).ok()?;
        if header.family != family
            || matches!(
                header.details,
                Ac3FrameDetails::Eac3 {
                    stream_type: 1 | 3,
                    ..
                } | Ac3FrameDetails::Eac3 {
                    substream_id: 1..,
                    ..
                }
            )
        {
            return None;
        }
        let (frame, remaining) = raw.split_at_checked(header.frame_bytes)?;
        if remaining.is_empty() {
            // The reference header parser takes its duration from the final
            // syncframe. The CRC covers bytes after the sync word.
            if Crc16A52::of(&frame[2..]) != 0 {
                return None;
            }
            return Some(header);
        }
        raw = remaining;
    }
    None
}

#[derive(Debug)]
enum DolbyScan<'a> {
    Reading(&'a [u8]),
    Complete,
    Failed(Error),
}

#[derive(Debug)]
pub(super) struct DolbyJob<'a> {
    codec: DolbyCodec,
    data: &'a [u8],
    state: DolbyScan<'a>,
    frames: usize,
    maximum_syncframes: usize,
}

impl<'a> DolbyJob<'a> {
    pub(super) fn new(
        codec: DolbyCodec,
        data: &'a [u8],
        limits: MatroskaDolbyLimits,
    ) -> Result<Self> {
        if data.is_empty() {
            return Err(Error::Invalid("empty Dolby packet"));
        }
        check_limit(data.len(), limits.maximum_packet_bytes)?;
        Ok(Self {
            codec,
            data,
            state: DolbyScan::Reading(data),
            frames: 0,
            maximum_syncframes: limits.maximum_syncframes,
        })
    }

    pub(super) fn family(&self) -> Ac3Family {
        self.codec.family()
    }

    pub(super) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<&'a [u8]>> {
        if let DolbyScan::Failed(error) = self.state {
            return Err(error);
        }
        let result = self.scan(work, cancel);
        if let Err(error) = result {
            self.state = DolbyScan::Failed(error);
        }
        result
    }

    fn scan(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStep<&'a [u8]>> {
        while let DolbyScan::Reading(remaining) = self.state {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(BuildStep::Yield);
            }
            self.frames = self.frames.checked_add(1).ok_or(Error::Overflow)?;
            // Using policy errors for the three discovery and clock count bounds raises gated Matroska counts by 0.113%.
            if self.frames > self.maximum_syncframes {
                return Err(Error::Policy("Matroska Dolby syncframe count"));
            }
            let header = ac3::probe_header(remaining)?;
            if header.family != self.codec.family()
                || matches!(self.codec, DolbyCodec::Ac3Bsid(bsid) if bsid != header.bsid)
            {
                return Err(Error::Invalid("Dolby syncframe disagrees with track codec"));
            }
            let rest = remaining
                .get(header.frame_bytes..)
                .ok_or(Error::Truncated)?;
            if rest.is_empty() {
                self.state = DolbyScan::Complete;
                return Ok(BuildStep::Ready(self.data));
            }
            self.state = DolbyScan::Reading(rest);
        }
        Ok(BuildStep::Complete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: MatroskaDolbyLimits = MatroskaDolbyLimits {
        maximum_packet_bytes: 8 * 1024,
        maximum_syncframes: 2,
    };

    fn eac3_frame() -> &'static [u8] {
        // The independently projected mixed fixture stores the untouched Dolby
        // packet after its 15-byte test record header.
        let mut feed =
            include_bytes!("../../../playback/tests/fixtures/mkv-feed/hevc-dolby.feed").as_slice();
        while let Some((header, remaining)) = feed.split_at_checked(15) {
            let size = u32::from_be_bytes(header[11..].try_into().unwrap()) as usize;
            let (payload, tail) = remaining.split_at(size);
            if header[0] == 2 {
                return payload;
            }
            feed = tail;
        }
        panic!("missing E-AC-3 test packet")
    }

    #[test]
    fn demux_duration_uses_whole_ticks_of_the_final_independent_syncframe() {
        let data = eac3_frame();
        let duration = |raw: &[u8], scale| dolby_duration_ns(Ac3Family::Eac3, raw, scale);
        assert_eq!(duration(data, 1_000_000), Some(32_000_000));
        assert_eq!(duration(data, 3_000_000), Some(30_000_000));
        assert_eq!(duration(data, 64_000_000), None);
        assert_eq!(duration(&data[..data.len() - 1], 1_000_000), None);
        assert_eq!(duration(&data.repeat(2), 1_000_000), Some(32_000_000));
        assert_eq!(duration(&data.repeat(33), 1_000_000), None);
        let mut damaged = data.repeat(2);
        *damaged.last_mut().unwrap() ^= 1;
        assert_eq!(duration(&damaged, 1_000_000), None);

        let mut dependent = data.to_vec();
        dependent[2] = (dependent[2] & 0x3f) | 0x40;
        assert!(matches!(
            ac3::probe_header(&dependent).unwrap().details,
            Ac3FrameDetails::Eac3 { stream_type: 1, .. }
        ));
        assert_eq!(duration(&dependent, 1_000_000), None);
    }

    #[test]
    fn complete_dolby_packet_keeps_its_storage_and_checks_every_syncframe() {
        let packet = eac3_frame().repeat(2);
        let cancel = AtomicBool::new(false);
        let mut job = DolbyJob::new(DolbyCodec::Eac3, &packet, LIMITS).unwrap();
        assert!(matches!(
            job.step(&mut WorkBudget::new(1), &cancel),
            Ok(BuildStep::Yield)
        ));
        let BuildStep::Ready(bytes) = job.step(&mut WorkBudget::new(1), &cancel).unwrap() else {
            panic!("complete syncframes were not published");
        };
        assert!(std::ptr::eq(bytes, packet.as_slice()));
        assert!(matches!(
            job.step(&mut WorkBudget::new(1), &cancel),
            Ok(BuildStep::Complete)
        ));

        let cases = [
            (
                DolbyCodec::Eac3,
                &packet[..packet.len() - 1],
                LIMITS,
                Error::Truncated,
            ),
            (
                DolbyCodec::Ac3,
                packet.as_slice(),
                LIMITS,
                Error::Invalid("Dolby syncframe disagrees with track codec"),
            ),
            (
                DolbyCodec::Eac3,
                packet.as_slice(),
                MatroskaDolbyLimits {
                    maximum_syncframes: 1,
                    ..LIMITS
                },
                Error::Policy("Matroska Dolby syncframe count"),
            ),
        ];
        for (codec, data, limits, expected) in cases {
            let mut job = DolbyJob::new(codec, data, limits).unwrap();
            for _ in 0..2 {
                assert_eq!(
                    job.step(&mut WorkBudget::new(2), &cancel).err(),
                    Some(expected)
                );
            }
        }

        let mut job = DolbyJob::new(DolbyCodec::Eac3, &packet, LIMITS).unwrap();
        assert!(matches!(
            job.step(&mut WorkBudget::new(1), &cancel),
            Ok(BuildStep::Yield)
        ));
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            job.step(&mut WorkBudget::new(1), &cancelled).err(),
            Some(Error::Cancelled)
        );
        assert_eq!(
            job.step(&mut WorkBudget::new(1), &cancel).err(),
            Some(Error::Cancelled)
        );
    }
}
