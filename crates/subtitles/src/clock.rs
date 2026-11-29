use triergon_core::{Result, Rounding, TimeBase};

/// A packet's original timestamps and duration, in ticks of one time base.
///
/// An absent timestamp or duration is represented by `None`. Zero duration
/// and negative timestamps are valid values. A receiver that requires a
/// time base can use `TimeBase` directly. Use `()` for a clock that carries
/// timestamps only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PacketClock<T = i64, B = Option<TimeBase>, D = Option<T>> {
    /// Presentation timestamp.
    pub pts: Option<T>,
    /// Decoding timestamp.
    pub dts: Option<T>,
    /// Packet duration.
    pub duration: D,
    /// Seconds per tick.
    pub timebase: B,
}

impl PacketClock {
    /// A presentation timestamp already expressed in microseconds.
    #[must_use]
    pub const fn from_microseconds(pts: Option<i64>) -> Self {
        Self {
            pts,
            dts: None,
            duration: None,
            timebase: Some(TimeBase::MICROSECONDS),
        }
    }

    #[inline]
    pub(crate) fn pts_microseconds(self) -> Result<Option<i64>> {
        match (self.timebase, self.pts) {
            (Some(base), pts) if base == TimeBase::MICROSECONDS => Ok(pts),
            (Some(base), Some(pts)) => base
                .rescale(pts, TimeBase::MICROSECONDS, Rounding::NearestAway)
                .map(Some),
            _ => Ok(None),
        }
    }
}

impl<T> PacketClock<T, TimeBase, ()> {
    /// Timestamps in a known time base, with no duration carried.
    #[must_use]
    pub const fn timestamps(pts: Option<T>, dts: Option<T>, timebase: TimeBase) -> Self {
        Self {
            pts,
            dts,
            timebase,
            duration: (),
        }
    }
}
