//! The glyph buffer: the shaping input and output, and the editing operations
//! substitution and positioning perform on it.
//!
//! The operations keep HarfBuzz's semantics exactly, because they decide clusters:
//! a lookup reads glyphs at `idx` and writes its output after `out_len`, either in
//! place (while the output is no longer than what was read) or into a separate
//! vector, and [`Buffer::sync`] makes the output the new content.
//! Translated from HarfBuzz 14.6.0 (see `docs/provenance.md`).

mod info;

pub(crate) use info::{
    Attachment, CharFlag, GlyphClass, GlyphProps, Info, LigProps, Pos, ShaperProps, Substitution,
    UnicodeProps,
};
pub use info::{Glyph, Position};

use crate::ot::digest::Digest;
use crate::work::{self, Limits};
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};
use triergon_font::GlyphId;

/// Flags the shaping steps raise to tell later steps what to look for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Scratch {
    pub(crate) default_ignorables: bool,
    pub(crate) continuations: bool,
    pub(crate) fraction_slash: bool,
    pub(crate) cgj: bool,
    pub(crate) space_fallback: bool,
    pub(crate) variation_selector_fallback: bool,
    pub(crate) arabic_stch: bool,
}

/// Up to five characters of context on either side of the item.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Context {
    chars: [u32; Self::LENGTH],
    len: u8,
}

impl Context {
    pub(crate) const LENGTH: usize = 5;

    /// Context characters, nearest to the item first.
    pub(crate) fn chars(&self) -> &[u32] {
        &self.chars[..usize::from(self.len)]
    }

    fn push(&mut self, c: u32) {
        if usize::from(self.len) < Self::LENGTH {
            self.chars[usize::from(self.len)] = c;
            self.len += 1;
        }
    }
}

/// Where an output pass writes.
#[derive(Debug, PartialEq, Eq)]
enum Output {
    /// No pass is running.
    None,
    /// Over the input already read.
    InPlace,
    /// Into `Buffer::out`, the output having overtaken the input.
    Separate,
}

/// Reusable storage for shaping one item: its characters on input, its glyphs and
/// positions on output. Capacity is charged to the [`Budget`] it was created with
/// and kept across items; the work of each shaping call is bounded by its
/// [`Limits`], beyond what the font functions ([`Metrics`](crate::Metrics))
/// spend of their own budget.
#[derive(Debug)]
pub struct Buffer {
    pub(crate) info: BudgetVec<Info>,
    out: BudgetVec<Info>,
    pub(crate) pos: BudgetVec<Pos>,
    pub(crate) idx: usize,
    pub(crate) out_len: usize,
    output: Output,
    /// `[before, after]` the item.
    pub(crate) context: [Context; 2],
    pub(crate) scratch: Scratch,
    /// The last ligature id given out, zero before the first.
    last_lig_id: u8,
    random_state: u32,
    limits: Limits,
    /// The work left before the current call stops with a policy error.
    work: WorkBudget,
    /// The most glyphs the current call may hold.
    max_glyphs: usize,
    /// At least the glyphs in the buffer, for skipping lookups that cannot apply.
    pub(crate) digest: Digest,
}

impl Buffer {
    /// A buffer with the default [`Limits`].
    pub fn new(budget: &Budget) -> Self {
        Self::with_limits(budget, Limits::default())
    }

    /// A buffer whose shaping calls are each bounded by `limits`.
    pub fn with_limits(budget: &Budget, limits: Limits) -> Self {
        Self {
            info: BudgetVec::new(budget),
            out: BudgetVec::new(budget),
            pos: BudgetVec::new(budget),
            idx: 0,
            out_len: 0,
            output: Output::None,
            context: [Context::default(); 2],
            scratch: Scratch::default(),
            last_lig_id: 0,
            random_state: 1,
            limits,
            work: WorkBudget::new(0),
            max_glyphs: 0,
            digest: Digest::EMPTY,
        }
    }

    /// The number of glyphs.
    pub fn len(&self) -> usize {
        self.info.len()
    }

    /// Whether the buffer holds no glyphs.
    pub fn is_empty(&self) -> bool {
        self.info.is_empty()
    }

    /// The shaped glyphs with their positions, in visual order.
    pub fn glyphs(&self) -> impl ExactSizeIterator<Item = (Glyph, Position)> + '_ {
        self.info
            .as_slice()
            .iter()
            .zip(self.pos.as_slice())
            .map(|(info, pos)| {
                let glyph = Glyph {
                    // Shaped glyphs are glyph indices of the face.
                    id: GlyphId(u16::try_from(info.glyph).unwrap_or(0)),
                    cluster: info.cluster,
                };
                (glyph, pos.position)
            })
    }

    /// Starts a new item: `text[item]` with the characters around it as context.
    /// Clusters are indices into `text`.
    pub(crate) fn load(&mut self, text: &[char], item: std::ops::Range<usize>) -> Result<()> {
        let chars = text
            .get(item.clone())
            .ok_or(Error::Invalid("item outside the text"))?;
        let max_glyphs = self.limits.max_glyphs(chars.len());
        if chars.len() > max_glyphs {
            return Err(Error::Policy("glyphs in the buffer"));
        }
        self.max_glyphs = max_glyphs;
        self.info.clear();
        self.out.clear();
        self.pos.clear();
        self.idx = 0;
        self.out_len = 0;
        self.output = Output::None;
        self.scratch = Scratch::default();
        self.last_lig_id = 0;
        self.random_state = 1;
        self.work = self.limits.budget(chars.len());
        self.context = [Context::default(); 2];
        for &c in text[..item.start].iter().rev().take(Context::LENGTH) {
            self.context[0].push(u32::from(c));
        }
        for &c in text[item.end..].iter().take(Context::LENGTH) {
            self.context[1].push(u32::from(c));
        }
        self.info.try_reserve_exact(chars.len())?;
        for (i, &c) in chars.iter().enumerate() {
            let cluster = u32::try_from(item.start + i).map_err(|_| Error::Overflow)?;
            let info = Info {
                glyph: u32::from(c),
                cluster,
                ..Info::default()
            };
            self.info.try_push(info).map_err(|e| e.error)?;
        }
        Ok(())
    }

    /// Recomputes the digest from the glyphs.
    pub(crate) fn update_digest(&mut self) {
        let mut digest = Digest::EMPTY;
        for info in self.info.as_slice() {
            digest.add(info.glyph);
        }
        self.digest = digest;
    }

    /// Charges `units` of work against the call's [`Limits`].
    pub(crate) fn charge(&mut self, units: usize) -> Result<()> {
        work::charge(&mut self.work, units)
    }

    /// The work left of the current call, for steps that charge it themselves.
    pub(crate) fn work(&mut self) -> &mut WorkBudget {
        &mut self.work
    }

    pub(crate) fn infos(&self) -> &[Info] {
        self.info.as_slice()
    }

    pub(crate) fn infos_mut(&mut self) -> &mut [Info] {
        self.info.as_mut_slice()
    }

    /// The glyphs and the work left, for a step that charges as it edits.
    pub(crate) fn infos_and_work(&mut self) -> (&mut [Info], &mut WorkBudget) {
        (self.info.as_mut_slice(), &mut self.work)
    }

    pub(crate) fn cur(&self) -> &Info {
        &self.info.as_slice()[self.idx]
    }

    pub(crate) fn cur_mut(&mut self) -> &mut Info {
        let idx = self.idx;
        &mut self.info.as_mut_slice()[idx]
    }

    /// The input glyph `offset` after the current one.
    pub(crate) fn peek(&self, offset: usize) -> Option<&Info> {
        self.info.as_slice().get(self.idx + offset)
    }

    /// The output glyph at `i`, or the input glyph before an output pass.
    pub(crate) fn out_info(&self, i: usize) -> &Info {
        if self.output == Output::Separate {
            &self.out.as_slice()[i]
        } else {
            &self.info.as_slice()[i]
        }
    }

    pub(crate) fn out_info_mut(&mut self, i: usize) -> &mut Info {
        if self.output == Output::Separate {
            &mut self.out.as_mut_slice()[i]
        } else {
            &mut self.info.as_mut_slice()[i]
        }
    }

    /// The output glyphs so far.
    pub(crate) fn out_infos_mut(&mut self) -> &mut [Info] {
        let len = self.out_len;
        if self.output == Output::Separate {
            &mut self.out.as_mut_slice()[..len]
        } else {
            &mut self.info.as_mut_slice()[..len]
        }
    }

    /// The last output glyph.
    pub(crate) fn prev(&self) -> &Info {
        self.out_info(self.out_len - 1)
    }

    /// Glyphs before the current one: the output so far, or the input before
    /// `idx` when no output is being written.
    pub(crate) fn backtrack_len(&self) -> usize {
        if self.output != Output::None {
            self.out_len
        } else {
            self.idx
        }
    }

    /// The output so far and the input that remains.
    pub(crate) fn sequence_len(&self) -> usize {
        self.backtrack_len() + (self.len() - self.idx)
    }

    pub(crate) fn clear_output(&mut self) {
        self.output = Output::InPlace;
        self.idx = 0;
        self.out_len = 0;
        self.out.clear();
    }

    /// Whether the buffer may hold `len` glyphs under its [`Limits`].
    fn check_glyphs(&self, len: usize) -> Result<()> {
        if len > self.max_glyphs {
            return Err(Error::Policy("glyphs in the buffer"));
        }
        Ok(())
    }

    /// Prepares positions for every glyph, all zero.
    pub(crate) fn clear_positions(&mut self) -> Result<()> {
        self.output = Output::None;
        self.out_len = 0;
        self.pos.clear();
        self.pos.try_resize(self.len(), Pos::default())
    }

    /// Copies the rest of the input to the output and makes the output the
    /// content.
    pub(crate) fn sync(&mut self) -> Result<()> {
        debug_assert_ne!(self.output, Output::None);
        let remaining = self.len() - self.idx;
        let separate = self.output == Output::Separate;
        if separate {
            self.check_glyphs(self.out_len + remaining)?;
        }
        self.next_glyphs(remaining)?;
        if separate {
            std::mem::swap(&mut self.info, &mut self.out);
            self.out.clear();
        } else {
            self.info.try_resize(self.out_len, Info::default())?;
        }
        self.output = Output::None;
        self.out_len = 0;
        self.idx = 0;
        Ok(())
    }

    /// Makes room to write `num_out` glyphs in place of `num_in`, leaving the
    /// in-place output once it would overtake the input.
    fn make_room_for(&mut self, num_in: usize, num_out: usize) -> Result<()> {
        self.check_glyphs(self.out_len + num_out)?;
        if self.output != Output::Separate && self.out_len + num_out > self.idx + num_in {
            self.out.clear();
            reserve(&mut self.out, self.out_len + num_out)?;
            self.out
                .try_extend_from_slice(&self.info.as_slice()[..self.out_len])?;
            self.output = Output::Separate;
        }
        if self.output == Output::Separate {
            reserve(&mut self.out, self.out_len + num_out)?;
        }
        Ok(())
    }

    /// Writes `info` as the next output glyph; room must have been made.
    fn write_out(&mut self, info: Info) -> Result<()> {
        if self.output == Output::Separate {
            self.out.try_push(info).map_err(|e| e.error)?;
        } else {
            self.info.as_mut_slice()[self.out_len] = info;
        }
        self.out_len += 1;
        Ok(())
    }

    /// Moves the current glyph to the output.
    pub(crate) fn next_glyph(&mut self) -> Result<()> {
        if self.output != Output::None {
            let info = self.info.as_slice()[self.idx];
            if self.output == Output::Separate {
                self.out.try_push(info).map_err(|e| e.error)?;
            } else if self.out_len != self.idx {
                self.info.as_mut_slice()[self.out_len] = info;
            }
            self.out_len += 1;
        }
        self.idx += 1;
        Ok(())
    }

    pub(crate) fn next_glyphs(&mut self, count: usize) -> Result<()> {
        if self.output != Output::None {
            let range = self.idx..self.idx + count;
            if self.output == Output::Separate {
                self.out
                    .try_extend_from_slice(&self.info.as_slice()[range])?;
            } else if self.out_len != self.idx {
                self.info.as_mut_slice().copy_within(range, self.out_len);
            }
            self.out_len += count;
        }
        self.idx += count;
        Ok(())
    }

    /// Drops the last output glyph.
    pub(crate) fn pop_out(&mut self) {
        self.out_len -= 1;
        if self.output == Output::Separate {
            self.out.pop();
        }
    }

    pub(crate) fn skip_glyph(&mut self) {
        self.idx += 1;
    }

    /// Replaces `num_in` input glyphs by `glyphs`, each a copy of the current glyph
    /// (or of the last output glyph at the end) with a new glyph index.
    pub(crate) fn replace_glyphs(&mut self, num_in: usize, glyphs: &[u32]) -> Result<()> {
        self.make_room_for(num_in, glyphs.len())?;
        self.merge_clusters(self.idx, self.idx + num_in)?;
        let orig = if self.idx < self.len() {
            *self.cur()
        } else {
            *self.prev()
        };
        for &glyph in glyphs {
            self.write_out(Info { glyph, ..orig })?;
        }
        self.idx += num_in;
        Ok(())
    }

    pub(crate) fn replace_glyph(&mut self, glyph: u32) -> Result<()> {
        self.replace_glyphs(1, &[glyph])
    }

    pub(crate) fn output_glyph(&mut self, glyph: u32) -> Result<()> {
        self.replace_glyphs(0, &[glyph])
    }

    /// Moves the boundary between output and input so that the output holds `i`
    /// glyphs.
    pub(crate) fn move_to(&mut self, i: usize) -> Result<()> {
        if self.output == Output::None {
            self.idx = i;
            return Ok(());
        }
        if self.out_len < i {
            let count = i - self.out_len;
            self.charge(count)?;
            self.make_room_for(count, count)?;
            self.next_glyphs(count)?;
        } else if self.out_len > i {
            let count = self.out_len - i;
            self.charge(count)?;
            if self.idx < count {
                self.shift_forward(count - self.idx)?;
            }
            self.idx -= count;
            self.out_len -= count;
            if self.output == Output::Separate {
                let start = self.idx;
                let moved = &self.out.as_slice()[self.out_len..self.out_len + count];
                self.info.as_mut_slice()[start..start + count].copy_from_slice(moved);
                self.out.try_resize(self.out_len, Info::default())?;
            } else {
                let range = self.out_len..self.out_len + count;
                self.info.as_mut_slice().copy_within(range, self.idx);
            }
        }
        Ok(())
    }

    /// Opens a gap of `count` glyphs before the input (only with separate output),
    /// charging the input it moves.
    fn shift_forward(&mut self, count: usize) -> Result<()> {
        let len = self.len();
        self.check_glyphs(len + count)?;
        self.charge(len - self.idx)?;
        reserve(&mut self.info, len + count)?;
        self.info.try_resize(len + count, Info::default())?;
        self.info
            .as_mut_slice()
            .copy_within(self.idx..len, self.idx + count);
        self.idx += count;
        Ok(())
    }

    /// Gives `info[start..end]` one cluster, the smallest, extending the range over
    /// glyphs that share a cluster with its ends.
    pub(crate) fn merge_clusters(&mut self, mut start: usize, mut end: usize) -> Result<()> {
        if end.saturating_sub(start) < 2 {
            return Ok(());
        }
        self.charge(end - start)?;
        let len = self.len();
        let info = self.info.as_mut_slice();
        let cluster = info[start..end]
            .iter()
            .map(|i| i.cluster)
            .min()
            .unwrap_or(0);
        if cluster != info[end - 1].cluster {
            while end < len && info[end - 1].cluster == info[end].cluster {
                work::charge(&mut self.work, 1)?;
                end += 1;
            }
        }
        if cluster != info[start].cluster {
            while self.idx < start && info[start - 1].cluster == info[start].cluster {
                work::charge(&mut self.work, 1)?;
                start -= 1;
            }
        }
        if self.idx == start && info[start].cluster != cluster {
            let old = info[start].cluster;
            self.rewrite_tail(self.out_len, old, cluster)?;
        }
        for info in &mut self.info.as_mut_slice()[start..end] {
            info.cluster = cluster;
        }
        Ok(())
    }

    fn rewrite_tail(&mut self, end: usize, from: u32, to: u32) -> Result<()> {
        let infos = if self.output == Output::Separate {
            &mut self.out
        } else {
            &mut self.info
        };
        for info in infos.as_mut_slice()[..end].iter_mut().rev() {
            if info.cluster != from {
                break;
            }
            work::charge(&mut self.work, 1)?;
            info.cluster = to;
        }
        Ok(())
    }

    /// [`Self::merge_clusters`] over output glyphs.
    pub(crate) fn merge_out_clusters(&mut self, mut start: usize, mut end: usize) -> Result<()> {
        if end.saturating_sub(start) < 2 {
            return Ok(());
        }
        self.charge(end - start)?;
        let cluster = (start..end)
            .map(|i| self.out_info(i).cluster)
            .min()
            .unwrap_or(0);
        while start > 0 && self.out_info(start - 1).cluster == self.out_info(start).cluster {
            self.charge(1)?;
            start -= 1;
        }
        while end < self.out_len && self.out_info(end - 1).cluster == self.out_info(end).cluster {
            self.charge(1)?;
            end += 1;
        }
        if end == self.out_len {
            let last = self.out_info(end - 1).cluster;
            let idx = self.idx;
            for info in &mut self.info.as_mut_slice()[idx..] {
                if info.cluster != last {
                    break;
                }
                work::charge(&mut self.work, 1)?;
                info.cluster = cluster;
            }
        }
        for i in start..end {
            self.out_info_mut(i).cluster = cluster;
        }
        Ok(())
    }

    /// Drops the current glyph, giving its cluster to a neighbour if no other glyph
    /// keeps it.
    pub(crate) fn delete_glyph(&mut self) -> Result<()> {
        let cluster = self.cur().cluster;
        let next_shares = self.peek(1).is_some_and(|n| n.cluster == cluster);
        let prev_shares = self.out_len > 0 && self.prev().cluster == cluster;
        if !next_shares && !prev_shares {
            if self.out_len > 0 {
                let old = self.prev().cluster;
                if cluster < old {
                    self.rewrite_tail(self.out_len, old, cluster)?;
                }
            } else if self.idx + 1 < self.len() {
                self.merge_clusters(self.idx, self.idx + 2)?;
            }
        }
        self.skip_glyph();
        Ok(())
    }

    /// Removes the glyphs `remove` selects, without an output pass, handing their
    /// clusters on as [`Self::delete_glyph`] does.
    pub(crate) fn delete_glyphs_inplace(&mut self, remove: impl Fn(&Info) -> bool) -> Result<()> {
        debug_assert_eq!(self.output, Output::None);
        let count = self.len();
        let has_pos = self.pos.len() == count;
        let mut j = 0;
        for i in 0..count {
            let info = self.info.as_slice()[i];
            if remove(&info) {
                let cluster = info.cluster;
                if i + 1 < count && cluster == self.info.as_slice()[i + 1].cluster {
                    continue;
                }
                if j > 0 {
                    let old = self.info.as_slice()[j - 1].cluster;
                    if cluster < old {
                        self.rewrite_tail(j, old, cluster)?;
                    }
                    continue;
                }
                if i + 1 < count {
                    self.merge_clusters(i, i + 2)?;
                }
                continue;
            }
            if j != i {
                self.info.as_mut_slice()[j] = self.info.as_slice()[i];
                if has_pos {
                    self.pos.as_mut_slice()[j] = self.pos.as_slice()[i];
                }
            }
            j += 1;
        }
        self.info.try_resize(j, Info::default())?;
        if has_pos {
            self.pos.try_resize(j, Pos::default())?;
        }
        Ok(())
    }

    /// Stable insertion sort of `info[start..end]` by `key`, merging the clusters
    /// of every glyph that moves with those it passes.
    pub(crate) fn sort_by_key(
        &mut self,
        start: usize,
        end: usize,
        key: impl Fn(&Info) -> u8,
    ) -> Result<()> {
        for i in start + 1..end {
            let k = key(&self.info.as_slice()[i]);
            let mut j = i;
            while j > start && key(&self.info.as_slice()[j - 1]) > k {
                self.charge(1)?;
                j -= 1;
            }
            if i == j {
                continue;
            }
            self.merge_clusters(j, i + 1)?;
            self.info.as_mut_slice()[j..=i].rotate_right(1);
        }
        Ok(())
    }

    pub(crate) fn reverse_range(&mut self, start: usize, end: usize) {
        self.info.as_mut_slice()[start..end].reverse();
        if self.pos.len() == self.info.len() {
            self.pos.as_mut_slice()[start..end].reverse();
        }
    }

    pub(crate) fn reverse(&mut self) {
        self.reverse_range(0, self.len());
    }

    /// Reverses the order of groups of glyphs, keeping each group's own order;
    /// `same_group(a, b)` says whether `b` continues the group of `a`.
    pub(crate) fn reverse_groups(&mut self, same_group: impl Fn(&Info, &Info) -> bool) {
        let len = self.len();
        if len == 0 {
            return;
        }
        let mut start = 0;
        for i in 1..len {
            let infos = self.info.as_slice();
            if !same_group(&infos[i - 1], &infos[i]) {
                self.reverse_range(start, i);
                start = i;
            }
        }
        self.reverse_range(start, len);
        self.reverse();
    }

    /// The end of the group that starts at `start`.
    pub(crate) fn group_end(
        &self,
        start: usize,
        same_group: impl Fn(&Info, &Info) -> bool,
    ) -> usize {
        let infos = self.info.as_slice();
        let mut end = start + 1;
        while end < infos.len() && same_group(&infos[end - 1], &infos[end]) {
            end += 1;
        }
        end
    }

    /// The next ligature id: one to seven and around, the nonzero values of the
    /// three bits a glyph has for it.
    pub(crate) fn allocate_lig_id(&mut self) -> u8 {
        self.last_lig_id = self.last_lig_id % 7 + 1;
        self.last_lig_id
    }

    /// The next number of the minimal standard generator `rand` features use.
    pub(crate) fn random_number(&mut self) -> u32 {
        self.random_state = ((u64::from(self.random_state) * 48271) % 2_147_483_647) as u32;
        self.random_state
    }
}

/// Grows `vec`'s capacity to at least `len` elements, doubling to keep pushes
/// amortised.
fn reserve<T>(vec: &mut BudgetVec<T>, len: usize) -> Result<()> {
    if len > vec.capacity() {
        let target = len.max(vec.capacity().saturating_mul(2)).max(16);
        vec.try_reserve_exact(target - vec.len())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Buffer, Limits};
    use triergon_core::{Budget, Error};

    fn limited(factor: usize, minimum: usize) -> Buffer {
        Buffer::with_limits(
            &Budget::new(1 << 20).unwrap(),
            Limits {
                glyphs_per_char: factor,
                minimum_glyphs: minimum,
                ..Limits::default()
            },
        )
    }

    #[test]
    fn input_characters_count_against_the_glyph_limit() {
        let mut buffer = limited(0, 1);
        assert_eq!(
            buffer.load(&['a', 'b'], 0..2),
            Err(Error::Policy("glyphs in the buffer")),
        );
        assert!(buffer.is_empty());
        assert_eq!(buffer.load(&['a'], 0..1), Ok(()));
    }

    #[test]
    fn synchronization_checks_the_output_with_its_unread_suffix() {
        let mut buffer = limited(1, 0);
        buffer.load(&['a', 'b'], 0..2).unwrap();
        buffer.clear_output();
        buffer.output_glyph(9).unwrap();
        assert_eq!(buffer.sync(), Err(Error::Policy("glyphs in the buffer")),);
        buffer.skip_glyph();
        buffer.sync().unwrap();
        assert_eq!(buffer.len(), 2);
    }

    #[test]
    fn ligature_ids_run_from_one_to_seven_and_around() {
        let mut buffer = limited(1, 0);
        let ids: Vec<u8> = (0..9).map(|_| buffer.allocate_lig_id()).collect();
        assert_eq!(ids, [1, 2, 3, 4, 5, 6, 7, 1, 2]);
    }

    #[test]
    fn moving_back_past_the_start_charges_the_input_it_moves() {
        let mut buffer = limited(4, 0);
        buffer.load(&['a'; 100], 0..100).unwrap();
        buffer.clear_output();
        buffer.replace_glyphs(0, &[1, 2]).unwrap();
        let before = buffer.work().remaining();
        buffer.move_to(0).unwrap();
        assert_eq!(before - buffer.work().remaining(), 2 + 100);
        assert_eq!(buffer.len(), 102);
    }

    #[test]
    fn the_buffer_holds_at_most_its_limit_of_glyphs() {
        let mut buffer = limited(2, 0);
        buffer.load(&['a', 'b'], 0..2).expect("load");
        buffer.clear_output();
        for glyph in 0..4 {
            buffer.output_glyph(glyph).expect("within the limit");
        }
        assert_eq!(
            buffer.output_glyph(4),
            Err(Error::Policy("glyphs in the buffer"))
        );
    }
}
