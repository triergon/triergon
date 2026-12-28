//! The pixels of a unit: two interlaced fields of run-length codes, expanded
//! into rows of colour indices.
use super::Halt;

/// Pixels from the end of one row to the start of the next: room for a short
/// run's 16-byte store past the end of a row.
pub(super) const SLACK: usize = 16;

/// Expand the fields that start at `fields` in `unit` (top, then bottom) into
/// `rows`, each `width` pixels and [`SLACK`] more, and return the smallest
/// rectangle holding every pixel of a `visible` colour, if there is one.
pub(super) fn expand(
    unit: &[u8],
    fields: [usize; 2],
    eight_bit: bool,
    rows: &mut [u8],
    width: usize,
    visible: &[bool; 256],
) -> Result<Option<Crop>, Halt> {
    let fields = fields.map(|offset| BitCursor::new(unit, offset));
    let bounds = if eight_bit {
        fill_fields(rows, width, visible, fields.map(EightBitRuns))?
    } else {
        fill_fields(rows, width, visible, fields.map(TwoBitRuns))?
    };
    Ok(bounds.crop())
}

/// A source of runs for one line: the count (0 for the rest of the line) and
/// colour of the next run, then a byte boundary at the end of the line.
trait Runs: Copy {
    fn next_run(&mut self) -> Result<(usize, u8), Halt>;
    fn end_line(&mut self);
}

/// Sixteen pixels of each colour, copied rather than filled so that a short
/// run is one load and one store. Aligned, so that no load straddles a line.
#[repr(align(16))]
struct Splats([[u8; 16]; 256]);

static SPLATS: Splats = {
    let mut table = [[0; 16]; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = [i as u8; 16];
        i += 1;
    }
    Splats(table)
};

/// Fill the rows from the two fields, returning the bounds of the visible
/// pixels. Lines are decoded one at a time, alternating between the fields:
/// interleaving the runs of two lines changes the order in which pixels reach
/// the plane.
// Inlining into the control pass costs up to 0.77% more instructions.
#[inline(never)]
fn fill_fields(
    rows: &mut [u8],
    width: usize,
    visible: &[bool; 256],
    mut fields: [impl Runs; 2],
) -> Result<Bounds, Halt> {
    let mut bounds = Bounds::default();
    for (y, row) in rows.chunks_mut(width + SLACK).enumerate() {
        let span = fill_line(row, width, visible, &mut fields[y % 2])?;
        bounds.add_line(y, span);
    }
    Ok(bounds)
}

/// One line of a field. Returns its first and last column of a visible
/// colour; a run past the end of the line fails.
// Inlining the line decoder adds 1.12% instructions on an 8-bit indexed subpicture.
#[inline(never)]
fn fill_line<R: Runs>(
    row: &mut [u8],
    width: usize,
    visible: &[bool; 256],
    source: &mut R,
) -> Result<Option<(usize, usize)>, Halt> {
    let mut runs = *source;
    let mut line = Line::default();
    while line.x < width {
        line.run(row, width, visible, &mut runs)?;
    }
    runs.end_line();
    *source = runs;
    Ok(line.span())
}

/// The progress of one line.
#[derive(Clone, Copy, Debug)]
struct Line {
    x: usize,
    first: usize,
    last: usize,
}

impl Default for Line {
    fn default() -> Self {
        Self {
            x: 0,
            first: usize::MAX,
            last: 0,
        }
    }
}

impl Line {
    #[inline(always)]
    fn run(
        &mut self,
        row: &mut [u8],
        width: usize,
        visible: &[bool; 256],
        runs: &mut impl Runs,
    ) -> Result<(), Halt> {
        let (count, colour) = runs.next_run()?;
        let x = self.x;
        let run = if count == 0 { width - x } else { count };
        let end = x + run;
        // Short runs are the common case: one store of sixteen bytes, which
        // later runs of the line (or the row's slack) absorb, beats a fill.
        if run <= 16 && end <= width {
            row[x..x + 16].copy_from_slice(&SPLATS.0[usize::from(colour)]);
        } else if end <= width {
            row[x..end].fill(colour);
        } else {
            return Err(Halt::Malformed);
        }
        // A niche-encoded first visible position adds 2.0351% on a VOB title stream.
        let seen = visible[usize::from(colour)];
        self.first = self.first.min(if seen { x } else { usize::MAX });
        self.last = if seen { end - 1 } else { self.last };
        self.x = end;
        Ok(())
    }

    fn span(self) -> Option<(usize, usize)> {
        (self.first != usize::MAX).then_some((self.first, self.last))
    }
}

/// A big-endian bit cursor over a unit, reading zero past its end. Every read
/// loads the four bytes holding its bits afresh, so nothing in the cursor's
/// path depends on how many bits the codes before it took.
#[derive(Clone, Copy)]
struct BitCursor<'a> {
    unit: &'a [u8],
    /// Bits consumed from the start of the unit; [`MAX_UNIT`](super::MAX_UNIT)
    /// keeps it in range.
    position: usize,
}

impl<'a> BitCursor<'a> {
    /// A cursor at `byte`, or at the end of the unit when that lies past it.
    fn new(unit: &'a [u8], byte: usize) -> Self {
        Self {
            unit,
            position: byte.min(unit.len()) * 8,
        }
    }

    /// The next 16 bits, not consumed.
    #[inline]
    fn peek(&self) -> u16 {
        let at = self.position / 8;
        let word = match self.unit.get(at..).and_then(<[u8]>::first_chunk::<4>) {
            Some(&word) => u32::from_be_bytes(word),
            None => self.word_past_end(at),
        };
        ((word << (self.position % 8)) >> 16) as u16
    }

    /// The four bytes from `at`, those past the end of the unit read as zero.
    #[cold]
    fn word_past_end(&self, at: usize) -> u32 {
        (0..4).fold(0, |word, k| {
            word << 8 | u32::from(self.unit.get(at + k).copied().unwrap_or(0))
        })
    }

    fn skip(&mut self, count: u32) {
        self.position += count as usize;
    }

    /// Up to 16 bits.
    fn take(&mut self, count: u32) -> u16 {
        let value = self.peek() >> (16 - count);
        self.skip(count);
        value
    }

    /// Whether the next bit starts within the unit.
    fn within_unit(&self) -> bool {
        self.position / 8 < self.unit.len()
    }

    /// Skip to the next byte boundary.
    fn align(&mut self) {
        self.position = self.position.next_multiple_of(8);
    }
}

/// Two-bit runs: 4, 8, 12 or 16-bit codes, a count above two colour bits,
/// one code nibble per two leading zero bits.
#[derive(Clone, Copy)]
struct TwoBitRuns<'a>(BitCursor<'a>);

impl Runs for TwoBitRuns<'_> {
    fn next_run(&mut self) -> Result<(usize, u8), Halt> {
        let c = &mut self.0;
        let next = c.peek();
        // A marker bit caps the leading zeros at 6: at most four nibbles.
        let bits = ((u32::from(next) << 16 | 1 << 25).leading_zeros() & !1) * 2 + 4;
        let code = next >> (16 - bits);
        c.skip(bits);
        Ok((usize::from(code >> 2), (code & 3) as u8))
    }

    fn end_line(&mut self) {
        self.0.align();
    }
}

/// Eight-bit runs: a run flag and a colour-width flag, a 2 or 8-bit colour,
/// and for runs a 3-bit (2 to 9) or 7-bit (10 to 136, 0 for the rest of the
/// line) count. A code must start before the end of the unit.
#[derive(Clone, Copy)]
struct EightBitRuns<'a>(BitCursor<'a>);

impl Runs for EightBitRuns<'_> {
    fn next_run(&mut self) -> Result<(usize, u8), Halt> {
        let c = &mut self.0;
        if !c.within_unit() {
            return Err(Halt::Malformed);
        }
        let flags = c.take(2);
        let colour = c.take(if flags & 1 == 0 { 2 } else { 8 }) as u8;
        if flags & 2 == 0 {
            return Ok((1, colour));
        }
        let count = if c.take(1) == 0 {
            usize::from(c.take(3)) + 2
        } else {
            match usize::from(c.take(7)) {
                0 => 0,
                n => n + 9,
            }
        };
        Ok((count, colour))
    }

    fn end_line(&mut self) {
        self.0.align();
    }
}

/// A rectangle of the drawn area.
#[derive(Clone, Copy, Debug)]
pub(super) struct Crop {
    pub(super) x: usize,
    pub(super) y: usize,
    pub(super) width: usize,
    pub(super) height: usize,
}

/// The smallest rectangle holding every visible pixel seen so far.
#[derive(Clone, Copy, Debug, Default)]
struct Bounds {
    rows: Option<(usize, usize)>,
    left: usize,
    right: usize,
}

impl Bounds {
    fn add_line(&mut self, y: usize, span: Option<(usize, usize)>) {
        let Some((first, last)) = span else {
            return;
        };
        match &mut self.rows {
            Some((top, bottom)) => {
                *top = (*top).min(y);
                *bottom = (*bottom).max(y);
                self.left = self.left.min(first);
                self.right = self.right.max(last);
            }
            None => {
                *self = Self {
                    rows: Some((y, y)),
                    left: first,
                    right: last,
                }
            }
        }
    }

    fn crop(self) -> Option<Crop> {
        self.rows.map(|(top, bottom)| Crop {
            x: self.left,
            y: top,
            width: self.right - self.left + 1,
            height: bottom - top + 1,
        })
    }
}
