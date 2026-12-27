//! Slice segment header (clause 7.3.6, semantics 7.4.7).

use crate::bits::BitCursor;
use crate::ps::{Active, Pps, ShortTermRps, Sps, parse_st_rps};
use crate::{DecodeError, Result};
use triergon_framing::hevc;

/// slice_type (Table 7-7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum SliceType {
    B = 0,
    P = 1,
    I = 2,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LongTermEntry {
    pub(crate) poc_lsb: u32,
    pub(crate) used_by_curr: bool,
    pub(crate) msb_present: bool,
    pub(crate) delta_poc_msb_cycle: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WeightEntry {
    pub(crate) luma_weight: i32,
    pub(crate) luma_offset: i32,
    pub(crate) chroma_weight: [i32; 2],
    pub(crate) chroma_offset: [i32; 2],
    /// luma_weight_flag || chroma_weight_flag (explicit weights differ from default).
    pub(crate) present: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PredWeightTable {
    pub(crate) luma_log2_denom: u32,
    pub(crate) chroma_log2_denom: u32,
    pub(crate) l: [[WeightEntry; 16]; 2],
}

#[derive(Clone, Debug)]
pub(crate) struct SliceHeader {
    pub(crate) nal_unit_type: u8,
    pub(crate) temporal_id: u8,
    pub(crate) first_slice_segment_in_pic: bool,
    pub(crate) no_output_of_prior_pics: bool,
    pub(crate) pps_id: u8,
    pub(crate) dependent_slice_segment: bool,
    pub(crate) segment_address: u32,
    pub(crate) slice_type: SliceType,
    pub(crate) pic_output_flag: bool,
    pub(crate) poc_lsb: u32,
    pub(crate) st_rps: ShortTermRps,
    /// The num_long_term_sps + num_long_term_pics entries (at most 32).
    pub(crate) long_term: [LongTermEntry; 32],
    pub(crate) num_long_term: usize,
    pub(crate) num_long_term_sps: u32,
    pub(crate) temporal_mvp: bool,
    pub(crate) sao_luma: bool,
    pub(crate) sao_chroma: bool,
    pub(crate) num_ref_idx: [u32; 2],
    pub(crate) list_entry: [Option<[u8; 16]>; 2],
    pub(crate) mvd_l1_zero: bool,
    pub(crate) cabac_init: bool,
    pub(crate) collocated_from_l0: bool,
    pub(crate) collocated_ref_idx: u32,
    pub(crate) pwt: Option<PredWeightTable>,
    pub(crate) max_num_merge_cand: u32,
    pub(crate) slice_qp: i32,
    pub(crate) cb_qp_offset: i32,
    pub(crate) cr_qp_offset: i32,
    pub(crate) deblocking_disabled: bool,
    pub(crate) beta_offset_div2: i32,
    pub(crate) tc_offset_div2: i32,
    pub(crate) loop_filter_across_slices: bool,
    /// Byte offset of slice_segment_data() within the RBSP (header bytes excluded).
    pub(crate) data_offset: usize,
    /// SliceAddrRs of the slice containing this segment.
    pub(crate) slice_addr_rs: u32,
}

impl SliceHeader {
    pub(crate) fn long_term(&self) -> &[LongTermEntry] {
        &self.long_term[..self.num_long_term]
    }
    pub(crate) fn num_pic_total_curr(&self) -> u32 {
        let mut n = 0;
        n += self.st_rps.used[..self.st_rps.num_delta_pocs()]
            .iter()
            .filter(|&&u| u)
            .count() as u32;
        for lt in self.long_term() {
            if lt.used_by_curr {
                n += 1;
            }
        }
        n
    }
}

fn ceil_log2(v: u32) -> u32 {
    if v <= 1 {
        0
    } else {
        32 - (v - 1).leading_zeros()
    }
}

/// Peek the PPS id and first_slice_segment_in_pic_flag without full parsing.
pub(crate) fn peek_pps_id(rbsp: &[u8], nal_unit_type: u8) -> Result<(bool, u8)> {
    let mut r = BitCursor::new(rbsp);
    let first = r.flag()?;
    if hevc::is_irap(nal_unit_type) {
        r.skip(1)?;
    }
    let id = r.ue_max(63, "slice_pic_parameter_set_id")? as u8;
    Ok((first, id))
}

fn parse_pwt(r: &mut BitCursor<'_>, sh: &SliceHeader) -> Result<PredWeightTable> {
    let luma_log2_denom = r.ue_max(7, "luma_log2_weight_denom")?;
    let chroma_log2_denom = offset_within(
        luma_log2_denom as i32,
        r.se()?,
        0..=7,
        "ChromaLog2WeightDenom",
    )? as u32;
    let mut t = PredWeightTable {
        luma_log2_denom,
        chroma_log2_denom,
        l: [[WeightEntry::default(); 16]; 2],
    };
    let lists = if sh.slice_type == SliceType::B { 2 } else { 1 };
    let half_c = 128i32; // WpOffsetHalfRangeC without high_precision_offsets
    for list in 0..lists {
        let n = sh.num_ref_idx[list] as usize;
        let mut lf = [false; 16];
        let mut cf = [false; 16];
        for f in lf.iter_mut().take(n) {
            *f = r.flag()?;
        }
        for f in cf.iter_mut().take(n) {
            *f = r.flag()?;
        }
        for i in 0..n {
            let e = &mut t.l[list][i];
            e.luma_weight = 1 << luma_log2_denom;
            e.luma_offset = 0;
            e.chroma_weight = [1 << chroma_log2_denom; 2];
            e.chroma_offset = [0; 2];
            e.present = lf[i] || cf[i];
            if lf[i] {
                let dw = r.se_range(-128, 127, "delta_luma_weight")?;
                e.luma_weight = (1 << luma_log2_denom) + dw;
                e.luma_offset = r.se_range(-128, 127, "luma_offset")?;
            }
            if cf[i] {
                for j in 0..2 {
                    let dw = r.se_range(-128, 127, "delta_chroma_weight")?;
                    let w = (1 << chroma_log2_denom) + dw;
                    let doff = r.se_range(-4 * half_c, 4 * half_c - 1, "delta_chroma_offset")?;
                    let off = (half_c + doff - ((half_c * w) >> chroma_log2_denom))
                        .clamp(-half_c, half_c - 1);
                    e.chroma_weight[j] = w;
                    e.chroma_offset[j] = off;
                }
            }
        }
    }
    Ok(t)
}

/// Parse a slice segment header with its picture's parameter sets. `prev` is the header
/// of the preceding independent slice segment of the same picture (required for
/// dependent slice segments).
pub(crate) fn parse_slice_header(
    rbsp: &[u8],
    nal_unit_type: u8,
    temporal_id: u8,
    active: &Active,
    prev: Option<&SliceHeader>,
) -> Result<SliceHeader> {
    let sps: &Sps = active.sps();
    let pps: &Pps = active.pps();
    let mut r = BitCursor::new(rbsp);
    let first_slice_segment_in_pic = r.flag()?;
    let mut no_output_of_prior_pics = false;
    if hevc::is_irap(nal_unit_type) {
        no_output_of_prior_pics = r.flag()?;
    }
    let pps_id = r.ue_max(63, "slice_pic_parameter_set_id")? as u8;
    let mut dependent = false;
    let mut segment_address = 0;
    if !first_slice_segment_in_pic {
        if pps.dependent_slice_segments_enabled {
            dependent = r.flag()?;
        }
        segment_address = r.read(ceil_log2(sps.pic_size_ctb()))?;
        if segment_address >= sps.pic_size_ctb() {
            return Err(DecodeError::Invalid("slice_segment_address"));
        }
    }
    let mut sh = if dependent {
        let p = prev.ok_or(DecodeError::Invalid(
            "dependent slice segment without independent segment",
        ))?;
        let mut s = p.clone();
        s.nal_unit_type = nal_unit_type;
        s.temporal_id = temporal_id;
        s.first_slice_segment_in_pic = false;
        s.no_output_of_prior_pics = no_output_of_prior_pics;
        s.dependent_slice_segment = true;
        s.segment_address = segment_address;
        s
    } else {
        SliceHeader {
            nal_unit_type,
            temporal_id,
            first_slice_segment_in_pic,
            no_output_of_prior_pics,
            pps_id,
            dependent_slice_segment: false,
            segment_address,
            slice_type: SliceType::I,
            pic_output_flag: true,
            poc_lsb: 0,
            st_rps: ShortTermRps::default(),
            long_term: [LongTermEntry::default(); 32],
            num_long_term: 0,
            num_long_term_sps: 0,
            temporal_mvp: false,
            sao_luma: false,
            sao_chroma: false,
            num_ref_idx: [0, 0],
            list_entry: [None; 2],
            mvd_l1_zero: false,
            cabac_init: false,
            collocated_from_l0: true,
            collocated_ref_idx: 0,
            pwt: None,
            max_num_merge_cand: 5,
            slice_qp: 26,
            cb_qp_offset: 0,
            cr_qp_offset: 0,
            deblocking_disabled: pps.deblocking_disabled,
            beta_offset_div2: pps.beta_offset_div2,
            tc_offset_div2: pps.tc_offset_div2,
            loop_filter_across_slices: pps.loop_filter_across_slices,
            data_offset: 0,
            slice_addr_rs: segment_address,
        }
    };
    sh.pps_id = pps_id;
    if !dependent {
        r.skip(pps.num_extra_slice_header_bits as usize)?;
        let st = match r.ue_max(2, "slice_type")? {
            0 => SliceType::B,
            1 => SliceType::P,
            _ => SliceType::I,
        };
        sh.slice_type = st;
        if pps.output_flag_present {
            sh.pic_output_flag = r.flag()?;
        }
        if !hevc::is_idr(nal_unit_type) {
            sh.poc_lsb = r.read(sps.log2_max_poc_lsb)?;
            let st_sps = r.flag()?;
            let num_st = sps.num_short_term_ref_pic_sets;
            if !st_sps {
                let mdpb = sps.max_dec_pic_buffering[sps.max_sub_layers_minus1 as usize] - 1;
                sh.st_rps = parse_st_rps(&mut r, num_st, num_st, &sps.st_rps[..num_st], mdpb)?;
            } else {
                if num_st == 0 {
                    return Err(DecodeError::Invalid(
                        "short_term_ref_pic_set_sps_flag without SPS sets",
                    ));
                }
                let idx = if num_st > 1 {
                    r.read(ceil_log2(num_st as u32))? as usize
                } else {
                    0
                };
                if idx >= num_st {
                    return Err(DecodeError::Invalid("short_term_ref_pic_set_idx"));
                }
                sh.st_rps = sps.st_rps[idx];
            }
            parse_long_term_refs(&mut r, sps, &mut sh)?;
            if sps.temporal_mvp {
                sh.temporal_mvp = r.flag()?;
            }
        }
        if sps.sao {
            sh.sao_luma = r.flag()?;
            sh.sao_chroma = r.flag()?;
        }
        if sh.slice_type != SliceType::I {
            parse_inter_slice(&mut r, pps, &mut sh)?;
        }
        let bd_off = 6 * (sps.bit_depth_luma as i32 - 8);
        sh.slice_qp = offset_within(pps.init_qp, r.se()?, -bd_off..=51, "SliceQpY")?;
        if pps.slice_chroma_qp_offsets_present {
            sh.cb_qp_offset = r.se_range(-12, 12, "slice_cb_qp_offset")?;
            sh.cr_qp_offset = r.se_range(-12, 12, "slice_cr_qp_offset")?;
        }
        let mut override_flag = false;
        if pps.deblocking_override_enabled {
            override_flag = r.flag()?;
        }
        if override_flag {
            sh.deblocking_disabled = r.flag()?;
            if !sh.deblocking_disabled {
                sh.beta_offset_div2 = r.se_range(-6, 6, "slice_beta_offset_div2")?;
                sh.tc_offset_div2 = r.se_range(-6, 6, "slice_tc_offset_div2")?;
            }
        }
        if pps.loop_filter_across_slices
            && (sh.sao_luma || sh.sao_chroma || !sh.deblocking_disabled)
        {
            sh.loop_filter_across_slices = r.flag()?;
        }
        sh.slice_addr_rs = segment_address;
    }
    if pps.tiles_enabled || pps.entropy_coding_sync {
        let n = r.ue_max(sps.pic_size_ctb(), "num_entry_point_offsets")?;
        if n > 0 {
            let len = r.ue_max(31, "offset_len_minus1")? + 1;
            // Substreams are decoded serially, so the offsets are read but not kept.
            for _ in 0..n {
                r.read(len)?;
            }
        }
    }
    if pps.slice_header_extension_present {
        let len = r.ue_max(256, "slice_segment_header_extension_length")?;
        r.skip(len as usize * 8)?;
    }
    // byte_alignment(): alignment_bit_equal_to_one then zeros.
    let one = r.flag()?;
    if !one {
        return Err(DecodeError::Invalid("slice header byte_alignment"));
    }
    r.align();
    sh.data_offset = r.position() >> 3;
    Ok(sh)
}

/// Long-term reference pictures and their accumulated POC MSB cycles (7-52).
fn parse_long_term_refs(r: &mut BitCursor<'_>, sps: &Sps, sh: &mut SliceHeader) -> Result<()> {
    if sps.long_term_refs_present {
        let nsps = sps.num_long_term_ref_pics_sps;
        let num_lt_sps = if nsps > 0 {
            r.ue_max(nsps, "num_long_term_sps")?
        } else {
            0
        };
        let num_lt_pics = r.ue_max(32, "num_long_term_pics")?;
        if num_lt_sps + num_lt_pics > 32 {
            return Err(DecodeError::Invalid("too many long-term pictures"));
        }
        sh.num_long_term_sps = num_lt_sps;
        for i in 0..num_lt_sps + num_lt_pics {
            let mut e = LongTermEntry::default();
            if i < num_lt_sps {
                let idx = if nsps > 1 {
                    r.read(ceil_log2(nsps))?
                } else {
                    0
                };
                if idx >= nsps {
                    return Err(DecodeError::Invalid("lt_idx_sps"));
                }
                e.poc_lsb = sps.lt_ref_pic_poc_lsb[idx as usize];
                e.used_by_curr = sps.lt_used_by_curr[idx as usize];
            } else {
                e.poc_lsb = r.read(sps.log2_max_poc_lsb)?;
                e.used_by_curr = r.flag()?;
            }
            e.msb_present = r.flag()?;
            if e.msb_present {
                let max = 1 << (32 - sps.log2_max_poc_lsb);
                e.delta_poc_msb_cycle = r.ue_max(max, "delta_poc_msb_cycle_lt")?;
            }
            sh.long_term[sh.num_long_term] = e;
            sh.num_long_term += 1;
        }
        // DeltaPocMsbCycleLt accumulation (7-52).
        for i in 0..sh.num_long_term {
            if i != 0 && i as u32 != num_lt_sps {
                let p = sh.long_term[i - 1].delta_poc_msb_cycle;
                let cycle = &mut sh.long_term[i].delta_poc_msb_cycle;
                *cycle = cycle
                    .checked_add(p)
                    .ok_or(DecodeError::Invalid("DeltaPocMsbCycleLt"))?;
            }
        }
    }
    Ok(())
}

/// Reference lists, motion prediction, and weighting of a P or B slice.
fn parse_inter_slice(r: &mut BitCursor<'_>, pps: &Pps, sh: &mut SliceHeader) -> Result<()> {
    let st = sh.slice_type;
    sh.num_ref_idx = [
        pps.num_ref_idx_l0_default,
        if st == SliceType::B {
            pps.num_ref_idx_l1_default
        } else {
            0
        },
    ];
    if r.flag()? {
        sh.num_ref_idx[0] = r.ue_max(14, "num_ref_idx_l0_active_minus1")? + 1;
        if st == SliceType::B {
            sh.num_ref_idx[1] = r.ue_max(14, "num_ref_idx_l1_active_minus1")? + 1;
        }
    }
    let total = sh.num_pic_total_curr();
    if total == 0 {
        return Err(DecodeError::Invalid("P/B slice without reference pictures"));
    }
    if pps.lists_modification_present && total > 1 {
        let bits = ceil_log2(total);
        let count = if sh.slice_type == SliceType::B { 2 } else { 1 };
        for l in 0..count {
            if r.flag()? {
                let mut entries = [0; 16];
                for entry in entries.iter_mut().take(sh.num_ref_idx[l] as usize) {
                    let v = r.read(bits)?;
                    if v >= total {
                        return Err(DecodeError::Invalid(["list_entry_l0", "list_entry_l1"][l]));
                    }
                    *entry = v as u8;
                }
                sh.list_entry[l] = Some(entries);
            }
        }
    }
    if st == SliceType::B {
        sh.mvd_l1_zero = r.flag()?;
    }
    if pps.cabac_init_present {
        sh.cabac_init = r.flag()?;
    }
    if sh.temporal_mvp {
        if st == SliceType::B {
            sh.collocated_from_l0 = r.flag()?;
        }
        if (sh.collocated_from_l0 && sh.num_ref_idx[0] > 1)
            || (!sh.collocated_from_l0 && sh.num_ref_idx[1] > 1)
        {
            let lim = if sh.collocated_from_l0 {
                sh.num_ref_idx[0]
            } else {
                sh.num_ref_idx[1]
            } - 1;
            sh.collocated_ref_idx = r.ue_max(lim, "collocated_ref_idx")?;
        }
    }
    if (pps.weighted_pred && st == SliceType::P) || (pps.weighted_bipred && st == SliceType::B) {
        sh.pwt = Some(parse_pwt(r, sh)?);
    }
    let five_minus = r.ue_max(4, "five_minus_max_num_merge_cand")?;
    sh.max_num_merge_cand = 5 - five_minus;
    Ok(())
}

/// `base + delta` when it lies in `range`. The delta is any se(v) value, so the sum is
/// checked before it is formed.
fn offset_within(
    base: i32,
    delta: i32,
    range: core::ops::RangeInclusive<i32>,
    what: &'static str,
) -> Result<i32> {
    base.checked_add(delta)
        .filter(|value| range.contains(value))
        .ok_or(DecodeError::Invalid(what))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_deltas_must_fit_before_they_are_added() {
        assert_eq!(offset_within(7, -7, 0..=7, "d"), Ok(0));
        assert_eq!(offset_within(26, 25, -12..=51, "q"), Ok(51));
        for delta in [i32::MAX, i32::MIN] {
            assert_eq!(
                offset_within(7, delta, 0..=7, "ChromaLog2WeightDenom"),
                Err(DecodeError::Invalid("ChromaLog2WeightDenom"))
            );
            assert_eq!(
                offset_within(-12, delta, -12..=51, "SliceQpY"),
                Err(DecodeError::Invalid("SliceQpY"))
            );
        }
    }
}
