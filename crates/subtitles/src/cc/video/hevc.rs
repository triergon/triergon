//! The HEVC parameter set and slice segment header fields that decide picture
//! output (7.3.2.2, 7.3.2.3, 7.3.6.1, 7.3.7): order counts, the reference
//! picture set, `no_output_of_prior_pics_flag`, `pic_output_flag`, the
//! sub-layer buffering values and the VUI frame period. The rest of each RBSP
//! is passed over.

use super::nal::{LastPayload, Timing};
use triergon_bitstream::{BitError, BitSource, Rbsp};
use triergon_core::{Budget, BudgetVec, Error, Result};
use triergon_framing::{
    compat::hevc::{HevcReferenceSet, read_hevc_picture_sps, read_hevc_slice_reference_set},
    picture_output::HevcLimits,
};

/// The fields of a sequence parameter set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SpsFields {
    pub separate_colour_plane: bool,
    pub log2_max_lsb: u32,
    /// The highest sub-layer's buffering values.
    pub limits: HevcLimits,
    /// Its `sps_max_dec_pic_buffering_minus1 + 1`.
    pub max_dec_pic_buffering: u32,
    /// `long_term_ref_pics_present_flag`.
    pub long_term: bool,
    pub timing: Option<Timing>,
}

/// A sequence parameter set with its short-term reference picture sets and
/// long-term order count LSBs.
#[derive(Debug)]
pub(crate) struct Sps {
    pub fields: SpsFields,
    sets: BudgetVec<StSet>,
    deltas: BudgetVec<i32>,
    lt_lsbs: BudgetVec<u32>,
}

fn push_deltas(
    deltas: &[i32],
    references: &mut BudgetVec<Reference>,
) -> std::result::Result<(), Failure> {
    references.try_reserve(deltas.len())?;
    for &delta in deltas {
        references
            .try_push(Reference::Delta(delta))
            .map_err(|rejected| Failure::Memory(rejected.error))?;
    }
    Ok(())
}

/// One short-term reference picture set: `negative` then `positive` deltas of
/// its SPS's deltas from `start`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StSet {
    start: usize,
    len: usize,
}

/// The fields of a picture parameter set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pps {
    pub sps_id: u8,
    pub output_flag_present: bool,
    pub extra_slice_header_bits: u32,
}

/// A reference picture of a slice's reference picture set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reference {
    /// Its order count relative to the current picture's.
    Delta(i32),
    /// A long-term picture named by its order count LSBs.
    Lsb(u32),
    /// A long-term picture named by its order count relative to the current
    /// picture's.
    LongDelta(i64),
}

/// The fields of a picture's first slice segment header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Slice {
    pub nal_type: u8,
    pub temporal_id: u8,
    pub sps_id: u8,
    pub no_output_of_prior_pics: bool,
    pub pic_output: bool,
    pub poc_lsb: u32,
}

/// An SPS a new one replaced, with the payload it was read from.
#[derive(Debug)]
pub(crate) struct ReplacedSps {
    pub id: u8,
    pub sps: Option<Sps>,
    payload: LastPayload,
}

/// The parameter sets received, by id.
#[derive(Debug)]
pub(crate) struct Tables {
    pool: Budget,
    sps: BudgetVec<Option<Sps>>,
    /// The payload of the SPS stored under each id, so that a set repeated
    /// unchanged is told from a change whatever came between.
    sps_payloads: BudgetVec<LastPayload>,
    pps: BudgetVec<Option<Pps>>,
    last_sps: LastPayload,
    last_pps: LastPayload,
}

const SPS_IDS: usize = 16;
const PPS_IDS: usize = 64;

type Bits<'a> = Rbsp<'a>;

/// Why a read stopped.
enum Failure {
    Invalid,
    Memory(Error),
}

impl From<BitError> for Failure {
    fn from(_: BitError) -> Self {
        Self::Invalid
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Memory(error)
    }
}

impl Tables {
    pub(crate) fn new(pool: &Budget) -> Self {
        Self {
            pool: pool.clone(),
            sps: BudgetVec::new(pool),
            sps_payloads: BudgetVec::new(pool),
            pps: BudgetVec::new(pool),
            last_sps: LastPayload::new(pool),
            last_pps: LastPayload::new(pool),
        }
    }

    pub(crate) fn sps(&self, id: u8) -> Option<&Sps> {
        self.sps.get(usize::from(id))?.as_ref()
    }

    /// Reads an SPS NAL unit payload (after the two header bytes) and stores
    /// it, returning the set it replaces; a set repeating the one stored under
    /// its id changes nothing, whatever sets came between. An SPS cut short,
    /// out of range or not taken by the reference is ignored.
    pub(crate) fn put_sps(&mut self, payload: &[u8]) -> Result<Option<ReplacedSps>> {
        if self.sps.is_empty() {
            self.sps.try_extend_with(SPS_IDS, |_| None)?;
        }
        if self.sps_payloads.is_empty() {
            let pool = &self.pool;
            self.sps_payloads
                .try_extend_with(SPS_IDS, |_| LastPayload::new(pool))?;
        }
        // The id is part of the payload: a payload stored under some id
        // repeats that id's set.
        if self.last_sps.repeats(payload) || self.sps_payloads.iter().any(|p| p.repeats(payload)) {
            return Ok(None);
        }
        self.last_sps.remember(payload)?;
        match self.read_sps(payload) {
            Ok((id, sps)) => {
                let at = usize::from(id);
                let mut stored = LastPayload::new(&self.pool);
                stored.remember(payload)?;
                Ok(Some(ReplacedSps {
                    id,
                    sps: self.sps[at].replace(sps),
                    payload: std::mem::replace(&mut self.sps_payloads[at], stored),
                }))
            }
            Err(Failure::Memory(error)) => Err(error),
            Err(Failure::Invalid) => Ok(None),
        }
    }

    pub(crate) fn put_pps(&mut self, payload: &[u8]) -> Result<Option<(u8, Option<Pps>)>> {
        if self.pps.is_empty() {
            self.pps.try_resize(PPS_IDS, None)?;
        }
        if self.last_pps.repeats(payload) {
            return Ok(None);
        }
        self.last_pps.remember(payload)?;
        let mut bits = Rbsp::lenient(payload);
        Ok(read_pps(&mut bits).ok().and_then(|(id, pps)| {
            let slot = self.pps.get_mut(usize::from(id))?;
            Some((id, slot.replace(pps)))
        }))
    }

    /// Forgets the last sets read, after a failed step puts sets back. The
    /// payload stored under each SPS id comes back with its set.
    pub(crate) fn forget_repeats(&mut self) {
        self.last_sps.forget();
        self.last_pps.forget();
    }

    pub(crate) fn restore_sps(&mut self, old: ReplacedSps) {
        let at = usize::from(old.id);
        if let (Some(slot), Some(payload)) = (self.sps.get_mut(at), self.sps_payloads.get_mut(at)) {
            *slot = old.sps;
            *payload = old.payload;
        }
    }

    pub(crate) fn restore_pps(&mut self, id: u8, old: Option<Pps>) {
        if let Some(slot) = self.pps.get_mut(usize::from(id)) {
            *slot = old;
        }
    }

    /// The fields of a slice segment NAL unit that starts a picture, and its
    /// reference picture set in `references` (cleared first). `None` when it
    /// does not start a picture, its parameter sets are missing or it is cut
    /// short.
    pub(crate) fn slice(
        &self,
        nal: &[u8],
        references: &mut BudgetVec<Reference>,
    ) -> Result<Option<Slice>> {
        references.clear();
        let (Some(&first), Some(&second)) = (nal.first(), nal.get(1)) else {
            return Ok(None);
        };
        let mut bits = Rbsp::lenient(nal.get(2..).unwrap_or_default());
        match self.read_slice(
            &mut bits,
            first >> 1 & 0x3f,
            (second & 7).saturating_sub(1),
            references,
        ) {
            Ok(slice) => Ok(slice),
            Err(Failure::Invalid) => {
                references.clear();
                Ok(None)
            }
            Err(Failure::Memory(error)) => Err(error),
        }
    }

    fn read_sps(&self, payload: &[u8]) -> std::result::Result<(u8, Sps), Failure> {
        let mut sets = BudgetVec::new(&self.pool);
        let mut deltas = BudgetVec::new(&self.pool);
        let mut lt_lsbs = BudgetVec::new(&self.pool);
        let fields = read_hevc_picture_sps(payload, |set| {
            match set {
                HevcReferenceSet::ShortTermCount(count) => sets.try_reserve(count)?,
                HevcReferenceSet::ShortTermDeltas(values) => {
                    let start = deltas.len();
                    deltas.try_extend_from_slice(values)?;
                    sets.try_push(StSet {
                        start,
                        len: values.len(),
                    })
                    .map_err(|rejected| rejected.error)?;
                }
                HevcReferenceSet::LongTermCount(count) => lt_lsbs.try_reserve(count)?,
                HevcReferenceSet::LongTermLsb(lsb) => {
                    lt_lsbs.try_push(lsb).map_err(|rejected| rejected.error)?;
                }
            }
            Ok(())
        })
        .map_err(|error| match error {
            Error::Invalid(_) | Error::Truncated => Failure::Invalid,
            error => Failure::Memory(error),
        })?;
        Ok((
            fields.id,
            Sps {
                fields: SpsFields {
                    separate_colour_plane: fields.separate_colour_plane,
                    log2_max_lsb: fields.log2_max_lsb,
                    limits: fields.limits,
                    max_dec_pic_buffering: fields.max_dec_pic_buffering,
                    long_term: fields.long_term,
                    timing: fields.timing.map(|(num_units_in_tick, time_scale)| Timing {
                        num_units_in_tick,
                        time_scale,
                    }),
                },
                sets,
                deltas,
                lt_lsbs,
            },
        ))
    }

    fn read_slice(
        &self,
        bits: &mut Bits<'_>,
        nal_type: u8,
        temporal_id: u8,
        references: &mut BudgetVec<Reference>,
    ) -> std::result::Result<Option<Slice>, Failure> {
        if !bits.flag()? {
            return Ok(None); // not the first slice segment of a picture
        }
        let irap = (16..=23).contains(&nal_type);
        let no_output_of_prior_pics = irap && bits.flag()?;
        let pps_id = bits.ue()?;
        let pps = *self
            .pps
            .get(pps_id as usize)
            .and_then(Option::as_ref)
            .ok_or(Failure::Invalid)?;
        let sps = self.sps(pps.sps_id).ok_or(Failure::Invalid)?;
        bits.skip(pps.extra_slice_header_bits)?; // slice_reserved_flag
        bits.ue()?; // slice_type
        let pic_output = !pps.output_flag_present || bits.flag()?;
        if sps.fields.separate_colour_plane {
            bits.read(2)?; // colour_plane_id
        }
        let mut slice = Slice {
            nal_type,
            temporal_id,
            sps_id: pps.sps_id,
            no_output_of_prior_pics,
            pic_output,
            poc_lsb: 0,
        };
        if matches!(nal_type, 19 | 20) {
            return Ok(Some(slice)); // IDR: no order count LSBs, an empty set
        }
        slice.poc_lsb = bits.read(sps.fields.log2_max_lsb)?;
        let count = sps.sets.len();
        if bits.flag()? {
            // short_term_ref_pic_set_sps_flag
            let width = usize::BITS - count.saturating_sub(1).leading_zeros();
            let index = if count > 1 {
                bits.read(width)? as usize
            } else {
                0
            };
            let set = *sps.sets.get(index).ok_or(Failure::Invalid)?;
            push_deltas(&sps.deltas[set.start..set.start + set.len], references)?;
        } else {
            let mut own = [0; 32];
            let len = read_hevc_slice_reference_set(bits, count, &mut own, |index| {
                let set = sps.sets.get(index)?;
                sps.deltas.get(set.start..set.start + set.len)
            })
            .map_err(|_| Failure::Invalid)?;
            push_deltas(&own[..len], references)?;
        }
        read_long_term(bits, sps, slice, references)?;
        Ok(Some(slice))
    }
}

fn read_long_term(
    bits: &mut Bits<'_>,
    sps: &Sps,
    slice: Slice,
    references: &mut BudgetVec<Reference>,
) -> std::result::Result<(), Failure> {
    if !sps.fields.long_term {
        return Ok(());
    }
    let lt_count = sps.lt_lsbs.len();
    let from_sps = if lt_count > 0 { bits.ue()? as usize } else { 0 };
    let own = bits.ue()? as usize;
    let total = from_sps.checked_add(own).ok_or(Failure::Invalid)?;
    if from_sps > lt_count || total > 32 {
        return Err(Failure::Invalid);
    }
    let max_lsb = 1i64 << sps.fields.log2_max_lsb;
    let mut cycle = 0i64;
    references.try_reserve(total)?;
    for i in 0..total {
        let lsb = if i < from_sps {
            let width = usize::BITS - lt_count.saturating_sub(1).leading_zeros();
            let index = if lt_count > 1 {
                bits.read(width)? as usize
            } else {
                0
            };
            *sps.lt_lsbs.get(index).ok_or(Failure::Invalid)?
        } else {
            let lsb = bits.read(sps.fields.log2_max_lsb)?;
            bits.flag()?; // used_by_curr_pic_lt_flag
            lsb
        };
        // delta_poc_msb_present_flag and DeltaPocMsbCycleLt (7-52), whose
        // absent deltas count 0.
        let present = bits.flag()?;
        let delta = if present { i64::from(bits.ue()?) } else { 0 };
        cycle = if i == 0 || i == from_sps {
            delta
        } else {
            cycle + delta
        };
        let reference = if present {
            Reference::LongDelta(-cycle * max_lsb - (i64::from(slice.poc_lsb) - i64::from(lsb)))
        } else {
            Reference::Lsb(lsb)
        };
        references
            .try_push(reference)
            .map_err(|rejected| Failure::Memory(rejected.error))?;
    }
    Ok(())
}

fn read_pps(bits: &mut Bits<'_>) -> std::result::Result<(u8, Pps), BitError> {
    let id = bits.ue()?;
    let sps_id = bits.ue()?;
    if id as usize >= PPS_IDS || sps_id as usize >= SPS_IDS {
        return Err(BitError::LongPrefix);
    }
    bits.flag()?; // dependent_slice_segments_enabled_flag
    let output_flag_present = bits.flag()?;
    let extra_slice_header_bits = bits.read(3)?;
    Ok((
        id as u8,
        Pps {
            sps_id: sps_id as u8,
            output_flag_present,
            extra_slice_header_bits,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use triergon_harness_protocol::unhex;

    /// Whether an SPS NAL unit is taken, and its timing.
    fn timing(nal: &[u8]) -> (bool, Option<Timing>) {
        let pool = Budget::new(1 << 20).expect("pool");
        let mut tables = Tables::new(&pool);
        match tables.put_sps(&nal[2..]).expect("memory") {
            Some(ReplacedSps { id, .. }) => {
                (true, tables.sps(id).and_then(|sps| sps.fields.timing))
            }
            None => (false, None),
        }
    }

    #[test]
    fn sequence_parameter_sets_state_the_frame_rate() {
        // From a libx265 encode at 30000/1001 Hz.
        let hevc = unhex(
            "4201010408000003009e0800000300001e90041062cb2225c995e02dc080800100000303e90000753008",
        );
        let expected = Timing {
            num_units_in_tick: 1001,
            time_scale: 30000,
        };
        assert_eq!(timing(&hevc), (true, Some(expected)));
    }

    #[test]
    fn hevc_poc_lsb_lengths_above_16_bits_refuse_the_parameter_set() {
        // As observed: 16-bit LSBs are taken and longer ones refused.
        let expected = (
            true,
            Some(Timing {
                num_units_in_tick: 1001,
                time_scale: 60_000,
            }),
        );
        assert_eq!(timing(&hevc_sps(12)), expected);
        assert_eq!(timing(&hevc_sps(13)), (false, None));
        assert_eq!(timing(&hevc_sps(0xffff_fffb)), (false, None));
        // Summed in 32 bits: 0xFFFFFFFE codes two-bit LSBs.
        assert_eq!(timing(&hevc_sps(0xffff_fffe)), expected);
    }

    #[test]
    fn a_repeated_parameter_set_changes_nothing() {
        let pool = Budget::new(1 << 20).expect("pool");
        let mut tables = Tables::new(&pool);
        let sps = hevc_sps(4);
        assert!(matches!(
            tables.put_sps(&sps[2..]),
            Ok(Some(ReplacedSps {
                id: 0,
                sps: None,
                ..
            }))
        ));
        assert!(matches!(tables.put_sps(&sps[2..]), Ok(None)));
        // Another set replaces it, and the first comes back in its place.
        let other = hevc_sps(5);
        assert!(matches!(
            tables.put_sps(&other[2..]),
            Ok(Some(ReplacedSps {
                id: 0,
                sps: Some(_),
                ..
            }))
        ));
        assert!(matches!(
            tables.put_sps(&sps[2..]),
            Ok(Some(ReplacedSps {
                id: 0,
                sps: Some(_),
                ..
            }))
        ));
    }

    #[test]
    fn a_set_put_back_is_repeated_by_its_payload() {
        // A failed step puts back the set it replaced; the payload stored
        // under the id comes back with it, so repeating that set changes
        // nothing.
        let pool = Budget::new(1 << 20).expect("pool");
        let mut tables = Tables::new(&pool);
        let (sps, other) = (hevc_sps(4), hevc_sps(5));
        assert!(tables.put_sps(&sps[2..]).expect("memory").is_some());
        let replaced = tables
            .put_sps(&other[2..])
            .expect("memory")
            .expect("replaced");
        tables.restore_sps(replaced);
        tables.forget_repeats();
        assert!(matches!(tables.put_sps(&sps[2..]), Ok(None)));
    }

    #[test]
    fn sets_of_two_ids_repeated_in_turn_change_nothing() {
        let pool = Budget::new(1 << 20).expect("pool");
        let mut tables = Tables::new(&pool);
        let (zero, one) = (hevc_sps_of(4, 0), hevc_sps_of(4, 1));
        assert!(matches!(
            tables.put_sps(&zero[2..]),
            Ok(Some(ReplacedSps {
                id: 0,
                sps: None,
                ..
            }))
        ));
        assert!(matches!(
            tables.put_sps(&one[2..]),
            Ok(Some(ReplacedSps {
                id: 1,
                sps: None,
                ..
            }))
        ));
        for _ in 0..3 {
            assert!(matches!(tables.put_sps(&zero[2..]), Ok(None)));
            assert!(matches!(tables.put_sps(&one[2..]), Ok(None)));
        }
        // A changed set of either id replaces that id's alone.
        let changed = hevc_sps_of(5, 1);
        assert!(matches!(
            tables.put_sps(&changed[2..]),
            Ok(Some(ReplacedSps {
                id: 1,
                sps: Some(_),
                ..
            }))
        ));
        assert!(matches!(tables.put_sps(&zero[2..]), Ok(None)));
    }

    /// Writes RBSP bits and frames them as a NAL unit.
    #[derive(Default)]
    struct BitWriter {
        bits: Vec<bool>,
    }

    impl BitWriter {
        fn put(&mut self, value: u64, width: u32) -> &mut Self {
            self.bits
                .extend((0..width).rev().map(|bit| value >> bit & 1 == 1));
            self
        }

        fn flag(&mut self, set: bool) -> &mut Self {
            self.put(u64::from(set), 1)
        }

        fn ue(&mut self, value: u32) -> &mut Self {
            let code = u64::from(value) + 1;
            let width = 64 - code.leading_zeros();
            self.put(0, width - 1).put(code, width)
        }

        /// The NAL unit: `header`, the bits with their stop bit, and emulation
        /// prevention bytes.
        fn nal(&mut self, header: &[u8]) -> Vec<u8> {
            self.flag(true);
            while !self.bits.len().is_multiple_of(8) {
                self.flag(false);
            }
            let mut nal = header.to_vec();
            let mut zeros = 0;
            for byte in self.bits.chunks(8) {
                let byte = byte.iter().fold(0u8, |b, &bit| b << 1 | u8::from(bit));
                if zeros == 2 && byte <= 3 {
                    nal.push(3);
                    zeros = 0;
                }
                zeros = if byte == 0 { zeros + 1 } else { 0 };
                nal.push(byte);
            }
            nal
        }
    }

    /// An HEVC sequence parameter set with VUI timing 1001/60000 whose
    /// `log2_max_pic_order_cnt_lsb_minus4` is coded as `poc_lsb_minus4`, with one
    /// long-term reference picture whose POC LSBs take that many bits plus four.
    fn hevc_sps(poc_lsb_minus4: u32) -> Vec<u8> {
        hevc_sps_of(poc_lsb_minus4, 0)
    }

    /// [`hevc_sps`] with SPS id `id`.
    fn hevc_sps_of(poc_lsb_minus4: u32, id: u32) -> Vec<u8> {
        let mut bits = BitWriter::default();
        bits.put(0, 4).put(0, 3).flag(true); // VPS, one sub-layer, nesting
        bits.put(0x0160_0000, 32).put(0, 32).put(0, 24).put(93, 8); // profile_tier_level
        bits.ue(id).ue(1).ue(1920).ue(1080).flag(false); // id, 4:2:0, size, no window
        bits.ue(0).ue(0).ue(poc_lsb_minus4);
        bits.flag(true).ue(4).ue(0).ue(0); // sub-layer ordering
        for _ in 0..6 {
            bits.ue(0); // block sizes and transform depths
        }
        bits.flag(false).put(0, 2).flag(false); // no scaling lists, AMP, SAO, PCM
        bits.ue(0); // no short-term reference picture sets
        let poc_lsb_bits = poc_lsb_minus4.wrapping_add(4).min(16);
        bits.flag(true).ue(1).put(1, poc_lsb_bits).flag(true); // one long-term picture
        bits.put(0, 2).flag(true); // TMVP, strong intra smoothing; VUI
        bits.put(0, 4).put(0, 3).flag(false); // VUI flags up to the display window
        bits.flag(true).put(1001, 32).put(60_000, 32).flag(false);
        bits.flag(false).flag(false); // no bitstream restriction; no extensions
        bits.nal(&[0x42, 0x01])
    }
}
