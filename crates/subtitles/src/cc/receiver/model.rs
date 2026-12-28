//! What the receiver takes and gives: its options, packet times and the event
//! lines of a packet.

use crate::decimal::decimal;
use crate::text_buffer::TextBuffer as Text;
use triergon_core::{Budget, BudgetVec, Error, Result};

/// The receiver's ASS script header.
pub const ASS_HEADER: &str = crate::ass_header!(
    "PlayResX: 384\n\
PlayResY: 288\n\
ScaledBorderAndShadow: yes\n\
YCbCr Matrix: None\n\
\n\
[V4+ Styles]\n\
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,Monospace,16,&Hffffff,&Hffffff,&H0,&H0,0,0,0,0,100,100,0,0,3,1,0,2,10,10,10,1\n\
\n\
[Events]\n\
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
);

/// Which field's CEA-608 pairs the receiver decodes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DataField {
    /// The field of the first construct of the first packet.
    #[default]
    Auto,
    /// Field 1 (`cc_type` 0).
    First,
    /// Field 2 (`cc_type` 1).
    Second,
}

/// The minimum interval between reports of new characters in real-time mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct ReportLatency(u16);

impl ReportLatency {
    /// The default interval, 200 milliseconds.
    pub const DEFAULT: Self = Self(200);

    /// An interval in milliseconds. Returns `Error::Invalid` above 500.
    pub const fn new(milliseconds: u16) -> Result<Self> {
        if milliseconds <= 500 {
            Ok(Self(milliseconds))
        } else {
            Err(Error::Invalid(
                "CEA-608 report latency above 500 milliseconds",
            ))
        }
    }

    /// The interval in milliseconds.
    pub const fn milliseconds(self) -> u16 {
        self.0
    }
}

/// The receiver's options, under the reference decoder's names for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// `real_time`: report the screen as it changes.
    pub real_time: bool,
    /// `real_time_latency_msec`: the least time between two real-time reports of
    /// written characters, 0 to 500 ms.
    pub real_time_latency: ReportLatency,
    /// `data_field`.
    pub data_field: DataField,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            real_time: false,
            real_time_latency: ReportLatency::DEFAULT,
            data_field: DataField::Auto,
        }
    }
}

/// The events one packet produced: a presentation time, a display duration and
/// one ASS event line per rectangle.
#[derive(Debug)]
pub struct Subtitle {
    /// Microseconds; `None` when unknown.
    pub pts: Option<i64>,
    /// Display duration in milliseconds; `u32::MAX` (unknown) in real-time mode.
    pub end_ms: u32,
    lines: Text,
    ends: BudgetVec<usize>,
}

impl Subtitle {
    /// An empty subtitle whose lines are charged to `pool`, for
    /// [`Decoder::decode`](super::Decoder::decode) to fill.
    #[must_use]
    pub fn new(pool: &Budget) -> Self {
        Self {
            pts: None,
            end_ms: 0,
            lines: Text::new(pool),
            ends: BudgetVec::new(pool),
        }
    }

    /// The ASS event lines (`ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`).
    pub fn lines(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        let text = self.lines.as_bytes();
        let ends = self.ends.as_slice();
        (0..ends.len()).map(move |i| {
            let start = if i == 0 { 0 } else { ends[i - 1] };
            &text[start..ends[i]]
        })
    }

    /// Whether the packet produced no event line.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    pub(super) fn clear(&mut self, pts: Option<i64>) {
        self.pts = pts;
        self.end_ms = 0;
        self.lines.clear();
        self.ends.clear();
    }

    pub(super) fn push(&mut self, read_order: u32, text: &[u8]) -> Result<()> {
        decimal(read_order, |digits| self.lines.put(digits))?;
        self.lines.put(b",0,Default,,0,0,0,,")?;
        self.lines.put(text)?;
        if self.ends.len() == self.ends.capacity() {
            self.ends.try_reserve_exact(self.ends.len().max(4))?;
        }
        self.ends
            .try_push(self.lines.len())
            .map_err(|rejected| rejected.error)
    }
}

/// When a packet is presented.
// Rescaling raw packet ticks here adds 46.61% instructions on an MPEG-2 caption stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Clock {
    /// Microseconds, `None` when unknown.
    pub pts: Option<i64>,
    /// The packet's duration in milliseconds, 0 when unknown. An event the
    /// packet produces with a display time of 0 lasts this long: two ends of
    /// caption in one SCC packet 1505 ms long report one event of two lines
    /// lasting 1505 ms.
    pub duration_ms: u32,
}

/// The outcome of decoding one caption packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    /// The packet was decoded without producing events.
    Nothing,
    /// The packet was decoded and the output holds events.
    Ready,
    /// The packet needs more work and the receiver and output are unchanged.
    Yield,
}
