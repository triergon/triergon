//! The PES header fields: prefix, flags and timestamps.
use triergon_core::{Budget, Bytes, Error, Result, WorkBudget};

/// The `packet_start_code_prefix` that begins every PES packet (H.222.0 §2.4.3.7).
pub(crate) const START_CODE_PREFIX: [u8; 3] = [0, 0, 1];

// Copying decoded prefix fields added 0.052% to PGS instructions.
/// The common six-byte packet prefix, before format-specific header data.
#[derive(Clone, Copy)]
pub(crate) struct PacketPrefix<'a>(&'a [u8; 6]);

impl<'a> PacketPrefix<'a> {
    #[inline]
    pub(crate) fn read(bytes: &'a [u8]) -> Option<Self> {
        let prefix = bytes.first_chunk::<6>()?;
        (prefix[..3] == START_CODE_PREFIX).then_some(Self(prefix))
    }

    pub(crate) fn stream_id(self) -> u8 {
        self.0[3]
    }

    pub(crate) fn packet_length(self) -> u16 {
        u16::from_be_bytes([self.0[4], self.0[5]])
    }

    pub(crate) fn declared_total(self) -> Option<usize> {
        declared_total(self.packet_length())
    }

    #[inline]
    pub(crate) fn optional_header_total(self, maximum: usize) -> Result<Option<usize>> {
        let total = self.declared_total();
        if let Some(total) = total {
            if total > maximum {
                return Err(crate::limit(total, maximum));
            }
            if total < HeaderTarget::OPTIONAL_PREFIX.bytes() {
                return Err(Error::Invalid("PES optional-header length"));
            }
        }
        Ok(total)
    }
}

pub(crate) fn declared_total(length: u16) -> Option<usize> {
    (length != 0).then_some(HeaderTarget::PACKET_PREFIX.bytes() + usize::from(length))
}

/// The next complete grammar boundary in a staged PES header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub(crate) struct HeaderTarget(usize);

pub(crate) enum HeaderStage {
    PacketPrefix,
    OptionalPrefix,
    OptionalData,
}

impl HeaderTarget {
    pub(crate) const PACKET_PREFIX: Self = Self(6);
    pub(crate) const OPTIONAL_PREFIX: Self = Self(9);

    pub(crate) fn from_complete(header: &PesHeader) -> Self {
        Self(header.as_bytes().len())
    }

    pub(crate) fn with_optional_data(length: u8) -> Self {
        Self(Self::OPTIONAL_PREFIX.bytes() + usize::from(length))
    }

    pub(crate) const fn bytes(self) -> usize {
        self.0
    }

    pub(crate) const fn stage(self) -> HeaderStage {
        match self {
            Self::PACKET_PREFIX => HeaderStage::PacketPrefix,
            Self::OPTIONAL_PREFIX => HeaderStage::OptionalPrefix,
            _ => HeaderStage::OptionalData,
        }
    }
}

/// Header progress for a cutter whose carrier state stores its header bytes separately.
/// The wire bounds fit both the byte position and next check in one word.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(target_pointer_width = "64", repr(C, align(8)))]
#[cfg_attr(target_pointer_width = "32", repr(C, align(4)))]
pub(crate) struct HeaderProgress {
    used: u16,
    target: u16,
}

impl HeaderProgress {
    pub(crate) const START: Self = Self {
        used: 0,
        target: HeaderTarget::PACKET_PREFIX.0 as u16,
    };

    pub(crate) const fn used(self) -> usize {
        self.used as usize
    }

    pub(crate) const fn target(self) -> HeaderTarget {
        HeaderTarget(self.target as usize)
    }

    pub(crate) fn update(&mut self, used: usize, target: HeaderTarget) {
        debug_assert!(used <= super::HEADER_MAX);
        self.used = used as u16;
        self.target = target.0 as u16;
    }

    pub(crate) fn rewind(&mut self, consumed: usize, bytes: &[u8; super::HEADER_MAX]) {
        let used = self.used() - consumed;
        let target = if used < HeaderTarget::PACKET_PREFIX.bytes() {
            HeaderTarget::PACKET_PREFIX
        } else if used < HeaderTarget::OPTIONAL_PREFIX.bytes() {
            HeaderTarget::OPTIONAL_PREFIX
        } else {
            HeaderTarget::with_optional_data(bytes[8])
        };
        self.update(used, target);
    }
}

const _: () = {
    assert!(super::HEADER_MAX <= u16::MAX as usize);
    assert!(size_of::<HeaderProgress>() == size_of::<usize>());
    assert!(align_of::<HeaderProgress>() == align_of::<usize>());
};

/// Storage and progress of a header split across source carriers.
// Preserve the existing 64-bit byte, count and target offsets of 0, 264 and 272.
#[derive(Debug)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
pub(crate) struct HeaderBuffer {
    pub(crate) bytes: [u8; super::HEADER_MAX],
    pub(crate) used: usize,
    pub(crate) target: HeaderTarget,
}

impl HeaderBuffer {
    pub(crate) const fn new() -> Self {
        Self {
            bytes: [0; super::HEADER_MAX],
            used: 0,
            target: HeaderTarget::PACKET_PREFIX,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.used = 0;
        self.target = HeaderTarget::PACKET_PREFIX;
    }

    #[inline]
    pub(crate) fn append(&mut self, bytes: &[u8]) {
        self.used = append_header(&mut self.bytes, self.used, bytes);
    }
}

/// Append the bytes admitted by the current grammar boundary.
#[inline]
pub(crate) fn append_header(
    header: &mut [u8; super::HEADER_MAX],
    used: usize,
    bytes: &[u8],
) -> usize {
    let end = used + bytes.len();
    header[used..end].copy_from_slice(bytes);
    end
}

/// A PES that does not begin with the start code prefix.
pub(crate) const START_CODE: &str = "PES start code";

/// PTS_DTS_flags set to the forbidden value 01.
pub(crate) const FORBIDDEN_TIME_FLAGS: &str = "forbidden PES time flags";

/// A PTS or DTS field whose prefix or marker bits are wrong.
pub(crate) const TIMESTAMP_MARKERS: &str = "PES timestamp markers";

use super::{HeaderBytes, PesHeader};

fn take<'a>(bytes: &'a [u8], position: &mut usize, count: usize) -> Result<&'a [u8]> {
    let end = position.checked_add(count).ok_or(Error::Overflow)?;
    let value = bytes
        .get(*position..end)
        .ok_or(Error::Invalid("PES optional-field length"))?;
    *position = end;
    Ok(value)
}

pub(crate) fn timestamp(bytes: &[u8], prefix: u8) -> Result<u64> {
    if bytes.len() != 5
        || bytes[0] >> 4 != prefix
        || bytes[0] & 1 == 0
        || bytes[2] & 1 == 0
        || bytes[4] & 1 == 0
    {
        return Err(Error::Invalid(TIMESTAMP_MARKERS));
    }
    Ok(timestamp_bits(bytes))
}
/// The caller independently checks the five-byte field's applicability.
pub(crate) fn timestamp_bits(bytes: &[u8]) -> u64 {
    (u64::from(bytes[0] & 0x0e) << 29)
        | (u64::from(bytes[1]) << 22)
        | (u64::from(bytes[2] & 0xfe) << 14)
        | (u64::from(bytes[3]) << 7)
        | u64::from(bytes[4] >> 1)
}

/// Whether the three marker bits of a five-byte timestamp field are set.
pub(crate) fn timestamp_markers(bytes: &[u8]) -> bool {
    bytes[0] & 1 != 0 && bytes[2] & 1 != 0 && bytes[4] & 1 != 0
}

/// Parse a complete timestamp-only header without stepping its three stages.
/// Refusal leaves the caller free to use the ordinary parser and diagnostics.
pub(crate) fn parse_timed_header(
    bytes: &[u8],
    maximum: usize,
    work: &WorkBudget,
) -> Option<(PesHeader, Option<usize>)> {
    let prefix = bytes.first_chunk::<9>()?;
    if prefix[..3] != START_CODE_PREFIX
        || prefix[6] & 0xf0 != 0x80
        || !matches!((prefix[7], prefix[8]), (0x80, 5) | (0xc0, 10))
    {
        return None;
    }
    let used = 9 + usize::from(prefix[8]);
    if used > maximum || work.remaining() < used as u64 + 3 {
        return None;
    }
    let length = u16::from_be_bytes([prefix[4], prefix[5]]);
    let declared = declared_total(length);
    if declared.is_some_and(|total| total < used || total > maximum) {
        return None;
    }
    let bytes = bytes.get(..used)?;
    let timing = prefix[7] >> 6;
    let pts_raw33 = Some(timestamp(&bytes[9..14], timing).ok()?);
    let dts_raw33 = if timing == 3 {
        Some(timestamp(&bytes[14..19], 1).ok()?)
    } else {
        None
    };
    Some((
        PesHeader {
            stream_id: prefix[3],
            declared_packet_length: length,
            pts_raw33,
            dts_raw33,
            data_alignment_indicator: prefix[6] & 4 != 0,
            priority: prefix[6] & 8 != 0,
            raw: HeaderBytes::inline(bytes)?,
        },
        declared,
    ))
}

pub(crate) fn parse_header(budget: &Budget, bytes: &[u8]) -> Result<PesHeader> {
    let used = bytes.len();
    if used < 9 || bytes[6] & 0xc0 != 0x80 || used != 9 + usize::from(bytes[8]) {
        return Err(Error::Invalid("PES optional-header prefix"));
    }
    if bytes[6] & 0x30 != 0 {
        return Err(Error::Unsupported("scrambled PES"));
    }
    let flags = bytes[7];
    let timing = flags >> 6;
    if timing == 1 {
        return Err(Error::Invalid(FORBIDDEN_TIME_FLAGS));
    }
    let mut position = 9;
    let pts_raw33 = if timing >= 2 {
        Some(timestamp(take(bytes, &mut position, 5)?, timing)?)
    } else {
        None
    };
    let dts_raw33 = if timing == 3 {
        Some(timestamp(take(bytes, &mut position, 5)?, 1)?)
    } else {
        None
    };
    if flags & 32 != 0 {
        let field = take(bytes, &mut position, 6)?;
        let extension = (u16::from(field[4] & 3) << 7) | u16::from(field[5] >> 1);
        if field[0] & 4 == 0
            || field[2] & 4 == 0
            || field[4] & 4 == 0
            || field[5] & 1 == 0
            || extension > 299
        {
            return Err(Error::Invalid("ESCR markers/extension"));
        }
    }
    if flags & 16 != 0 {
        let field = take(bytes, &mut position, 3)?;
        if field[0] & 128 == 0 || field[2] & 1 == 0 {
            return Err(Error::Invalid("ES rate markers"));
        }
    }
    if flags & 8 != 0 {
        take(bytes, &mut position, 1)?;
    }
    if flags & 4 != 0 && take(bytes, &mut position, 1)?[0] & 128 == 0 {
        return Err(Error::Invalid("copy-info marker"));
    }
    if flags & 2 != 0 {
        take(bytes, &mut position, 2)?;
    }
    if flags & 1 != 0 {
        let ext = take(bytes, &mut position, 1)?[0];
        if ext & 0x0e != 14 {
            return Err(Error::Invalid("PES extension reserved bits"));
        }
        if ext & 128 != 0 {
            take(bytes, &mut position, 16)?;
        }
        if ext & 64 != 0 {
            let size = usize::from(take(bytes, &mut position, 1)?[0]);
            take(bytes, &mut position, size)?;
        }
        if ext & 32 != 0 {
            let field = take(bytes, &mut position, 2)?;
            if field[0] & 128 == 0 || field[1] & 128 == 0 {
                return Err(Error::Invalid("PES sequence markers"));
            }
        }
        if ext & 16 != 0 && take(bytes, &mut position, 2)?[0] & 0xc0 != 0x40 {
            return Err(Error::Invalid("P-STD prefix"));
        }
        if ext & 1 != 0 {
            let length = take(bytes, &mut position, 1)?[0];
            if length & 128 == 0 {
                return Err(Error::Invalid("PES extension-2 marker"));
            }
            let field = take(bytes, &mut position, usize::from(length & 127))?;
            if let Some(first) = field.first() {
                if first & 128 != 0 && first & 1 == 0 {
                    if field.len() < 6 {
                        return Err(Error::Invalid("PES TREF length"));
                    }
                    // Reserved prefix is retained; validate the three marker bits.
                    let tref = &field[1..6];
                    if tref[0] & 1 == 0 || tref[2] & 1 == 0 || tref[4] & 1 == 0 {
                        return Err(Error::Invalid("PES TREF markers"));
                    }
                }
            } else {
                return Err(Error::Invalid("empty PES extension-2"));
            }
        }
    }
    if bytes[position..].iter().any(|byte| *byte != 255) {
        return Err(Error::Invalid("PES header stuffing"));
    }
    let raw = match HeaderBytes::inline(bytes) {
        Some(raw) => raw,
        None => HeaderBytes::Extended(Bytes::copy_from_slice(budget, bytes)?),
    };
    Ok(PesHeader {
        stream_id: bytes[3],
        declared_packet_length: u16::from_be_bytes([bytes[4], bytes[5]]),
        pts_raw33,
        dts_raw33,
        data_alignment_indicator: bytes[6] & 4 != 0,
        priority: bytes[6] & 8 != 0,
        raw,
    })
}

#[cfg(test)]
mod timed_header_tests {
    use super::*;
    use crate::pes::HEADER_MAX;
    use crate::pes::PesAssembler;
    use crate::{AssemblyStep, ParseLimits, SourceEpochs, SourceRange};
    use std::sync::atomic::AtomicBool;
    use triergon_core::SourceId;

    fn stamp(raw: u64, prefix: u8) -> [u8; 5] {
        [
            (prefix << 4) | u8::try_from((raw >> 29) & 0x0e).unwrap() | 1,
            ((raw >> 22) & 255).try_into().unwrap(),
            u8::try_from((raw >> 14) & 0xfe).unwrap() | 1,
            ((raw >> 7) & 255).try_into().unwrap(),
            u8::try_from((raw << 1) & 0xfe).unwrap() | 1,
        ]
    }

    fn header(pts: u64, dts: Option<u64>, control: u8) -> ([u8; HEADER_MAX], usize) {
        let mut raw = [0; HEADER_MAX];
        let (timing, used) = if dts.is_some() { (3, 19) } else { (2, 14) };
        raw[..9].copy_from_slice(&[
            0,
            0,
            1,
            0xe0,
            0,
            0,
            control,
            timing << 6,
            u8::try_from(used - 9).unwrap(),
        ]);
        raw[9..14].copy_from_slice(&stamp(pts, timing));
        if let Some(dts) = dts {
            raw[14..19].copy_from_slice(&stamp(dts, 1));
        }
        (raw, used)
    }

    #[test]
    fn complete_timestamps_match_general_headers_and_keep_admission_bounds() {
        let pool = Budget::new(4096).unwrap();
        for pts in [0, 1, 0x0001_0000_0011, (1 << 33) - 1] {
            for dts in [None, Some(0), Some((1 << 33) - 1)] {
                for control in 0x80..=0x8f {
                    let (mut raw, used) = header(pts, dts, control);
                    for length in [0, u16::try_from(used - 6).unwrap(), u16::MAX] {
                        raw[4..6].copy_from_slice(&length.to_be_bytes());
                        let work = WorkBudget::new(used as u64 + 3);
                        let (fast, total) =
                            parse_timed_header(&raw[..used], 1 << 20, &work).unwrap();
                        let slow = parse_header(&pool, &raw[..used]).unwrap();
                        assert_eq!(format!("{fast:?}"), format!("{slow:?}"));
                        assert_eq!(fast.pts_raw33, Some(pts));
                        assert_eq!(fast.dts_raw33, dts);
                        assert_eq!(total, (length != 0).then_some(usize::from(length) + 6));
                        assert_eq!(work.spent(), 0);
                        let too_small = if length == 0 {
                            used - 1
                        } else {
                            usize::from(length) + 5
                        };
                        assert!(parse_timed_header(&raw[..used], too_small, &work).is_none());
                        for units in [0, used as u64 + 2] {
                            assert!(
                                parse_timed_header(&raw[..used], 1 << 20, &WorkBudget::new(units))
                                    .is_none()
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn invalid_and_incomplete_timestamps_fall_back_to_the_general_parser() {
        let pool = Budget::new(4096).unwrap();
        for dts in [None, Some((1 << 33) - 1)] {
            let (raw, used) = header(0x0001_0000_0011, dts, 0x84);
            let work = WorkBudget::new(4096);
            for length in 0..used {
                assert!(parse_timed_header(&raw[..length], 1 << 20, &work).is_none());
            }
            for at in std::iter::once(6).chain(9..used) {
                for bit in 0..8 {
                    let mut changed = raw;
                    changed[at] ^= 1 << bit;
                    let fast = parse_timed_header(&changed[..used], 1 << 20, &work);
                    match parse_header(&pool, &changed[..used]) {
                        Ok(slow) => {
                            assert_eq!(format!("{:?}", fast.unwrap().0), format!("{slow:?}"));
                        }
                        Err(_) => assert!(fast.is_none()),
                    }
                }
            }
            for at in [0, 1, 2, 7, 8] {
                let mut changed = raw;
                changed[at] ^= 1;
                assert!(parse_timed_header(&changed[..used], 1 << 20, &work).is_none());
            }
            let mut short = raw;
            short[4..6].copy_from_slice(&u16::try_from(used - 7).unwrap().to_be_bytes());
            assert!(parse_timed_header(&short[..used], 1 << 20, &work).is_none());
        }
        let (mut raw, used) = header(17, None, 0x84);
        raw[8] += 1;
        raw[used] = 0xff;
        assert!(parse_header(&pool, &raw[..used + 1]).is_ok());
        assert!(parse_timed_header(&raw[..used + 1], 1 << 20, &WorkBudget::new(4096)).is_none());
    }

    #[test]
    fn extended_header_retains_every_byte_after_a_pressure_retry() {
        let pool = Budget::new(4096).unwrap();
        let source = SourceId(1);
        let mut raw = [0xff; HEADER_MAX + 1];
        let length = u16::try_from(raw.len() - 6).unwrap().to_be_bytes();
        raw[..9].copy_from_slice(&[0, 0, 1, 0xe0, length[0], length[1], 0x80, 0, 255]);
        let mut assembler = PesAssembler::new(
            256,
            true,
            pool.clone(),
            ParseLimits::default(),
            SourceEpochs::default(),
        )
        .unwrap();
        assembler
            .push(
                Bytes::copy_from_slice(&pool, &raw).unwrap(),
                true,
                source,
                0,
            )
            .unwrap();
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            assembler.poll(&mut WorkBudget::new(HEADER_MAX as u64 + 2), &cancel),
            Ok(AssemblyStep::Yield)
        ));
        assert_eq!(assembler.partial_header(), &raw[..HEADER_MAX]);
        let pressure = pool.reserve(pool.available()).unwrap();
        let mut work = WorkBudget::new(1);
        assert!(matches!(
            assembler.poll(&mut work, &cancel),
            Err(Error::Backpressure { .. })
        ));
        assert!(assembler.blocked_growth_floor().is_some());
        assert!(matches!(
            assembler.poll(&mut WorkBudget::new(1), &cancel),
            Err(Error::Backpressure { .. })
        ));
        assert_eq!(assembler.partial_header(), &raw[..HEADER_MAX]);
        drop(pressure);
        let AssemblyStep::Output(pes) = assembler.poll(&mut WorkBudget::new(2), &cancel).unwrap()
        else {
            panic!("expected the completed PES");
        };
        assert_eq!(pes.header.as_bytes(), &raw[..HEADER_MAX]);
        assert_eq!(pes.payload().next(), Some(&raw[HEADER_MAX..]));
        assert_eq!(
            pes.header_source_ranges.as_slice(),
            &[SourceRange {
                entity: source,
                offset: 0,
                bytes: HEADER_MAX,
            }]
        );
        assert!(assembler.blocked_growth_floor().is_none());
    }
}
