//! FFmpeg's `dvdsub` receiver: packets in, presented subpictures out.
//!
//! The decoder reassembles subpicture units across packets, runs the display
//! control sequence table, expands the interlaced 2-bit or 8-bit pixels,
//! resolves the colours and removes transparent borders, with the reference's
//! tolerances at every step (see [`Decoder`]).
mod options;
mod pixels;

use super::wire::{Command, Commands, DvdArea};
use crate::bound_bytes;
use crate::work_credit::WorkCredit;
use pixels::{Crop, SLACK};
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};
use triergon_pixel::{ChannelRounding, YcbcrMatrix};

pub use options::{Options, ifo_palette};

/// Bounds of one [`Decoder`].
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Largest subpicture unit, in bytes, including what reassembly buffers.
    /// A value above `usize::MAX / 16` counts as that.
    pub max_unit: usize,
    /// Largest decoded area, in pixels. A larger area gives `Error::Policy`.
    pub max_pixels: usize,
}

/// The largest unit any limit allows: a position in it counted in bits, the
/// zeros read past its end included, fits `usize`.
const MAX_UNIT: usize = usize::MAX / 16;

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_unit: 1 << 24,
            max_pixels: 16 << 20,
        }
    }
}

/// One presented subpicture. Times are milliseconds after the packet's PTS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subtitle<'a> {
    /// The last start command's date; 0 without one.
    pub start_ms: u32,
    /// The last stop command's date; 0 without one.
    pub end_ms: u32,
    /// A forced start preceded the displayed bitmap.
    pub forced: bool,
    /// The displayed rectangle.
    pub bitmap: Bitmap<'a>,
}

impl Subtitle<'_> {
    /// The window the reference reports for a packet `duration_ms` long: a
    /// subtitle without an end (0) ends when its packet does.
    #[must_use]
    pub fn ending_with_packet(self, duration_ms: u32) -> Self {
        Self {
            end_ms: if self.end_ms == 0 {
                duration_ms
            } else {
                self.end_ms
            },
            ..self
        }
    }
}

/// The displayed rectangle: its ARGB colours (4, or 256 for eight-bit
/// pixels) and `height` rows of `width` colour indices, `stride` bytes apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bitmap<'a> {
    /// Left column on the canvas, after any transparent border is removed.
    pub x: u16,
    /// Top row on the canvas, after any transparent border is removed.
    pub y: u16,
    /// Width in pixels.
    pub width: u16,
    /// Height in rows.
    pub height: u16,
    /// `0xAARRGGBB` colours by pixel value.
    pub palette: &'a [u32],
    /// The colour indices from the rectangle's first pixel to the end of the
    /// decoder's plane; row `r` starts at `r * stride`.
    pub pixels: &'a [u8],
    /// Bytes from one row to the next: the drawn area's width plus 16.
    pub stride: usize,
}

/// What [`Decoder::decode`] did with a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status<'a> {
    /// The packet completed a unit that presents this subpicture.
    Ready(Subtitle<'a>),
    /// Nothing to present: the packet was buffered, dropped, or its unit shows
    /// no visible pixels.
    Nothing,
    /// The work budget ran out. The decoder keeps the unit and how far it got:
    /// [`resume`](Decoder::resume) it with more work, or
    /// [`abandon`](Decoder::abandon) it; [`decode`](Decoder::decode) refuses
    /// another packet until then. A unit needs its bytes, the command bytes each
    /// of its sequences reads and the pixels of every area it draws, each paid
    /// once however many slices it takes.
    Yield,
}

/// FFmpeg's `dvdsub` decoder.
///
/// * **Reassembly.** A packet of at least ten bytes starts a unit: a 16-bit
///   size and control offset, or (after a zero word) 32-bit ones, which also
///   widen the sequence links. The unit is complete once it holds its declared
///   size or the first sequence header (4 bytes, or 6 when wide). An
///   incomplete start whose control offset lies beyond its size, and a shorter
///   packet, are dropped; later packets are appended until the unit completes,
///   and bytes after it are discarded. Every structure is read from all of the
///   unit's bytes, regardless of the declared size.
/// * **Control.** Sequences are followed from the control offset while the
///   link moves forward; a control offset of 0 runs none. A sequence ends at
///   `0xff`, at an unknown command (including `CHG_COLCON`) or at the end of
///   the unit; truncated operands drop the unit. Every sequence with both a
///   display area and field offsets (and at least two rows) redraws the
///   bitmap with the colours set so far; a failed redraw drops the unit after
///   the rest of it has run. The last start and stop dates give the display
///   window.
/// * **Colours.** The colour selectors and the contrast of each colour carry
///   over from unit to unit, even from units that present nothing. `0x04`
///   sets the first four contrasts to its raw nibbles and `0x84` all 256 to
///   255 minus its bytes. Four-colour bitmaps take the supplied palette (or
///   automatic greys) with seventeen times the contrast as alpha; an
///   extended area (`0x85`) anywhere in the unit makes its bitmaps eight-bit,
///   with the unit's own `0x83` colours, converted with
///   BT.601 rounded to nearest, and the contrast as alpha.
/// * **Pixels.** Two-bit fields are read from their offset to the end of the
///   unit, zero beyond it; an offset within four bytes of the end drops the
///   unit. An eight-bit code may run past the end, but must start before it.
///   A run past the end of a line drops the unit.
/// * **Presentation.** A forced start anywhere in the unit keeps the whole
///   area (a menu); otherwise rows and columns of fully transparent pixels are
///   removed, and a fully transparent bitmap presents nothing.
/// * **Refusal.** A decode that fails, or yields and is abandoned, changes
///   nothing the decoder carries to later packets: a unit over
///   [`Limits::max_unit`], an area over [`Limits::max_pixels`] or memory the
///   budget refuses leaves the buffered bytes, the colours and what
///   [`rewind`](Self::rewind) undoes as they were, so the decoder continues as
///   if the packet had never been sent.
#[derive(Debug)]
pub struct Decoder {
    options: Options,
    limits: Limits,
    pending: BudgetVec<u8>,
    plane: BudgetVec<u8>,
    colours: Colours,
    palette: [u32; 256],
    /// How to undo the last decode that neither yielded nor failed.
    last: Option<Undo>,
    /// The unit that yielded, if any.
    suspended: Option<Suspended>,
    /// A copy of a yielded unit that came whole in its packet, released when
    /// the unit completes or is abandoned.
    held: BudgetVec<u8>,
}

/// Which buffer holds a unit after it yields: the copy of a packet that
/// brought the whole unit, or the reassembly buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Kept {
    Held,
    Pending,
}

/// A unit that yielded: how far its run got and how to finish it.
#[derive(Clone, Copy, Debug)]
struct Suspended {
    cursor: Cursor,
    header: Header,
    kept: Kept,
    undo: Undo,
}

/// The state before a decode: its colours, the length of the reassembly
/// buffer, and whether the decode completed a buffered unit (which the next
/// decode then discards).
#[derive(Clone, Copy, Debug)]
struct Undo {
    colours: Colours,
    pending: usize,
    completed: bool,
}

/// The colour state that carries over between units.
#[derive(Clone, Copy, Debug)]
struct Colours {
    /// Palette entries of pixel values 0 to 3.
    selectors: [u8; 4],
    /// Each colour's contrast: 0 is transparent.
    contrast: [u8; 256],
}

impl Default for Colours {
    fn default() -> Self {
        Self {
            selectors: [0; 4],
            contrast: [0; 256],
        }
    }
}

impl Decoder {
    /// A decoder with nothing buffered and no colours carried, charging its
    /// buffers to `pool`.
    pub fn new(pool: &Budget, options: Options, limits: Limits) -> Self {
        Self {
            options,
            limits: Limits {
                max_unit: limits.max_unit.min(MAX_UNIT),
                ..limits
            },
            pending: BudgetVec::new(pool),
            plane: BudgetVec::new(pool),
            colours: Colours::default(),
            palette: [0; 256],
            last: None,
            suspended: None,
            held: BudgetVec::new(pool),
        }
    }

    /// Undo the last [`decode`](Self::decode) that neither yielded nor
    /// failed, so that the same packet can be decoded again: for a consumer
    /// that could not store its subtitle. Refused while a unit is suspended.
    pub fn rewind(&mut self) -> Result<()> {
        self.refuse_while_suspended()?;
        if let Some(undo) = self.last.take() {
            self.colours = undo.colours;
            self.pending.truncate(undo.pending);
        }
        Ok(())
    }

    fn refuse_while_suspended(&self) -> Result<()> {
        if self.suspended.is_some() {
            return Err(Error::Invalid(
                "DVD receiver: resume or abandon the yielded unit",
            ));
        }
        Ok(())
    }

    /// The colour, canvas and selection options.
    pub fn options(&self) -> &Options {
        &self.options
    }

    /// Decode one packet. An empty packet presents nothing.
    pub fn decode(&mut self, packet: &[u8], work: &mut WorkBudget) -> Result<Status<'_>> {
        self.refuse_while_suspended()?;
        // A unit the last decode completed is discarded by this one.
        let resumed = match self.last {
            Some(Undo {
                completed: true, ..
            }) => 0,
            _ => self.pending.len(),
        };
        // The packet continues the buffered unit rather than starting one.
        let continues = resumed != 0;
        let length = resumed.saturating_add(packet.len());
        bound_bytes(length, self.limits.max_unit)?;
        let undo = Undo {
            colours: self.colours,
            pending: resumed,
            completed: false,
        };
        let header = if continues {
            self.pending.try_extend_from_slice(packet)?;
            Header::read(&self.pending)
        } else {
            Header::read(packet)
        };
        let Some(header) = header.filter(|header| header.complete(length)) else {
            if !continues {
                // An incomplete start is kept unless its control offset lies
                // beyond its size.
                let start = header.filter(|header| header.control <= header.size);
                self.restart_pending(start.map_or(&[], |_| packet))?;
            }
            self.last = Some(undo);
            return Ok(Status::Nothing);
        };
        let unit = Suspended {
            cursor: Cursor::new(self.colours),
            header,
            kept: if continues { Kept::Pending } else { Kept::Held },
            undo,
        };
        self.run(unit, (!continues).then_some(packet), work)
    }

    /// Continue the unit that yielded, from where it stopped.
    pub fn resume(&mut self, work: &mut WorkBudget) -> Result<Status<'_>> {
        let unit = self
            .suspended
            .take()
            .ok_or(Error::Invalid("DVD receiver: no yielded unit"))?;
        self.run(unit, None, work)
    }

    /// Drop the unit that yielded, as if its packet had never been sent.
    pub fn abandon(&mut self) {
        if let Some(unit) = self.suspended.take() {
            if unit.kept == Kept::Pending {
                self.pending.truncate(unit.undo.pending);
            } else {
                self.release_held();
            }
        }
    }

    /// Free the copy of a yielded unit.
    fn release_held(&mut self) {
        let budget = self.held.budget().clone();
        self.held = BudgetVec::new(&budget);
    }

    /// Run a complete unit on from its cursor, read from `packet` while that
    /// is still the caller's and from the buffer that keeps it otherwise.
    ///
    /// A unit that came whole in its packet and yields is copied, for the
    /// packet goes back to its caller. A copy the pool refuses fails the call
    /// with that error, and the receiver is as it was before the packet: its
    /// colours and the reassembly buffer are only changed once a unit
    /// completes.
    fn run(
        &mut self,
        mut unit: Suspended,
        packet: Option<&[u8]>,
        work: &mut WorkBudget,
    ) -> Result<Status<'_>> {
        let bytes = packet.unwrap_or(match unit.kept {
            Kept::Pending => self.pending.as_slice(),
            Kept::Held => self.held.as_slice(),
        });
        let outcome = Pass {
            options: &self.options,
            limits: self.limits,
            palette: &mut self.palette,
            plane: &mut self.plane,
            work,
            cursor: &mut unit.cursor,
        }
        .run(bytes, unit.header);
        let copied = packet.is_none() && unit.kept == Kept::Held;
        if copied && !matches!(outcome, Err(Halt::Yield)) {
            self.release_held();
        }
        match outcome {
            Ok(_) | Err(Halt::Malformed) => {
                self.colours = unit.cursor.colours;
                if unit.kept == Kept::Held {
                    self.pending.clear();
                }
                self.last = Some(Undo {
                    completed: unit.kept == Kept::Pending,
                    ..unit.undo
                });
            }
            Err(Halt::Yield) => {
                if let Some(packet) = packet {
                    self.held.clear();
                    self.held.try_extend_from_slice(packet)?;
                }
                self.suspended = Some(unit);
            }
            Err(Halt::Failed(_)) => {
                if unit.kept == Kept::Pending {
                    self.pending.truncate(unit.undo.pending);
                }
            }
        }
        match outcome {
            Ok(shown) => Ok(Status::Ready(
                shown.subtitle(&self.palette, self.plane.as_slice()),
            )),
            Err(Halt::Malformed) => Ok(Status::Nothing),
            Err(Halt::Yield) => Ok(Status::Yield),
            Err(Halt::Failed(error)) => Err(error),
        }
    }

    /// Replace the buffered bytes with `start`, or change nothing when the
    /// memory is refused.
    fn restart_pending(&mut self, start: &[u8]) -> Result<()> {
        self.pending
            .try_reserve_exact(start.len().saturating_sub(self.pending.len()))?;
        self.pending.clear();
        self.pending.try_extend_from_slice(start)
    }
}

/// The leading words of a unit.
#[derive(Clone, Copy, Debug)]
struct Header {
    size: usize,
    control: usize,
    /// 32-bit size, control offset and sequence links.
    wide: bool,
}

impl Header {
    /// `None` for a packet the receiver does not start a unit with.
    fn read(unit: &[u8]) -> Option<Self> {
        let [s0, s1, s2, s3, s4, s5, s6, s7, s8, s9, ..] = *unit else {
            return None;
        };
        let word = |a: u8, b: u8| usize::from(u16::from_be_bytes([a, b]));
        let long = |b: [u8; 4]| u32::from_be_bytes(b) as usize;
        Some(match word(s0, s1) {
            0 => Self {
                size: long([s2, s3, s4, s5]),
                control: long([s6, s7, s8, s9]),
                wide: true,
            },
            size => Self {
                size,
                control: word(s2, s3),
                wide: false,
            },
        })
    }

    /// The bytes of a sequence's date and link.
    fn sequence_header(self) -> usize {
        if self.wide { 6 } else { 4 }
    }

    fn complete(self, length: usize) -> bool {
        length >= self.size || length >= self.control.saturating_add(self.sequence_header())
    }
}

/// Why a unit presents nothing.
#[derive(Clone, Copy, Debug)]
enum Halt {
    /// Nothing visible, or operands or a run past the end of the unit or line.
    Malformed,
    /// The work budget ran out.
    Yield,
    Failed(Error),
}

impl From<Error> for Halt {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

/// A presented subpicture whose colours and pixels sit in the decoder.
#[derive(Clone, Copy, Debug)]
struct Shown {
    start_ms: u32,
    end_ms: u32,
    forced: bool,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    colours: usize,
    offset: usize,
    stride: usize,
}

impl Shown {
    fn subtitle<'a>(self, palette: &'a [u32; 256], plane: &'a [u8]) -> Subtitle<'a> {
        Subtitle {
            start_ms: self.start_ms,
            end_ms: self.end_ms,
            forced: self.forced,
            bitmap: Bitmap {
                x: self.x,
                y: self.y,
                width: self.width,
                height: self.height,
                palette: &palette[..self.colours],
                pixels: &plane[self.offset..],
                stride: self.stride,
            },
        }
    }
}

/// What a unit's commands have set so far.
#[derive(Clone, Copy, Debug, Default)]
struct UnitState {
    start: u16,
    stop: u16,
    forced: bool,
    /// An extended area made the unit's bitmaps eight-bit.
    eight_bit: bool,
    /// Where the unit's last `0x83` colours start.
    extended_palette: Option<usize>,
}

/// How far a run through a unit got. Every step is paid for before it changes
/// anything, so a run that yields stops between steps and continues from here.
// Packing the command and drawing phases into enums costs up to 1.38% more instructions.
#[derive(Clone, Copy, Debug)]
struct Cursor {
    /// The unit's bytes are paid for.
    paid: bool,
    /// Work granted towards the step that did not fit, paid with it.
    credit: WorkCredit<u64>,
    /// The sequence being run, and how far its commands have been read.
    at: usize,
    read: usize,
    /// Every command of that sequence has run.
    ended: bool,
    area: Option<DvdArea>,
    /// The offsets of the top and bottom fields' pixels.
    fields: Option<[usize; 2]>,
    state: UnitState,
    drawn: Option<Drawn>,
    failed: bool,
    colours: Colours,
}

impl Cursor {
    fn new(colours: Colours) -> Self {
        Self {
            paid: false,
            credit: WorkCredit::default(),
            at: 0,
            read: 0,
            ended: false,
            area: None,
            fields: None,
            state: UnitState::default(),
            drawn: None,
            failed: false,
            colours,
        }
    }
}

/// The last bitmap drawn.
#[derive(Clone, Copy, Debug)]
struct Drawn {
    area: DvdArea,
    width: usize,
    height: usize,
    colours: usize,
    /// The rectangle of visible pixels, if any.
    visible: Option<Crop>,
    forced: bool,
}

/// One slice of a unit's run through its control sequences.
struct Pass<'d, 'w> {
    options: &'d Options,
    limits: Limits,
    palette: &'d mut [u32; 256],
    plane: &'d mut BudgetVec<u8>,
    work: &'w mut WorkBudget,
    cursor: &'d mut Cursor,
}

impl Pass<'_, '_> {
    fn run(&mut self, unit: &[u8], header: Header) -> std::result::Result<Shown, Halt> {
        if !self.cursor.paid {
            if !self.pay(unit.len()) {
                return Err(Halt::Yield);
            }
            self.cursor.paid = true;
            self.cursor.at = header.control;
        }
        // Offset 0 holds the unit's own header, never a sequence.
        if header.control == 0 {
            return Err(Halt::Malformed);
        }
        let head_bytes = header.sequence_header();
        while let Some((head, body)) = unit
            .get(self.cursor.at..)
            .and_then(|rest| rest.split_at_checked(head_bytes))
        {
            let date = u16::from_be_bytes([head[0], head[1]]);
            let next = head[2..]
                .iter()
                .fold(0_usize, |n, &b| n << 8 | usize::from(b));
            if !self.cursor.ended {
                self.commands(body, self.cursor.at + head_bytes, date)?;
                self.cursor.ended = true;
            }
            if let (Some(area), Some(fields)) = (self.cursor.area, self.cursor.fields) {
                let state = self.cursor.state;
                match self.draw(unit, area, fields, &state) {
                    Ok(Some(next)) => self.cursor.drawn = Some(next),
                    Ok(None) => {}
                    Err(Halt::Malformed) => self.cursor.failed = true,
                    Err(halt) => return Err(halt),
                }
            }
            if next <= self.cursor.at {
                break;
            }
            let cursor = &mut *self.cursor;
            (cursor.at, cursor.read, cursor.ended) = (next, 0, false);
            (cursor.area, cursor.fields) = (None, None);
        }
        let state = self.cursor.state;
        let drawn = (self.cursor.drawn)
            .filter(|_| !self.cursor.failed)
            .ok_or(Halt::Malformed)?;
        if self.options.forced_only && !drawn.forced {
            return Err(Halt::Malformed);
        }
        let (width, stride) = (drawn.width, drawn.width + SLACK);
        let crop = if state.forced {
            Crop {
                x: 0,
                y: 0,
                width,
                height: drawn.height,
            }
        } else {
            drawn.visible.ok_or(Halt::Malformed)?
        };
        let milliseconds = |date: u16| u32::from(date) * 1024 / 90;
        // Crops lie within the drawn area, whose sides fit in 12 bits.
        let narrow = |value: usize| value as u16;
        Ok(Shown {
            start_ms: milliseconds(state.start),
            end_ms: milliseconds(state.stop),
            forced: drawn.forced,
            x: drawn.area.left + narrow(crop.x),
            y: drawn.area.top + narrow(crop.y),
            width: narrow(crop.width),
            height: narrow(crop.height),
            colours: drawn.colours,
            offset: crop.y * stride + crop.x,
            stride,
        })
    }

    /// Pay for the next step, or bank all the work left towards it and yield.
    fn pay(&mut self, cost: usize) -> bool {
        let owed = (cost as u64).saturating_sub(self.cursor.credit.0);
        if self.work.try_charge(owed) {
            self.cursor.credit.clear();
            return true;
        }
        let rest = self.work.remaining();
        self.work.take(rest);
        self.cursor.credit.0 = self.cursor.credit.0.saturating_add(rest);
        false
    }

    /// Run a sequence's commands from where the cursor stopped; `start` is
    /// where `body` sits in the unit.
    fn commands(&mut self, body: &[u8], start: usize, date: u16) -> std::result::Result<(), Halt> {
        let mut commands = Commands::resume(body, self.cursor.read);
        while commands.position() < body.len() {
            let from = commands.position();
            let command = commands.next_command().ok_or(Halt::Malformed)?;
            // A sequence reads on to its end command, through the bytes of the
            // sequences after it if need be: each sequence pays for what it
            // reads.
            if !self.pay(commands.position() - from) {
                return Err(Halt::Yield);
            }
            self.cursor.read = commands.position();
            let cursor = &mut *self.cursor;
            match command {
                Command::ForcedStart => cursor.state.forced = true,
                Command::Start => cursor.state.start = date,
                Command::Stop => cursor.state.stop = date,
                Command::Palette(word) => {
                    cursor.colours.selectors =
                        std::array::from_fn(|i| (word >> (4 * i) & 15) as u8);
                }
                Command::Alpha(word) => {
                    for i in 0..4 {
                        cursor.colours.contrast[i] = (word >> (4 * i) & 15) as u8;
                    }
                }
                Command::ExtendedContrast(values) => {
                    for (alpha, value) in cursor.colours.contrast.iter_mut().zip(values) {
                        *alpha = 255 - value;
                    }
                }
                // The colours follow the opcode.
                Command::ExtendedPalette(_) => {
                    cursor.state.extended_palette = Some(start + from + 1);
                }
                Command::Area(value) => cursor.area = Some(value),
                Command::ExtendedArea(value) => {
                    cursor.area = Some(value);
                    cursor.state.eight_bit = true;
                }
                Command::Fields { top, bottom } => {
                    cursor.fields = Some([top as usize, bottom as usize]);
                }
                Command::End | Command::Unknown => break,
            }
        }
        Ok(())
    }

    /// Resolve the colours and expand one area into the plane; `None` for an
    /// area the receiver skips (reversed, or a single row).
    fn draw(
        &mut self,
        unit: &[u8],
        area: DvdArea,
        fields: [usize; 2],
        state: &UnitState,
    ) -> std::result::Result<Option<Drawn>, Halt> {
        let Some((width, height)) = area.dimensions() else {
            return Ok(None);
        };
        let (width, height) = (usize::from(width), usize::from(height));
        if height < 2 {
            return Ok(None);
        }
        let area_pixels = width * height;
        if area_pixels > self.limits.max_pixels {
            return Err(Halt::Failed(Error::Policy("DVD subtitle pixel count")));
        }
        if !self.pay(area_pixels) {
            return Err(Halt::Yield);
        }
        let colours = self.resolve_palette(unit, state)?;
        let mut visible = [false; 256];
        for (seen, argb) in visible.iter_mut().zip(&self.palette[..colours]) {
            *seen = argb >> 24 != 0;
        }
        let short = |&offset: &usize| offset.saturating_add(4) > unit.len();
        if !state.eight_bit && fields.iter().any(short) {
            return Err(Halt::Malformed);
        }
        let stride = width + SLACK;
        // The plane only grows: every pixel shown is written before it is read.
        if self.plane.len() < stride * height {
            self.plane.try_resize(stride * height, 0)?;
        }
        let rows = &mut self.plane[..stride * height];
        let visible = pixels::expand(unit, fields, state.eight_bit, rows, width, &visible)?;
        Ok(Some(Drawn {
            area,
            width,
            height,
            colours,
            visible,
            forced: state.forced,
        }))
    }

    // Passing the visibility array through this helper costs 2.38% on an IFO palette stream.
    #[inline(always)]
    fn resolve_palette(
        &mut self,
        unit: &[u8],
        state: &UnitState,
    ) -> std::result::Result<usize, Halt> {
        Ok(if state.eight_bit {
            let table: &[u8; 768] = state
                .extended_palette
                .and_then(|at| unit.get(at..at.checked_add(768)?)?.try_into().ok())
                .ok_or(Halt::Malformed)?;
            for ((argb, yuv), alpha) in self
                .palette
                .iter_mut()
                .zip(table.chunks_exact(3))
                .zip(self.cursor.colours.contrast)
            {
                *argb = u32::from(alpha) << 24
                    | YcbcrMatrix::BT601.rgb(yuv[0], yuv[1], yuv[2], ChannelRounding::Nearest);
            }
            256
        } else {
            let contrast = std::array::from_fn(|i| self.cursor.colours.contrast[i]);
            let four = four_colours(
                self.options.palette.as_ref(),
                self.cursor.colours.selectors,
                contrast,
            );
            self.palette[..4].copy_from_slice(&four);
            4
        })
    }
}

/// The four colours of a two-bit bitmap: the supplied palette's selected
/// entries, or without one the receiver's automatic greys, with alpha
/// seventeen times the contrast (modulo 256).
///
/// The greys rank the distinct selectors of the visible pixel values in pixel
/// order: for `m` of them the levels are the nearest integers to
/// `255 * rank / (m - 1)` (255 for a single one), scaled by 255/256.
fn four_colours(source: Option<&[u32; 16]>, selectors: [u8; 4], contrast: [u8; 4]) -> [u32; 4] {
    let alpha = contrast.map(|c| u32::from(c.wrapping_mul(17)) << 24);
    if let Some(rgb) = source {
        return std::array::from_fn(|i| rgb[usize::from(selectors[i])] & 0x00ff_ffff | alpha[i]);
    }
    let mut rank = [None; 16];
    let mut classes = 0_u32;
    for i in 0..4 {
        let slot = &mut rank[usize::from(selectors[i])];
        if contrast[i] != 0 && slot.is_none() {
            *slot = Some(classes);
            classes += 1;
        }
    }
    std::array::from_fn(|i| {
        if contrast[i] == 0 {
            return 0;
        }
        let rank = rank[usize::from(selectors[i])].unwrap_or(0);
        let level = if classes == 1 {
            255
        } else {
            (255 * rank + (classes - 1) / 2) / (classes - 1)
        };
        alpha[i] | ((255 * level / 256) * 0x0001_0101)
    })
}
