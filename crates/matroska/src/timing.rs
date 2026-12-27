//! Matroska source time.
//!
//! Container time never loses precision to satisfy another API's clock grid. A
//! packet clock in whole Segment ticks is a separate policy,
//! [`compat::clock`](crate::compat::clock).
use crate::{Error, Result};
use std::num::NonZeroU64;

/// Exact rational nanoseconds. Denominators are bounded by a block's frame count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExactTime {
    numerator: i128,
    denominator: u16,
}

impl ExactTime {
    /// `numerator / denominator` nanoseconds in lowest terms. Fails with
    /// [`Error::Invalid`] for a zero denominator.
    pub fn new(numerator: i128, denominator: u16) -> Result<Self> {
        if denominator == 0 {
            return Err(Error::Invalid("zero time denominator"));
        }
        if denominator == 1 {
            return Ok(Self {
                numerator,
                denominator,
            });
        }
        if numerator == 0 {
            return Ok(Self {
                numerator: 0,
                denominator: 1,
            });
        }
        let mut a = numerator.unsigned_abs();
        let mut b = u128::from(denominator);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let divisor = a as i128;
        Ok(Self {
            numerator: numerator / divisor,
            denominator: (i128::from(denominator) / divisor) as u16,
        })
    }
    /// The signed numerator of the reduced fraction, in nanoseconds.
    pub fn numerator(self) -> i128 {
        self.numerator
    }
    /// The denominator of the reduced fraction, at least 1.
    pub fn denominator(self) -> u16 {
        self.denominator
    }
    /// Round once, to the nearest nanosecond, with ties away from zero.
    pub fn rounded_ns(self) -> Result<i64> {
        if self.denominator == 1 {
            return i64::try_from(self.numerator).map_err(|_| Error::Overflow);
        }
        let d = i128::from(self.denominator);
        let q = self.numerator / d;
        let r = self.numerator % d;
        let v = if r.abs() * 2 >= d {
            q.checked_add(self.numerator.signum())
                .ok_or(Error::Overflow)?
        } else {
            q
        };
        i64::try_from(v).map_err(|_| Error::Overflow)
    }
    /// Round once, to the nearest nanosecond with ties upward, as a duration. Fails
    /// with [`Error::Invalid`] for a negative value and [`Error::Overflow`] past `u64`.
    pub fn rounded_duration_ns(self) -> Result<u64> {
        let n = u128::try_from(self.numerator).map_err(|_| Error::Invalid("negative duration"))?;
        if self.denominator == 1 {
            return u64::try_from(n).map_err(|_| Error::Overflow);
        }
        let d = u128::from(self.denominator);
        u64::try_from((n + d / 2) / d).map_err(|_| Error::Overflow)
    }
}

/// The source timing facts of one frame of a Block, from which
/// [`source`](Self::source) derives its exact time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockTiming {
    /// The Block's timestamp in Segment ticks: Cluster Timestamp plus the Block's
    /// signed relative timestamp.
    pub timestamp_ticks: i128,
    /// TimestampScale: nanoseconds per Segment tick, nonzero.
    pub scale_ns: NonZeroU64,
    /// The track's CodecDelay in nanoseconds; 0 when absent.
    pub codec_delay_ns: u64,
    /// The track's DefaultDuration in nanoseconds; `None` when absent.
    pub default_duration_ns: Option<u64>,
    /// BlockDuration in Segment ticks, covering every frame of the Block; `None`
    /// when absent.
    pub duration_ticks: Option<u64>,
    /// Index of this frame in the Block's lace, below `frames`.
    pub frame: u16,
    /// Number of frames in the Block's lace; 1 when it is not laced.
    pub frames: u16,
}

/// Exact presentation time and duration of one frame, in rational nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacketTiming {
    /// Presentation time; `None` for a later laced frame that no nonzero frame
    /// duration places.
    pub pts: Option<ExactTime>,
    /// Frame duration; `None` when unknown.
    pub duration: Option<ExactTime>,
}

impl BlockTiming {
    pub(crate) fn validate(self) -> Result<()> {
        if self.frames == 0 || self.frame >= self.frames {
            return Err(Error::Invalid("block timing parameters"));
        }
        Ok(())
    }

    /// RFC 9559 §§10.3.5, 11.2: delay is subtracted in nanoseconds.
    #[inline]
    pub(crate) fn source_base_ns(self) -> Result<i128> {
        self.validate()?;
        self.timestamp_ticks
            .checked_mul(i128::from(self.scale_ns.get()))
            .and_then(|n| n.checked_sub(i128::from(self.codec_delay_ns)))
            .ok_or(Error::Overflow)
    }

    /// Frame presentation time when the track default places the lace.
    #[inline(always)]
    pub(crate) fn integral_frame_pts(self, base: i128) -> Result<Option<i128>> {
        match (self.frame, self.default_duration_ns) {
            (0, _) => Ok(Some(base)),
            (frame, Some(duration)) if duration != 0 => Ok(Some(
                base.checked_add(i128::from(duration) * i128::from(frame))
                    .ok_or(Error::Overflow)?,
            )),
            _ => Ok(None),
        }
    }

    /// The exact source time (RFC 9559 §11.2): the Block timestamp in nanoseconds
    /// less CodecDelay, plus the duration of the earlier frames of the lace. The
    /// duration is each frame's share of BlockDuration, or DefaultDuration when
    /// BlockDuration is absent. The Block timestamp is the first frame's and the
    /// later frames follow one another (§10.3.5), so a later frame has a time only
    /// when a nonzero frame duration places it: a zero BlockDuration places none,
    /// DefaultDuration still does. Fails with [`Error::Invalid`] for `frame` outside
    /// `0..frames`, and with [`Error::Overflow`] when a
    /// value does not fit.
    pub fn source(self) -> Result<PacketTiming> {
        let base = self.source_base_ns()?;
        let Some(ticks) = self.duration_ticks else {
            let pts = self
                .integral_frame_pts(base)?
                .map(|pts| ExactTime::new(pts, 1))
                .transpose()?;
            let duration = self
                .default_duration_ns
                .map(|duration| ExactTime::new(i128::from(duration), 1))
                .transpose()?;
            return Ok(PacketTiming { pts, duration });
        };
        let duration = ExactTime::new(
            i128::from(ticks)
                .checked_mul(i128::from(self.scale_ns.get()))
                .ok_or(Error::Overflow)?,
            self.frames,
        )?;
        let pts = if self.frames == 1 {
            Some(ExactTime::new(base, 1)?)
        } else if duration.numerator != 0 {
            Some(self.after(base, duration)?)
        } else {
            self.integral_frame_pts(base)?
                .map(|pts| ExactTime::new(pts, 1))
                .transpose()?
        };
        Ok(PacketTiming {
            pts,
            duration: Some(duration),
        })
    }
    /// The time of this frame when every frame before it in the lace lasts `step`.
    fn after(self, base: i128, step: ExactTime) -> Result<ExactTime> {
        let value = base
            .checked_mul(i128::from(step.denominator))
            .and_then(|n| {
                step.numerator
                    .checked_mul(i128::from(self.frame))
                    .and_then(|step| n.checked_add(step))
            })
            .ok_or(Error::Overflow)?;
        ExactTime::new(value, step.denominator)
    }
}
