//! The CEA-608 caption receiver: caption data to timed ASS events, reported
//! as the reference's `cc_dec` decoder reports them.
//!
//! Packets are `cc_data` constructs (three bytes each). The receiver keeps one
//! field's byte pairs, runs them through a two-screen caption memory and reports
//! each caption it finishes as one ASS event line.
//!
//! **Repeated control codes.** CEA-608 sends each control code twice, and a
//! receiver acts on the first and ignores only the immediate repeat (47 CFR
//! 15.119(h)(2)(i)(4), 2011 edition), so a special character whose doubled
//! code is sent twice (four copies in a row) is written twice. The receiver
//! follows the reference instead, as observed: a control code (first byte
//! `0x10` to `0x1F`) equal to the pair before it is ignored however often it
//! repeats, also across packets, and two to five copies of the eighth-note
//! code in a row write one ♪. Any other pair ends the repetition: characters
//! (including a first byte failing parity, written as a block), an XDS pair,
//! or another control code, of either data channel or without a meaning.
//! Pairs dropped before decoding (padding, a second byte failing parity) do
//! not.
//!
//! **Snapshots.** Erase displayed memory, end of caption and, without
//! `real_time`, carriage return capture the displayed screen (an end of
//! caption after showing the other screen) and are reported. Each report
//! starts at the time of the snapshot before it, 0 before the first; the
//! commands that select a mode report nothing themselves.
//!
//! Without `real_time` a report lasts until its snapshot: an end of caption
//! at 4198 ms after one at 2066 ms reports a caption starting at 2066 ms
//! lasting 2132 ms. In pop-on mode it holds the caption captured at the
//! snapshot before (an end of caption clears the displayed screen once it is
//! captured), so a caption is reported when the next end of caption, erase or
//! carriage return removes it; in the other modes it holds the screen just
//! captured, before a carriage return scrolls it. An empty capture is not
//! reported, but its time still starts the next report. The pop-on capture
//! still waiting is reported by [`Decoder::drain`], starting at the latest
//! snapshot and lasting as long as the interval before it, or, after a
//! switch to another mode, by the next pop-on snapshot, as late as it comes:
//! a caption shown at 1000 ms, a roll-up carriage return at 2000 ms and an
//! end of caption at 3000 ms report the roll-up row (1000 ms, 1000 ms long),
//! then the first caption again (2000 ms, 1000 ms long).
//!
//! With `real_time` a report holds the displayed screen as it is, empty after
//! an erase, and has no end (`u32::MAX`); the latency clock moves to its
//! start. Characters written to the displayed screen (paint-on, roll-up and
//! text modes, not pop-on) since the last report are reported at the end of
//! their packet when its time, moved back to the start of a report in the
//! same packet, is at least `real_time_latency_msec` after the latency clock;
//! the clock then moves to that time. A packet of unknown time never reports
//! characters, and nothing is drained.
//!
//! Several reports in one packet are lines of one subtitle with the start and
//! duration of the last line; a duration of 0 becomes the packet's duration.
//! A report starting at an unknown time has no `pts`. A duration takes an
//! unknown time as `i64::MIN` microseconds, wraps the difference and rounds it
//! to milliseconds kept to 32 bits: an erase at an unknown time after an end
//! of caption at 967 633 µs lasts 2 783 137 840 ms.
//!
//! **Work.** A packet is decoded in one call that needs
//! [`Decoder::packet_work`] units available and spends one per construct and
//! 512 per caption it reports.

mod memory;
mod render;
mod screen;
#[cfg(test)]
mod tests;

use crate::cc::cc_data::{constructs, is_field_pair};
use crate::cc::line21::odd_parity;
use crate::decimal::decimal;
use crate::text_buffer::TextBuffer as Text;
use memory::{Effect, Memory};
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};

/// Work spent per `cc_data` construct and per caption laid out and written.
const CONSTRUCT_WORK: u64 = 1;
const CAPTION_WORK: u64 = 512;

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
    /// [`Decoder::decode`] to fill.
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

    fn clear(&mut self, pts: Option<i64>) {
        self.pts = pts;
        self.end_ms = 0;
        self.lines.clear();
        self.ends.clear();
    }

    fn push(&mut self, read_order: u32, text: &[u8]) -> Result<()> {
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

/// Two captured screens. A pop-on report swaps them, so the capture before
/// the latest stays available.
#[derive(Debug)]
struct Snapshots {
    /// The screen the next capture replaces.
    current: Text,
    /// The pop-on capture waiting to be reported.
    waiting: Text,
    /// The capture that was waiting before the packet being decoded.
    before: Text,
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

/// The caption receiver: one field's CEA-608 pairs to timed ASS events.
#[derive(Debug)]
pub struct Decoder {
    options: Options,
    snapshots: Snapshots,
    state: State,
}

/// What a packet changes besides the captured text. A refused packet puts its
/// copy back.
#[derive(Clone, Debug)]
struct State {
    /// The field decoded, once known.
    field: Option<u8>,
    memory: Memory,
    /// When the previous and the latest snapshot were reported, microseconds
    /// (`i64::MIN` when a packet time was unknown).
    snapshot_times: [i64; 2],
    /// The control code of the last pair (first byte low), ignored while it
    /// repeats; zero after any other pair.
    last_control: u16,
    /// Characters were written to the displayed screen since the last
    /// report.
    touched: bool,
    /// The start of the last real-time report, microseconds: written
    /// characters are next reported a latency after it.
    last_real_time: i64,
    /// The `ReadOrder` of the next event line.
    read_order: u32,
}

impl Decoder {
    /// A decoder with the screen empty and `options` applied; its text is
    /// charged to `pool`.
    #[must_use]
    pub fn new(pool: &Budget, options: Options) -> Self {
        Self {
            options,
            snapshots: Snapshots {
                current: Text::new(pool),
                waiting: Text::new(pool),
                before: Text::new(pool),
            },
            state: State {
                field: match options.data_field {
                    DataField::Auto => None,
                    DataField::First => Some(0),
                    DataField::Second => Some(1),
                },
                memory: Memory::default(),
                snapshot_times: [0; 2],
                last_control: 0,
                touched: false,
                last_real_time: 0,
                read_order: 0,
            },
        }
    }

    /// The ASS script header events refer to.
    #[must_use]
    pub const fn header(&self) -> &'static str {
        ASS_HEADER
    }

    /// The work [`decode`](Self::decode) needs available for a packet of
    /// `len` bytes: every construct reporting a caption, and one more.
    #[must_use]
    pub const fn packet_work(len: usize) -> u64 {
        let constructs = (len / 3) as u64;
        constructs
            .saturating_mul(CONSTRUCT_WORK + CAPTION_WORK)
            .saturating_add(CAPTION_WORK)
    }

    /// Decodes one packet of `cc_data` constructs into `out`, spending
    /// work for the constructs and events it processes. Returns
    /// [`Status::Yield`] when less than [`packet_work`](Self::packet_work)
    /// remains.
    ///
    /// # Errors
    ///
    /// Only when the pool cannot hold the text. The receiver is then as it was
    /// before the call, so the packet can be decoded again; `out` is empty and
    /// no work is spent.
    pub fn decode(
        &mut self,
        packet: &[u8],
        clock: Clock,
        out: &mut Subtitle,
        work: &mut WorkBudget,
    ) -> Result<Status> {
        if work.remaining() < Self::packet_work(packet.len()) {
            return Ok(Status::Yield);
        }
        out.clear(clock.pts);
        let before = if self.may_report(packet, clock) {
            self.snapshots.before.clear();
            self.snapshots
                .before
                .put(self.snapshots.waiting.as_bytes())?;
            Some(self.state.clone())
        } else {
            None
        };
        let reported = match self.receive(packet, clock, out) {
            Ok(reported) => reported,
            Err(error) => {
                if let Some(state) = before {
                    self.state = state;
                    std::mem::swap(&mut self.snapshots.waiting, &mut self.snapshots.before);
                }
                out.clear(None);
                return Err(error);
            }
        };
        let constructs = (packet.len() / 3) as u64;
        let captions = out.ends.len() as u64;
        work.take(constructs * CONSTRUCT_WORK + captions * CAPTION_WORK);
        Ok(if reported {
            Status::Ready
        } else {
            Status::Nothing
        })
    }

    /// Whether `packet` can report a caption. Only a report stores text, so
    /// decoding any other packet cannot fail. The test reads every construct
    /// as a pair of the decoded field, so it can hold for a packet that
    /// reports nothing.
    fn may_report(&self, packet: &[u8], clock: Clock) -> bool {
        let due = self.options.real_time && self.is_due(clock.pts.unwrap_or(i64::MIN));
        (due && self.state.touched)
            || constructs(packet).iter().any(|&[_, hi, lo]| {
                let command = matches!(hi & 0x7f, 0x14 | 0x15 | 0x1c);
                (command && matches!(lo & 0x7f, 0x2c | 0x2d | 0x2f))
                    || (due && (hi | lo) & 0x7f != 0)
            })
    }

    /// Whether characters written by `at` (microseconds) are reported in
    /// real-time mode.
    fn is_due(&self, at: i64) -> bool {
        let latency = i64::from(self.options.real_time_latency.milliseconds()) * 1000;
        at >= self.state.last_real_time.saturating_add(latency)
    }

    fn receive(&mut self, packet: &[u8], clock: Clock, out: &mut Subtitle) -> Result<bool> {
        let now = clock.pts.unwrap_or(i64::MIN);
        let constructs = constructs(packet);
        // Without a field set by the options, the first construct received
        // selects it, whatever the construct carries.
        if let Some(&[flags, ..]) = constructs.first() {
            let field = *self.state.field.get_or_insert(flags & 1);
            for &[flags, hi, lo] in constructs {
                if !is_field_pair(flags, field) {
                    continue;
                }
                // A second byte failing parity drops the pair; a first byte
                // failing it becomes the solid block.
                if !odd_parity(lo) {
                    continue;
                }
                let hi = if odd_parity(hi) { hi & 0x7f } else { 0x7f };
                // Padding is a null pair under a standard flag byte; under
                // another flag byte a null pair counts as a code.
                // `0xfa` never gets here (`is_field_pair` requires `cc_valid`), but the full
                // set compiles to a cheaper test: without it, 1.00002 of main's instructions
                // in sum, 1,000 to 3,000 more on each video case.
                if hi == 0 && lo & 0x7f == 0 && matches!(flags, 0xfa | 0xfc | 0xfd) {
                    continue;
                }
                self.pair(hi, lo & 0x7f, now, out)?;
            }
        }
        // The interval runs from the subtitle's time, which an erase or end of
        // caption in this packet has moved back to its snapshot's start.
        let at = out.pts.unwrap_or(i64::MIN);
        if self.options.real_time && self.state.touched && self.is_due(at) {
            self.state.last_real_time = at;
            self.state.touched = false;
            self.state.memory.capture(&mut self.snapshots.current)?;
            out.push(self.state.read_order, self.snapshots.current.as_bytes())?;
            self.state.read_order = self.state.read_order.wrapping_add(1);
            out.end_ms = u32::MAX;
        }
        if out.is_empty() {
            return Ok(false);
        }
        if out.end_ms == 0 {
            out.end_ms = clock.duration_ms;
        }
        Ok(true)
    }

    /// The drain after the last packet: reports the pop-on caption still
    /// waiting, once. Returns whether `out` holds an event.
    ///
    /// # Errors
    ///
    /// Only when the pool cannot hold the text. The caption then stays waiting
    /// and `out` is empty.
    pub fn drain(&mut self, out: &mut Subtitle) -> Result<bool> {
        out.clear(None);
        let waiting = &mut self.snapshots.waiting;
        if self.options.real_time || waiting.is_empty() {
            return Ok(false);
        }
        if let Err(error) = out.push(self.state.read_order, waiting.as_bytes()) {
            out.clear(None);
            return Err(error);
        }
        self.state.read_order = self.state.read_order.wrapping_add(1);
        waiting.clear();
        let [start, end] = self.state.snapshot_times;
        out.pts = known(end);
        out.end_ms = milliseconds(end.wrapping_sub(start));
        Ok(true)
    }

    /// Decodes one pair of the selected field, parity removed, received at
    /// `now` (microseconds, `i64::MIN` when unknown).
    fn pair(&mut self, hi: u8, lo: u8, now: i64, out: &mut Subtitle) -> Result<()> {
        if matches!(hi, 0x10..=0x1f) {
            let code = u16::from_le_bytes([hi, lo]);
            if self.state.last_control == code {
                return Ok(());
            }
            self.state.last_control = code;
        } else {
            // No control code has a first byte of 0.
            self.state.last_control = 0;
        }
        let effect =
            self.state
                .memory
                .apply(hi, lo, self.options.real_time, &mut self.snapshots.current)?;
        match effect {
            Effect::None => {}
            Effect::Touched => self.state.touched = true,
            Effect::Snapshot => self.report(now, out)?,
        }
        Ok(())
    }

    /// Reports the snapshot just taken at `now`. Its event starts at the
    /// snapshot before it.
    // Inlining the snapshot report into the pair loop adds 6.93% instructions on an MPEG-2 caption stream.
    #[inline(never)]
    fn report(&mut self, now: i64, out: &mut Subtitle) -> Result<()> {
        let start = self.state.snapshot_times[1];
        self.state.snapshot_times = [start, now];
        self.state.touched = false;
        if self.options.real_time {
            self.state.last_real_time = start;
            out.end_ms = u32::MAX;
        } else {
            // A pop-on caption is reported when it leaves the screen, so the
            // capture before this one is reported and this one waits.
            let snapshots = &mut self.snapshots;
            if self.state.memory.is_pop_on() {
                std::mem::swap(&mut snapshots.current, &mut snapshots.waiting);
            }
            if snapshots.current.is_empty() {
                return Ok(());
            }
            out.end_ms = milliseconds(now.wrapping_sub(start));
        }
        out.push(self.state.read_order, self.snapshots.current.as_bytes())?;
        out.pts = known(start);
        self.state.read_order = self.state.read_order.wrapping_add(1);
        Ok(())
    }
}

fn known(time: i64) -> Option<i64> {
    (time != i64::MIN).then_some(time)
}

/// Microseconds to milliseconds, rounded to nearest with ties away from zero,
/// kept to the low 32 bits: a caption reported at an unknown time after a
/// snapshot at 934 267 µs lasts 2 783 137 874 ms, and one starting at 0
/// lasts 1 511 828 488 ms.
fn milliseconds(us: i64) -> u32 {
    crate::milliseconds(us) as u32
}
