//! Buffer arithmetic shared by the transport models: where FFmpeg's reader holds its
//! 32768-byte buffer in the source as read callbacks of a bounded size fill it, and where a
//! refill can start when the reader returns to the sample entry.
use crate::{
    BuildStatus, Limits, Next,
    boxes::{BoxChildren, BoxHeader, BoxView},
    compat::mov::recovery::DescriptionContext,
    fields,
    reference_trace::mov::modeled_open::{EntryRevisit, ModeledInitialRead},
};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{Error, Result, WorkBudget};

/// Capacity of the reference wrapper's original allocation.
pub(super) const CAPACITY: u64 = 32768;
/// Most bytes FFmpeg's reader discards by reading forward instead of seeking.
pub(super) const DISCARD_BOUND: u64 = 32768;
/// Most children walked at one level, top-level boxes included.
pub(super) const CHILD_LIMIT: u32 = 16;

const LEVEL_0: [[u8; 4]; 2] = [*b"mvhd", *b"trak"];
const LEVEL_1: [[u8; 4]; 2] = [*b"tkhd", *b"mdia"];
const LEVEL_2: [[u8; 4]; 3] = [*b"mdhd", *b"hdlr", *b"minf"];
const LEVEL_3: [[u8; 4]; 3] = [*b"vmhd", *b"dinf", *b"stbl"];
const LEVEL_4: [[u8; 4]; 6] = [*b"stsd", *b"stts", *b"stsc", *b"stsz", *b"stco", *b"stss"];
const LEVEL_5: [[u8; 4]; 1] = [*b"raw "];

fn expected(level: u8) -> &'static [[u8; 4]] {
    match level {
        0 => &LEVEL_0,
        1 => &LEVEL_1,
        2 => &LEVEL_2,
        3 => &LEVEL_3,
        4 => &LEVEL_4,
        5 => &LEVEL_5,
        _ => &[],
    }
}
fn next_kind(level: u8) -> [u8; 4] {
    match level {
        0 => *b"trak",
        1 => *b"mdia",
        2 => *b"minf",
        3 => *b"stbl",
        4 => *b"stsd",
        _ => *b"raw ",
    }
}
fn small_plain(header: &BoxHeader, length: u64, refusal: &'static str) -> Result<()> {
    if header.header_size != 8
        || header.size.is_none()
        || header.end()?.is_none_or(|end| end > length)
    {
        return Err(Error::Unsupported(refusal));
    }
    Ok(())
}
pub(super) fn visual_entry(raw: &BoxView, refusal: &'static str) -> Result<()> {
    let b = raw.payload();
    if raw.header().kind != *b"raw "
        || b.len() != 78
        || b[..6] != [0; 6]
        || fields::u16_at(b, 6)? != 1
        || b[8..24] != [0; 16]
        || fields::u16_at(b, 24)? != 2
        || fields::u16_at(b, 26)? != 2
        || fields::u32_at(b, 28)? != 0x0048_0000
        || fields::u32_at(b, 32)? != 0x0048_0000
        || fields::u32_at(b, 36)? != 0
        || fields::u16_at(b, 40)? != 1
        || b[42..74] != [0; 32]
        || fields::u16_at(b, 74)? != 24
        || fields::u16_at(b, 76)? != u16::MAX
    {
        return Err(Error::Unsupported(refusal));
    }
    Ok(())
}

/// The terminal read exists only when every admitted window can skip to the
/// packet by reading, without an absolute seek.
pub(super) fn initial_read_plan(
    context: DescriptionContext,
    range: Range<u64>,
    windows: &[Window],
) -> Option<ModeledInitialRead> {
    let size = range.end.checked_sub(range.start)?;
    if size == 0 || size > 16 * 1024 * 1024 || range.start < context.physical_length {
        return None;
    }
    let quantum = u64::try_from(context.custom_read_maximum)
        .ok()?
        .min(CAPACITY);
    let possible_windows = u32::try_from(windows.len()).ok()?;
    let (mut least, mut most) = (u64::MAX, 0);
    for window in windows {
        let end = window.end;
        if range.start.checked_sub(end)? > DISCARD_BOUND {
            return None;
        }
        let remaining = context.physical_length.checked_sub(end)?;
        let calls = remaining.checked_add(quantum - 1)? / quantum;
        least = least.min(calls);
        most = most.max(calls);
    }
    Some(ModeledInitialRead {
        possible_windows,
        positive_callback_calls_min: least,
        positive_callback_calls_max: most,
        terminal_callback_position: context.physical_length,
        terminal_callback_requested: CAPACITY as u32,
    })
}

#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Window {
    pub(super) cursor: u64,
    begin: u64,
    pub(super) end: u64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Revisit {
    pub(super) kind: EntryRevisit,
    pub(super) first_anchor: u64,
    pub(super) last_anchor: u64,
}

impl Revisit {
    pub(super) fn buffered(target: u64) -> Self {
        Self {
            kind: EntryRevisit::Buffered,
            first_anchor: target,
            last_anchor: target,
        }
    }

    pub(super) fn window_at(self, seed: Window, anchor: u64) -> Window {
        if self.kind == EntryRevisit::Buffered {
            seed
        } else {
            Window::at(anchor)
        }
    }
}

impl Window {
    pub(super) fn at(target: u64) -> Self {
        Self {
            cursor: target,
            begin: target,
            end: target,
        }
    }

    pub(super) fn contains(self, target: u64) -> bool {
        (self.begin..=self.end).contains(&target)
    }

    pub(super) fn matches(self, source_position: u64, ptr_offset: u64, end_offset: u64) -> bool {
        self.end == source_position
            && self.cursor.checked_sub(self.begin) == Some(ptr_offset)
            && self.end.checked_sub(self.begin) == Some(end_offset)
    }

    /// Each model admits only positive callback sizes when validating its context.
    pub(super) fn consume(
        &mut self,
        target: u64,
        context: DescriptionContext,
        bounds_error: &'static str,
    ) -> Result<()> {
        if target < self.cursor || target > context.physical_length {
            return Err(Error::Unsupported(bounds_error));
        }
        if target > self.end {
            let quantum = u64::try_from(context.custom_read_maximum)
                .map_err(|_| Error::Overflow)?
                .min(CAPACITY);
            let needed = target.checked_sub(self.end).ok_or(Error::Overflow)?;
            let fills = needed.checked_add(quantum - 1).ok_or(Error::Overflow)? / quantum;
            self.begin = self
                .end
                .checked_add((fills - 1).checked_mul(quantum).ok_or(Error::Overflow)?)
                .ok_or(Error::Overflow)?;
            self.end = self
                .end
                .checked_add(fills.checked_mul(quantum).ok_or(Error::Overflow)?)
                .ok_or(Error::Overflow)?
                .min(context.physical_length);
        }
        self.cursor = target;
        Ok(())
    }

    pub(super) fn revisit_set(
        &mut self,
        target: u64,
        forward_error: &'static str,
    ) -> Result<Revisit> {
        if self.contains(target) {
            self.cursor = target;
            return Ok(Revisit::buffered(target));
        }
        let filled = self.end.checked_sub(self.begin).ok_or(Error::Overflow)?;
        let gap = self
            .begin
            .checked_sub(target)
            .ok_or(Error::Unsupported(forward_error))?;
        // A revisit may originate anywhere in the preceding filled window.
        // Keep every source-consistent anchor when the target reaches into it.
        let (kind, first_anchor) = if gap < filled {
            (
                EntryRevisit::OneWindowCallbackSet,
                self.begin.saturating_sub(filled),
            )
        } else {
            (EntryRevisit::DirectCallback, target)
        };
        Ok(Revisit {
            kind,
            first_anchor,
            last_anchor: target,
        })
    }
}

/// Which transport model a file is walked for.
#[derive(Clone, Copy, Debug)]
pub(super) enum WalkKind {
    /// The raw-video model: `mdat` ends the file.
    TerminalMedia,
    /// The root-walk model: `free` boxes may follow `mdat`.
    AllRoots,
}

/// A reason that names the model of `$kind`.
macro_rules! reason {
    ($kind:expr, $reason:literal) => {
        match $kind {
            WalkKind::TerminalMedia => concat!("raw-video transport ", $reason),
            WalkKind::AllRoots => concat!("root-walk transport ", $reason),
        }
    };
}
/// The refusal of a file outside what the model of `$kind` accepts.
macro_rules! refusal {
    ($kind:expr, $reason:literal) => {
        Error::Unsupported(reason!($kind, $reason))
    };
}
pub(super) use {reason, refusal};

/// Sees the same raw-video metadata in either transport model.
pub(super) struct WalkSource<'a> {
    pub(super) ftyp: &'a BoxView,
    pub(super) movie: &'a BoxView,
    pub(super) table: &'a BoxView,
    pub(super) entry: &'a BoxView,
    pub(super) roots: &'a [BoxHeader],
    pub(super) physical_length: u64,
    pub(super) media: &'a Range<u64>,
}

#[derive(Debug)]
pub(super) enum SourceWalk {
    Roots {
        at: usize,
        end: u64,
        matched: usize,
    },
    Metadata {
        level: u8,
        matched: usize,
        children: BoxChildren,
        descend: Option<BoxView>,
    },
    Ready,
}

impl SourceWalk {
    pub(super) fn new() -> Self {
        Self::Roots {
            at: 0,
            end: 0,
            matched: 0,
        }
    }

    pub(super) fn started(&self) -> bool {
        !matches!(self, Self::Roots { at: 0, .. })
    }

    pub(super) fn poll(
        &mut self,
        kind: WalkKind,
        src: WalkSource<'_>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStatus> {
        if matches!(self, Self::Ready) {
            return Ok(BuildStatus::Ready);
        }
        let plain = reason!(kind, "requires bounded plain source atoms");
        let limits = Limits {
            max_boxes: CHILD_LIMIT,
            ..Limits::default()
        };
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            match self {
                Self::Roots { at, end, matched } => {
                    let Some(header) = src.roots.get(*at) else {
                        if *matched != 3 || *end != src.physical_length {
                            return Err(refusal!(kind, "incomplete source root carriage"));
                        }
                        *self = Self::Metadata {
                            level: 0,
                            matched: 0,
                            children: src.movie.children(0, limits)?,
                            descend: None,
                        };
                        continue;
                    };
                    if !work.try_charge(1) {
                        return Ok(BuildStatus::Yield);
                    }
                    small_plain(header, src.physical_length, plain)?;
                    if header.start != *end {
                        return Err(refusal!(kind, "discontinuous source root carriage"));
                    }
                    *end = header.end()?.ok_or(refusal!(kind, "unknown root end"))?;
                    if header.kind == *b"free" {
                        if matches!(kind, WalkKind::TerminalMedia) && *matched == 3 {
                            return Err(refusal!(kind, "media is not terminal"));
                        }
                    } else {
                        if [*b"ftyp", *b"moov", *b"mdat"].get(*matched) != Some(&header.kind) {
                            return Err(refusal!(kind, "unreviewed source root order"));
                        }
                        if (*matched == 0 && header != src.ftyp.header())
                            || (*matched == 1 && header != src.movie.header())
                            || (*matched == 2 && &header.payload_range()? != src.media)
                        {
                            return Err(refusal!(kind, "metadata/root range binding"));
                        }
                        *matched += 1;
                    }
                    *at += 1;
                }
                Self::Metadata {
                    level,
                    matched,
                    children,
                    descend,
                } => match children.poll(work)? {
                    Next::Yield => return Ok(BuildStatus::Yield),
                    Next::Item(raw) => {
                        small_plain(raw.header(), src.physical_length, plain)?;
                        let code = raw.header().kind;
                        if code == *b"free" && *level != 5 {
                            continue;
                        }
                        if expected(*level).get(*matched) != Some(&code) {
                            return Err(refusal!(kind, "unreviewed metadata child order"));
                        }
                        match (*level, &code) {
                            (2, b"hdlr") if fields::fourcc(raw.payload(), 8)? != *b"vide" => {
                                return Err(refusal!(kind, "nonvisual source handler"));
                            }
                            (3, b"dinf") if raw.payload()
                                != b"\0\0\0\x1cdref\0\0\0\0\0\0\0\x01\0\0\0\x0curl \0\0\0\x01" =>
                            {
                                return Err(refusal!(kind, "unreviewed source data reference"));
                            }
                            (3, b"stbl") if !box_matches(&raw, src.table) => {
                                return Err(refusal!(kind, "source table binding"));
                            }
                            (4, b"stsd") if fields::u32_at(raw.payload(), 0)? != 0
                                || fields::u32_at(raw.payload(), 4)? != 1 =>
                            {
                                return Err(refusal!(kind, "unreviewed source catalogue"));
                            }
                            (5, _) if !box_matches(&raw, src.entry) => {
                                return Err(refusal!(kind, "source entry binding"));
                            }
                            _ => {}
                        }
                        if code == next_kind(*level) {
                            *descend = Some(raw);
                        }
                        *matched += 1;
                    }
                    Next::End => {
                        if *matched != expected(*level).len() {
                            return Err(refusal!(kind, "incomplete metadata"));
                        }
                        if *level == 5 {
                            *self = Self::Ready;
                            return Ok(BuildStatus::Ready);
                        }
                        let child = descend
                            .take()
                            .ok_or(refusal!(kind, "missing metadata child"))?;
                        *level += 1;
                        *matched = 0;
                        *children = child.children(if *level == 5 { 8 } else { 0 }, limits)?;
                    }
                },
                Self::Ready => return Ok(BuildStatus::Ready),
            }
        }
    }
}

fn box_matches(a: &BoxView, b: &BoxView) -> bool {
    a.header() == b.header() && a.bytes().as_ref() == b.bytes().as_ref()
}

#[cfg(test)]
mod tests {
    use super::{EntryRevisit, Window};
    use triergon_core::Error;

    #[test]
    fn revisit_anchors_at_the_edges_of_a_filled_window() {
        let seed = Window {
            begin: 16,
            cursor: 19,
            end: 24,
        };
        for (target, kind, first) in [
            (8, EntryRevisit::DirectCallback, 8),
            (9, EntryRevisit::OneWindowCallbackSet, 8),
            (15, EntryRevisit::OneWindowCallbackSet, 8),
            (16, EntryRevisit::Buffered, 16),
            (24, EntryRevisit::Buffered, 24),
        ] {
            let mut window = seed;
            let revisit = window
                .revisit_set(target, "forward revisit")
                .expect("valid revisit");
            assert_eq!(
                (revisit.kind, revisit.first_anchor, revisit.last_anchor),
                (kind, first, target)
            );
            for anchor in first..=target {
                let candidate = revisit.window_at(window, anchor);
                if kind == EntryRevisit::Buffered {
                    assert!(candidate.matches(24, target - 16, 8));
                } else {
                    assert!(candidate.matches(anchor, 0, 0));
                }
            }
        }
        let mut window = seed;
        assert!(matches!(
            window.revisit_set(25, "forward revisit"),
            Err(Error::Unsupported("forward revisit"))
        ));
        assert!(window.matches(24, 3, 8));
    }
}
