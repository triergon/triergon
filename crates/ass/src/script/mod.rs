//! The script model and what a player does with it.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

mod event;
mod fonts;
mod info;
mod overrides;
mod read_order;
mod reader;
mod style;

pub use event::Event;
pub use fonts::EmbeddedFont;
pub use info::{Info, ScriptType, WrapStyle, YCbCrMatrix};
pub use style::{
    Alignment, Bold, BorderStyle, ColourSlot, Colours, Encoding, HAlign, Italic, Justify, Margins,
    Rgba, Style, VAlign,
};

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use triergon_core::{Budget, BudgetVec, Bytes, Charged, Error, Result, WorkBudget};

use crate::number::header_int;
use crate::scan::{next_token, skip_while, until_nul};
use crate::{Limits, charge};
use fonts::PendingFont;
use info::Headers;
use read_order::ReadOrder;
use reader::{Section, work_prefix};

/// Script identities also key embedded font registration.
static SCRIPTS: AtomicU64 = AtomicU64::new(1);

/// How a script is read.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options<'a> {
    /// Bounds on the work of each call and on what the script holds.
    pub limits: Limits,
    /// Keep the decoded fonts of `[Fonts]` (libass's `ass_set_extract_fonts`).
    pub extract_fonts: bool,
    /// `[Style.]Field=Value` overrides (libass's `ass_set_style_overrides`),
    /// applied after a whole script or a codec private is read.
    pub style_overrides: &'a [&'a [u8]],
}

/// A parsed ASS or SSA script: header values, styles, events, embedded fonts
/// and the parser state kept between packets of a stream.
#[derive(Debug)]
pub struct Script {
    id: u64,
    alive: Arc<Charged<AtomicBool>>,
    next_event: u64,
    budget: Budget,
    limits: Limits,
    extract_fonts: bool,
    overrides: BudgetVec<Bytes>,
    info: Info,
    styles: BudgetVec<Style>,
    events: BudgetVec<Event>,
    default_style: usize,
    style_format: Option<Bytes>,
    event_format: Option<Bytes>,
    fonts: BudgetVec<EmbeddedFont>,
    section: Section,
    headers: Headers,
    pending_font: Option<PendingFont>,
    read_order: ReadOrder,
    check_read_order: bool,
    /// The earliest retained event end, or `i64::MAX`.
    earliest_end: i64,
}

impl Drop for Script {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
    }
}

impl Script {
    /// The error of [`Script::parse`] for a script that declares no script
    /// type, for which libass returns no track.
    pub const NO_SCRIPT_TYPE: Error = Error::Invalid("no script type");

    /// An empty script for a stream (`ass_new_track`): libass's default style
    /// and nothing else. Feed it with [`Script::process_codec_private`] and
    /// [`Script::process_chunk`].
    pub fn new(budget: &Budget, options: &Options<'_>) -> Result<Self> {
        let mut overrides = BudgetVec::new(budget);
        for &item in options.style_overrides {
            let item = Bytes::copy_from_slice(budget, until_nul(item))?;
            overrides.try_push(item)?;
        }
        let mut styles = BudgetVec::new(budget);
        styles.try_push(Style::libass_default(budget)?)?;
        Ok(Self {
            id: SCRIPTS.fetch_add(1, Ordering::Relaxed),
            alive: Arc::new(Charged::try_new(
                budget,
                size_of::<Charged<AtomicBool>>() + 2 * size_of::<usize>(),
                || AtomicBool::new(true),
            )?),
            next_event: 0,
            budget: budget.clone(),
            limits: options.limits,
            extract_fonts: options.extract_fonts,
            overrides,
            info: Info::default(),
            styles,
            events: BudgetVec::new(budget),
            default_style: 0,
            style_format: None,
            event_format: None,
            fonts: BudgetVec::new(budget),
            section: Section::None,
            headers: Headers::default(),
            pending_font: None,
            read_order: ReadOrder::new(budget),
            check_read_order: true,
            earliest_end: i64::MAX,
        })
    }

    /// A whole script in memory (`ass_read_memory` without a codepage).
    /// Events are numbered in file order and the style overrides applied.
    ///
    /// # Errors
    ///
    /// [`Script::NO_SCRIPT_TYPE`] for a script that declares none; `Policy` past a [`Limits`] bound; `Limit` or
    /// `Backpressure` when the budget is exhausted.
    pub fn parse(budget: &Budget, data: &[u8], options: &Options<'_>) -> Result<Self> {
        let mut script = Self::new(budget, options)?;
        let mut work = options.limits.work();
        script.process_text(data, &mut work)?;
        for (i, event) in script.events.as_mut_slice().iter_mut().enumerate() {
            event.read_order = i32::try_from(i).unwrap_or(i32::MAX);
        }
        if script.info.script_type == ScriptType::Unknown {
            return Err(Self::NO_SCRIPT_TYPE);
        }
        script.apply_overrides(&mut work)?;
        Ok(script)
    }

    /// More script text (`ass_process_data`): header, style and event lines
    /// in the current section. An embedded font the budget has no room to
    /// decode stays pending, and the next text read, even if empty, decodes it.
    ///
    /// # Errors
    ///
    /// As [`Script::parse`], except that no script type is required.
    pub fn process_data(&mut self, data: &[u8]) -> Result<()> {
        let mut work = self.limits.work();
        self.process_text(data, &mut work)
    }

    /// A Matroska codec private (`ass_process_codec_private`): the header and
    /// styles, a fallback event format when it has none, then the overrides.
    ///
    /// # Errors
    ///
    /// As [`Script::process_data`].
    pub fn process_codec_private(&mut self, data: &[u8]) -> Result<()> {
        let mut work = self.limits.work();
        self.process_text(data, &mut work)?;
        if self.event_format.is_none() {
            self.event_format_fallback()?;
        }
        self.apply_overrides(&mut work)
    }

    /// Style lines from another script (`ass_read_styles` on memory): every
    /// line is read in the styles section, which is restored afterwards.
    ///
    /// # Errors
    ///
    /// As [`Script::process_data`].
    pub fn process_styles(&mut self, data: &[u8]) -> Result<()> {
        let mut work = self.limits.work();
        let section = std::mem::replace(&mut self.section, Section::Styles);
        let result = self.process_text(data, &mut work);
        self.section = section;
        result
    }

    /// One Matroska packet (`ass_process_chunk`): `ReadOrder, Layer`, then the
    /// event format after its first three fields, timed by the container in
    /// milliseconds. A packet whose ReadOrder was seen is dropped while the
    /// check is on, as is one that ends before its text or arrives before an
    /// event format. A returned error leaves the packet eligible for retry.
    ///
    /// # Errors
    ///
    /// As [`Script::process_data`].
    pub fn process_chunk(&mut self, data: &[u8], start: i64, duration: i64) -> Result<()> {
        let mut work = self.limits.work();
        let check = self.check_read_order;
        if check && !self.read_order.is_active() {
            charge(&mut work, self.events.len())?;
            for event in self.events.as_slice() {
                if self.read_order.test_and_set(event.read_order)?.is_none() {
                    break;
                }
            }
        }
        if self.event_format.is_none() {
            return Ok(());
        }
        let data = until_nul(work_prefix(data, &work));
        charge(&mut work, data.len())?;
        let mut rest = data;
        let Some(token) = next_token(&mut rest, false) else {
            return Ok(());
        };
        let read_order = crate::c_long::atoi(token);
        if check && self.is_duplicate(read_order, &mut work)? {
            return Ok(());
        }
        let Some(token) = next_token(&mut rest, false) else {
            return Ok(());
        };
        let event = self.event_tail(rest, 3, &mut work).and_then(|event| {
            let Some(mut event) = event else {
                return Ok(());
            };
            event.read_order = read_order;
            event.layer = header_int(token);
            event.start = start;
            event.duration = duration;
            self.push_event(event)
        });
        if check && event.is_err() {
            self.read_order.clear(read_order);
        }
        event
    }

    /// Whether [`Script::process_chunk`] drops packets whose ReadOrder was
    /// seen (`ass_set_check_readorder`); on by default.
    pub fn set_check_read_order(&mut self, check: bool) {
        self.check_read_order = check;
    }

    /// Removes every event (`ass_flush_events`), as after a seek.
    pub fn flush_events(&mut self) {
        self.events.clear();
        self.earliest_end = i64::MAX;
        self.read_order.drop_bitmap();
    }

    /// Removes the events that end before `deadline` (`ass_prune_events`),
    /// keeping the order of the rest; their ReadOrder may be seen again. The
    /// events are scanned only when one may end before the deadline, so a
    /// player can prune at every frame; a scan is bounded by
    /// [`Limits::events`].
    pub fn prune_events(&mut self, deadline: i64) {
        if deadline <= self.earliest_end {
            return;
        }
        self.earliest_end = i64::MAX;
        let events = self.events.as_mut_slice();
        let mut kept = 0;
        for i in 0..events.len() {
            let end = events[i].end();
            if end < deadline {
                if self.check_read_order {
                    self.read_order.clear(events[i].read_order);
                }
            } else {
                self.earliest_end = self.earliest_end.min(end);
                events.swap(kept, i);
                kept += 1;
            }
        }
        self.events.truncate(kept);
    }

    /// The `[Script Info]` values.
    pub fn info(&self) -> &Info {
        &self.info
    }

    /// The styles: libass's default style, then the script's in order.
    pub fn styles(&self) -> &[Style] {
        self.styles.as_slice()
    }

    /// The events held, in the order they were read.
    pub fn events(&self) -> &[Event] {
        self.events.as_slice()
    }

    pub(crate) fn lifetime(&self) -> &Arc<Charged<AtomicBool>> {
        &self.alive
    }

    pub(crate) fn event_revision(&self) -> (u64, usize) {
        (self.next_event, self.events.len())
    }

    /// The index into [`Script::styles`] of the style named `Default` last,
    /// else 0.
    pub const fn default_style(&self) -> usize {
        self.default_style
    }

    /// The style `Format:` line, without its prefix.
    pub fn style_format(&self) -> Option<&[u8]> {
        self.style_format.as_deref()
    }

    /// The event `Format:` line, without its prefix.
    pub fn event_format(&self) -> Option<&[u8]> {
        self.event_format.as_deref()
    }

    /// Fonts decoded from `[Fonts]` when [`Options::extract_fonts`] is set.
    pub fn fonts(&self) -> &[EmbeddedFont] {
        self.fonts.as_slice()
    }

    /// The script's identity, no other script's in the process.
    pub(crate) const fn id(&self) -> u64 {
        self.id
    }

    /// The bounds the script was read with.
    pub const fn limits(&self) -> &Limits {
        &self.limits
    }

    /// The index into [`Script::styles`] of the style an event names: leading
    /// `*` removed, `Default` in any case, the last style with exactly that
    /// name, else the default style. (`\r` takes only an exact name, and
    /// otherwise returns to the event's style.)
    pub(crate) fn lookup_style(&self, name: &[u8]) -> usize {
        let name = skip_while(name, |c| c == b'*');
        let name: &[u8] = if name.eq_ignore_ascii_case(b"Default") {
            b"Default"
        } else {
            name
        };
        self.styles
            .as_slice()
            .iter()
            .rposition(|s| s.name() == name)
            .unwrap_or(self.default_style)
    }

    fn apply_overrides(&mut self, work: &mut WorkBudget) -> Result<()> {
        for i in 0..self.overrides.len() {
            let item = self.overrides.as_slice()[i].clone();
            self.apply_override(&item, work)?;
        }
        Ok(())
    }

    fn push_event(&mut self, mut event: Event) -> Result<()> {
        if self.events.len() >= self.limits.events {
            return Err(Error::Policy("ass events"));
        }
        let next = self.next_event.checked_add(1).ok_or(Error::Overflow)?;
        event.ordinal = self.next_event;
        let earliest_end = self.earliest_end.min(event.end());
        self.events.try_push(event)?;
        self.earliest_end = earliest_end;
        self.next_event = next;
        Ok(())
    }

    /// Whether `read_order` was seen: by the bitmap while it is active, else
    /// by scanning the events held.
    fn is_duplicate(&mut self, read_order: i32, work: &mut WorkBudget) -> Result<bool> {
        if self.read_order.is_active() {
            return Ok(self.read_order.test_and_set(read_order)? == Some(true));
        }
        charge(work, self.events.len())?;
        Ok(self.events().iter().any(|e| e.read_order == read_order))
    }
}

#[cfg(test)]
mod tests {
    use super::{Options, Script};
    use triergon_core::Budget;

    fn script_with(set_limits: impl FnOnce(&mut crate::Limits)) -> (Budget, Script) {
        let budget = Budget::new(1 << 20).unwrap();
        let mut options = Options::default();
        set_limits(&mut options.limits);
        let script = Script::new(&budget, &options).unwrap();
        (budget, script)
    }

    #[test]
    fn refusing_a_new_default_style_keeps_the_existing_default() {
        use triergon_core::Bytes;

        let (budget, mut script) = script_with(|_| {});
        script
            .process_data(b"[V4+ Styles]\nFormat: Name, Fontname")
            .unwrap();
        let existing = script.styles()[0].clone();
        while script.styles.len() < script.styles.capacity() {
            script.styles.try_push(existing.clone()).unwrap();
        }
        let names = 2 * Bytes::owner_overhead_bytes() + b"DefaultArial".len();
        let blocker = budget.reserve(budget.available() - names).unwrap();
        assert!(script.process_data(b"Style: Default, Arial").is_err());
        assert_eq!(script.default_style(), 0);
        assert!(script.default_style() < script.styles().len());

        drop(blocker);
        script.process_data(b"Style: Default, Arial").unwrap();
        assert_eq!(script.default_style(), script.styles().len() - 1);
    }

    #[test]
    fn skipped_line_and_byte_order_mark_bytes_count_against_the_work_limit() {
        let (_, mut script) = script_with(|limits| limits.work = 5);
        assert_eq!(
            script.process_data(b"\r\n\xef\xbb\xbf\r\n"),
            Err(triergon_core::Error::Policy("ass work")),
        );
        assert_eq!(script.process_data(b"\r\n\xef\xbb\xbf\0skip"), Ok(()));
    }

    #[test]
    fn a_refused_packet_can_be_retried_with_the_same_read_order() {
        let (_, mut script) = script_with(|limits| limits.events = 1);
        script
            .process_codec_private(b"[V4+ Styles]\n[Events]")
            .unwrap();
        script
            .process_chunk(b"1,0,Default,,0,0,0,,one", 0, 1)
            .unwrap();
        let packet = b"2,0,Default,,0,0,0,,two";
        assert_eq!(
            script.process_chunk(packet, 2, 1),
            Err(triergon_core::Error::Policy("ass events"))
        );
        script.prune_events(2);
        script.process_chunk(packet, 2, 1).unwrap();
        assert_eq!(script.events().len(), 1);
        assert_eq!(script.events()[0].text(), b"two");
    }

    #[test]
    fn pruning_keeps_what_ends_at_the_deadline() {
        let (_, mut script) = script_with(|_| {});
        script
            .process_codec_private(b"[Script Info]\nScriptType: v4.00+\n")
            .unwrap();
        script
            .process_chunk(b"1,0,Default,,0,0,0,,a", 0, 100)
            .unwrap();
        script
            .process_chunk(b"2,0,Default,,0,0,0,,b", 50, 100)
            .unwrap();
        for deadline in [99, 100] {
            script.prune_events(deadline);
            assert_eq!(script.events().len(), 2);
        }
        script.prune_events(101);
        assert_eq!(script.events().len(), 1);
        // The pruned ReadOrder is free again; the held one is not.
        script
            .process_chunk(b"1,0,Default,,0,0,0,,a", 0, 100)
            .unwrap();
        script
            .process_chunk(b"2,0,Default,,0,0,0,,b", 0, 100)
            .unwrap();
        assert_eq!(script.events().len(), 2);
    }
}
