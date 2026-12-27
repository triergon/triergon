//! The core frame header of a canonical DTS stream field by field (ETSI TS 102 114
//! V1.6.1 §3.4, §5.3, §5.4.2): the source bits of each field and the constraints
//! the header breaks. An inspection says nothing about the frame body or whether a
//! decoder accepts the stream.
use super::core_frame::{
    CORE_SYNC, EXTENSION_SYNC, INVALID_LFF, MAXIMUM_VERSION, MINIMUM_FSIZE, MINIMUM_NBLKS,
    NORMAL_SHORT, OPEN_RATE, core_rate, dialog_gain_db, full_bandwidth_channels, is_extension_id,
    is_normal_block_count, is_pcm_resolution, nominal_bitrate,
};
use std::ops::Range;
use triergon_bitstream::bits_at;
use triergon_core::{Error, Result, Time};

const FIELD_COUNT: usize = 27;

/// A field of the core frame header (ETSI TS 102 114 V1.6.1 clause 5.3,
/// Table 5-1). The variants are in bitstream order, including the conditional
/// `HCRC`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DtsCoreField {
    /// `SYNC`, 32 bits: the sync word, `0x7FFE8001` for a core frame.
    Sync,
    /// `FTYPE`, 1 bit: 1 for a normal frame, 0 for a termination frame.
    Normal,
    /// `SHORT`, 5 bits: the deficit sample count, 31 in a normal frame.
    Short,
    /// `CPF`, 1 bit: whether the header carries `HCRC`.
    CrcPresent,
    /// `NBLKS`, 7 bits: the number of 32-sample blocks per channel, minus one.
    BlockCount,
    /// `FSIZE`, 14 bits: the frame size in bytes, minus one.
    FrameSize,
    /// `AMODE`, 6 bits: the audio channel arrangement code.
    AudioMode,
    /// `SFREQ`, 4 bits: the core sampling frequency code.
    SampleRate,
    /// `RATE`, 5 bits: the transmission bit rate code.
    Rate,
    /// `FixedBit`, 1 bit: reserved, 0.
    Fixed,
    /// `DYNF`, 1 bit: the embedded dynamic range flag.
    Dynamic,
    /// `TIMEF`, 1 bit: the embedded time stamp flag.
    Timestamp,
    /// `AUXF`, 1 bit: the auxiliary data flag.
    Auxiliary,
    /// `HDCD`, 1 bit: the HDCD source flag.
    Hdcd,
    /// `EXT_AUDIO_ID`, 3 bits: the extension audio descriptor.
    ExtensionId,
    /// `EXT_AUDIO`, 1 bit: whether the frame carries an extension.
    Extension,
    /// `ASPF`, 1 bit: the audio sync word insertion flag.
    AudioSync,
    /// `LFF`, 2 bits: the low frequency effects flag.
    Lfe,
    /// `HFLAG`, 1 bit: the predictor history flag.
    History,
    /// `HCRC`, 16 bits: the header CRC word, in the header only when `CPF` is 1.
    Hcrc,
    /// `FILTS`, 1 bit: the multirate interpolator switch.
    Filter,
    /// `VERNUM`, 4 bits: the encoder software revision.
    Version,
    /// `CHIST`, 2 bits: the copy history.
    CopyHistory,
    /// `PCMR`, 3 bits: the source PCM resolution code.
    PcmResolution,
    /// `SUMF`, 1 bit: the front sum/difference flag.
    SumFront,
    /// `SUMS`, 1 bit: the surround sum/difference flag.
    SumSurround,
    /// `DIALNORM`, 4 bits: the dialog normalization for `VERNUM` 6 and 7,
    /// unspecified for other versions.
    DialogWord,
}

impl DtsCoreField {
    /// Every field, in bitstream order.
    pub const ALL: [Self; FIELD_COUNT] = [
        Self::Sync,
        Self::Normal,
        Self::Short,
        Self::CrcPresent,
        Self::BlockCount,
        Self::FrameSize,
        Self::AudioMode,
        Self::SampleRate,
        Self::Rate,
        Self::Fixed,
        Self::Dynamic,
        Self::Timestamp,
        Self::Auxiliary,
        Self::Hdcd,
        Self::ExtensionId,
        Self::Extension,
        Self::AudioSync,
        Self::Lfe,
        Self::History,
        Self::Hcrc,
        Self::Filter,
        Self::Version,
        Self::CopyHistory,
        Self::PcmResolution,
        Self::SumFront,
        Self::SumSurround,
        Self::DialogWord,
    ];

    /// Offset of the field in bits in a header without `HCRC`.
    const fn offset(self) -> u8 {
        const OFFSETS: [u8; FIELD_COUNT] = {
            let mut offsets = [0; FIELD_COUNT];
            let mut index = 1;
            while index < FIELD_COUNT {
                let before = DtsCoreField::ALL[index - 1];
                offsets[index] = offsets[index - 1];
                if !matches!(before, DtsCoreField::Hcrc) {
                    offsets[index] += before.width();
                }
                index += 1;
            }
            offsets
        };
        OFFSETS[self as usize]
    }

    /// Width of the field in bits, 1 to 32.
    pub const fn width(self) -> u8 {
        const WIDTHS: [u8; FIELD_COUNT] = [
            32, 1, 5, 1, 7, 14, 6, 4, 5, 1, 1, 1, 1, 1, 3, 1, 1, 2, 1, 16, 1, 4, 2, 3, 1, 1, 4,
        ];
        WIDTHS[self as usize]
    }
}

/// What the source holds of one header field. When the source ends inside a
/// field, `prefix` holds exactly `observed_bits` bits, not shifted or zero-filled
/// to the declared width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldObservation {
    /// No bit of the field was read: the source ends before it, or a
    /// [`DtsHeaderInspector`] stopped at a sync word that is not the core sync
    /// word.
    NotReached,
    /// The field is not in this header: `HCRC` when `CPF` is 0, also when the
    /// source ends before the place `HCRC` would have. While `CPF` is unknown
    /// `HCRC` is `NotReached`; no missing value is filled with zero.
    NotInSyntax,
    /// At least one bit of the field was read.
    Bits {
        /// Offset of the field's first bit from the start of the inspected bytes,
        /// in bits.
        offset: u16,
        /// Width of the complete field in bits, 1 to 32.
        width: u8,
        /// How many of the field's bits the source holds: `width` for a complete
        /// field, 1 to `width - 1` when the source ends inside it.
        observed_bits: u8,
        /// The observed bits as an unsigned integer, the first bit most
        /// significant: the field's value when it is complete.
        prefix: u32,
    },
}

impl FieldObservation {
    /// The value of a complete field; `None` when it is partial, not reached or
    /// not in the header.
    pub const fn value(self) -> Option<u32> {
        match self {
            Self::Bits {
                width,
                observed_bits,
                prefix,
                ..
            } if width == observed_bits => Some(prefix),
            _ => None,
        }
    }

    /// The bits read for the field, as bit offsets from the start of the
    /// inspected bytes: `offset..offset + observed_bits`. `None` when no bit was
    /// read.
    pub fn bit_range(self) -> Option<Range<u16>> {
        match self {
            Self::Bits {
                offset,
                observed_bits,
                ..
            } => Some(offset..offset.checked_add(u16::from(observed_bits))?),
            _ => None,
        }
    }
}

/// The constraints of the specification that an inspected header breaks, as a
/// set of the flags below. Each flag is set from the complete fields it names,
/// independently of the others. None is relaxed to match a more permissive
/// decoder. An empty set does not say that a decoder can use the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtsInspectionIssues(u32);

impl DtsInspectionIssues {
    /// The source ends before the last header field is complete. Not set when
    /// the sync word is complete and is not the core sync word.
    pub const TRUNCATED: Self = Self(1);
    /// The first 32 bits are not the core sync word `0x7FFE8001`.
    pub const NONCANONICAL_SYNC: Self = Self(1 << 1);
    /// The reserved bit after `RATE` is 1.
    pub const FIXED_BIT: Self = Self(1 << 2);
    /// `FSIZE` is below 95.
    pub const FRAME_SIZE: Self = Self(1 << 3);
    /// `NBLKS` is below 5, or a normal frame has an `NBLKS` other than 7, 15,
    /// 31, 63 and 127.
    pub const BLOCK_COUNT: Self = Self(1 << 4);
    /// `SFREQ` is a code without a sampling frequency.
    pub const SAMPLE_RATE_CODE: Self = Self(1 << 5);
    /// `RATE` is neither a nominal bit rate, 0 to 24, nor 29, the open rate.
    pub const BITRATE_CODE: Self = Self(1 << 6);
    /// `LFF` is 3.
    pub const LFE_CODE: Self = Self(1 << 7);
    /// `PCMR` is 4 or 7.
    pub const PCM_RESOLUTION: Self = Self(1 << 8);
    /// A normal frame has a `SHORT` other than 31.
    pub const NORMAL_SHORT: Self = Self(1 << 9);
    /// `FTYPE` is 0: a termination frame.
    pub const TERMINATION: Self = Self(1 << 10);
    /// `VERNUM` is above 7.
    pub const FUTURE_VERSION: Self = Self(1 << 11);
    /// `EXT_AUDIO` is 1 with an `EXT_AUDIO_ID` other than 0, 2 and 6.
    pub const UNSUPPORTED_EXTENSION: Self = Self(1 << 12);
    /// The first 32 bits are the extension substream sync word `0x64582025`.
    /// Set together with [`NONCANONICAL_SYNC`](Self::NONCANONICAL_SYNC).
    pub const EXTENSION_SUBSTREAM: Self = Self(1 << 13);

    /// The set as a mask, one bit for each flag.
    pub const fn bits(self) -> u32 {
        self.0
    }
    /// Whether no flag is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    /// Whether every flag of `flags` is set.
    pub const fn contains(self, flags: Self) -> bool {
        self.0 & flags.0 == flags.0
    }
    const fn add(&mut self, flag: Self, broken: bool) {
        if broken {
            self.0 |= flag.0;
        }
    }

    const fn source_status(self) -> DtsInspectionSourceStatus {
        const NOT_HANDLED: u32 = DtsInspectionIssues::TERMINATION.0
            | DtsInspectionIssues::FUTURE_VERSION.0
            | DtsInspectionIssues::UNSUPPORTED_EXTENSION.0;
        if self.contains(Self::EXTENSION_SUBSTREAM) {
            DtsInspectionSourceStatus::Unsupported
        } else if self.contains(Self::NONCANONICAL_SYNC) {
            DtsInspectionSourceStatus::Invalid
        } else if self.contains(Self::TRUNCATED) {
            DtsInspectionSourceStatus::Truncated
        } else if self.0 & !NOT_HANDLED != 0 {
            DtsInspectionSourceStatus::Invalid
        } else if self.is_empty() {
            DtsInspectionSourceStatus::NormalHeader
        } else {
            DtsInspectionSourceStatus::Unsupported
        }
    }
}

/// The values an inspected header's complete fields stand for. Each is `None`
/// while a field it needs is unknown or incomplete, or holds a code without a
/// value. Even a present value does not validate the rest of the frame or its
/// coded audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtsInspectionViews {
    /// `FSIZE + 1`, the declared frame size in bytes: 1 to 16384, computed also
    /// for the invalid sizes below 96.
    pub declared_frame_bytes: Option<u32>,
    /// Core sampling frequency in Hz, for an `SFREQ` code that has one: 8000,
    /// 11025, 12000, 16000, 22050, 24000, 32000, 44100 or 48000.
    pub core_rate_hz: Option<u32>,
    /// Core samples per channel from a complete NBLKS in 5..=127, before any
    /// termination adjustment. Normal-frame restrictions apply to `normal_window`.
    pub coded_window_samples: Option<u32>,
    /// Number of full-bandwidth channels, 1 to 8, for `AMODE` 0 to 15; `None`
    /// for the arrangement codes above 15. The LFE channel is not counted.
    pub full_bandwidth_channels: Option<u8>,
    /// Bit rate in bits per second for `RATE` 0 to 24, 32000 to 1536000; `None`
    /// for every other code.
    pub nominal_bitrate: Option<u32>,
    /// Whether `RATE` is 29, the open bit rate; `None` while `RATE` is
    /// incomplete.
    pub open_bitrate: Option<bool>,
    /// Duration of a normal frame, `coded_window_samples / core_rate_hz`
    /// seconds: present only for `FTYPE` 1, `SHORT` 31, `NBLKS` 7, 15, 31, 63 or
    /// 127, an `SFREQ` code with a frequency and `VERNUM` 0 to 7. No time is
    /// made up for a termination frame or a later version.
    pub normal_window: Option<Time>,
    /// Dialog normalization gain in dB: `-(16 + DIALNORM)` for `VERNUM` 6 and
    /// `-DIALNORM` for `VERNUM` 7. `None` for the other versions, whose
    /// `DIALNORM` bits are unspecified.
    pub dialog_gain_db: Option<i8>,
}

/// The class of an inspected header, the first of these that applies: an
/// extension substream sync word (`Unsupported`), another sync word than the
/// core one (`Invalid`), a header the source ends inside (`Truncated`), a field
/// the specification rules out (`Invalid`), a termination frame, later version
/// or reserved extension (`Unsupported`), and otherwise `NormalHeader`.
/// `NormalHeader` validates neither the rest of the frame nor its audio, and
/// does not say that a decoder accepts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtsInspectionSourceStatus {
    /// A complete header of a normal core frame without any issue.
    NormalHeader,
    /// The source ends before the header is complete.
    Truncated,
    /// The sync word is neither the core nor the extension substream sync word,
    /// or a field holds a value the specification rules out.
    Invalid,
    /// An extension substream, a termination frame, `VERNUM` above 7 or a
    /// reserved extension code.
    Unsupported,
}

/// The core header fields found in the first payload bits of a frame, as
/// [`inspect_header_bits`] reads them: what is present of each field, the
/// constraints the header breaks and the values its fields stand for. It keeps a
/// copy of the header bits, at most 120, and nothing else of the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtsPackedHeader {
    prefix: HeaderPrefix,
    issues: DtsInspectionIssues,
    views: DtsInspectionViews,
    required: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeaderPrefix {
    bytes: [u8; 15],
    observed_bits: u8,
}

impl HeaderPrefix {
    fn value(&self, field: DtsCoreField) -> Option<u32> {
        self.field(field).value()
    }

    fn field(&self, field: DtsCoreField) -> FieldObservation {
        // CPF at bit 38 says whether HCRC is in the header.
        let cpf = self.observed_bits >= 39 && self.bytes[4] & 2 != 0;
        if field == DtsCoreField::Hcrc && self.observed_bits >= 39 && !cpf {
            return FieldObservation::NotInSyntax;
        }
        let mut offset = field.offset();
        if field as usize >= DtsCoreField::Filter as usize && cpf {
            offset += 16;
        }
        if offset >= self.observed_bits {
            return FieldObservation::NotReached;
        }
        let width = field.width();
        let count = width.min(self.observed_bits - offset);
        let Some(prefix) = bits_at(&self.bytes, usize::from(offset), u32::from(count)) else {
            return FieldObservation::NotReached;
        };
        FieldObservation::Bits {
            offset: u16::from(offset),
            width,
            observed_bits: count,
            prefix,
        }
    }
}

impl DtsPackedHeader {
    /// The source bits of a field, including any partial prefix.
    pub fn field(&self, field: DtsCoreField) -> FieldObservation {
        self.prefix.field(field)
    }
    /// The value of `field` when all of its bits are present; `None` when it is
    /// partial, not reached or not in the header.
    pub fn value(&self, field: DtsCoreField) -> Option<u32> {
        self.field(field).value()
    }
    /// The constraints the header breaks.
    pub const fn issues(&self) -> DtsInspectionIssues {
        self.issues
    }
    /// The values the complete fields stand for.
    pub const fn views(&self) -> DtsInspectionViews {
        self.views
    }
    /// Length of the header in bits, sync word included: 104, or 120 with
    /// `HCRC`. `None` unless the core sync word and `CPF` are both complete.
    pub const fn required_header_bits(&self) -> Option<u16> {
        self.required
    }
    /// Whether the bits begin with the core sync word and hold every header
    /// field completely.
    pub fn syntax_complete(&self) -> bool {
        self.value(DtsCoreField::Sync) == Some(CORE_SYNC)
            && self.value(DtsCoreField::DialogWord).is_some()
    }
    /// The header's class, derived from [`issues`](Self::issues).
    pub fn source_status(&self) -> DtsInspectionSourceStatus {
        self.issues.source_status()
    }
}

/// Inspects the core header in the first `valid_bits` bits of `storage`, most
/// significant bit first, as
/// [`DtsPackedPayload::storage_bytes`](crate::dts::DtsPackedPayload::storage_bytes)
/// holds a frame unpacked from any packing. Bits after `valid_bits` are ignored.
/// At most 120 bits are read, and only the header prefix and the values derived
/// from it are kept. A header that breaks the specification, or that the bits
/// end inside, is reported in the result. A complete non-core sync word ends
/// the inspection before any core field that follows it.
///
/// Fails with `Invalid` when `valid_bits` exceeds the bits `storage` holds.
pub fn inspect_header_bits(storage: &[u8], valid_bits: usize) -> Result<DtsPackedHeader> {
    if valid_bits > storage.len().checked_mul(8).ok_or(Error::Overflow)? {
        return Err(Error::Invalid("DTS valid bit extent"));
    }
    let observed = observed_header_bits(storage, valid_bits);
    let mut bytes = [0; 15];
    let len = observed.div_ceil(8);
    bytes[..len].copy_from_slice(&storage[..len]);
    if !observed.is_multiple_of(8) {
        bytes[len - 1] &= u8::MAX << (8 - observed % 8);
    }
    let prefix = HeaderPrefix {
        bytes,
        observed_bits: observed as u8,
    };
    let (issues, views) = validate_header(&prefix)?;
    let required = match (
        prefix.value(DtsCoreField::Sync),
        prefix.value(DtsCoreField::CrcPresent),
    ) {
        (Some(CORE_SYNC), Some(cpf)) => Some(if cpf == 0 { 104 } else { 120 }),
        _ => None,
    };
    Ok(DtsPackedHeader {
        prefix,
        issues,
        views,
        required,
    })
}

/// How many of the first `valid_bits` bits of `storage` an inspection reads: the
/// header, or the sync word alone when that is complete and is not the core one.
pub(super) fn observed_header_bits(storage: &[u8], valid_bits: usize) -> usize {
    if valid_bits >= 32 && !storage.starts_with(&CORE_SYNC.to_be_bytes()) {
        return 32;
    }
    let has_crc = valid_bits >= 39 && storage[4] & 2 != 0;
    valid_bits.min(if has_crc { 120 } else { 104 })
}

/// The constraints the complete fields of `prefix` break, and the values they stand for.
fn validate_header(prefix: &HeaderPrefix) -> Result<(DtsInspectionIssues, DtsInspectionViews)> {
    use DtsCoreField as F;
    use DtsInspectionIssues as I;
    let value = |field| prefix.value(field);
    let sync = value(F::Sync);
    let normal = value(F::Normal);
    let short = value(F::Short);
    let blocks = value(F::BlockCount);
    let frame_size = value(F::FrameSize);
    let rate_code = value(F::SampleRate);
    let bitrate_code = value(F::Rate);
    let version = value(F::Version);
    let dialog = value(F::DialogWord);
    let core_rate_hz = rate_code.and_then(core_rate);
    let nominal_bitrate = bitrate_code.and_then(nominal_bitrate);
    let coded_window_samples = blocks.filter(|&n| n >= MINIMUM_NBLKS).map(|n| (n + 1) * 32);
    let normal_blocks = blocks.is_some_and(is_normal_block_count);

    let mut issues = I(0);
    let core = sync.is_none_or(|sync| sync == CORE_SYNC);
    issues.add(I::NONCANONICAL_SYNC, !core);
    issues.add(I::EXTENSION_SUBSTREAM, sync == Some(EXTENSION_SYNC));
    issues.add(I::TRUNCATED, core && dialog.is_none());
    issues.add(I::FIXED_BIT, value(F::Fixed) == Some(1));
    issues.add(I::FRAME_SIZE, frame_size.is_some_and(|n| n < MINIMUM_FSIZE));
    issues.add(
        I::BLOCK_COUNT,
        blocks.is_some_and(|n| n < MINIMUM_NBLKS)
            || (normal == Some(1) && blocks.is_some() && !normal_blocks),
    );
    issues.add(
        I::NORMAL_SHORT,
        normal == Some(1) && short.is_some_and(|n| n != NORMAL_SHORT),
    );
    issues.add(I::TERMINATION, normal == Some(0));
    issues.add(
        I::SAMPLE_RATE_CODE,
        rate_code.is_some() && core_rate_hz.is_none(),
    );
    issues.add(
        I::BITRATE_CODE,
        bitrate_code.is_some_and(|code| code != OPEN_RATE) && nominal_bitrate.is_none(),
    );
    issues.add(I::LFE_CODE, value(F::Lfe) == Some(INVALID_LFF));
    issues.add(
        I::PCM_RESOLUTION,
        value(F::PcmResolution).is_some_and(|code| !is_pcm_resolution(code)),
    );
    issues.add(
        I::FUTURE_VERSION,
        version.is_some_and(|n| n > MAXIMUM_VERSION),
    );
    issues.add(
        I::UNSUPPORTED_EXTENSION,
        value(F::Extension) == Some(1)
            && value(F::ExtensionId).is_some_and(|id| !is_extension_id(id)),
    );

    let normal_window = match (coded_window_samples, core_rate_hz) {
        (Some(samples), Some(hz))
            if normal == Some(1)
                && short == Some(NORMAL_SHORT)
                && normal_blocks
                && version.is_some_and(|n| n <= MAXIMUM_VERSION) =>
        {
            Some(Time::new(i128::from(samples), u128::from(hz))?)
        }
        _ => None,
    };
    let views = DtsInspectionViews {
        declared_frame_bytes: frame_size.map(|n| n + 1),
        core_rate_hz,
        coded_window_samples,
        full_bandwidth_channels: value(F::AudioMode).and_then(full_bandwidth_channels),
        nominal_bitrate,
        open_bitrate: bitrate_code.map(|code| code == OPEN_RATE),
        normal_window,
        dialog_gain_db: version
            .zip(dialog)
            .and_then(|(version, dialog)| dialog_gain_db(version, dialog)),
    };
    Ok((issues, views))
}
