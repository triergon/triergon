//! CABAC context variable layout and initialization (clause 9.3.2.2, Tables 9-5 .. 9-31)
//! and the level binarization, over the shared arithmetic engine.

use crate::DecodeError;
use triergon_bitstream::cabac::{Engine, InvalidOffset, WithHeadroom, init_state};

pub(crate) fn invalid_offset(_: InvalidOffset) -> DecodeError {
    DecodeError::Invalid("arithmetic code offset out of range")
}

/// The arithmetic decoder of a slice.
pub(crate) type Cabac<'a> = Engine<'a, WithHeadroom>;

/// Context offsets (one context variable per entry).
pub(crate) mod ctx {
    pub(crate) const SAO_MERGE: usize = 0;
    pub(crate) const SAO_TYPE: usize = 1;
    pub(crate) const SPLIT_CU: usize = 2; // 3
    pub(crate) const CU_TRANSQUANT_BYPASS: usize = 5;
    pub(crate) const CU_SKIP: usize = 6; // 3
    pub(crate) const PRED_MODE: usize = 9;
    pub(crate) const PART_MODE: usize = 10; // 4
    pub(crate) const PREV_INTRA_LUMA_PRED: usize = 14;
    pub(crate) const INTRA_CHROMA_PRED_MODE: usize = 15;
    pub(crate) const RQT_ROOT_CBF: usize = 16;
    pub(crate) const MERGE_FLAG: usize = 17;
    pub(crate) const MERGE_IDX: usize = 18;
    pub(crate) const INTER_PRED_IDC: usize = 19; // 5
    pub(crate) const REF_IDX: usize = 24; // 2
    pub(crate) const MVP_FLAG: usize = 26;
    pub(crate) const SPLIT_TRANSFORM: usize = 27; // 3
    pub(crate) const CBF_LUMA: usize = 30; // 2
    pub(crate) const CBF_CHROMA: usize = 32; // 5
    pub(crate) const ABS_MVD_GT0: usize = 37;
    pub(crate) const ABS_MVD_GT1: usize = 38;
    pub(crate) const CU_QP_DELTA_ABS: usize = 39; // 2
    pub(crate) const TRANSFORM_SKIP: usize = 41; // 2 (luma, chroma)
    pub(crate) const LAST_X_PREFIX: usize = 43; // 18
    pub(crate) const LAST_Y_PREFIX: usize = 61; // 18
    pub(crate) const CODED_SUB_BLOCK: usize = 79; // 4
    pub(crate) const SIG_COEFF: usize = 83; // 42
    pub(crate) const GT1: usize = 125; // 24
    pub(crate) const GT2: usize = 149; // 6
    pub(crate) const NUM: usize = 155;
}

/// initValue tables per initType (0, 1, 2), laid out to match `ctx`.
fn init_values(init_type: usize) -> [u8; ctx::NUM] {
    let mut v = [154u8; ctx::NUM];
    let t = init_type;
    let mut put = |off: usize, vals: &[u8]| {
        v[off..off + vals.len()].copy_from_slice(vals);
    };
    // Table 9-5, 9-6
    put(ctx::SAO_MERGE, &[[153], [153], [153]][t]);
    put(ctx::SAO_TYPE, &[[200], [185], [160]][t]);
    // Table 9-7
    put(
        ctx::SPLIT_CU,
        &[[139, 141, 157], [107, 139, 126], [107, 139, 126]][t],
    );
    // Table 9-8
    put(ctx::CU_TRANSQUANT_BYPASS, &[154]);
    // Table 9-9 (no initType 0)
    put(
        ctx::CU_SKIP,
        &[[154, 154, 154], [197, 185, 201], [197, 185, 201]][t],
    );
    // Table 9-10
    put(ctx::PRED_MODE, &[[154], [149], [134]][t]);
    // Table 9-11 (initType 0 has only ctxIdx 0)
    put(
        ctx::PART_MODE,
        &[
            [184, 154, 154, 154],
            [154, 139, 154, 154],
            [154, 139, 154, 154],
        ][t],
    );
    // Table 9-12
    put(ctx::PREV_INTRA_LUMA_PRED, &[[184], [154], [183]][t]);
    // Table 9-13
    put(ctx::INTRA_CHROMA_PRED_MODE, &[[63], [152], [152]][t]);
    // Table 9-14
    put(ctx::RQT_ROOT_CBF, &[[154], [79], [79]][t]);
    // Table 9-15
    put(ctx::MERGE_FLAG, &[[154], [110], [154]][t]);
    // Table 9-16
    put(ctx::MERGE_IDX, &[[154], [122], [137]][t]);
    // Table 9-17
    put(
        ctx::INTER_PRED_IDC,
        &[[154; 5], [95, 79, 63, 31, 31], [95, 79, 63, 31, 31]][t],
    );
    // Table 9-18
    put(ctx::REF_IDX, &[[154, 154], [153, 153], [153, 153]][t]);
    // Table 9-19
    put(ctx::MVP_FLAG, &[[154], [168], [168]][t]);
    // Table 9-20
    put(
        ctx::SPLIT_TRANSFORM,
        &[[153, 138, 138], [124, 138, 94], [224, 167, 122]][t],
    );
    // Table 9-21
    put(ctx::CBF_LUMA, &[[111, 141], [153, 111], [153, 111]][t]);
    // Table 9-22 (ctxIdx 0..3 + 12, 4..7 + 13, 8..11 + 14)
    put(
        ctx::CBF_CHROMA,
        &[
            [94, 138, 182, 154, 154],
            [149, 107, 167, 154, 154],
            [149, 92, 167, 154, 154],
        ][t],
    );
    // Table 9-23
    put(ctx::ABS_MVD_GT0, &[[154], [140], [169]][t]);
    put(ctx::ABS_MVD_GT1, &[[154], [198], [198]][t]);
    // Table 9-24
    put(ctx::CU_QP_DELTA_ABS, &[154, 154]);
    // Table 9-25
    put(ctx::TRANSFORM_SKIP, &[139, 139]);
    // Tables 9-26 / 9-27
    const LAST: [[u8; 18]; 3] = [
        [
            110, 110, 124, 125, 140, 153, 125, 127, 140, 109, 111, 143, 127, 111, 79, 108, 123, 63,
        ],
        [
            125, 110, 94, 110, 95, 79, 125, 111, 110, 78, 110, 111, 111, 95, 94, 108, 123, 108,
        ],
        [
            125, 110, 124, 110, 95, 94, 125, 111, 111, 79, 125, 126, 111, 111, 79, 108, 123, 93,
        ],
    ];
    put(ctx::LAST_X_PREFIX, &LAST[t]);
    put(ctx::LAST_Y_PREFIX, &LAST[t]);
    // Table 9-28
    put(
        ctx::CODED_SUB_BLOCK,
        &[
            [91, 171, 134, 141],
            [121, 140, 61, 154],
            [121, 140, 61, 154],
        ][t],
    );
    // Table 9-29 (ctxIdx 0..41, 42..83, 84..125)
    const SIG: [[u8; 42]; 3] = [
        [
            111, 111, 125, 110, 110, 94, 124, 108, 124, 107, 125, 141, 179, 153, 125, 107, 125,
            141, 179, 153, 125, 107, 125, 141, 179, 153, 125, 140, 139, 182, 182, 152, 136, 152,
            136, 153, 136, 139, 111, 136, 139, 111,
        ],
        [
            155, 154, 139, 153, 139, 123, 123, 63, 153, 166, 183, 140, 136, 153, 154, 166, 183,
            140, 136, 153, 154, 166, 183, 140, 136, 153, 154, 170, 153, 123, 123, 107, 121, 107,
            121, 167, 151, 183, 140, 151, 183, 140,
        ],
        [
            170, 154, 139, 153, 139, 123, 123, 63, 124, 166, 183, 140, 136, 153, 154, 166, 183,
            140, 136, 153, 154, 166, 183, 140, 136, 153, 154, 170, 153, 138, 138, 122, 121, 122,
            121, 167, 151, 183, 140, 151, 183, 140,
        ],
    ];
    put(ctx::SIG_COEFF, &SIG[t]);
    // Table 9-30
    const GT1: [[u8; 24]; 3] = [
        [
            140, 92, 137, 138, 140, 152, 138, 139, 153, 74, 149, 92, 139, 107, 122, 152, 140, 179,
            166, 182, 140, 227, 122, 197,
        ],
        [
            154, 196, 196, 167, 154, 152, 167, 182, 182, 134, 149, 136, 153, 121, 136, 137, 169,
            194, 166, 167, 154, 167, 137, 182,
        ],
        [
            154, 196, 167, 167, 154, 152, 167, 182, 182, 134, 149, 136, 153, 121, 136, 122, 169,
            208, 166, 167, 154, 152, 167, 182,
        ],
    ];
    put(ctx::GT1, &GT1[t]);
    // Table 9-31
    put(
        ctx::GT2,
        &[
            [138, 153, 136, 167, 152, 152],
            [107, 167, 91, 122, 107, 167],
            [107, 167, 91, 107, 107, 167],
        ][t],
    );
    v
}

/// Initialize all context variables for SliceQpY and initType (9-4 .. 9-6). State byte is
/// (pStateIdx << 1) | valMps.
pub(crate) fn init_contexts(states: &mut [u8; ctx::NUM], slice_qp: i32, init_type: usize) {
    let iv = init_values(init_type);
    for (s, &init) in states.iter_mut().zip(iv.iter()) {
        let slope = (init >> 4) as i32;
        let offset = (init & 15) as i32;
        *s = init_state(slope * 5 - 45, (offset << 3) - 16, slice_qp);
    }
}

/// Syntax on top of the shared engine.
pub(crate) trait Bins {
    /// True if decoding has read past the end of the data (corrupt stream).
    fn overrun(&self) -> bool;
    /// coeff_abs_level_remaining (9.3.3.11) with cRiceParam `rice`.
    fn level_remaining(&mut self, rice: u32) -> u32;
    /// k-th order Exp-Golomb bypass bins (9.3.3.3).
    fn exp_golomb(&mut self, k: u32) -> u32;
    /// CuQpDeltaVal after a cu_qp_delta_abs prefix of `prefix` (0..=5) context bins: the
    /// EG0 suffix that follows a prefix of 5, then cu_qp_delta_sign_flag (9.3.3.10). A value
    /// outside -(26 + QpBdOffsetY / 2)..=25 + QpBdOffsetY / 2 (7.4.9.14) is refused.
    fn cu_qp_delta(&mut self, prefix: u32, qp_bd_offset: i32) -> Result<i32, DecodeError>;
    /// One MvdLX component whose abs_mvd_greater0_flag is set (7.3.8.9): abs_mvd_minus2
    /// (EG1) when `greater1`, then mvd_sign_flag. A value outside -2^15..=2^15 - 1
    /// (7.4.9.10) is refused.
    fn mvd_component(&mut self, greater1: bool) -> Result<i32, DecodeError>;
}

impl Bins for Cabac<'_> {
    #[inline]
    fn overrun(&self) -> bool {
        self.bits_read() as isize > (self.data().len() * 8) as isize + 64
    }

    /// The common case (prefix <= 3, i.e. a TR prefix plus a rice-bit suffix within the next
    /// 16 bins) is resolved from one 16-bin quotient: the quotient of the first n bins is
    /// its top n bits.
    #[inline(always)]
    fn level_remaining(&mut self, rice: u32) -> u32 {
        let q = self.peek_bypass(16);
        let prefix = (q << 16).leading_ones();
        if prefix <= 3 {
            let n = prefix + 1 + rice;
            let qn = q >> (16 - n);
            self.consume_bypass(n, qn);
            self.refill();
            return (prefix << rice) + (qn & ((1 << rice) - 1));
        }
        let prefix = self.bypass_unary(32);
        if prefix <= 3 {
            (prefix << rice) + self.bypass_bits(rice)
        } else {
            // A conforming stream's suffix is at most 32 bins. A value past 32 bits is
            // returned as the largest, which no level admits.
            let suf = self.bypass_bits((prefix - 3 + rice).min(32));
            let value = (((1u64 << (prefix - 3)) + 2) << rice) + u64::from(suf);
            u32::try_from(value).unwrap_or(u32::MAX)
        }
    }

    /// The prefix ends at bit 32 of the value: no element it codes is that long, and the
    /// next prefix bin would shift past the value's width.
    fn exp_golomb(&mut self, mut k: u32) -> u32 {
        let mut v = 0u32;
        while k < 32 && self.bypass() == 1 {
            v = v.saturating_add(1 << k);
            k += 1;
        }
        if k > 0 {
            v = v.saturating_add(self.bypass_bits(k.min(31)));
        }
        v
    }

    fn cu_qp_delta(&mut self, prefix: u32, qp_bd_offset: i32) -> Result<i32, DecodeError> {
        let abs = if prefix == 5 {
            prefix.saturating_add(self.exp_golomb(0))
        } else {
            prefix
        };
        let negative = abs != 0 && self.bypass() == 1;
        let value = if negative {
            -i64::from(abs)
        } else {
            i64::from(abs)
        };
        let half = i64::from(qp_bd_offset / 2);
        if !(-(26 + half)..=25 + half).contains(&value) {
            return Err(DecodeError::Invalid("CuQpDeltaVal"));
        }
        Ok(value as i32)
    }

    fn mvd_component(&mut self, greater1: bool) -> Result<i32, DecodeError> {
        let abs = if greater1 {
            self.exp_golomb(1).saturating_add(2)
        } else {
            1
        };
        let value = if self.bypass() == 1 {
            -i64::from(abs)
        } else {
            i64::from(abs)
        };
        i16::try_from(value)
            .map(i32::from)
            .map_err(|_| DecodeError::Invalid("MvdLX"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_state_example() {
        let mut s = [0u8; ctx::NUM];
        init_contexts(&mut s, 26, 0);
        // initValue 154 -> m=0, n=64 -> pre=64 -> mps 1, p 0.
        assert_eq!(s[ctx::CU_TRANSQUANT_BYPASS], 1);
    }

    #[test]
    fn zero_input_decodes_zero_bypass_and_termination_bins() {
        let data = [0u8; 16];
        let mut c = Cabac::new(&data, 0).unwrap();
        for _ in 0..40 {
            assert_eq!(c.bypass(), 0);
        }
        assert_eq!(c.terminate(), 0);
    }

    /// Offset 509 of range 510 doubles past the range with every one bit, so this input
    /// decodes a one for every bypass bin.
    fn ones() -> [u8; 64] {
        let mut data = [0xff; 64];
        data[0] = 0xfe;
        data
    }

    /// Data whose first `n` bypass bins are `bins` and the rest zero: with the range at
    /// its initial 510, the bins are the quotient digits of the first 9 + n bits by 510.
    fn bypass_data(bins: u64, n: u32) -> [u8; 24] {
        let mut data = [0; 24];
        let dividend = (u128::from(bins) * 510) << (128 - 9 - n);
        data[..16].copy_from_slice(&dividend.to_be_bytes());
        data
    }

    #[test]
    fn an_exp_golomb_value_past_32_bits_is_the_largest() {
        let data = ones();
        for k in [0, 1] {
            let mut c = Cabac::new(&data, 0).unwrap();
            assert_eq!(c.exp_golomb(k), u32::MAX);
        }
    }

    /// 32 prefix ones and a 31-bit suffix of 1 sum to 2^32, and 31 prefix ones from
    /// order 1 with a suffix of 2 likewise: neither is the small value it is modulo 2^32.
    #[test]
    fn a_qp_delta_or_vector_difference_past_32_bits_is_refused() {
        let data = bypass_data((0xffff_ffff << 32) | 2, 64);
        let mut c = Cabac::new(&data, 0).unwrap();
        let refused = Err(DecodeError::Invalid("CuQpDeltaVal"));
        assert_eq!(c.cu_qp_delta(5, 12), refused);
        let data = bypass_data((0x7fff_ffff << 32) | 4, 63);
        let mut c = Cabac::new(&data, 0).unwrap();
        assert_eq!(c.mvd_component(true), Err(DecodeError::Invalid("MvdLX")));
    }

    /// A 32-bin prefix with cRiceParam 4 codes at least 2^33 + 32.
    #[test]
    fn a_remaining_level_past_32_bits_is_the_largest() {
        let data = bypass_data(0xffff_ffff << 32, 64);
        let mut c = Cabac::new(&data, 0).unwrap();
        assert_eq!(c.level_remaining(4), u32::MAX);
    }

    #[test]
    fn a_qp_delta_suffix_is_checked_before_it_is_added() {
        let data = ones();
        let mut c = Cabac::new(&data, 0).unwrap();
        let refused = Err(DecodeError::Invalid("CuQpDeltaVal"));
        assert_eq!(c.cu_qp_delta(5, 0), refused);
        let zeros = [0u8; 16];
        let mut c = Cabac::new(&zeros, 0).unwrap();
        assert_eq!(c.cu_qp_delta(5, 12), Ok(5));
        assert_eq!(c.cu_qp_delta(0, 12), Ok(0));
    }

    #[test]
    fn a_motion_vector_difference_must_fit_16_bits() {
        let data = ones();
        let mut c = Cabac::new(&data, 0).unwrap();
        assert_eq!(c.mvd_component(true), Err(DecodeError::Invalid("MvdLX")));
        let zeros = [0u8; 16];
        let mut c = Cabac::new(&zeros, 0).unwrap();
        assert_eq!(c.mvd_component(true), Ok(2));
        assert_eq!(c.mvd_component(false), Ok(1));
    }
}
