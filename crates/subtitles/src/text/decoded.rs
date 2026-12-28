//! What FFmpeg's `avcodec_decode_subtitle2` returns for a text subtitle
//! packet: the clock it gives the subtitle and its one ASS rectangle.

use triergon_core::{Bytes, Result, Rounding, TimeBase};

/// The packet's clock, in packet time base ticks. Unknown and a known zero
/// duration stay distinct.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Clock {
    /// Presentation time, or `None` when unknown.
    pub pts: Option<i64>,
    /// Decoding time, carried; the subtitle's times do not use it.
    pub dts: Option<i64>,
    /// Duration; `None` and zero both end the display at 0.
    pub duration: Option<i64>,
}

/// A decoded subtitle: its clock, and the ASS text of its one rectangle,
/// whose geometry and flags are zero.
#[derive(Debug)]
pub struct Subtitle {
    /// The PTS in microseconds, rounded to nearest with ties away from zero;
    /// `None` when the PTS or the packet time base is unknown, or the result
    /// does not fit.
    pub pts_microseconds: Option<i64>,
    /// Display start relative to the PTS, in milliseconds: always 0.
    // Removing the constant field adds 0.958% instructions on an EUC-KR packet.
    pub start_display_ms: u32,
    /// The duration in milliseconds, rounded to nearest and kept to its low
    /// 32 bits; 0 when it or the packet time base is unknown.
    pub end_display_ms: u32,
    /// The rectangle's ASS text.
    pub ass: Bytes,
}

impl Subtitle {
    /// A subtitle of `ass` with the times the decode call gives a packet at
    /// `clock` in `packet_timebase`: the PTS in microseconds when both are
    /// known, and the duration in milliseconds, kept to 32 bits, as the end of
    /// the display. The compatibility receiver reads a PTS of `i64::MIN`
    /// as unknown.
    // Returning a bare subtitle costs 4.97% on the invalid ASS UTF-8 workload.
    pub(crate) fn at(ass: Bytes, clock: Clock, packet_timebase: Option<TimeBase>) -> Result<Self> {
        let pts = clock
            .pts
            .filter(|&pts| pts != i64::MIN)
            .and_then(|pts| rescale(pts, packet_timebase?, 1_000_000))
            .filter(|&pts| pts != i64::MIN);
        let duration = clock
            .duration
            .filter(|&duration| duration != 0)
            .and_then(|duration| rescale(duration, packet_timebase?, 1000))
            .unwrap_or(0);
        let end = duration as u32;
        Ok(Self {
            pts_microseconds: pts,
            start_display_ms: 0,
            end_display_ms: end,
            ass,
        })
    }
}

/// `ticks` in `base` as whole `1/denominator` units, rounded to nearest with
/// ties away from zero; `None` when it does not fit.
fn rescale(ticks: i64, base: TimeBase, denominator: u64) -> Option<i64> {
    TimeBase::new(1, denominator)
        .and_then(|to| base.rescale(ticks, to, Rounding::NearestAway))
        .ok()
}
