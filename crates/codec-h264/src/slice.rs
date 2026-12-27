//! Slice header (clause 7.3.3 / 7.4.3), reference list modification (7.3.3.1), prediction
//! weight table (7.3.3.2) and decoded reference picture marking (7.3.3.3).

use crate::DecodeError;
use crate::nal::NalHeader;
use crate::picture::Structure;
use crate::ps::{PocType, Pps, R, Sps};
use crate::slicedec::WeightTable;
use triergon_bitstream::BitReader;
use triergon_framing::avc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SliceType {
    P,
    B,
    I,
    SP,
    SI,
}

impl SliceType {
    pub(crate) fn is_intra(self) -> bool {
        matches!(self, SliceType::I | SliceType::SI)
    }
}

/// One memory_management_control_operation with its operands (7.3.3.3, Table 7-9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mmco {
    /// 1: the short-term picture `difference_of_pic_nums_minus1 + 1` below the current
    /// picture number becomes unused.
    ShortTermUnused { difference_minus1: u32 },
    /// 2: the long-term picture `long_term_pic_num` becomes unused.
    LongTermUnused { long_term_pic_num: u32 },
    /// 3: that short-term picture becomes long-term with `long_term_frame_idx`.
    ShortTermToLongTerm {
        difference_minus1: u32,
        long_term_frame_idx: u32,
    },
    /// 4: long-term indices from `max_long_term_frame_idx_plus1` on become unused.
    MaxLongTermIdx { plus1: u32 },
    /// 5: every reference becomes unused.
    AllUnused,
    /// 6: the current picture becomes long-term with `long_term_frame_idx`.
    CurrentToLongTerm { long_term_frame_idx: u32 },
}

impl Mmco {
    /// memory_management_control_operation.
    #[cfg(feature = "inspect")]
    pub(crate) fn op(self) -> u32 {
        match self {
            Mmco::ShortTermUnused { .. } => 1,
            Mmco::LongTermUnused { .. } => 2,
            Mmco::ShortTermToLongTerm { .. } => 3,
            Mmco::MaxLongTermIdx { .. } => 4,
            Mmco::AllUnused => 5,
            Mmco::CurrentToLongTerm { .. } => 6,
        }
    }
}

/// One reordering command of ref_pic_list_modification(), by its
/// modification_of_pic_nums_idc (7.3.3.1, Table 7-7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListModification {
    /// 0: the picture number prediction minus `abs_diff_pic_num_minus1 + 1`.
    Subtract(u32),
    /// 1: the picture number prediction plus `abs_diff_pic_num_minus1 + 1`.
    Add(u32),
    /// 2: the long-term picture `long_term_pic_num`.
    LongTerm(u32),
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WeightEntry {
    pub(crate) luma: Option<(i32, i32)>,
    pub(crate) chroma: [Option<(i32, i32)>; 2],
}

#[derive(Clone, Debug)]
pub(crate) struct PredictionWeights {
    pub(crate) entries: Box<[[WeightEntry; 32]; 2]>,
    pub(crate) log2_denom: [u32; 2],
}

/// The explicit weights of a slice with the unit weight for each entry it leaves out, and
/// the logarithms of the luma and chroma denominators.
pub(crate) fn expand_weights(table: Option<&PredictionWeights>) -> (Box<WeightTable>, [u32; 2]) {
    let mut weights: Box<WeightTable> = Box::new([[[(0, 0); 3]; 32]; 2]);
    let Some(table) = table else {
        return (weights, [0; 2]);
    };
    let log_wd = table.log2_denom;
    for (expanded, entries) in weights.iter_mut().zip(table.entries.iter()) {
        for (out, entry) in expanded.iter_mut().zip(entries) {
            out[0] = entry.luma.unwrap_or((1 << log_wd[0], 0));
            out[1] = entry.chroma[0].unwrap_or((1 << log_wd[1], 0));
            out[2] = entry.chroma[1].unwrap_or((1 << log_wd[1], 0));
        }
    }
    (weights, log_wd)
}

/// Reference picture marking syntax (7.3.3.3).
#[derive(Clone, Debug)]
pub(crate) enum RefPicMarking {
    NonReference,
    Idr {
        no_output_of_prior_pics: bool,
        long_term: bool,
    },
    SlidingWindow,
    Adaptive(Vec<Mmco>),
}

#[derive(Clone, Debug)]
// Preserve the measured 168-byte slice header and field order on 64-bit targets.
#[cfg_attr(target_pointer_width = "64", repr(C))]
pub(crate) struct SliceHeader {
    pub(crate) ref_mods: [Vec<ListModification>; 2],
    pub(crate) ref_marking: RefPicMarking,
    pub(crate) delta_poc: [i32; 2],
    pub(crate) num_ref_idx_active: [u32; 2],
    pub(crate) weights: Option<PredictionWeights>,
    /// Bit position of slice_data() in the RBSP.
    pub(crate) data_bit_pos: usize,
    pub(crate) first_mb: u32,
    pub(crate) frame_num: u32,
    pub(crate) idr_pic_id: Option<u32>,
    pub(crate) poc_lsb: u32,
    pub(crate) delta_poc_bottom: i32,
    pub(crate) redundant_pic_cnt: u32,
    pub(crate) slice_qp: i32,
    pub(crate) slice_alpha_c0_offset: i32,
    pub(crate) slice_beta_offset: i32,
    pub(crate) nal: NalHeader,
    pub(crate) structure: Structure,
    pub(crate) direct_spatial_mv_pred: bool,
    pub(crate) mbaff: bool,
    pub(crate) slice_type: SliceType,
    pub(crate) cabac_init_idc: u8,
    pub(crate) disable_deblocking_filter_idc: u8,
}

impl SliceHeader {
    pub(crate) fn is_idr(&self) -> bool {
        self.idr_pic_id.is_some()
    }
}

fn inval(what: &'static str) -> DecodeError {
    DecodeError::Invalid(what)
}

/// The slice header fields before the parameter sets are known.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Prefix {
    pub(crate) first_mb: u32,
    pub(crate) slice_type: SliceType,
    pub(crate) pps_id: u32,
}

impl Prefix {
    /// first_mb_in_slice, slice_type and pic_parameter_set_id.
    pub(crate) fn read(r: &mut BitReader<'_>) -> R<Prefix> {
        let first_mb = r.ue();
        let st = r.ue();
        let pps_id = r.ue();
        if st > 9 {
            return Err(inval("slice_type"));
        }
        if pps_id > 255 {
            return Err(inval("pic_parameter_set_id"));
        }
        let slice_type = match st % 5 {
            0 => SliceType::P,
            1 => SliceType::B,
            2 => SliceType::I,
            3 => SliceType::SP,
            _ => SliceType::SI,
        };
        Ok(Prefix {
            first_mb,
            slice_type,
            pps_id,
        })
    }
}

/// The rest of the slice header after `prefix`, which named `pps` (and through it `sps`).
pub(crate) fn parse_slice_header(
    r: &mut BitReader<'_>,
    prefix: Prefix,
    nal: NalHeader,
    sps: &Sps,
    pps: &Pps,
) -> R<SliceHeader> {
    let Prefix {
        first_mb,
        slice_type,
        ..
    } = prefix;
    let idr = nal.nal_unit_type == avc::IDR;
    if sps.separate_colour_plane {
        r.read(2);
    }
    let frame_num = r.read(sps.log2_max_frame_num);
    let structure = if !sps.frame_mbs_only && r.bit() {
        if r.bit() {
            Structure::Bottom
        } else {
            Structure::Top
        }
    } else {
        Structure::Frame
    };
    let field_pic = structure.is_field();
    let mbaff = sps.mb_adaptive_frame_field && !field_pic;
    let pic_size_in_mbs = sps.pic_width_in_mbs * sps.frame_height_in_mbs() / (1 + field_pic as u32);
    if first_mb
        .checked_mul(1 + mbaff as u32)
        .is_none_or(|first| first >= pic_size_in_mbs)
    {
        return Err(inval("first_mb_in_slice"));
    }
    let idr_pic_id = idr.then(|| r.ue());
    let mut poc_lsb = 0;
    let mut delta_poc_bottom = 0;
    let mut delta_poc = [0; 2];
    match sps.poc {
        PocType::Lsb { log2_max_lsb } => {
            poc_lsb = r.read(log2_max_lsb);
            if pps.bottom_field_pic_order_in_frame_present && !field_pic {
                delta_poc_bottom = r.se();
            }
        }
        PocType::Cycle {
            delta_always_zero: false,
            ..
        } => {
            delta_poc[0] = r.se();
            if pps.bottom_field_pic_order_in_frame_present && !field_pic {
                delta_poc[1] = r.se();
            }
        }
        PocType::Cycle { .. } | PocType::FrameNum => {}
    }
    let mut redundant_pic_cnt = 0;
    if pps.redundant_pic_cnt_present {
        redundant_pic_cnt = r.ue();
    }
    let mut direct_spatial_mv_pred = false;
    if slice_type == SliceType::B {
        direct_spatial_mv_pred = r.bit();
    }
    let mut num_ref_idx_active = pps.num_ref_idx_default;
    if matches!(slice_type, SliceType::P | SliceType::SP | SliceType::B) {
        if r.bit() {
            num_ref_idx_active[0] = r.ue().saturating_add(1);
            if slice_type == SliceType::B {
                num_ref_idx_active[1] = r.ue().saturating_add(1);
            }
        }
        // A P slice has no second list, whatever default the picture parameter set gives it.
        if slice_type != SliceType::B {
            num_ref_idx_active[1] = 0;
        }
        let max = if field_pic { 32 } else { 16 };
        if num_ref_idx_active[0] > max || num_ref_idx_active[1] > max {
            return Err(inval("num_ref_idx_active_minus1"));
        }
    } else {
        num_ref_idx_active = [0; 2];
    }
    let ref_mods = read_ref_list_modifications(r, slice_type)?;
    let weights = if (pps.weighted_pred && matches!(slice_type, SliceType::P | SliceType::SP))
        || (pps.weighted_bipred_idc == 1 && slice_type == SliceType::B)
    {
        Some(read_prediction_weights(
            r,
            sps,
            slice_type,
            num_ref_idx_active,
        )?)
    } else {
        None
    };
    let ref_marking = read_ref_pic_marking(r, nal.nal_ref_idc != 0, idr)?;
    let mut cabac_init_idc = 0;
    if pps.entropy_coding_mode && !slice_type.is_intra() {
        cabac_init_idc = r.ue();
        if cabac_init_idc > 2 {
            return Err(inval("cabac_init_idc"));
        }
    }
    let slice_qp = pps
        .pic_init_qp
        .checked_add(r.se())
        .filter(|qp| (0..=51).contains(qp))
        .ok_or(inval("slice_qp_delta"))?;
    if matches!(slice_type, SliceType::SP | SliceType::SI) {
        if slice_type == SliceType::SP {
            r.bit();
        }
        r.se();
    }
    let mut disable_deblocking_filter_idc = 0;
    let mut slice_alpha_c0_offset = 0;
    let mut slice_beta_offset = 0;
    if pps.deblocking_filter_control_present {
        disable_deblocking_filter_idc = r.ue();
        if disable_deblocking_filter_idc > 2 {
            return Err(inval("disable_deblocking_filter_idc"));
        }
        if disable_deblocking_filter_idc != 1 {
            let alpha_div2 = r.se();
            let beta_div2 = r.se();
            if !(-6..=6).contains(&alpha_div2) || !(-6..=6).contains(&beta_div2) {
                return Err(inval("slice_alpha/beta_offset_div2"));
            }
            slice_alpha_c0_offset = alpha_div2 * 2;
            slice_beta_offset = beta_div2 * 2;
        }
    }
    if r.overrun() {
        return Err(inval("slice header truncated"));
    }
    Ok(SliceHeader {
        nal,
        first_mb,
        slice_type,
        frame_num,
        structure,
        idr_pic_id,
        poc_lsb,
        delta_poc_bottom,
        delta_poc,
        redundant_pic_cnt,
        direct_spatial_mv_pred,
        num_ref_idx_active,
        ref_mods,
        weights,
        ref_marking,
        cabac_init_idc: cabac_init_idc as u8,
        slice_qp,
        disable_deblocking_filter_idc: disable_deblocking_filter_idc as u8,
        slice_alpha_c0_offset,
        slice_beta_offset,
        mbaff,
        data_bit_pos: r.position(),
    })
}

/// dec_ref_pic_marking() (7.3.3.3).
fn read_ref_pic_marking(r: &mut BitReader<'_>, reference: bool, idr: bool) -> R<RefPicMarking> {
    if !reference {
        return Ok(RefPicMarking::NonReference);
    }
    if idr {
        return Ok(RefPicMarking::Idr {
            no_output_of_prior_pics: r.bit(),
            long_term: r.bit(),
        });
    }
    if !r.bit() {
        return Ok(RefPicMarking::SlidingWindow);
    }
    let mut operations = Vec::new();
    loop {
        let op = r.ue();
        if op == 0 {
            return Ok(RefPicMarking::Adaptive(operations));
        }
        if operations.len() > 66 || r.overrun() {
            return Err(inval("memory_management_control_operation"));
        }
        operations.push(match op {
            1 => Mmco::ShortTermUnused {
                difference_minus1: r.ue(),
            },
            2 => Mmco::LongTermUnused {
                long_term_pic_num: r.ue(),
            },
            3 => Mmco::ShortTermToLongTerm {
                difference_minus1: r.ue(),
                long_term_frame_idx: r.ue(),
            },
            4 => Mmco::MaxLongTermIdx { plus1: r.ue() },
            5 => Mmco::AllUnused,
            6 => Mmco::CurrentToLongTerm {
                long_term_frame_idx: r.ue(),
            },
            _ => return Err(inval("memory_management_control_operation")),
        });
    }
}

/// Reference list modification (7.3.3.1).
fn read_ref_list_modifications(
    r: &mut BitReader<'_>,
    slice_type: SliceType,
) -> R<[Vec<ListModification>; 2]> {
    let mut ref_mods: [Vec<ListModification>; 2] = [Vec::new(), Vec::new()];
    for list in 0..2 {
        let present = if list == 0 {
            !slice_type.is_intra()
        } else {
            slice_type == SliceType::B
        };
        if present && r.bit() {
            loop {
                let idc = r.ue();
                if idc == 3 {
                    break;
                }
                if ref_mods[list].len() > 64 || r.overrun() {
                    return Err(inval("modification_of_pic_nums_idc"));
                }
                ref_mods[list].push(match idc {
                    0 => ListModification::Subtract(r.ue()),
                    1 => ListModification::Add(r.ue()),
                    2 => ListModification::LongTerm(r.ue()),
                    _ => return Err(inval("modification_of_pic_nums_idc")),
                });
            }
        }
    }
    Ok(ref_mods)
}

/// Prediction weight table (7.3.3.2).
fn read_prediction_weights(
    r: &mut BitReader<'_>,
    sps: &Sps,
    slice_type: SliceType,
    num_ref_idx_active: [u32; 2],
) -> R<PredictionWeights> {
    let denominator =
        |r: &mut BitReader<'_>, what| Some(r.ue()).filter(|&d| d <= 7).ok_or(inval(what));
    // A weight and its offset, each in -128..=127.
    let weight = |r: &mut BitReader<'_>, what| {
        let pair = (r.se(), r.se());
        let range = -128..=127;
        (range.contains(&pair.0) && range.contains(&pair.1))
            .then_some(pair)
            .ok_or(inval(what))
    };
    let luma_log2_wd = denominator(r, "luma_log2_weight_denom")?;
    let chroma = sps.chroma_array_type() != 0;
    let chroma_log2_wd = if chroma {
        denominator(r, "chroma_log2_weight_denom")?
    } else {
        0
    };
    let mut w = Box::new([[WeightEntry::default(); 32]; 2]);
    let nlists = if slice_type == SliceType::B { 2 } else { 1 };
    for list in 0..nlists {
        for entry in w[list].iter_mut().take(num_ref_idx_active[list] as usize) {
            if r.bit() {
                entry.luma = Some(weight(r, "luma weight")?);
            }
            if chroma && r.bit() {
                for c in &mut entry.chroma {
                    *c = Some(weight(r, "chroma weight")?);
                }
            }
        }
    }
    Ok(PredictionWeights {
        entries: w,
        log2_denom: [luma_log2_wd, chroma_log2_wd],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ps::{parse_pps, parse_sps};

    #[test]
    fn a_p_slice_ignores_the_default_size_of_the_second_list() {
        let sps = [66, 0, 30, 0xda, 0x79, 0, 0, 0, 0, 0, 0, 0, 0];
        let sps = parse_sps(&mut BitReader::with_end(&sps, 40)).unwrap();
        // num_ref_idx_l1_default_active_minus1 = 16: legal, and above what a frame slice may use.
        let pps = [
            0b1100_1100,
            0b0010_0010,
            0b0011_1000,
            0x80,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        let pps = parse_pps(&mut BitReader::with_end(&pps, 32), &[]).unwrap();
        assert_eq!(pps.num_ref_idx_default, [1, 17]);
        let prefix = Prefix {
            first_mb: 0,
            slice_type: SliceType::P,
            pps_id: 0,
        };
        let nal = NalHeader {
            nal_ref_idc: 0,
            nal_unit_type: 1,
        };
        // frame_num, no override, no list modification, slice_qp_delta.
        let data = [0b0000_0010, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let header =
            parse_slice_header(&mut BitReader::with_end(&data, 8), prefix, nal, &sps, &pps);
        assert_eq!(header.map(|h| h.num_ref_idx_active), Ok([1, 0]));
    }

    #[test]
    fn deblocking_offsets_must_fit_before_scaling() {
        // Each buffer carries the eight bytes of padding the reader's window loads.
        let sps = [66, 0, 30, 0xda, 0x79, 0, 0, 0, 0, 0, 0, 0, 0];
        let sps = parse_sps(&mut BitReader::with_end(&sps, 40)).unwrap();
        // CAVLC, with deblocking_filter_control_present_flag set.
        let pps = [0xce, 0x3c, 0x80, 0, 0, 0, 0, 0, 0, 0, 0];
        let pps = parse_pps(&mut BitReader::with_end(&pps, 24), &[]).unwrap();
        assert!(pps.deblocking_filter_control_present);
        let prefix = Prefix {
            first_mb: 0,
            slice_type: SliceType::I,
            pps_id: 0,
        };
        let nal = NalHeader {
            nal_ref_idc: 0,
            nal_unit_type: 1,
        };

        let parse = |alpha: i32, beta: i32| {
            let mut bits = String::from("000011"); // frame_num, slice_qp_delta, filter idc
            for value in [alpha, beta] {
                let code = 2 * u64::from(value.unsigned_abs()) + u64::from(value <= 0);
                bits.push_str(&"0".repeat(code.ilog2() as usize));
                bits.push_str(&format!("{code:b}"));
            }
            let mut data = [0; 18];
            for (i, bit) in bits.bytes().enumerate() {
                data[i / 8] |= (bit - b'0') << (7 - i % 8);
            }
            parse_slice_header(
                &mut BitReader::with_end(&data, bits.len()),
                prefix,
                nal,
                &sps,
                &pps,
            )
            .map(|h| (h.slice_alpha_c0_offset, h.slice_beta_offset))
        };

        assert_eq!(parse(-6, 6), Ok((-12, 12)));
        for (alpha, beta) in [(i32::MAX, 0), (0, i32::MAX)] {
            assert_eq!(
                parse(alpha, beta),
                Err(DecodeError::Invalid("slice_alpha/beta_offset_div2"))
            );
        }
    }
}
