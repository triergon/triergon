//! Parameter-set records whose layout the caller declares: the ranges of the
//! length fields and arrays, not the `avcC` or `hvcC` grammar.
//!
//! Length fields are big-endian integers of the declared widths. Neither field
//! offsets nor which NAL units belong to an array are read from the bytes. The
//! whole record, unknown and reserved bytes included, is kept.
use crate::check_limit;
use crate::retryable;
use crate::{
    BuildStep,
    nal::{Codec, ConfigInspection, LengthSize, NalHeader},
};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Result, SourceId, WorkBudget};

/// One NAL unit the caller declares: its length field and the NAL unit right after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredConfigNal {
    /// Byte range in the record of the NAL unit's big-endian length field: 1 to
    /// 4 bytes, inside its array and after the array's preceding NAL unit.
    pub length_field: Range<usize>,
    /// Byte range in the record of the NAL unit. It starts where `length_field`
    /// ends, ends inside its array, and is as long as the field's value says.
    pub payload: Range<usize>,
}

/// One array the caller declares. Only byte ranges, lengths and fixed NAL headers are
/// checked against the record; membership and the other fields are taken as declared.
#[derive(Clone, Debug)]
pub struct DeclaredConfigArray<'a> {
    /// Byte range in the record of the whole array. Arrays are declared in
    /// ascending order and do not overlap.
    pub raw_range: Range<usize>,
    /// The `nal_unit_type` the array declares for its NAL units: at most 31 for
    /// H.264 and 63 for H.265.
    pub nal_unit_type: u8,
    /// The array's declared completeness, such as `array_completeness` of an
    /// HEVC record; `None` when nothing is declared. It is kept unchecked.
    pub completeness: Option<bool>,
    /// The array's NAL units in record order.
    pub nals: &'a [DeclaredConfigNal],
}

/// Bounds of a [`DeclaredConfigParser`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeclaredConfigLimits {
    /// The most bytes the record may hold. Must not be zero.
    pub maximum_record_bytes: usize,
    /// The most arrays that may be declared.
    pub maximum_arrays: usize,
    /// The most NAL units that may be declared over all arrays.
    pub maximum_nals: usize,
    /// The most bytes one NAL unit may hold. Must not be zero.
    pub maximum_nal_bytes: usize,
}

/// One declared NAL unit as a span of the record, with its checked fixed header.
#[derive(Clone, Debug)]
pub struct DeclaredConfigNalView {
    bytes: Bytes,
    length_bytes: Bytes,
    range: Range<usize>,
    header: NalHeader,
    mismatch: bool,
}

impl DeclaredConfigNalView {
    /// The NAL unit's bytes, a span of the record.
    pub fn source_bytes(&self) -> &Bytes {
        &self.bytes
    }
    /// The bytes of the NAL unit's length field, a span of the record.
    pub fn length_field_bytes(&self) -> &Bytes {
        &self.length_bytes
    }
    /// Byte range of the NAL unit in the record.
    pub fn source_range(&self) -> Range<usize> {
        self.range.clone()
    }
    /// The fixed header read from the NAL unit.
    pub const fn header(&self) -> NalHeader {
        self.header
    }
    /// Whether the header's `nal_unit_type` differs from the type its array
    /// declares; the bytes are kept either way.
    pub const fn array_type_mismatch(&self) -> bool {
        self.mismatch
    }
}

/// One declared array of a [`DeclaredConfiguration`].
#[derive(Clone, Debug)]
pub struct DeclaredConfigArrayView {
    bytes: Bytes,
    range: Range<usize>,
    nal_indices: Range<usize>,
    declared_type: u8,
    declared_completeness: Option<bool>,
}

impl DeclaredConfigArrayView {
    /// The array's bytes, a span of the record.
    pub fn source_bytes(&self) -> &Bytes {
        &self.bytes
    }
    /// Byte range of the array in the record.
    pub fn source_range(&self) -> Range<usize> {
        self.range.clone()
    }
    /// Indices of the array's NAL units in [`DeclaredConfiguration::nals`].
    pub fn nal_indices(&self) -> Range<usize> {
        self.nal_indices.clone()
    }
    /// The `nal_unit_type` the array declares for its NAL units.
    pub const fn declared_nal_unit_type(&self) -> u8 {
        self.declared_type
    }
    /// The array's declared completeness; `None` when nothing was declared.
    pub const fn declared_completeness(&self) -> Option<bool> {
        self.declared_completeness
    }
}

/// A record with the layout the caller declared, owning its views and bytes. The
/// source and the sample width are kept as declared, not read from the record.
#[derive(Debug)]
pub struct DeclaredConfiguration {
    source: SourceId,
    codec: Codec,
    raw: Bytes,
    sample_width: LengthSize,
    arrays: BudgetVec<DeclaredConfigArrayView>,
    nals: BudgetVec<DeclaredConfigNalView>,
}

impl DeclaredConfiguration {
    /// The source the caller named for the record.
    pub const fn source_id(&self) -> SourceId {
        self.source
    }
    /// The coding standard the caller declared, even when the record has no arrays.
    pub const fn codec(&self) -> Codec {
        self.codec
    }
    /// The whole record as it was given.
    pub fn source_bytes(&self) -> &Bytes {
        &self.raw
    }
    /// Width of the length field before each NAL unit of a media sample, as the
    /// caller declared it.
    pub const fn sample_length_size(&self) -> LengthSize {
        self.sample_width
    }
    /// Always [`ConfigInspection::DeclaredOpaque`]: the record's own syntax is
    /// not parsed.
    pub const fn inspection(&self) -> ConfigInspection {
        ConfigInspection::DeclaredOpaque
    }
    /// The declared arrays in record order.
    pub fn arrays(&self) -> &[DeclaredConfigArrayView] {
        self.arrays.as_slice()
    }
    /// The NAL units of all arrays in record order.
    pub fn nals(&self) -> &[DeclaredConfigNalView] {
        self.nals.as_slice()
    }
}

/// A declared NAL unit: its array, its place in it, and the index of the first view
/// of that array.
#[derive(Clone, Copy)]
struct At {
    array: usize,
    nal: usize,
    first_view: usize,
}

#[derive(Clone, Copy)]
enum Phase {
    /// Checks array `index`, which starts at or after `previous_end`.
    Count {
        index: usize,
        previous_end: usize,
    },
    ReserveArrays,
    ReserveNals,
    StartArray(usize),
    /// Checks the ranges of a NAL unit, which start at or after `previous_end`.
    StartNal {
        at: At,
        previous_end: usize,
    },
    /// Reads the length field byte at `position` into `value`.
    Length {
        at: At,
        position: usize,
        value: u32,
    },
    PublishNal(At),
    PublishArray {
        array: usize,
        first_view: usize,
    },
    Finish,
}

/// Where a parse stands. The record and the views over it are held only while it is
/// read.
enum State {
    Reading {
        raw: Bytes,
        arrays: BudgetVec<DeclaredConfigArrayView>,
        nals: BudgetVec<DeclaredConfigNalView>,
    },
    Complete,
    Failed(Error),
}

/// Checks a complete record against the layout the caller declares. Each count, range
/// check, length byte and view costs one unit of work, and the views' storage is
/// reserved before the first is written. Record versions, reserved bits, the ISO/IEC
/// 14496-15 grammar and parameter-set contents are not read.
pub struct DeclaredConfigParser<'a> {
    source: SourceId,
    codec: Codec,
    sample_width: LengthSize,
    declarations: &'a [DeclaredConfigArray<'a>],
    limits: DeclaredConfigLimits,
    state: State,
    phase: Phase,
    total_nals: usize,
}

impl std::fmt::Debug for DeclaredConfigParser<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (arrays, nals, failure) = match &self.state {
            State::Reading { arrays, nals, .. } => (arrays.len(), nals.len(), None),
            State::Complete => (0, 0, None),
            &State::Failed(error) => (0, 0, Some(error)),
        };
        formatter
            .debug_struct("DeclaredConfigParser")
            .field("source", &self.source)
            .field("codec", &self.codec)
            .field("sample_width", &self.sample_width)
            .field("limits", &self.limits)
            .field("declared_arrays", &self.declarations.len())
            .field("checked_arrays", &arrays)
            .field("checked_nals", &nals)
            .field("failure", &failure)
            .finish_non_exhaustive()
    }
}

impl<'a> DeclaredConfigParser<'a> {
    /// A parser for the record `raw`, charged to `pool`, with the layout that `arrays`
    /// declares. `source` and `sample_width` are kept as declared. Fails with
    /// [`Error::ForeignPool`] when `raw` is charged to another pool; [`Error::Invalid`]
    /// when it is empty or a byte limit is zero; [`Error::Limit`] when the record
    /// exceeds `maximum_record_bytes`, and [`Error::Policy`] when there are more than
    /// `maximum_arrays` arrays.
    pub fn new(
        pool: &Budget,
        codec: Codec,
        source: SourceId,
        raw: Bytes,
        sample_width: LengthSize,
        arrays: &'a [DeclaredConfigArray<'a>],
        limits: DeclaredConfigLimits,
    ) -> Result<Self> {
        if !raw.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        if raw.is_empty() || limits.maximum_record_bytes == 0 || limits.maximum_nal_bytes == 0 {
            return Err(Error::Invalid("empty declared configuration policy/source"));
        }
        check_limit(raw.len(), limits.maximum_record_bytes)?;
        crate::check_count(
            arrays.len(),
            limits.maximum_arrays,
            "declared configuration array count",
        )?;
        Ok(Self {
            source,
            codec,
            sample_width,
            declarations: arrays,
            limits,
            state: State::Reading {
                raw,
                arrays: BudgetVec::new(pool),
                nals: BudgetVec::new(pool),
            },
            phase: Phase::Count {
                index: 0,
                previous_end: 0,
            },
            total_nals: 0,
        })
    }

    /// Checks the declared layout against the record and builds its views.
    ///
    /// Fails with [`Error::Invalid`] for a range that is out of order or leaves its
    /// array or the record, a length field that is not 1 to 4 bytes directly before its
    /// NAL unit or whose value is not the unit's length, an array type above the
    /// codec's largest `nal_unit_type` and a refused NAL header; [`Error::Truncated`]
    /// for a NAL unit shorter than its header; [`Error::Policy`] past `maximum_nals`;
    /// [`Error::Limit`] past `maximum_nal_bytes`; [`Error::Cancelled`] when `cancel` is set.
    /// [`Error::Backpressure`] and [`Error::Allocation`] are retryable: the parser
    /// keeps its progress. Every other error is final and returned again by each later
    /// call.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<DeclaredConfiguration>> {
        if let State::Failed(error) = self.state {
            return Err(error);
        }
        if cancel.load(Ordering::Relaxed) {
            self.state = State::Failed(Error::Cancelled);
            return Err(Error::Cancelled);
        }
        let result = self.advance(work, cancel);
        if let Err(error) = result
            && !retryable(error)
        {
            self.state = State::Failed(error);
        }
        result
    }

    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<DeclaredConfiguration>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let State::Reading { raw, arrays, nals } = &mut self.state else {
                return Ok(BuildStep::Complete);
            };
            if !work.try_charge(1) {
                return Ok(BuildStep::Yield);
            }
            match self.phase {
                Phase::Count {
                    index,
                    previous_end,
                } => {
                    let Some(array) = self.declarations.get(index) else {
                        self.phase = Phase::ReserveArrays;
                        continue;
                    };
                    check_range(&array.raw_range, previous_end, raw.len())?;
                    let type_maximum = match self.codec {
                        Codec::Avc => 31,
                        Codec::Hevc => 63,
                    };
                    if array.nal_unit_type > type_maximum {
                        return Err(Error::Invalid("declared NAL array type"));
                    }
                    self.total_nals = self
                        .total_nals
                        .checked_add(array.nals.len())
                        .ok_or(Error::Overflow)?;
                    crate::check_count(
                        self.total_nals,
                        self.limits.maximum_nals,
                        "declared configuration NAL unit count",
                    )?;
                    self.phase = Phase::Count {
                        index: index + 1,
                        previous_end: array.raw_range.end,
                    };
                }
                Phase::ReserveArrays => {
                    arrays.try_reserve_exact(self.declarations.len())?;
                    self.phase = Phase::ReserveNals;
                }
                Phase::ReserveNals => {
                    nals.try_reserve_exact(self.total_nals)?;
                    self.phase = Phase::StartArray(0);
                }
                Phase::StartArray(array) => {
                    self.phase = match self.declarations.get(array) {
                        None => Phase::Finish,
                        Some(declared) => Phase::StartNal {
                            at: At {
                                array,
                                nal: 0,
                                first_view: nals.len(),
                            },
                            previous_end: declared.raw_range.start,
                        },
                    };
                }
                Phase::StartNal { at, previous_end } => {
                    let array = &self.declarations[at.array];
                    let Some(nal) = array.nals.get(at.nal) else {
                        self.phase = Phase::PublishArray {
                            array: at.array,
                            first_view: at.first_view,
                        };
                        continue;
                    };
                    check_range(&nal.length_field, previous_end, array.raw_range.end)?;
                    check_range(&nal.payload, nal.length_field.end, array.raw_range.end)?;
                    let width = nal.length_field.len();
                    if !(1..=4).contains(&width) || nal.payload.start != nal.length_field.end {
                        return Err(Error::Invalid("declared NAL length field range"));
                    }
                    if nal.payload.len() < self.codec.minimum_header_bytes() {
                        return Err(Error::Truncated);
                    }
                    check_limit(nal.payload.len(), self.limits.maximum_nal_bytes)?;
                    self.phase = Phase::Length {
                        at,
                        position: nal.length_field.start,
                        value: 0,
                    };
                }
                Phase::Length {
                    at,
                    position,
                    value,
                } => {
                    let nal = &self.declarations[at.array].nals[at.nal];
                    self.phase = if position == nal.length_field.end {
                        if usize::try_from(value).map_err(|_| Error::Overflow)? != nal.payload.len()
                        {
                            return Err(Error::Invalid("declared NAL length mismatch"));
                        }
                        Phase::PublishNal(at)
                    } else {
                        Phase::Length {
                            at,
                            position: position + 1,
                            value: (value << 8) | u32::from(raw.as_ref()[position]),
                        }
                    };
                }
                Phase::PublishNal(at) => {
                    let array = &self.declarations[at.array];
                    let nal = &array.nals[at.nal];
                    let bytes = raw.slice(nal.payload.clone())?;
                    let header = NalHeader::parse(self.codec, bytes.as_ref())?;
                    let view = DeclaredConfigNalView {
                        bytes,
                        length_bytes: raw.slice(nal.length_field.clone())?,
                        range: nal.payload.clone(),
                        header,
                        mismatch: header.nal_unit_type() != array.nal_unit_type,
                    };
                    nals.try_push(view).map_err(|error| error.error)?;
                    self.phase = Phase::StartNal {
                        at: At {
                            nal: at.nal + 1,
                            ..at
                        },
                        previous_end: nal.payload.end,
                    };
                }
                Phase::PublishArray { array, first_view } => {
                    let declared = &self.declarations[array];
                    let view = DeclaredConfigArrayView {
                        bytes: raw.slice(declared.raw_range.clone())?,
                        range: declared.raw_range.clone(),
                        nal_indices: first_view..nals.len(),
                        declared_type: declared.nal_unit_type,
                        declared_completeness: declared.completeness,
                    };
                    arrays.try_push(view).map_err(|error| error.error)?;
                    self.phase = Phase::StartArray(array + 1);
                }
                Phase::Finish => {
                    let configuration = DeclaredConfiguration {
                        source: self.source,
                        codec: self.codec,
                        raw: raw.clone(),
                        sample_width: self.sample_width,
                        arrays: std::mem::replace(arrays, BudgetVec::new(raw.budget())),
                        nals: std::mem::replace(nals, BudgetVec::new(raw.budget())),
                    };
                    self.state = State::Complete;
                    return Ok(BuildStep::Ready(configuration));
                }
            }
        }
    }
}

fn check_range(range: &Range<usize>, minimum: usize, maximum: usize) -> Result<()> {
    if range.start < minimum || range.start > range.end || range.end > maximum {
        Err(Error::Invalid("declared configuration range"))
    } else {
        Ok(())
    }
}
