//! Parameter sets: VPS (clause 7.3.2.1), SPS (7.3.2.2), PPS (7.3.2.3), profile/tier/level
//! (7.3.3), scaling lists (7.3.4 / 7.4.5), short-term RPS (7.3.7 / 7.4.8), VUI (E.2.1).

use crate::bits::BitCursor;
use crate::tables::{DEFAULT_SCALING_INTER, DEFAULT_SCALING_INTRA, DIAG_SCAN_4X4, DIAG_SCAN_8X8};
use crate::{DecodeError, Result};
use triergon_codec::{Budget, BudgetVec, SampleAspectRatio};

/// A parameter set as the decoder keeps it: charged for its size, and shared with the
/// pictures and layout that use it.
pub(crate) type Shared<T> = std::sync::Arc<triergon_codec::Charged<Box<T>>>;

pub(crate) const MAX_SPS: usize = 16;
pub(crate) const MAX_PPS: usize = 64;
/// Level 6.2 MaxLumaPs (Table A.8).
pub(crate) const MAX_LUMA_PS: u64 = 35_651_584;
pub(crate) const MAX_DIM: u32 = 16888;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ShortTermRps {
    pub(crate) num_negative: u8,
    pub(crate) num_positive: u8,
    /// DeltaPocS0 followed by DeltaPocS1.
    pub(crate) delta_poc: [i32; 32],
    pub(crate) used: [bool; 32],
}

impl ShortTermRps {
    #[inline]
    pub(crate) fn num_delta_pocs(&self) -> usize {
        self.num_negative as usize + self.num_positive as usize
    }
}

/// st_ref_pic_set( stRpsIdx ). `sets` holds candidate RPSs 0..stRpsIdx-1.
pub(crate) fn parse_st_rps(
    r: &mut BitCursor<'_>,
    st_rps_idx: usize,
    num_short_term_ref_pic_sets: usize,
    sets: &[ShortTermRps],
    max_dec_pic_buffering_minus1: u32,
) -> Result<ShortTermRps> {
    let mut out = ShortTermRps::default();
    let inter = if st_rps_idx != 0 { r.flag()? } else { false };
    if inter {
        let delta_idx_minus1 = if st_rps_idx == num_short_term_ref_pic_sets {
            r.ue_max(st_rps_idx as u32 - 1, "delta_idx_minus1")?
        } else {
            0
        };
        let ref_idx = st_rps_idx - (delta_idx_minus1 as usize + 1);
        let rf = &sets[ref_idx];
        let delta_rps_sign = r.flag()?;
        let abs_delta_rps_minus1 = r.ue_max(32767, "abs_delta_rps_minus1")? as i32;
        let delta_rps = if delta_rps_sign {
            -(abs_delta_rps_minus1 + 1)
        } else {
            abs_delta_rps_minus1 + 1
        };
        let n = rf.num_delta_pocs();
        let mut used_by_curr = [false; 33];
        let mut use_delta = [true; 33];
        for j in 0..=n {
            used_by_curr[j] = r.flag()?;
            if !used_by_curr[j] {
                use_delta[j] = r.flag()?;
            }
        }
        let nneg = rf.num_negative as usize;
        // (7-61) then (7-62): each list takes the reference set's entries, and the set
        // itself as entry n with a delta of 0, in its own order.
        let mut count = 0;
        for negative in [true, false] {
            let order = if negative {
                (nneg..n).rev().chain([n]).chain(0..nneg)
            } else {
                (0..nneg).rev().chain([n]).chain(nneg..n)
            };
            for j in order {
                let dpoc = if j == n { 0 } else { rf.delta_poc[j] } + delta_rps;
                if use_delta[j] && dpoc != 0 && (dpoc < 0) == negative {
                    out.delta_poc[count] = dpoc;
                    out.used[count] = used_by_curr[j];
                    count += 1;
                }
            }
            if negative {
                out.num_negative = count as u8;
            }
        }
        // 7.4.8 bounds the coded counts by the buffer size, not a predicted set's.
        if count > 16 {
            return Err(DecodeError::Invalid("too many RPS entries"));
        }
        out.num_positive = count as u8 - out.num_negative;
    } else {
        let nneg = r.ue_max(max_dec_pic_buffering_minus1, "num_negative_pics")?;
        let npos = r.ue_max(max_dec_pic_buffering_minus1 - nneg, "num_positive_pics")?;
        out.num_negative = nneg as u8;
        out.num_positive = npos as u8;
        let mut poc = 0i32;
        for i in 0..nneg as usize {
            let d = r.ue_max(32767, "delta_poc_s0_minus1")? as i32 + 1;
            poc -= d;
            out.delta_poc[i] = poc;
            out.used[i] = r.flag()?;
        }
        poc = 0;
        for i in 0..npos as usize {
            let d = r.ue_max(32767, "delta_poc_s1_minus1")? as i32 + 1;
            poc += d;
            out.delta_poc[nneg as usize + i] = poc;
            out.used[nneg as usize + i] = r.flag()?;
        }
    }
    Ok(out)
}

/// Scaling factors (clause 7.4.5) expanded to full block sizes, stored as [y][x] row-major.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ScalingList {
    /// sizeId 0: 6 matrices of 16.
    pub(crate) sl4: [[u8; 16]; 6],
    /// sizeId 1: 6 matrices of 64.
    pub(crate) sl8: [[u8; 64]; 6],
    /// sizeId 2: 6 matrices of 256.
    pub(crate) sl16: [[u8; 256]; 6],
    /// sizeId 3: 6 matrices of 1024 (only 0 and 3 used for 4:2:0).
    pub(crate) sl32: [[u8; 1024]; 6],
}

#[derive(Clone)]
struct ScalingListRaw {
    list: [[[u8; 64]; 6]; 4],
    dc: [[u8; 6]; 2],
}

impl ScalingListRaw {
    fn default_lists() -> Self {
        let mut list = [[[16u8; 64]; 6]; 4];
        for sl in list.iter_mut().skip(1) {
            for (m, l) in sl.iter_mut().enumerate() {
                *l = if m < 3 {
                    DEFAULT_SCALING_INTRA
                } else {
                    DEFAULT_SCALING_INTER
                };
            }
        }
        ScalingListRaw {
            list,
            dc: [[16; 6]; 2],
        }
    }

    fn parse(r: &mut BitCursor<'_>) -> Result<Self> {
        let mut s = ScalingListRaw::default_lists();
        for size_id in 0..4usize {
            let step = if size_id == 3 { 3 } else { 1 };
            let mut matrix_id = 0usize;
            while matrix_id < 6 {
                let pred_mode = r.flag()?;
                let coef_num = 64.min(1 << (4 + (size_id << 1)));
                if !pred_mode {
                    let max = if size_id == 3 {
                        matrix_id / 3
                    } else {
                        matrix_id
                    };
                    let delta = r.ue_max(max as u32, "scaling_list_pred_matrix_id_delta")? as usize;
                    if delta == 0 {
                        let d = if size_id == 0 {
                            [16u8; 64]
                        } else if matrix_id < 3 {
                            DEFAULT_SCALING_INTRA
                        } else {
                            DEFAULT_SCALING_INTER
                        };
                        s.list[size_id][matrix_id] = d;
                        if size_id > 1 {
                            s.dc[size_id - 2][matrix_id] = 16;
                        }
                    } else {
                        let ref_id = matrix_id - delta * step;
                        s.list[size_id][matrix_id] = s.list[size_id][ref_id];
                        if size_id > 1 {
                            s.dc[size_id - 2][matrix_id] = s.dc[size_id - 2][ref_id];
                        }
                    }
                } else {
                    let mut next = 8i32;
                    if size_id > 1 {
                        let dc = r.se_range(-7, 247, "scaling_list_dc_coef_minus8")?;
                        next = dc + 8;
                        s.dc[size_id - 2][matrix_id] = next as u8;
                    }
                    for e in s.list[size_id][matrix_id].iter_mut().take(coef_num) {
                        let delta = r.se_range(-128, 127, "scaling_list_delta_coef")?;
                        next = (next + delta + 256) % 256;
                        if next == 0 {
                            return Err(DecodeError::Invalid("scaling list entry zero"));
                        }
                        *e = next as u8;
                    }
                }
                matrix_id += step;
            }
        }
        // 32x32 chroma matrices (only used for ChromaArrayType 3) derive from 16x16 (7-50).
        for m in [1usize, 2, 4, 5] {
            s.list[3][m] = s.list[2][m];
            s.dc[1][m] = s.dc[0][m];
        }
        Ok(s)
    }

    fn expand(&self) -> ScalingList {
        let mut out = ScalingList {
            sl4: [[16; 16]; 6],
            sl8: [[16; 64]; 6],
            sl16: [[16; 256]; 6],
            sl32: [[16; 1024]; 6],
        };
        for m in 0..6 {
            for i in 0..16 {
                let (x, y) = DIAG_SCAN_4X4[i];
                out.sl4[m][y as usize * 4 + x as usize] = self.list[0][m][i];
            }
            for i in 0..64 {
                let (x, y) = DIAG_SCAN_8X8[i];
                let (x, y) = (x as usize, y as usize);
                out.sl8[m][y * 8 + x] = self.list[1][m][i];
                let v2 = self.list[2][m][i];
                for j in 0..2 {
                    for k in 0..2 {
                        out.sl16[m][(y * 2 + j) * 16 + x * 2 + k] = v2;
                    }
                }
                let v3 = self.list[3][m][i];
                for j in 0..4 {
                    for k in 0..4 {
                        out.sl32[m][(y * 4 + j) * 32 + x * 4 + k] = v3;
                    }
                }
            }
            out.sl16[m][0] = self.dc[0][m];
            out.sl32[m][0] = self.dc[1][m];
        }
        out
    }
}

impl ScalingList {
    pub(crate) fn default_list() -> ScalingList {
        ScalingListRaw::default_lists().expand()
    }
}

/// profile_tier_level() (7.3.3); returns general_profile_idc, the one field used.
fn parse_ptl(r: &mut BitCursor<'_>, max_sub_layers_minus1: u32) -> Result<u8> {
    // general_profile_space (2), general_tier_flag (1).
    r.skip(3)?;
    let profile_idc = r.read(5)? as u8;
    // general_profile_compatibility_flag[32], progressive/interlaced/non_packed/frame_only
    // (4), 43 constraint bits, one more and general_level_idc (8).
    r.skip(32 + 4 + 43 + 1 + 8)?;
    let mut prof_present = [false; 8];
    let mut lvl_present = [false; 8];
    for i in 0..max_sub_layers_minus1 as usize {
        prof_present[i] = r.flag()?;
        lvl_present[i] = r.flag()?;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.skip(2)?;
        }
    }
    for i in 0..max_sub_layers_minus1 as usize {
        if prof_present[i] {
            r.skip(88)?;
        }
        if lvl_present[i] {
            r.skip(8)?;
        }
    }
    Ok(profile_idc)
}

/// Check that a VPS carries its `vps_video_parameter_set_id`; nothing else of it is used.
pub(crate) fn parse_vps(rbsp: &[u8]) -> Result<()> {
    BitCursor::new(rbsp).read(4)?;
    Ok(())
}

/// The VUI fields the output pictures carry (E.2.1).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Vui {
    pub(crate) sar: (u32, u32),
    pub(crate) video_signal_type_present: bool,
    pub(crate) full_range: bool,
    pub(crate) colour_description_present: bool,
    pub(crate) colour_primaries: u8,
    pub(crate) transfer_characteristics: u8,
    pub(crate) matrix_coeffs: u8,
}

impl Default for Vui {
    /// The values of a stream that signals none of them.
    fn default() -> Self {
        Vui {
            sar: (0, 1),
            video_signal_type_present: false,
            full_range: false,
            colour_description_present: false,
            colour_primaries: 2,
            transfer_characteristics: 2,
            matrix_coeffs: 2,
        }
    }
}

fn parse_sub_layer_hrd(r: &mut BitCursor<'_>, cpb_cnt: u32, sub_pic: bool) -> Result<()> {
    for _ in 0..cpb_cnt {
        r.ue()?;
        r.ue()?;
        if sub_pic {
            r.ue()?;
            r.ue()?;
        }
        r.skip(1)?;
    }
    Ok(())
}

fn parse_hrd(r: &mut BitCursor<'_>, common: bool, max_sub_layers_minus1: u32) -> Result<()> {
    let mut nal = false;
    let mut vcl = false;
    let mut sub_pic = false;
    if common {
        nal = r.flag()?;
        vcl = r.flag()?;
        if nal || vcl {
            sub_pic = r.flag()?;
            if sub_pic {
                r.skip(8 + 5 + 1 + 5)?;
            }
            r.skip(8)?;
            if sub_pic {
                r.skip(4)?;
            }
            r.skip(15)?;
        }
    }
    for _ in 0..=max_sub_layers_minus1 {
        let fixed_general = r.flag()?;
        let fixed_cvs = if !fixed_general { r.flag()? } else { true };
        let mut low_delay = false;
        if fixed_cvs {
            r.ue()?;
        } else {
            low_delay = r.flag()?;
        }
        let cpb_cnt = if !low_delay {
            r.ue_max(31, "cpb_cnt_minus1")? + 1
        } else {
            1
        };
        if nal {
            parse_sub_layer_hrd(r, cpb_cnt, sub_pic)?;
        }
        if vcl {
            parse_sub_layer_hrd(r, cpb_cnt, sub_pic)?;
        }
    }
    Ok(())
}

fn parse_vui(r: &mut BitCursor<'_>, max_sub_layers_minus1: u32) -> Result<Vui> {
    let mut v = Vui::default();
    if r.flag()? {
        let idc = r.read(8)?;
        if idc == 255 {
            let w = r.read(16)?;
            let h = r.read(16)?;
            v.sar = (w, h);
        } else if let Some(sar) = SampleAspectRatio::from_avc_hevc_idc(idc as u8) {
            v.sar = (sar.width.get(), sar.height.get());
        }
    }
    if r.flag()? {
        r.skip(1)?; // overscan_appropriate_flag
    }
    if r.flag()? {
        v.video_signal_type_present = true;
        r.skip(3)?; // video_format
        v.full_range = r.flag()?;
        if r.flag()? {
            v.colour_description_present = true;
            v.colour_primaries = r.read(8)? as u8;
            v.transfer_characteristics = r.read(8)? as u8;
            v.matrix_coeffs = r.read(8)? as u8;
        }
    }
    if r.flag()? {
        r.ue()?;
        r.ue()?;
    }
    r.skip(1)?; // neutral_chroma_indication_flag
    r.skip(1)?; // field_seq_flag
    r.skip(1)?; // frame_field_info_present_flag
    if r.flag()? {
        // default_display_window offsets.
        for _ in 0..4 {
            r.ue()?;
        }
    }
    if r.flag()? {
        r.skip(64)?;
        if r.flag()? {
            r.ue()?;
        }
        if r.flag()? {
            parse_hrd(r, true, max_sub_layers_minus1)?;
        }
    }
    if r.flag()? {
        r.skip(3)?;
        r.ue()?;
        r.ue()?;
        r.ue()?;
        r.ue()?;
        r.ue()?;
    }
    Ok(v)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sps {
    pub(crate) id: u8,
    pub(crate) max_sub_layers_minus1: u32,
    pub(crate) profile_idc: u8,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Conformance window in luma samples (left, right, top, bottom).
    pub(crate) conf_win: [u32; 4],
    pub(crate) bit_depth_luma: u32,
    pub(crate) bit_depth_chroma: u32,
    pub(crate) log2_max_poc_lsb: u32,
    pub(crate) max_dec_pic_buffering: [u32; 8],
    pub(crate) max_num_reorder: [u32; 8],
    pub(crate) max_latency_increase_plus1: [u32; 8],
    pub(crate) log2_min_cb: u32,
    pub(crate) log2_ctb: u32,
    pub(crate) log2_min_tb: u32,
    pub(crate) log2_max_tb: u32,
    pub(crate) max_th_depth_inter: u32,
    pub(crate) max_th_depth_intra: u32,
    /// The scaling factors when scaling_list_enabled_flag is set.
    pub(crate) scaling_list: Option<ScalingList>,
    pub(crate) amp: bool,
    pub(crate) sao: bool,
    pub(crate) pcm: bool,
    pub(crate) pcm_bit_depth_luma: u32,
    pub(crate) pcm_bit_depth_chroma: u32,
    pub(crate) log2_min_pcm: u32,
    pub(crate) log2_max_pcm: u32,
    pub(crate) pcm_loop_filter_disabled: bool,
    /// st_ref_pic_set(i), i < num_short_term_ref_pic_sets.
    pub(crate) st_rps: [ShortTermRps; 64],
    pub(crate) num_short_term_ref_pic_sets: usize,
    pub(crate) long_term_refs_present: bool,
    /// lt_ref_pic_poc_lsb_sps[i] and used_by_curr_pic_lt_sps_flag[i],
    /// i < num_long_term_ref_pics_sps.
    pub(crate) lt_ref_pic_poc_lsb: [u32; 32],
    pub(crate) lt_used_by_curr: [bool; 32],
    pub(crate) num_long_term_ref_pics_sps: u32,
    pub(crate) temporal_mvp: bool,
    pub(crate) strong_intra_smoothing: bool,
    pub(crate) vui: Vui,
    // Derived.
    pub(crate) ctb_size: u32,
    pub(crate) pic_w_ctb: u32,
    pub(crate) pic_h_ctb: u32,
}

impl Sps {
    #[inline]
    pub(crate) fn pic_size_ctb(&self) -> u32 {
        self.pic_w_ctb * self.pic_h_ctb
    }
    pub(crate) fn high_bit_depth(&self) -> bool {
        self.bit_depth_luma > 8 || self.bit_depth_chroma > 8
    }
}

pub(crate) fn parse_sps(rbsp: &[u8]) -> Result<Sps> {
    let mut r = BitCursor::new(rbsp);
    r.skip(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.read(3)?;
    if max_sub_layers_minus1 > 6 {
        return Err(DecodeError::Invalid("sps_max_sub_layers_minus1"));
    }
    let _temporal_id_nesting = r.flag()?;
    let profile_idc = parse_ptl(&mut r, max_sub_layers_minus1)?;
    let id = r.ue_max(15, "sps_seq_parameter_set_id")? as u8;
    let chroma_format_idc = r.ue_max(3, "chroma_format_idc")?;
    if chroma_format_idc == 3 && r.flag()? {
        return Err(DecodeError::Unsupported(
            "separate_colour_plane_flag (4:4:4 RExt)",
        ));
    }
    match chroma_format_idc {
        1 => {}
        0 => {
            return Err(DecodeError::Unsupported(
                "chroma_format_idc 0 (monochrome, RExt)",
            ));
        }
        2 => {
            return Err(DecodeError::Unsupported(
                "chroma_format_idc 2 (4:2:2, RExt)",
            ));
        }
        _ => {
            return Err(DecodeError::Unsupported(
                "chroma_format_idc 3 (4:4:4, RExt)",
            ));
        }
    }
    let width = r.ue()?;
    let height = r.ue()?;
    let mut conf_win = [0u32; 4];
    if r.flag()? {
        for c in &mut conf_win {
            *c = r.ue()?;
        }
    }
    let bit_depth_luma = r.ue_max(8, "bit_depth_luma_minus8")? + 8;
    let bit_depth_chroma = r.ue_max(8, "bit_depth_chroma_minus8")? + 8;
    if bit_depth_luma > 10 || bit_depth_chroma > 10 {
        return Err(DecodeError::Unsupported("bit depth above 10 (RExt)"));
    }
    if bit_depth_luma != bit_depth_chroma {
        return Err(DecodeError::Unsupported("unequal luma/chroma bit depth"));
    }
    let log2_max_poc_lsb = r.ue_max(12, "log2_max_pic_order_cnt_lsb_minus4")? + 4;
    let sub_layer_ordering_info = r.flag()?;
    let mut max_dec_pic_buffering = [0u32; 8];
    let mut max_num_reorder = [0u32; 8];
    let mut max_latency_increase_plus1 = [0u32; 8];
    let start = if sub_layer_ordering_info {
        0
    } else {
        max_sub_layers_minus1
    };
    for i in start..=max_sub_layers_minus1 {
        let i = i as usize;
        max_dec_pic_buffering[i] = r.ue_max(15, "sps_max_dec_pic_buffering_minus1")? + 1;
        max_num_reorder[i] = r.ue_max(max_dec_pic_buffering[i] - 1, "sps_max_num_reorder_pics")?;
        max_latency_increase_plus1[i] = r.ue()?;
    }
    if !sub_layer_ordering_info {
        for i in 0..max_sub_layers_minus1 as usize {
            let s = max_sub_layers_minus1 as usize;
            max_dec_pic_buffering[i] = max_dec_pic_buffering[s];
            max_num_reorder[i] = max_num_reorder[s];
            max_latency_increase_plus1[i] = max_latency_increase_plus1[s];
        }
    }
    let log2_min_cb = r.ue_max(3, "log2_min_luma_coding_block_size_minus3")? + 3;
    let log2_ctb = log2_min_cb + r.ue_max(3, "log2_diff_max_min_luma_coding_block_size")?;
    let log2_min_tb = r.ue_max(3, "log2_min_luma_transform_block_size_minus2")? + 2;
    let log2_max_tb = log2_min_tb + r.ue_max(3, "log2_diff_max_min_luma_transform_block_size")?;
    if !(4..=6).contains(&log2_ctb) {
        return Err(DecodeError::Invalid("CTB size outside 16..64"));
    }
    if log2_min_tb >= log2_min_cb || log2_max_tb > 5 || log2_max_tb > log2_ctb {
        return Err(DecodeError::Invalid("transform block size range"));
    }
    if width == 0
        || height == 0
        || width % (1 << log2_min_cb) != 0
        || height % (1 << log2_min_cb) != 0
    {
        return Err(DecodeError::Invalid(
            "picture size not a multiple of MinCbSizeY",
        ));
    }
    if width > MAX_DIM || height > MAX_DIM || (width as u64 * height as u64) > MAX_LUMA_PS {
        return Err(DecodeError::Policy("picture size above level 6.2 limits"));
    }
    let max_th_depth_inter = r.ue_max(
        log2_ctb - log2_min_tb,
        "max_transform_hierarchy_depth_inter",
    )?;
    let max_th_depth_intra = r.ue_max(
        log2_ctb - log2_min_tb,
        "max_transform_hierarchy_depth_intra",
    )?;
    let mut scaling_list = None;
    if r.flag()? {
        if r.flag()? {
            scaling_list = Some(ScalingListRaw::parse(&mut r)?.expand());
        } else {
            scaling_list = Some(ScalingList::default_list());
        }
    }
    let amp = r.flag()?;
    let sao = r.flag()?;
    let pcm = r.flag()?;
    let (
        mut pcm_bit_depth_luma,
        mut pcm_bit_depth_chroma,
        mut log2_min_pcm,
        mut log2_max_pcm,
        mut pcm_lf,
    ) = (8, 8, 3, 3, false);
    if pcm {
        pcm_bit_depth_luma = r.read(4)? + 1;
        pcm_bit_depth_chroma = r.read(4)? + 1;
        if pcm_bit_depth_luma > bit_depth_luma || pcm_bit_depth_chroma > bit_depth_chroma {
            return Err(DecodeError::Invalid("PCM bit depth exceeds bit depth"));
        }
        log2_min_pcm = r.ue_max(2, "log2_min_pcm_luma_coding_block_size_minus3")? + 3;
        log2_max_pcm =
            log2_min_pcm + r.ue_max(2, "log2_diff_max_min_pcm_luma_coding_block_size")?;
        if log2_min_pcm < log2_min_cb.min(5) || log2_max_pcm > log2_ctb.min(5) {
            return Err(DecodeError::Invalid("PCM size"));
        }
        pcm_lf = r.flag()?;
    }
    let num_st = r.ue_max(64, "num_short_term_ref_pic_sets")? as usize;
    let mut st_rps = [ShortTermRps::default(); 64];
    let mdpb = max_dec_pic_buffering[max_sub_layers_minus1 as usize] - 1;
    for i in 0..num_st {
        st_rps[i] = parse_st_rps(&mut r, i, num_st, &st_rps[..i], mdpb)?;
    }
    let long_term_refs_present = r.flag()?;
    let mut lt_ref_pic_poc_lsb = [0; 32];
    let mut lt_used_by_curr = [false; 32];
    let mut num_lt = 0;
    if long_term_refs_present {
        num_lt = r.ue_max(32, "num_long_term_ref_pics_sps")?;
        for i in 0..num_lt as usize {
            lt_ref_pic_poc_lsb[i] = r.read(log2_max_poc_lsb)?;
            lt_used_by_curr[i] = r.flag()?;
        }
    }
    let temporal_mvp = r.flag()?;
    let strong_intra_smoothing = r.flag()?;
    let vui = if r.flag()? {
        parse_vui(&mut r, max_sub_layers_minus1)?
    } else {
        Vui::default()
    };
    parse_sps_extensions(&mut r)?;
    let ctb_size = 1 << log2_ctb;
    let pic_w_ctb = width.div_ceil(ctb_size);
    let pic_h_ctb = height.div_ceil(ctb_size);
    // SubWidthC == SubHeightC == 2 for 4:2:0. Each offset is any ue(v) value, so the
    // window is checked in 64 bits before it is scaled (7.4.3.2.1).
    let sub = 2;
    let side = |a: u32, b: u32| (u64::from(a) + u64::from(b)) * sub;
    if side(conf_win[0], conf_win[1]) >= u64::from(width)
        || side(conf_win[2], conf_win[3]) >= u64::from(height)
    {
        return Err(DecodeError::Invalid("conformance window"));
    }
    let conf_win = conf_win.map(|offset| offset * sub as u32);
    Ok(Sps {
        id,
        max_sub_layers_minus1,
        profile_idc,
        width,
        height,
        conf_win,
        bit_depth_luma,
        bit_depth_chroma,
        log2_max_poc_lsb,
        max_dec_pic_buffering,
        max_num_reorder,
        max_latency_increase_plus1,
        log2_min_cb,
        log2_ctb,
        log2_min_tb,
        log2_max_tb,
        max_th_depth_inter,
        max_th_depth_intra,
        scaling_list,
        amp,
        sao,
        pcm,
        pcm_bit_depth_luma,
        pcm_bit_depth_chroma,
        log2_min_pcm,
        log2_max_pcm,
        pcm_loop_filter_disabled: pcm_lf,
        st_rps,
        num_short_term_ref_pic_sets: num_st,
        long_term_refs_present,
        lt_ref_pic_poc_lsb,
        lt_used_by_curr,
        num_long_term_ref_pics_sps: num_lt,
        temporal_mvp,
        strong_intra_smoothing,
        vui,
        ctb_size,
        pic_w_ctb,
        pic_h_ctb,
    })
}

/// SPS range and screen-content extensions (7.3.2.2).
fn parse_sps_extensions(r: &mut BitCursor<'_>) -> Result<()> {
    if r.flag()? {
        let range = r.flag()?;
        let _multilayer = r.flag()?;
        let _3d = r.flag()?;
        let scc = r.flag()?;
        let _ext4 = r.read(4)?;
        if range {
            let names = [
                "transform_skip_rotation_enabled_flag (RExt)",
                "transform_skip_context_enabled_flag (RExt)",
                "implicit_rdpcm_enabled_flag (RExt)",
                "explicit_rdpcm_enabled_flag (RExt)",
                "extended_precision_processing_flag (RExt)",
                "intra_smoothing_disabled_flag (RExt)",
                "high_precision_offsets_enabled_flag (RExt)",
                "persistent_rice_adaptation_enabled_flag (RExt)",
                "cabac_bypass_alignment_enabled_flag (RExt)",
            ];
            for name in names {
                if r.flag()? {
                    return Err(DecodeError::Unsupported(name));
                }
            }
        }
        if scc {
            return Err(DecodeError::Unsupported("sps_scc_extension (SCC)"));
        }
        // Multilayer / 3D extensions only constrain non-base layers; ignored for the base layer.
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct Pps {
    pub(crate) id: u8,
    pub(crate) sps_id: u8,
    pub(crate) dependent_slice_segments_enabled: bool,
    pub(crate) output_flag_present: bool,
    pub(crate) num_extra_slice_header_bits: u32,
    pub(crate) sign_data_hiding: bool,
    pub(crate) cabac_init_present: bool,
    pub(crate) num_ref_idx_l0_default: u32,
    pub(crate) num_ref_idx_l1_default: u32,
    pub(crate) init_qp: i32,
    pub(crate) constrained_intra_pred: bool,
    pub(crate) transform_skip: bool,
    pub(crate) cu_qp_delta_enabled: bool,
    pub(crate) diff_cu_qp_delta_depth: u32,
    pub(crate) cb_qp_offset: i32,
    pub(crate) cr_qp_offset: i32,
    pub(crate) slice_chroma_qp_offsets_present: bool,
    pub(crate) weighted_pred: bool,
    pub(crate) weighted_bipred: bool,
    pub(crate) transquant_bypass: bool,
    pub(crate) tiles_enabled: bool,
    pub(crate) entropy_coding_sync: bool,
    pub(crate) num_tile_columns: u32,
    pub(crate) num_tile_rows: u32,
    pub(crate) uniform_spacing: bool,
    /// column_width_minus1[i], i < num_tile_columns - 1 (at most 19).
    pub(crate) column_width_minus1: [u32; 19],
    /// row_height_minus1[i], i < num_tile_rows - 1 (at most 21).
    pub(crate) row_height_minus1: [u32; 21],
    pub(crate) loop_filter_across_tiles: bool,
    pub(crate) loop_filter_across_slices: bool,
    pub(crate) deblocking_override_enabled: bool,
    pub(crate) deblocking_disabled: bool,
    pub(crate) beta_offset_div2: i32,
    pub(crate) tc_offset_div2: i32,
    pub(crate) scaling_list: Option<ScalingList>,
    pub(crate) lists_modification_present: bool,
    pub(crate) log2_parallel_merge_level: u32,
    pub(crate) slice_header_extension_present: bool,
    /// A range-extension tool signalled in pps_range_extension(), if any.
    pub(crate) range_ext_tool: Option<&'static str>,
    /// pps_scc_extension_flag was set (refused for SCC profiles at activation).
    pub(crate) scc_ext: bool,
}

pub(crate) fn parse_pps(rbsp: &[u8]) -> Result<Pps> {
    let mut r = BitCursor::new(rbsp);
    let id = r.ue_max(63, "pps_pic_parameter_set_id")? as u8;
    let sps_id = r.ue_max(15, "pps_seq_parameter_set_id")? as u8;
    let dependent_slice_segments_enabled = r.flag()?;
    let output_flag_present = r.flag()?;
    let num_extra_slice_header_bits = r.read(3)?;
    let sign_data_hiding = r.flag()?;
    let cabac_init_present = r.flag()?;
    let num_ref_idx_l0_default = r.ue_max(14, "num_ref_idx_l0_default_active_minus1")? + 1;
    let num_ref_idx_l1_default = r.ue_max(14, "num_ref_idx_l1_default_active_minus1")? + 1;
    let init_qp = 26 + r.se_range(-(26 + 12), 25, "init_qp_minus26")?;
    let constrained_intra_pred = r.flag()?;
    let transform_skip = r.flag()?;
    let cu_qp_delta_enabled = r.flag()?;
    let diff_cu_qp_delta_depth = if cu_qp_delta_enabled {
        r.ue_max(3, "diff_cu_qp_delta_depth")?
    } else {
        0
    };
    let cb_qp_offset = r.se_range(-12, 12, "pps_cb_qp_offset")?;
    let cr_qp_offset = r.se_range(-12, 12, "pps_cr_qp_offset")?;
    let slice_chroma_qp_offsets_present = r.flag()?;
    let weighted_pred = r.flag()?;
    let weighted_bipred = r.flag()?;
    let transquant_bypass = r.flag()?;
    let tiles_enabled = r.flag()?;
    let entropy_coding_sync = r.flag()?;
    let mut num_tile_columns = 1;
    let mut num_tile_rows = 1;
    let mut uniform_spacing = true;
    let mut column_width_minus1 = [0; 19];
    let mut row_height_minus1 = [0; 21];
    let mut loop_filter_across_tiles = true;
    if tiles_enabled {
        num_tile_columns = r.ue_max(19, "num_tile_columns_minus1")? + 1;
        num_tile_rows = r.ue_max(21, "num_tile_rows_minus1")? + 1;
        uniform_spacing = r.flag()?;
        if !uniform_spacing {
            for w in &mut column_width_minus1[..num_tile_columns as usize - 1] {
                *w = r.ue_max(1024, "column_width_minus1")?;
            }
            for h in &mut row_height_minus1[..num_tile_rows as usize - 1] {
                *h = r.ue_max(1024, "row_height_minus1")?;
            }
        }
        loop_filter_across_tiles = r.flag()?;
    }
    let loop_filter_across_slices = r.flag()?;
    let mut deblocking_override_enabled = false;
    let mut deblocking_disabled = false;
    let mut beta_offset_div2 = 0;
    let mut tc_offset_div2 = 0;
    if r.flag()? {
        deblocking_override_enabled = r.flag()?;
        deblocking_disabled = r.flag()?;
        if !deblocking_disabled {
            beta_offset_div2 = r.se_range(-6, 6, "pps_beta_offset_div2")?;
            tc_offset_div2 = r.se_range(-6, 6, "pps_tc_offset_div2")?;
        }
    }
    let scaling_list = if r.flag()? {
        Some(ScalingListRaw::parse(&mut r)?.expand())
    } else {
        None
    };
    let lists_modification_present = r.flag()?;
    let log2_parallel_merge_level = r.ue_max(4, "log2_parallel_merge_level_minus2")? + 2;
    let slice_header_extension_present = r.flag()?;
    let mut range_ext_tool: Option<&'static str> = None;
    let mut scc_ext = false;
    if r.flag()? {
        let range = r.flag()?;
        let _ml = r.flag()?;
        let _3d = r.flag()?;
        let scc = r.flag()?;
        let _e4 = r.read(4)?;
        if range {
            // Parsed tolerantly; only refused at activation when the SPS signals a range
            // extensions (or higher) profile. For Main/Main 10 profiles the payload is ignored.
            let mut parse = || -> Result<Option<&'static str>> {
                if transform_skip && r.ue()? != 0 {
                    return Ok(Some("log2_max_transform_skip_block_size_minus2 > 0 (RExt)"));
                }
                if r.flag()? {
                    return Ok(Some("cross_component_prediction_enabled_flag (RExt)"));
                }
                if r.flag()? {
                    return Ok(Some("chroma_qp_offset_list_enabled_flag (RExt)"));
                }
                if r.ue()? != 0 {
                    return Ok(Some("log2_sao_offset_scale_luma (RExt)"));
                }
                if r.ue()? != 0 {
                    return Ok(Some("log2_sao_offset_scale_chroma (RExt)"));
                }
                Ok(None)
            };
            range_ext_tool = parse().unwrap_or(Some("pps_range_extension (unparsable)"));
        }
        if scc && range_ext_tool.is_none() {
            scc_ext = true;
        }
    }
    Ok(Pps {
        id,
        sps_id,
        dependent_slice_segments_enabled,
        output_flag_present,
        num_extra_slice_header_bits,
        sign_data_hiding,
        cabac_init_present,
        num_ref_idx_l0_default,
        num_ref_idx_l1_default,
        init_qp,
        constrained_intra_pred,
        transform_skip,
        cu_qp_delta_enabled,
        diff_cu_qp_delta_depth,
        cb_qp_offset,
        cr_qp_offset,
        slice_chroma_qp_offsets_present,
        weighted_pred,
        weighted_bipred,
        transquant_bypass,
        tiles_enabled,
        entropy_coding_sync,
        num_tile_columns,
        num_tile_rows,
        uniform_spacing,
        column_width_minus1,
        row_height_minus1,
        loop_filter_across_tiles,
        loop_filter_across_slices,
        deblocking_override_enabled,
        deblocking_disabled,
        beta_offset_div2,
        tc_offset_div2,
        scaling_list,
        lists_modification_present,
        log2_parallel_merge_level,
        slice_header_extension_present,
        range_ext_tool,
        scc_ext,
    })
}

/// A PPS, the SPS it refers to and the picture layout they give: the parameter sets of a
/// coded picture, checked against each other.
#[derive(Clone, Debug)]
pub(crate) struct Active {
    sps: Shared<Sps>,
    pps: Shared<Pps>,
    layout: std::sync::Arc<Layout>,
}

impl Active {
    /// Refuses a PPS whose fields are outside the ranges its SPS gives them (7.4.3.3.1)
    /// or that uses a tool outside the SPS's profile.
    pub(crate) fn new(sps: Shared<Sps>, pps: Shared<Pps>, budget: &Budget) -> Result<Self> {
        if let Some(tool) = pps.range_ext_tool
            && sps.profile_idc >= 4
        {
            return Err(DecodeError::Unsupported(tool));
        }
        if pps.scc_ext && sps.profile_idc >= 9 {
            return Err(DecodeError::Unsupported("pps_scc_extension (SCC)"));
        }
        let qp_bd_offset = 6 * (sps.bit_depth_luma as i32 - 8);
        if pps.init_qp < -qp_bd_offset {
            return Err(DecodeError::Invalid("init_qp_minus26"));
        }
        if pps.diff_cu_qp_delta_depth > sps.log2_ctb - sps.log2_min_cb {
            return Err(DecodeError::Invalid("diff_cu_qp_delta_depth"));
        }
        if pps.log2_parallel_merge_level > sps.log2_ctb {
            return Err(DecodeError::Invalid("log2_parallel_merge_level_minus2"));
        }
        let layout = std::sync::Arc::new(Layout::new(&sps, &pps, budget)?);
        Ok(Active { sps, pps, layout })
    }

    pub(crate) fn sps(&self) -> &Shared<Sps> {
        &self.sps
    }

    pub(crate) fn pps(&self) -> &Shared<Pps> {
        &self.pps
    }

    pub(crate) fn layout(&self) -> &Layout {
        &self.layout
    }
}

/// Picture-level layout derived from an (SPS, PPS) pair: tile scan conversion (6.5.1) and
/// z-scan order (6.5.2).
#[derive(Debug)]
pub(crate) struct Layout {
    pub(crate) ctb_addr_rs_to_ts: BudgetVec<u32>,
    pub(crate) ctb_addr_ts_to_rs: BudgetVec<u32>,
    pub(crate) tile_id: BudgetVec<u16>, // indexed by ts
    /// MinTbAddrZs[y * w + x] in min TB units.
    pub(crate) min_tb_addr_zs: BudgetVec<u32>,
    pub(crate) min_tb_w: u32,
}

impl Layout {
    pub(crate) fn new(sps: &Sps, pps: &Pps, budget: &Budget) -> Result<Layout> {
        let w = sps.pic_w_ctb;
        let h = sps.pic_h_ctb;
        let cols = pps.num_tile_columns;
        let rows = pps.num_tile_rows;
        if cols > w || rows > h {
            return Err(DecodeError::Invalid("more tiles than CTBs"));
        }
        // At most 20 tile columns and 22 rows (num_tile_columns_minus1 <= 19,
        // num_tile_rows_minus1 <= 21).
        let mut col_w = [0u32; 20];
        let mut row_h = [0u32; 22];
        if pps.uniform_spacing {
            for i in 0..cols {
                col_w[i as usize] = ((i + 1) * w) / cols - (i * w) / cols;
            }
            for j in 0..rows {
                row_h[j as usize] = ((j + 1) * h) / rows - (j * h) / rows;
            }
        } else {
            let mut rem = w as i64;
            for i in 0..cols as usize - 1 {
                col_w[i] = pps.column_width_minus1[i] + 1;
                rem -= col_w[i] as i64;
            }
            if rem <= 0 {
                return Err(DecodeError::Invalid("tile column widths"));
            }
            col_w[cols as usize - 1] = rem as u32;
            let mut rem = h as i64;
            for j in 0..rows as usize - 1 {
                row_h[j] = pps.row_height_minus1[j] + 1;
                rem -= row_h[j] as i64;
            }
            if rem <= 0 {
                return Err(DecodeError::Invalid("tile row heights"));
            }
            row_h[rows as usize - 1] = rem as u32;
        }
        let mut col_bd = [0u32; 21];
        for i in 0..cols as usize {
            col_bd[i + 1] = col_bd[i] + col_w[i];
        }
        let mut row_bd = [0u32; 23];
        for j in 0..rows as usize {
            row_bd[j + 1] = row_bd[j] + row_h[j];
        }
        let n = (w * h) as usize;
        let mut rs_to_ts = BudgetVec::try_filled(budget, 0u32, n)?;
        for rs in 0..n as u32 {
            let tbx = rs % w;
            let tby = rs / w;
            let tile_x = col_bd[..cols as usize]
                .iter()
                .rposition(|&b| tbx >= b)
                .unwrap_or(0);
            let tile_y = row_bd[..rows as usize]
                .iter()
                .rposition(|&b| tby >= b)
                .unwrap_or(0);
            let mut v = 0;
            for cw in &col_w[..tile_x] {
                v += row_h[tile_y] * cw;
            }
            for rh in &row_h[..tile_y] {
                v += w * rh;
            }
            v += (tby - row_bd[tile_y]) * col_w[tile_x] + tbx - col_bd[tile_x];
            rs_to_ts[rs as usize] = v;
        }
        let mut ts_to_rs = BudgetVec::try_filled(budget, 0u32, n)?;
        for rs in 0..n {
            ts_to_rs[rs_to_ts[rs] as usize] = rs as u32;
        }
        let mut tile_id = BudgetVec::try_filled(budget, 0u16, n)?;
        let mut tidx = 0u16;
        for j in 0..rows as usize {
            for i in 0..cols as usize {
                for y in row_bd[j]..row_bd[j + 1] {
                    for x in col_bd[i]..col_bd[i + 1] {
                        tile_id[rs_to_ts[(y * w + x) as usize] as usize] = tidx;
                    }
                }
                tidx += 1;
            }
        }
        let shift = sps.log2_ctb - sps.log2_min_tb;
        let mtw = w << shift;
        let mth = h << shift;
        let mut zs = BudgetVec::try_filled(budget, 0u32, (mtw * mth) as usize)?;
        for y in 0..mth {
            for x in 0..mtw {
                let tbx = (x << sps.log2_min_tb) >> sps.log2_ctb;
                let tby = (y << sps.log2_min_tb) >> sps.log2_ctb;
                let rs = w * tby + tbx;
                let mut v = rs_to_ts[rs as usize] << (shift * 2);
                let mut p = 0;
                for i in 0..shift {
                    let m = 1u32 << i;
                    p += (if m & x != 0 { m * m } else { 0 })
                        + (if m & y != 0 { 2 * m * m } else { 0 });
                }
                v += p;
                zs[(y * mtw + x) as usize] = v;
            }
        }
        Ok(Layout {
            ctb_addr_rs_to_ts: rs_to_ts,
            ctb_addr_ts_to_rs: ts_to_rs,
            tile_id,
            min_tb_addr_zs: zs,
            min_tb_w: mtw,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_set(negative: &[i32], positive: &[i32]) -> ShortTermRps {
        let mut set = ShortTermRps {
            num_negative: negative.len() as u8,
            num_positive: positive.len() as u8,
            ..ShortTermRps::default()
        };
        for (i, &delta) in negative.iter().chain(positive).enumerate() {
            set.delta_poc[i] = delta;
            set.used[i] = true;
        }
        set
    }

    fn predicted(bits: u8, reference: ShortTermRps) -> ShortTermRps {
        parse_st_rps(&mut BitCursor::new(&[bits]), 1, 2, &[reference], 15).unwrap()
    }

    /// inter_ref_pic_set_prediction_flag, deltaRps -1, then entry 0 used, entry 1
    /// dropped and the reference set itself used: -1 and -2, nearest first (7-61).
    #[test]
    fn a_predicted_set_takes_the_reference_set_as_an_entry() {
        let set = predicted(0b1111_0010, reference_set(&[-1, -2], &[]));
        assert_eq!((set.num_negative, set.num_positive), (2, 0));
        assert_eq!(set.delta_poc[..2], [-1, -2]);
        assert_eq!(set.used[..2], [true, true]);
    }

    /// A candidate set predicted from one that fills a buffer of three pictures has one
    /// entry more than the buffer holds beside the current picture; only a set a slice
    /// uses is held to the buffer.
    #[test]
    fn a_predicted_set_may_outgrow_the_decoded_picture_buffer() {
        let reference = reference_set(&[-1, -2], &[]);
        let set = parse_st_rps(&mut BitCursor::new(&[0b1111_1100]), 1, 2, &[reference], 2);
        assert_eq!(set.map(|set| set.num_negative), Ok(3));
    }

    /// deltaRps +1 moves the entry at -1 onto the current picture, which no list takes,
    /// and leaves the reference set (kept, unused) and the entry at +2 after it (7-62).
    #[test]
    fn a_predicted_set_drops_an_entry_moved_onto_the_picture() {
        let set = predicted(0b1011_1010, reference_set(&[-1], &[1]));
        assert_eq!((set.num_negative, set.num_positive), (0, 2));
        assert_eq!(set.delta_poc[..2], [1, 2]);
        assert_eq!(set.used[..2], [false, true]);
    }
}
