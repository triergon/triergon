//! Sequence and picture parameter sets (clauses 7.3.2.1, 7.3.2.2, 7.4.2.1, 7.4.2.2, Annex E VUI).

use crate::DecodeError;
use crate::tables::{DEFAULT_4X4_INTER, DEFAULT_4X4_INTRA, DEFAULT_8X8_INTER, DEFAULT_8X8_INTRA};
use std::sync::Arc;
use triergon_bitstream::BitReader;
use triergon_codec::SampleAspectRatio;

pub(crate) type R<T> = Result<T, DecodeError>;

fn inval(what: &'static str) -> DecodeError {
    DecodeError::Invalid(what)
}

/// The VUI fields the decoder uses (Annex E.1.1).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Vui {
    pub(crate) sar: Option<SampleAspectRatio>,
    pub(crate) video_full_range: bool,
    pub(crate) video_signal_type_present: bool,
    pub(crate) colour_description_present: bool,
    pub(crate) colour_primaries: u8,
    pub(crate) transfer_characteristics: u8,
    pub(crate) matrix_coefficients: u8,
    /// bitstream_restriction_flag set and its fields read in full.
    pub(crate) restriction: Option<Restriction>,
}

/// The bitstream restriction fields of the VUI that bound output delay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Restriction {
    pub(crate) max_num_reorder_frames: u32,
    pub(crate) max_dec_frame_buffering: u32,
}

/// Cropped picture rectangle in luma samples (7.4.2.1.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Crop {
    pub(crate) left: u32,
    pub(crate) top: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl Vui {
    pub(crate) fn inferred() -> Self {
        Self {
            colour_primaries: 2,
            transfer_characteristics: 2,
            matrix_coefficients: 2,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Sps {
    pub(crate) profile_idc: u8,
    pub(crate) constraint_flags: u8,
    pub(crate) level_idc: u8,
    pub(crate) id: u32,
    pub(crate) chroma_format_idc: u32,
    pub(crate) separate_colour_plane: bool,
    pub(crate) bit_depth_luma: u32,
    pub(crate) bit_depth_chroma: u32,
    pub(crate) qpprime_y_zero_transform_bypass: bool,
    pub(crate) seq_scaling_matrix_present: bool,
    /// Scaling lists in zig-zag (scan) order: 6 4x4 and 6 8x8 (only 2 used for 4:2:0).
    pub(crate) scaling4: [[u8; 16]; 6],
    pub(crate) scaling8: [[u8; 64]; 6],
    pub(crate) log2_max_frame_num: u32,
    pub(crate) poc: PocType,
    pub(crate) max_num_ref_frames: u32,
    pub(crate) gaps_in_frame_num_allowed: bool,
    pub(crate) pic_width_in_mbs: u32,
    pub(crate) pic_height_in_map_units: u32,
    pub(crate) frame_mbs_only: bool,
    pub(crate) mb_adaptive_frame_field: bool,
    pub(crate) direct_8x8_inference: bool,
    pub(crate) crop: Crop,
    pub(crate) vui: Option<Vui>,
}

/// How the slices of a sequence code picture order counts: pic_order_cnt_type and the
/// fields that go with it (7.4.2.1.1, 8.2.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PocType {
    /// 0: each slice header carries pic_order_cnt_lsb of `log2_max_lsb` bits.
    Lsb { log2_max_lsb: u32 },
    /// 1: an expected count from the cycle of reference frame offsets, adjusted by the
    /// slice header's delta_pic_order_cnt unless `delta_always_zero`.
    Cycle {
        delta_always_zero: bool,
        offset_for_non_ref_pic: i32,
        offset_for_top_to_bottom_field: i32,
        offset_for_ref_frame: Vec<i32>,
    },
    /// 2: the count follows frame_num.
    FrameNum,
}

impl PocType {
    /// pic_order_cnt_type.
    #[cfg(feature = "inspect")]
    pub(crate) fn code(&self) -> u32 {
        match self {
            PocType::Lsb { .. } => 0,
            PocType::Cycle { .. } => 1,
            PocType::FrameNum => 2,
        }
    }
}

impl Sps {
    pub(crate) fn frame_height_in_mbs(&self) -> u32 {
        (2 - self.frame_mbs_only as u32).wrapping_mul(self.pic_height_in_map_units)
    }
    pub(crate) fn chroma_array_type(&self) -> u32 {
        if self.separate_colour_plane {
            0
        } else {
            self.chroma_format_idc
        }
    }
    fn read_crop(&self, r: &mut BitReader<'_>) -> R<Crop> {
        let width = self.pic_width_in_mbs * 16;
        let height = self.frame_height_in_mbs() * 16;
        if !r.bit() {
            return Ok(Crop {
                width,
                height,
                ..Crop::default()
            });
        }
        // CropUnitX and CropUnitY (7-19 to 7-22).
        let (sub_w, sub_h) = match self.chroma_array_type() {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        let unit_y = sub_h * (2 - self.frame_mbs_only as u32);
        let [left, right, top, bottom] = std::array::from_fn(|_| r.ue());
        let horizontal = left.saturating_add(right);
        let vertical = top.saturating_add(bottom);
        if horizontal >= width / sub_w || vertical >= height / unit_y {
            return Err(inval("frame cropping offsets"));
        }
        Ok(Crop {
            left: left * sub_w,
            top: top * unit_y,
            width: width - horizontal * sub_w,
            height: height - vertical * unit_y,
        })
    }
    pub(crate) fn max_frame_num(&self) -> u32 {
        1 << self.log2_max_frame_num
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Pps {
    pub(crate) id: u32,
    pub(crate) sps_id: u32,
    pub(crate) entropy_coding_mode: bool,
    pub(crate) bottom_field_pic_order_in_frame_present: bool,
    pub(crate) num_slice_groups: u32,
    pub(crate) num_ref_idx_default: [u32; 2],
    pub(crate) weighted_pred: bool,
    pub(crate) weighted_bipred_idc: u32,
    pub(crate) pic_init_qp: i32,
    pub(crate) chroma_qp_index_offset: i32,
    pub(crate) second_chroma_qp_index_offset: i32,
    pub(crate) deblocking_filter_control_present: bool,
    pub(crate) constrained_intra_pred: bool,
    pub(crate) redundant_pic_cnt_present: bool,
    pub(crate) transform_8x8_mode: bool,
    /// The picture's scaling matrix, when it codes one.
    pub(crate) scaling: Option<CodedScaling>,
}

impl Pps {
    /// The scaling lists in force while `sps` is active: the sequence's, or the picture's own
    /// matrix with each list it leaves out taken from the sequence (fall-back rule B).
    pub(crate) fn scaling_lists(&self, sps: &Sps) -> ([[u8; 16]; 6], [[u8; 64]; 6]) {
        match &self.scaling {
            Some(coded) => coded.resolve(&sps.scaling4, &sps.scaling8),
            None => (sps.scaling4, sps.scaling8),
        }
    }
}

/// scaling_list() syntax, clause 7.3.2.1.1.1. Returns true when useDefaultScalingMatrixFlag.
fn scaling_list(r: &mut BitReader<'_>, list: &mut [u8]) -> R<bool> {
    let mut last = 8i32;
    let mut next = 8i32;
    for j in 0..list.len() {
        if next != 0 {
            let delta = r.se();
            if !(-128..=127).contains(&delta) {
                return Err(inval("delta_scale out of range"));
            }
            next = (last + delta + 256) % 256;
            if j == 0 && next == 0 {
                return Ok(true);
            }
        }
        list[j] = if next == 0 { last as u8 } else { next as u8 };
        last = list[j] as i32;
    }
    Ok(false)
}

/// The lists of one scaling matrix as coded. `None` is a list that falls back outside the
/// matrix (Table 7-2): to the default lists in a sequence parameter set (rule A), and to the
/// lists of the active sequence in a picture parameter set (rule B).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CodedScaling {
    lists4: [Option<[u8; 16]>; 6],
    lists8: [Option<[u8; 64]>; 6],
}

impl CodedScaling {
    /// The first `count` lists of a scaling matrix (7.3.2.1.1, 7.3.2.2).
    fn parse(r: &mut BitReader<'_>, count: usize) -> R<Self> {
        let mut coded = Self::default();
        for i in 0..count {
            let present = r.bit();
            if let Some(k) = i.checked_sub(6) {
                coded.lists8[k] = if present {
                    let mut list = [0; 64];
                    let default = [DEFAULT_8X8_INTRA, DEFAULT_8X8_INTER][k % 2];
                    Some(if scaling_list(r, &mut list)? {
                        default
                    } else {
                        list
                    })
                } else if k < 2 {
                    None
                } else {
                    coded.lists8[k - 2]
                };
            } else {
                coded.lists4[i] = if present {
                    let mut list = [0; 16];
                    let default = [DEFAULT_4X4_INTRA, DEFAULT_4X4_INTER][i / 3];
                    Some(if scaling_list(r, &mut list)? {
                        default
                    } else {
                        list
                    })
                } else if i % 3 == 0 {
                    None
                } else {
                    coded.lists4[i - 1]
                };
            }
        }
        Ok(coded)
    }

    /// The matrix with each list that falls back taken from the list of `fallback4` or
    /// `fallback8` that heads its chain.
    fn resolve(
        &self,
        fallback4: &[[u8; 16]; 6],
        fallback8: &[[u8; 64]; 6],
    ) -> ([[u8; 16]; 6], [[u8; 64]; 6]) {
        (
            std::array::from_fn(|i| self.lists4[i].unwrap_or(fallback4[i - i % 3])),
            std::array::from_fn(|k| self.lists8[k].unwrap_or(fallback8[k % 2])),
        )
    }
}

/// hrd_parameters() (E.1.2), which the decoder skips.
fn hrd(r: &mut BitReader<'_>) -> R<()> {
    let cpb_cnt = r.ue().saturating_add(1);
    if cpb_cnt > 32 {
        return Err(inval("cpb_cnt_minus1"));
    }
    r.read(4);
    r.read(4);
    for _ in 0..cpb_cnt {
        r.ue();
        r.ue();
        r.bit();
    }
    // initial_cpb_removal_delay_length_minus1, cpb_removal_delay_length_minus1,
    // dpb_output_delay_length_minus1 and time_offset_length, 5 bits each.
    r.skip(20);
    Ok(())
}

fn parse_vui(r: &mut BitReader<'_>) -> R<Vui> {
    let mut v = Vui::inferred();
    if r.bit() {
        let idc = r.read(8) as u8;
        v.sar = if idc == 255 {
            SampleAspectRatio::new(r.read(16), r.read(16))
        } else {
            SampleAspectRatio::from_avc_hevc_idc(idc)
        };
    }
    if r.bit() {
        r.bit(); // overscan_appropriate_flag
    }
    v.video_signal_type_present = r.bit();
    if v.video_signal_type_present {
        r.read(3); // video_format
        v.video_full_range = r.bit();
        v.colour_description_present = r.bit();
        if v.colour_description_present {
            v.colour_primaries = r.read(8) as u8;
            v.transfer_characteristics = r.read(8) as u8;
            v.matrix_coefficients = r.read(8) as u8;
        }
    }
    if r.bit() {
        r.ue();
        r.ue();
    }
    if r.bit() {
        // num_units_in_tick, time_scale and fixed_frame_rate_flag.
        r.skip(65);
    }
    let nal_hrd = r.bit();
    if nal_hrd {
        hrd(r)?;
    }
    let vcl_hrd = r.bit();
    if vcl_hrd {
        hrd(r)?;
    }
    if nal_hrd || vcl_hrd {
        r.bit(); // low_delay_hrd_flag
    }
    r.bit(); // pic_struct_present_flag
    // Truncated VUIs exist in the wild; stop before reading past the end.
    if r.left() <= 0 {
        return Ok(v);
    }
    if r.bit() {
        // motion_vectors_over_pic_boundaries_flag, max_bytes_per_pic_denom,
        // max_bits_per_mb_denom and the two log2_max_mv_length fields.
        r.bit();
        r.ue();
        r.ue();
        r.ue();
        r.ue();
        let restriction = Restriction {
            max_num_reorder_frames: r.ue(),
            max_dec_frame_buffering: r.ue(),
        };
        v.restriction = (!r.overrun()).then_some(restriction);
    }
    Ok(v)
}

pub(crate) fn parse_sps(r: &mut BitReader<'_>) -> R<Sps> {
    let profile_idc = r.read(8) as u8;
    let constraint_flags = r.read(8) as u8;
    let level_idc = r.read(8) as u8;
    let id = r.ue();
    if id > 31 {
        return Err(inval("seq_parameter_set_id"));
    }
    let mut sps = Sps {
        profile_idc,
        constraint_flags,
        level_idc,
        id,
        chroma_format_idc: 1,
        separate_colour_plane: false,
        bit_depth_luma: 8,
        bit_depth_chroma: 8,
        qpprime_y_zero_transform_bypass: false,
        seq_scaling_matrix_present: false,
        scaling4: [[16; 16]; 6],
        scaling8: [[16; 64]; 6],
        log2_max_frame_num: 4,
        poc: PocType::FrameNum,
        max_num_ref_frames: 0,
        gaps_in_frame_num_allowed: false,
        pic_width_in_mbs: 0,
        pic_height_in_map_units: 0,
        frame_mbs_only: true,
        mb_adaptive_frame_field: false,
        direct_8x8_inference: false,
        crop: Crop::default(),
        vui: None,
    };
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        sps.chroma_format_idc = r.ue();
        if sps.chroma_format_idc > 3 {
            return Err(inval("chroma_format_idc"));
        }
        if sps.chroma_format_idc == 3 {
            sps.separate_colour_plane = r.bit();
        }
        sps.bit_depth_luma = r.ue().saturating_add(8);
        sps.bit_depth_chroma = r.ue().saturating_add(8);
        if sps.bit_depth_luma > 14 || sps.bit_depth_chroma > 14 {
            return Err(inval("bit_depth"));
        }
        sps.qpprime_y_zero_transform_bypass = r.bit();
        sps.seq_scaling_matrix_present = r.bit();
        if sps.seq_scaling_matrix_present {
            let n = if sps.chroma_format_idc != 3 { 8 } else { 12 };
            let mut default4 = [DEFAULT_4X4_INTRA; 6];
            default4[3] = DEFAULT_4X4_INTER;
            let mut default8 = [DEFAULT_8X8_INTRA; 6];
            default8[1] = DEFAULT_8X8_INTER;
            (sps.scaling4, sps.scaling8) = CodedScaling::parse(r, n)?.resolve(&default4, &default8);
        }
    }
    sps.log2_max_frame_num = r.ue().saturating_add(4);
    if sps.log2_max_frame_num > 16 {
        return Err(inval("log2_max_frame_num_minus4"));
    }
    sps.poc = match r.ue() {
        0 => {
            let log2_max_lsb = r.ue().saturating_add(4);
            if log2_max_lsb > 16 {
                return Err(inval("log2_max_pic_order_cnt_lsb_minus4"));
            }
            PocType::Lsb { log2_max_lsb }
        }
        1 => {
            let delta_always_zero = r.bit();
            let offset_for_non_ref_pic = r.se();
            let offset_for_top_to_bottom_field = r.se();
            let n = r.ue();
            if n > 255 {
                return Err(inval("num_ref_frames_in_pic_order_cnt_cycle"));
            }
            PocType::Cycle {
                delta_always_zero,
                offset_for_non_ref_pic,
                offset_for_top_to_bottom_field,
                offset_for_ref_frame: (0..n).map(|_| r.se()).collect(),
            }
        }
        2 => PocType::FrameNum,
        _ => return Err(inval("pic_order_cnt_type")),
    };
    sps.max_num_ref_frames = r.ue();
    if sps.max_num_ref_frames > 16 {
        return Err(inval("max_num_ref_frames"));
    }
    sps.gaps_in_frame_num_allowed = r.bit();
    sps.pic_width_in_mbs = r.ue().saturating_add(1);
    sps.pic_height_in_map_units = r.ue().saturating_add(1);
    sps.frame_mbs_only = r.bit();
    if !sps.frame_mbs_only {
        sps.mb_adaptive_frame_field = r.bit();
    }
    sps.direct_8x8_inference = r.bit();
    let max_map_units = if sps.frame_mbs_only { 1024 } else { 512 };
    if sps.pic_width_in_mbs > 1024 || sps.pic_height_in_map_units > max_map_units {
        return Err(DecodeError::Policy("picture dimensions"));
    }
    sps.crop = sps.read_crop(r)?;
    // The fields above size every buffer; the usability information after them is optional.
    if r.overrun() {
        return Err(inval("sequence parameter set truncated"));
    }
    if r.bit() {
        sps.vui = Some(parse_vui(r)?);
    }
    Ok(sps)
}

pub(crate) fn parse_pps(r: &mut BitReader<'_>, spss: &[Option<Arc<Sps>>]) -> R<Pps> {
    let id = r.ue();
    if id > 255 {
        return Err(inval("pic_parameter_set_id"));
    }
    let sps_id = r.ue();
    if sps_id > 31 {
        return Err(inval("seq_parameter_set_id"));
    }
    let entropy_coding_mode = r.bit();
    let bottom_field_pic_order_in_frame_present = r.bit();
    let num_slice_groups = r.ue().saturating_add(1);
    if num_slice_groups > 8 {
        return Err(inval("num_slice_groups_minus1"));
    }
    if num_slice_groups > 1 {
        // Slice group map syntax (FMO). Parsed so the PPS is well-formed; decoding refuses it.
        let map_type = r.ue();
        match map_type {
            0 => {
                for _ in 0..num_slice_groups {
                    r.ue();
                }
            }
            2 => {
                for _ in 0..num_slice_groups - 1 {
                    r.ue();
                    r.ue();
                }
            }
            3..=5 => {
                r.bit();
                r.ue();
            }
            6 => {
                let n = r.ue().saturating_add(1);
                if n > 1 << 20 {
                    return Err(DecodeError::Policy("slice group map units"));
                }
                let bits = (32 - (num_slice_groups - 1).leading_zeros()) as usize;
                let ids = n as usize * bits;
                if r.left() < ids as isize {
                    return Err(inval("pic_size_in_map_units_minus1"));
                }
                r.skip(ids);
            }
            _ => {}
        }
    }
    let l0 = r.ue().saturating_add(1);
    let l1 = r.ue().saturating_add(1);
    if l0 > 32 || l1 > 32 {
        return Err(inval("num_ref_idx_default_active_minus1"));
    }
    let weighted_pred = r.bit();
    let weighted_bipred_idc = r.read(2);
    // Unchecked here: the slice header checks SliceQPY.
    let pic_init_qp = r.se().wrapping_add(26);
    r.se(); // pic_init_qs_minus26
    let chroma_qp_index_offset = r.se();
    if !(-12..=12).contains(&chroma_qp_index_offset) {
        return Err(inval("chroma_qp_index_offset"));
    }
    let deblocking_filter_control_present = r.bit();
    let constrained_intra_pred = r.bit();
    let redundant_pic_cnt_present = r.bit();
    let mut transform_8x8_mode = false;
    let mut scaling = None;
    let mut second = chroma_qp_index_offset;
    if r.more_rbsp_data() {
        transform_8x8_mode = r.bit();
        if r.bit() {
            // The number of lists is the one field read with the sequence stored now.
            let sps = spss.get(sps_id as usize).and_then(|s| s.as_deref());
            let chroma_format_idc = sps.map_or(1, |s| s.chroma_format_idc);
            let n = 6 + if chroma_format_idc != 3 { 2 } else { 6 } * transform_8x8_mode as usize;
            scaling = Some(CodedScaling::parse(r, n)?);
        }
        second = r.se();
        if !(-12..=12).contains(&second) {
            return Err(inval("second_chroma_qp_index_offset"));
        }
    }
    if r.overrun() {
        return Err(inval("picture parameter set truncated"));
    }
    Ok(Pps {
        id,
        sps_id,
        entropy_coding_mode,
        bottom_field_pic_order_in_frame_present,
        num_slice_groups,
        num_ref_idx_default: [l0, l1],
        weighted_pred,
        weighted_bipred_idc,
        pic_init_qp,
        chroma_qp_index_offset,
        second_chroma_qp_index_offset: second,
        deblocking_filter_control_present,
        constrained_intra_pred,
        redundant_pic_cnt_present,
        transform_8x8_mode,
        scaling,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes of a bit string, with the padding the reader's window loads.
    fn pack(bits: &str) -> Vec<u8> {
        let mut data = vec![0; bits.len() / 8 + 9];
        for (i, bit) in bits.bytes().enumerate() {
            data[i / 8] |= (bit - b'0') << (7 - i % 8);
        }
        data
    }

    #[test]
    fn a_parameter_set_that_ends_inside_its_fields_is_refused() {
        // Baseline, one macroblock: 40 bits with the stop bit.
        let sps = [66, 0, 30, 0xda, 0x79, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(parse_sps(&mut BitReader::with_end(&sps, 40)).is_ok());
        assert_eq!(
            parse_sps(&mut BitReader::with_end(&sps, 36)).err(),
            Some(DecodeError::Invalid("sequence parameter set truncated"))
        );
        let pps = [0xce, 0x3c, 0x80, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(parse_pps(&mut BitReader::with_end(&pps, 24), &[]).is_ok());
        assert_eq!(
            parse_pps(&mut BitReader::with_end(&pps, 10), &[]).err(),
            Some(DecodeError::Invalid("picture parameter set truncated"))
        );
    }

    #[test]
    fn a_picture_matrix_falls_back_to_the_sequence_active_with_it() {
        // Picture parameter set first: a matrix that codes none of its six lists.
        let bits = "11001110001110000100000011";
        let pps = parse_pps(&mut BitReader::with_end(&pack(bits), bits.len()), &[]).unwrap();
        // High profile, one macroblock; the first list is 9 throughout, the others absent.
        let bits = concat!(
            "011001000000000000011110", // profile 100, level 30
            "1010110",                  // id, 4:2:0, 8 bits, no bypass
            "1",                        // seq_scaling_matrix_present_flag
            "1010000010011",            // list 0: 9, then the end of the list
            "0000000",                  // lists 1 to 7
            "101101001111001",          // frame numbers to the stop bit
        );
        let sps = parse_sps(&mut BitReader::with_end(&pack(bits), bits.len())).unwrap();
        assert_eq!(sps.scaling4[2], [9; 16]);
        let (lists4, lists8) = pps.scaling_lists(&sps);
        assert_eq!(lists4, sps.scaling4);
        assert_eq!(lists8[..2], sps.scaling8[..2]);
    }

    #[test]
    fn slice_group_ids_must_be_present_before_they_are_read() {
        // Two slice groups, map type 6, 2^20 map units and then nothing.
        let bits = format!(
            "1100{}{}{}1{}",
            "010",
            "00111",
            "0".repeat(20),
            "0".repeat(20)
        );
        let data = pack(&bits);
        assert_eq!(
            parse_pps(&mut BitReader::with_end(&data, bits.len()), &[]).err(),
            Some(DecodeError::Invalid("pic_size_in_map_units_minus1"))
        );
    }
}
