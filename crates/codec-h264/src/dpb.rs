//! Picture order count (8.2.1), picture numbers (8.2.4.1), reference list initialisation
//! (8.2.4.2) and modification (8.2.4.3), and decoded reference picture marking (8.2.5) of
//! the frame stores in the decoded picture buffer, which keeps their marking.

use crate::DecodeError;
use crate::picture::{Field, FrameStore, RefPic, Structure, ref_id};
use crate::ps::{PocType, Sps};
use crate::slice::{ListModification, Mmco, SliceHeader, SliceType};
use std::cmp::Reverse;
use triergon_framing::picture_output::{Entry, Marking, View};

/// A stored frame store and its marking, read for reference lists and marking.
pub(crate) trait Stored {
    fn store(&self) -> &FrameStore;
    /// The marking of field `par`.
    fn mark(&self, par: Structure) -> Marking;
    fn is_ref(&self) -> bool {
        self.mark(Structure::Top) != Marking::Unused
            || self.mark(Structure::Bottom) != Marking::Unused
    }
    /// Either field is marked `marking`.
    fn has(&self, marking: Marking) -> bool {
        self.mark(Structure::Top) == marking || self.mark(Structure::Bottom) == marking
    }
    /// Both fields are marked `marking`.
    fn is_frame(&self, marking: Marking) -> bool {
        self.mark(Structure::Top) == marking && self.mark(Structure::Bottom) == marking
    }
    /// Non-existing frames (frame_num gaps) are excluded from B-slice lists when POC is
    /// unknown.
    fn non_existing_bframe(&self, is_b: bool) -> bool {
        is_b && self.store().non_existing
    }
}

/// The stored frame stores `stored` in frame buffer number order: the order reference list
/// initialisation and marking visit them in, which settles ties between pictures with equal
/// picture numbers or order counts.
pub(crate) fn by_number<T: Stored>(mut stored: Vec<T>) -> Vec<T> {
    stored.sort_unstable_by_key(|s| s.store().number);
    stored
}

impl Stored for View<'_, FrameStore> {
    fn store(&self) -> &FrameStore {
        self.picture()
    }
    fn mark(&self, par: Structure) -> Marking {
        self.marking(par.parity())
    }
}

impl Stored for Entry<'_, FrameStore> {
    fn store(&self) -> &FrameStore {
        self.picture()
    }
    fn mark(&self, par: Structure) -> Marking {
        self.marking(par.parity())
    }
}

/// What a picture's order counts were counted from, by pic_order_cnt_type: the state the
/// next picture of that type continues.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PocBase {
    /// PicOrderCntMsb of type 0.
    Msb(i32),
    /// FrameNumOffset of types 1 and 2.
    FrameNumOffset(i32),
}

/// POC decoding state carried between pictures.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PocState {
    pub(crate) prev_poc_msb: i32,
    pub(crate) prev_poc_lsb: i32,
    pub(crate) prev_frame_num_offset: i32,
    pub(crate) prev_frame_num: u32,
    pub(crate) prev_ref_frame_num: u32,
    /// The previous picture in decoding order had mmco5.
    pub(crate) prev_mmco5: bool,
}

impl PocState {
    /// Steps over the inferred frame `frame_num` of a frame number gap (8.2.5.2):
    /// FrameNumOffset grows where the frame numbers wrap.
    pub(crate) fn pass_inferred_frame(&mut self, frame_num: u32, max_frame_num: u32) {
        if self.prev_frame_num > frame_num {
            self.prev_frame_num_offset = self
                .prev_frame_num_offset
                .wrapping_add(max_frame_num as i32);
        }
        self.prev_frame_num = frame_num;
        self.prev_ref_frame_num = frame_num;
    }
}

/// PicOrderCntMsb (equation 8-3). The previous least significant bits follow a memory
/// management operation 5 as a whole order count, so the difference wraps.
fn poc_msb(prev_msb: i32, prev_lsb: i32, lsb: i32, max_lsb: i32) -> i32 {
    if lsb < prev_lsb && prev_lsb.wrapping_sub(lsb) >= max_lsb / 2 {
        prev_msb.wrapping_add(max_lsb)
    } else if lsb > prev_lsb && lsb.wrapping_sub(prev_lsb) > max_lsb / 2 {
        prev_msb.wrapping_sub(max_lsb)
    } else {
        prev_msb
    }
}

/// Compute TopFieldOrderCnt / BottomFieldOrderCnt for the current picture (8.2.1).
/// Returns ([top, bottom], frame_num_offset). The offsets and counts come from
/// unbounded Exp-Golomb values, so the sums wrap as two's complement.
pub(crate) fn compute_poc(sps: &Sps, sh: &SliceHeader, st: &PocState) -> ([i32; 2], PocBase) {
    let fnum = sh.frame_num as i32;
    // FrameNumOffset (8-6, 8-11) of the types that count from frame_num.
    let frame_num_offset = || {
        if sh.is_idr() {
            0
        } else if st.prev_frame_num as i32 > fnum {
            st.prev_frame_num_offset
                .wrapping_add(sps.max_frame_num() as i32)
        } else {
            st.prev_frame_num_offset
        }
    };
    let nonref = sh.nal.nal_ref_idc == 0;
    match &sps.poc {
        &PocType::Lsb { log2_max_lsb } => {
            let max_lsb = 1i32 << log2_max_lsb;
            let (prev_msb, prev_lsb) = if sh.is_idr() {
                (0, 0)
            } else {
                (st.prev_poc_msb, st.prev_poc_lsb)
            };
            let lsb = sh.poc_lsb as i32;
            let msb = poc_msb(prev_msb, prev_lsb, lsb, max_lsb);
            let poc = msb.wrapping_add(lsb);
            let counts = if sh.structure.is_field() {
                [poc; 2]
            } else {
                [poc, poc.wrapping_add(sh.delta_poc_bottom)]
            };
            (counts, PocBase::Msb(msb))
        }
        PocType::Cycle {
            offset_for_non_ref_pic,
            offset_for_top_to_bottom_field,
            offset_for_ref_frame,
            ..
        } => {
            let offset = frame_num_offset();
            let n = offset_for_ref_frame.len() as i32;
            let mut abs = if n != 0 { offset.wrapping_add(fnum) } else { 0 };
            if nonref && abs > 0 {
                abs -= 1;
            }
            let mut expected = 0i32;
            if abs > 0 {
                let cycle = (abs - 1) / n;
                let in_cycle = (abs - 1) % n;
                let sum = |o: &[i32]| o.iter().fold(0i32, |s, &v| s.wrapping_add(v));
                let delta_cycle = sum(offset_for_ref_frame);
                expected = cycle.wrapping_mul(delta_cycle);
                expected = expected.wrapping_add(sum(&offset_for_ref_frame[..=in_cycle as usize]));
            }
            if nonref {
                expected = expected.wrapping_add(*offset_for_non_ref_pic);
            }
            let poc = expected.wrapping_add(sh.delta_poc[0]);
            let to_bottom = *offset_for_top_to_bottom_field;
            let counts = match sh.structure {
                Structure::Frame => [
                    poc,
                    poc.wrapping_add(to_bottom).wrapping_add(sh.delta_poc[1]),
                ],
                Structure::Top => [poc; 2],
                Structure::Bottom => [poc.wrapping_add(to_bottom); 2],
            };
            (counts, PocBase::FrameNumOffset(offset))
        }
        PocType::FrameNum => {
            let offset = frame_num_offset();
            let temp = if sh.is_idr() {
                0
            } else if nonref {
                offset.wrapping_add(fnum).wrapping_mul(2).wrapping_sub(1)
            } else {
                offset.wrapping_add(fnum).wrapping_mul(2)
            };
            ([temp, temp], PocBase::FrameNumOffset(offset))
        }
    }
}

/// Picture number helpers for the current picture.
pub(crate) struct PicNums {
    pub(crate) frame_num: u32,
    pub(crate) max_frame_num: u32,
    pub(crate) structure: Structure,
}

impl PicNums {
    pub(crate) fn curr_pic_num(&self) -> i32 {
        if self.structure == Structure::Frame {
            self.frame_num as i32
        } else {
            2 * self.frame_num as i32 + 1
        }
    }
    pub(crate) fn max_pic_num(&self) -> i32 {
        if self.structure == Structure::Frame {
            self.max_frame_num as i32
        } else {
            2 * self.max_frame_num as i32
        }
    }
    pub(crate) fn frame_num_wrap(&self, fs: &FrameStore) -> i32 {
        if fs.frame_num > self.frame_num {
            fs.frame_num as i32 - self.max_frame_num as i32
        } else {
            fs.frame_num as i32
        }
    }
    /// PicNum of field or frame `par` of a store.
    pub(crate) fn pic_num(&self, fs: &FrameStore, par: Structure) -> i32 {
        self.picture_number(self.frame_num_wrap(fs), par)
    }
    pub(crate) fn long_term_pic_num(&self, fs: &FrameStore, par: Structure) -> i32 {
        self.picture_number(fs.long_term_frame_idx as i32, par)
    }

    /// The stored frames marked `kind`, or in a field picture the stored fields, whose
    /// PicNum (short term) or LongTermPicNum (long term) is `number`, in storage order.
    /// `current` is the position of the current picture's first field when the current
    /// picture is its second field, which is never one of the results.
    fn numbered<'a, T: Stored>(
        &'a self,
        dpb: &'a [T],
        kind: Marking,
        number: i32,
        current: Option<usize>,
    ) -> impl Iterator<Item = (usize, Structure)> + 'a {
        let field = self.structure.is_field();
        dpb.iter().enumerate().flat_map(move |(i, d)| {
            let fs = d.store();
            let frame = (!field && d.is_frame(kind)).then_some(Structure::Frame);
            let fields = Field::ALL
                .into_iter()
                .filter(move |&par| field && fs.has_field(par) && d.mark(par.structure()) == kind);
            frame
                .into_iter()
                .chain(fields.map(Field::structure))
                .filter(move |&par| {
                    let n = if kind == Marking::LongTerm {
                        self.long_term_pic_num(fs, par)
                    } else {
                        self.pic_num(fs, par)
                    };
                    n == number && !(current == Some(i) && par == self.structure)
                })
                .map(move |par| (i, par))
        })
    }

    fn picture_number(&self, frame_number: i32, par: Structure) -> i32 {
        if self.structure.is_field() {
            frame_number
                .wrapping_mul(2)
                .wrapping_add(i32::from(par == self.structure))
        } else {
            frame_number
        }
    }
}

fn field_ref(dpb: &[View<'_, FrameStore>], idx: usize, par: Field) -> RefPic {
    let fs = dpb[idx].store();
    RefPic {
        idx,
        parity: par.structure(),
        poc: fs.poc[par.index()],
        long: dpb[idx].mark(par.structure()) == Marking::LongTerm,
        id: ref_id(fs.uid, par.structure()),
    }
}

fn frame_ref(dpb: &[View<'_, FrameStore>], idx: usize) -> RefPic {
    let fs = dpb[idx].store();
    RefPic {
        idx,
        parity: Structure::Frame,
        poc: fs.frame_poc(),
        long: dpb[idx].is_frame(Marking::LongTerm),
        id: ref_id(fs.uid, Structure::Frame),
    }
}

/// Append ordered frames or alternating fields (8.2.4.2.5).
fn append_references(
    dpb: &[View<'_, FrameStore>],
    frames: impl Iterator<Item = usize> + Clone,
    field: Option<Field>,
    kind: Marking,
    out: &mut Vec<RefPic>,
) {
    let Some(cur_par) = field else {
        out.extend(frames.map(|i| frame_ref(dpb, i)));
        return;
    };
    let fields = |parity: Field| {
        frames.clone().filter_map(move |i| {
            let frame = &dpb[i];
            (frame.store().has_field(parity) && frame.mark(parity.structure()) == kind)
                .then(|| field_ref(dpb, i, parity))
        })
    };
    let mut same = fields(cur_par);
    let mut opposite = fields(cur_par.opposite());
    for reference in same.by_ref() {
        out.push(reference);
        let Some(other) = opposite.next() else { break };
        out.push(other);
    }
    out.extend(same);
    out.extend(opposite);
}

/// Initial reference picture lists (8.2.4.2) from the stored pictures `dpb`, in storage
/// order. The picture being decoded is not stored, but the first field of its frame is
/// when it is a second field, and is then available to it.
fn init_ref_lists(
    dpb: &[View<'_, FrameStore>],
    nums: &PicNums,
    st: SliceType,
    cur_poc: i32,
) -> [Vec<RefPic>; 2] {
    let is_b = st == SliceType::B;
    let field = nums.structure.field();
    let marked = |picture: &View<'_, FrameStore>, marking: Marking| {
        if field.is_some() {
            Field::ALL.into_iter().any(|parity| {
                picture.store().has_field(parity) && picture.mark(parity.structure()) == marking
            })
        } else {
            picture.mark(Structure::Top) == marking && picture.mark(Structure::Bottom) == marking
        }
    };
    let short = dpb.iter().enumerate().filter_map(|(index, picture)| {
        (marked(picture, Marking::ShortTerm) && !picture.non_existing_bframe(is_b)).then_some(index)
    });
    let mut long: Vec<_> = dpb
        .iter()
        .enumerate()
        .filter_map(|(index, picture)| marked(picture, Marking::LongTerm).then_some(index))
        .collect();
    long.sort_by_key(|&index| dpb[index].store().long_term_frame_idx);

    let mut l0 = Vec::new();
    let mut l1 = Vec::new();
    if is_b {
        let mut before = Vec::new();
        let mut after = Vec::new();
        for index in short {
            let picture = &dpb[index];
            let poc = if field.is_some() {
                Field::ALL
                    .into_iter()
                    .filter(|&parity| {
                        picture.store().has_field(parity)
                            && picture.mark(parity.structure()) == Marking::ShortTerm
                    })
                    .map(|parity| picture.store().poc[parity.index()])
                    .min()
                    .unwrap_or(i32::MAX)
            } else {
                picture.store().frame_poc()
            };
            if poc > cur_poc {
                after.push((poc, index));
            } else if poc < cur_poc || field.is_some() {
                before.push((poc, index));
            }
        }
        before.sort_by_key(|&(poc, _)| Reverse(poc));
        after.sort_by_key(|&(poc, _)| poc);
        let before = before.iter().map(|&(_, index)| index);
        let after = after.iter().map(|&(_, index)| index);
        append_references(
            dpb,
            before.clone().chain(after.clone()),
            field,
            Marking::ShortTerm,
            &mut l0,
        );
        append_references(dpb, after.chain(before), field, Marking::ShortTerm, &mut l1);
    } else {
        let mut short: Vec<_> = short.collect();
        short.sort_by_key(|&index| Reverse(nums.frame_num_wrap(dpb[index].store())));
        append_references(
            dpb,
            short.iter().copied(),
            field,
            Marking::ShortTerm,
            &mut l0,
        );
    }
    for list in [&mut l0, &mut l1].into_iter().take(1 + usize::from(is_b)) {
        append_references(dpb, long.iter().copied(), field, Marking::LongTerm, list);
    }
    if is_b && l1.len() > 1 && l0 == l1 {
        l1.swap(0, 1);
    }
    [l0, l1]
}

/// RefPicList0 and RefPicList1 of a slice: initialised (8.2.4.2), then modified and cut to
/// the active length (8.2.4.3). Both are empty in an intra slice, and the second outside a
/// B slice.
pub(crate) fn slice_ref_lists(
    dpb: &[View<'_, FrameStore>],
    nums: &PicNums,
    sh: &SliceHeader,
    cur_poc: i32,
) -> Result<[Vec<RefPic>; 2], DecodeError> {
    if sh.slice_type.is_intra() {
        return Ok([Vec::new(), Vec::new()]);
    }
    let mut lists = init_ref_lists(dpb, nums, sh.slice_type, cur_poc);
    let used = if sh.slice_type == SliceType::B { 2 } else { 1 };
    for l in 0..used {
        let active = sh.num_ref_idx_active[l] as usize;
        modify_ref_list(dpb, nums, &mut lists[l], &sh.ref_mods[l], active)?;
    }
    lists[used..].iter_mut().for_each(Vec::clear);
    Ok(lists)
}

/// Apply ref_pic_list_modification (8.2.4.3) and truncate to num_ref_idx_active.
fn modify_ref_list(
    dpb: &[View<'_, FrameStore>],
    nums: &PicNums,
    list: &mut Vec<RefPic>,
    mods: &[ListModification],
    num_active: usize,
) -> Result<(), DecodeError> {
    let find = |pn: i32, kind: Marking| {
        let (i, par) = nums.numbered(dpb, kind, pn, None).next()?;
        Some(
            par.field()
                .map_or_else(|| frame_ref(dpb, i), |f| field_ref(dpb, i, f)),
        )
    };
    if !mods.is_empty() {
        let curr = nums.curr_pic_num();
        let maxp = nums.max_pic_num();
        let mut pred = curr;
        let mut ref_idx = 0usize;
        list.truncate(num_active);
        for &m in mods {
            let pic = match m {
                ListModification::Subtract(abs_minus1) | ListModification::Add(abs_minus1) => {
                    // abs_diff_pic_num_minus1 is not range checked: the sums wrap.
                    let abs = (abs_minus1 as i32).wrapping_add(1);
                    let no_wrap = if let ListModification::Subtract(_) = m {
                        let d = pred.wrapping_sub(abs);
                        if d < 0 { d.wrapping_add(maxp) } else { d }
                    } else {
                        let s = pred.wrapping_add(abs);
                        if s >= maxp { s.wrapping_sub(maxp) } else { s }
                    };
                    pred = no_wrap;
                    let pn = if no_wrap > curr {
                        no_wrap - maxp
                    } else {
                        no_wrap
                    };
                    find(pn, Marking::ShortTerm).ok_or(DecodeError::Invalid(
                        "ref_pic_list_modification: missing short-term picture",
                    ))?
                }
                ListModification::LongTerm(num) => find(num as i32, Marking::LongTerm).ok_or(
                    DecodeError::Invalid("ref_pic_list_modification: missing long-term picture"),
                )?,
            };
            if ref_idx > list.len() {
                return Err(DecodeError::Invalid("ref_pic_list_modification index"));
            }
            list.insert(ref_idx, pic);
            ref_idx += 1;
            // Remove the later duplicate (8-37 / 8-38).
            let mut n = ref_idx;
            let mut c = ref_idx;
            while c < list.len() {
                if list[c].id != pic.id {
                    list[n] = list[c];
                    n += 1;
                }
                c += 1;
            }
            list.truncate(n.max(ref_idx));
            list.truncate(num_active.max(ref_idx));
        }
    }
    list.truncate(num_active);
    Ok(())
}

/// Unmarks every field of `entry` marked `marking`.
fn unmark(entry: &mut Entry<'_, FrameStore>, marking: Marking) {
    for par in Field::ALL {
        if entry.mark(par.structure()) == marking {
            entry.set_marking(Some(par.structure().parity()), Marking::Unused);
        }
    }
}

/// Sliding window marking (8.2.5.3) of the stored pictures `dpb`. `first` is the position
/// of the current frame's first field when the current picture is its second field.
pub(crate) fn sliding_window(
    dpb: &mut [Entry<'_, FrameStore>],
    first: Option<usize>,
    nums: &PicNums,
    max_refs: u32,
) {
    let max = max_refs.max(1) as usize;
    loop {
        // Smallest FrameNumWrap among short-term.
        let mut count = 0;
        let victim = dpb
            .iter()
            .enumerate()
            .filter(|(i, entry)| Some(*i) != first && entry.is_ref())
            .filter_map(|(i, entry)| {
                count += 1;
                entry.has(Marking::ShortTerm).then_some((i, entry))
            })
            .min_by_key(|(_, entry)| nums.frame_num_wrap(entry.store()));
        let Some((victim, _)) = victim.filter(|_| count >= max) else {
            break;
        };
        unmark(&mut dpb[victim], Marking::ShortTerm);
    }
}

/// The marking of the current picture that adaptive marking (8.2.5.4) decides when the
/// picture is a frame or a first field, which is not stored yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NewMarking {
    /// The frame's, or the field's, marking.
    pub(crate) marking: Marking,
    /// LongTermFrameIdx, once one is assigned.
    pub(crate) long_term_frame_idx: Option<u32>,
}

/// The current picture's place in marking: not stored yet, or the second field of the
/// frame store at a position of the stored pictures, which holds its first field.
#[derive(Debug)]
pub(crate) enum Current<'a> {
    New(&'a mut NewMarking),
    Stored(usize),
}

impl Current<'_> {
    fn is(&self, i: usize) -> bool {
        self.stored() == Some(i)
    }

    fn stored(&self) -> Option<usize> {
        match *self {
            Current::New(_) => None,
            Current::Stored(at) => Some(at),
        }
    }

    /// Marks the current picture, of structure `structure`, and gives it
    /// `long_term_frame_idx` when that is some.
    pub(crate) fn mark(
        &mut self,
        dpb: &mut [Entry<'_, FrameStore>],
        structure: Structure,
        marking: Marking,
        long_term_frame_idx: Option<u32>,
    ) {
        match self {
            Current::New(new) => {
                new.marking = marking;
                if long_term_frame_idx.is_some() {
                    new.long_term_frame_idx = long_term_frame_idx;
                }
            }
            Current::Stored(at) => {
                let d = &mut dpb[*at];
                d.set_marking(Some(structure.parity()), marking);
                if let Some(idx) = long_term_frame_idx {
                    d.picture_mut().long_term_frame_idx = idx;
                }
            }
        }
    }
}

/// Adaptive memory control (8.2.5.4) of the stored pictures `dpb` and the current picture.
/// Returns true when mmco 5 was executed.
pub(crate) fn apply_mmcos(
    dpb: &mut [Entry<'_, FrameStore>],
    cur: &mut Current<'_>,
    nums: &PicNums,
    operations: &[Mmco],
    max_lt_idx: &mut Option<u32>,
) -> bool {
    let mut mmco5 = false;
    for &m in operations {
        match m {
            Mmco::ShortTermUnused { difference_minus1 } => {
                if let Some((i, par)) = short_term_picture(dpb, cur, nums, difference_minus1) {
                    dpb[i].set_marking(par.is_field().then(|| par.parity()), Marking::Unused);
                }
            }
            Mmco::LongTermUnused { long_term_pic_num } => {
                remove_long_term_picture(dpb, cur, nums, long_term_pic_num);
            }
            Mmco::ShortTermToLongTerm {
                difference_minus1,
                long_term_frame_idx,
            } => {
                if let Some((i, par)) = short_term_picture(dpb, cur, nums, difference_minus1) {
                    mark_picture_long_term(dpb, cur, i, par, long_term_frame_idx);
                }
            }
            Mmco::MaxLongTermIdx { plus1 } => {
                *max_lt_idx = plus1.checked_sub(1);
                cap_long_term_pictures(dpb, cur, *max_lt_idx);
            }
            Mmco::AllUnused => {
                reset_reference_marking(dpb, cur);
                *max_lt_idx = None;
                mmco5 = true;
            }
            Mmco::CurrentToLongTerm {
                long_term_frame_idx,
            } => mark_current_long_term(dpb, cur, nums, long_term_frame_idx),
        }
    }
    mmco5
}

/// The short-term frame or field that `difference_of_pic_nums_minus1` names (8.2.5.4.1
/// and 8.2.5.4.3); of several, the last stored.
fn short_term_picture(
    dpb: &[Entry<'_, FrameStore>],
    cur: &Current<'_>,
    nums: &PicNums,
    difference_minus1: u32,
) -> Option<(usize, Structure)> {
    let pn = nums
        .curr_pic_num()
        .wrapping_sub((difference_minus1 as i32).wrapping_add(1));
    nums.numbered(dpb, Marking::ShortTerm, pn, cur.stored())
        .last()
}

/// Mark the long-term picture with this LongTermPicNum unused (8.2.5.4.2).
fn remove_long_term_picture(
    dpb: &mut [Entry<'_, FrameStore>],
    cur: &Current<'_>,
    nums: &PicNums,
    long_term_pic_num: u32,
) {
    let lpn = long_term_pic_num as i32;
    loop {
        let Some((i, par)) = nums
            .numbered(dpb, Marking::LongTerm, lpn, cur.stored())
            .next()
        else {
            break;
        };
        dpb[i].set_marking(par.is_field().then(|| par.parity()), Marking::Unused);
    }
}

/// Assign LongTermFrameIdx to a short-term reference (8.2.5.4.3).
#[inline]
fn mark_picture_long_term(
    dpb: &mut [Entry<'_, FrameStore>],
    cur: &mut Current<'_>,
    i: usize,
    par: Structure,
    idx: u32,
) {
    // Free any other frame using this LongTermFrameIdx.
    for (j, d) in dpb.iter_mut().enumerate() {
        if j != i && d.has(Marking::LongTerm) && d.store().long_term_frame_idx == idx {
            unmark(d, Marking::LongTerm);
        }
    }
    if let Current::New(new) = cur
        && new.marking == Marking::LongTerm
        && new.long_term_frame_idx == Some(idx)
    {
        new.marking = Marking::Unused;
    }
    // A frame whose other field is long-term with a different index loses it.
    let d = &mut dpb[i];
    if par.is_field() {
        let other = par.opposite();
        if d.mark(other) == Marking::LongTerm && d.store().long_term_frame_idx != idx {
            d.set_marking(Some(other.parity()), Marking::Unused);
        }
        d.set_marking(Some(par.parity()), Marking::LongTerm);
    } else {
        d.set_marking(None, Marking::LongTerm);
    }
    d.picture_mut().long_term_frame_idx = idx;
}

/// Mark long-term references whose index exceeds the new maximum unused (8.2.5.4.4).
#[inline]
fn cap_long_term_pictures(
    dpb: &mut [Entry<'_, FrameStore>],
    cur: &Current<'_>,
    max_lt_idx: Option<u32>,
) {
    for (i, d) in dpb.iter_mut().enumerate() {
        if cur.is(i) {
            continue;
        }
        let over = match max_lt_idx {
            None => true,
            Some(mx) => d.store().long_term_frame_idx > mx,
        };
        if over {
            unmark(d, Marking::LongTerm);
        }
    }
}

/// Mark all references other than the current picture unused (8.2.5.4.5).
#[inline]
fn reset_reference_marking(dpb: &mut [Entry<'_, FrameStore>], cur: &Current<'_>) {
    for (i, d) in dpb.iter_mut().enumerate() {
        if !cur.is(i) {
            d.set_marking(None, Marking::Unused);
        }
    }
}

/// Make the current picture long term (8.2.5.4.6).
#[inline]
fn mark_current_long_term(
    dpb: &mut [Entry<'_, FrameStore>],
    cur: &mut Current<'_>,
    nums: &PicNums,
    idx: u32,
) {
    for (j, d) in dpb.iter_mut().enumerate() {
        if !cur.is(j) && d.has(Marking::LongTerm) && d.store().long_term_frame_idx == idx {
            unmark(d, Marking::LongTerm);
        }
    }
    match cur {
        Current::New(new) => {
            new.marking = Marking::LongTerm;
            new.long_term_frame_idx = Some(idx);
        }
        Current::Stored(at) => {
            // The second field of a frame store whose first field is stored.
            let d = &mut dpb[*at];
            let other = nums.structure.opposite();
            if d.mark(other) == Marking::LongTerm && d.store().long_term_frame_idx != idx {
                d.set_marking(Some(other.parity()), Marking::Unused);
            }
            d.set_marking(Some(nums.structure.parity()), Marking::LongTerm);
            d.picture_mut().long_term_frame_idx = idx;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::poc_msb;

    #[test]
    fn the_order_count_step_wraps_after_an_extreme_previous_count() {
        assert_eq!(poc_msb(0, 200, 10, 256), 256);
        assert_eq!(poc_msb(0, 10, 200, 256), -256);
        assert_eq!(poc_msb(0, i32::MIN, 1, 256), 0);
        assert_eq!(poc_msb(0, i32::MAX, 0, 256), 256);
    }
}
