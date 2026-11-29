//! FLAC stream configuration and frame headers (RFC 9639).
//!
//! The canonical decoder configuration is the native stream header: the `fLaC` marker
//! followed by metadata blocks, of which the first is STREAMINFO. Matroska CodecPrivate
//! holds exactly that; [`canonical_configuration`] rebuilds it from an ISO BMFF `dfLa`
//! box payload and from the first packet of an Ogg FLAC stream. [`FlacFrameHeader`]
//! reads and checks a frame header.
use crate::canonical::replace;
use triergon_bitstream::crc::Crc8;
use triergon_core::{BudgetVec, Error, Result};

/// Metadata block type of STREAMINFO.
pub const STREAMINFO: u8 = 0;
/// Metadata block type of VORBIS_COMMENT.
pub const VORBIS_COMMENT: u8 = 4;

/// The STREAMINFO metadata block (RFC 9639 section 8.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlacStreamInfo {
    /// Smallest block of the stream, in inter-channel samples.
    pub min_block_size: u16,
    /// Largest block of the stream, in inter-channel samples.
    pub max_block_size: u16,
    /// Smallest frame of the stream in bytes; 0 when unknown.
    pub min_frame_size: u32,
    /// Largest frame of the stream in bytes; 0 when unknown.
    pub max_frame_size: u32,
    /// Sample rate in Hz, a 20-bit field.
    pub sample_rate: u32,
    /// Channels, 1 to 8.
    pub channels: u8,
    /// Bits per sample, 4 to 32.
    pub bits_per_sample: u8,
    /// Inter-channel samples in the stream; 0 when unknown.
    pub total_samples: u64,
    /// MD5 of the unencoded audio; all zero when unknown.
    pub md5: [u8; 16],
}

impl FlacStreamInfo {
    /// Size of the block body.
    pub const BYTES: usize = 34;

    /// Parses a STREAMINFO block body. Fails when `body` is shorter than
    /// [`Self::BYTES`], codes fewer than 4 bits per sample, or has a minimum block size
    /// above its maximum.
    pub fn parse(body: &[u8]) -> Result<FlacStreamInfo> {
        let b = body.get(..Self::BYTES).ok_or(Error::Truncated)?;
        let be24 = |at: usize| u32::from_be_bytes([0, b[at], b[at + 1], b[at + 2]]);
        let packed = u64::from_be_bytes([b[10], b[11], b[12], b[13], b[14], b[15], b[16], b[17]]);
        let info = FlacStreamInfo {
            min_block_size: u16::from_be_bytes([b[0], b[1]]),
            max_block_size: u16::from_be_bytes([b[2], b[3]]),
            min_frame_size: be24(4),
            max_frame_size: be24(7),
            sample_rate: (packed >> 44) as u32,
            channels: ((packed >> 41) & 7) as u8 + 1,
            bits_per_sample: ((packed >> 36) & 31) as u8 + 1,
            total_samples: packed & ((1 << 36) - 1),
            md5: b[18..34].try_into().map_err(|_| Error::Truncated)?,
        };
        if info.bits_per_sample < 4 {
            return Err(Error::Invalid("FLAC bits per sample"));
        }
        // RFC 9639 wants both block sizes at least 16, except in a final block; FFmpeg
        // accepts smaller ones too, so only an inverted pair is refused.
        if info.min_block_size > info.max_block_size {
            return Err(Error::Invalid("FLAC block size range"));
        }
        Ok(info)
    }
}

/// One metadata block of a configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlacMetadataBlock<'a> {
    /// Block type, 0 to 127, such as [`STREAMINFO`] and [`VORBIS_COMMENT`].
    pub kind: u8,
    last: bool,
    /// The block's data, without its four-byte header.
    pub body: &'a [u8],
}

/// The metadata blocks after an `fLaC` marker, in order, ending at the block marked
/// last or at the end of `bytes`. Fails when `bytes` does not start with the marker.
/// The iterator yields one error and then ends when `bytes` stops inside a block header
/// or body.
pub fn metadata_blocks(
    bytes: &[u8],
) -> Result<impl Iterator<Item = Result<FlacMetadataBlock<'_>>>> {
    let mut rest = bytes
        .strip_prefix(MARKER)
        .ok_or(Error::Invalid("FLAC marker"))?;
    Ok(core::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        Some(
            read_metadata_block(std::mem::take(&mut rest)).map(|(block, remaining)| {
                if !block.last {
                    rest = remaining;
                }
                block
            }),
        )
    }))
}

fn read_metadata_block(bytes: &[u8]) -> Result<(FlacMetadataBlock<'_>, &[u8])> {
    let (header, rest) = bytes.split_first_chunk::<4>().ok_or(Error::Truncated)?;
    let length = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
    let (body, remaining) = rest.split_at_checked(length).ok_or(Error::Truncated)?;
    Ok((
        FlacMetadataBlock {
            kind: header[0] & 0x7f,
            last: header[0] & 0x80 != 0,
            body,
        },
        remaining,
    ))
}

/// The STREAMINFO of a canonical configuration: its first metadata block. Fails when
/// `configuration` does not start with the `fLaC` marker, or its first metadata block
/// is missing, incomplete, not STREAMINFO or one [`FlacStreamInfo::parse`] refuses.
pub fn stream_info(configuration: &[u8]) -> Result<FlacStreamInfo> {
    let blocks = configuration
        .strip_prefix(MARKER)
        .ok_or(Error::Invalid("FLAC marker"))?;
    stream_info_blocks(blocks)
}

fn stream_info_blocks(blocks: &[u8]) -> Result<FlacStreamInfo> {
    let (first, _) = read_metadata_block(blocks)?;
    if first.kind != STREAMINFO {
        return Err(Error::Invalid(
            "FLAC first metadata block is not STREAMINFO",
        ));
    }
    FlacStreamInfo::parse(first.body)
}

/// The marker a native FLAC stream, and its canonical configuration, starts with.
const MARKER: &[u8; 4] = b"fLaC";

/// The metadata blocks of an ISO BMFF `dfLa` box payload (version, flags, then blocks).
fn dfla_blocks(payload: &[u8]) -> Result<&[u8]> {
    let (header, blocks) = payload.split_at_checked(4).ok_or(Error::Truncated)?;
    if header[0] != 0 {
        return Err(Error::Unsupported("dfLa version"));
    }
    Ok(blocks)
}

/// The native STREAMINFO header and following header-packet count in the first
/// packet of an Ogg FLAC stream (RFC 9639 §10.1). The native bytes include the
/// `fLaC` marker and the metadata block header. A count of zero is unspecified.
/// The packet must have the version-one mapping prefix and exactly one 34-byte
/// STREAMINFO body. The body may then be parsed by [`stream_info`].
pub fn ogg_stream_header(packet: &[u8]) -> Result<(&[u8], u16)> {
    let rest = packet
        .strip_prefix(b"\x7fFLAC")
        .ok_or(Error::Invalid("Ogg FLAC mapping header"))?;
    let (header, native) = rest.split_first_chunk::<4>().ok_or(Error::Truncated)?;
    if header[0] != 1 {
        return Err(Error::Unsupported("Ogg FLAC mapping version"));
    }
    if native.len() != 8 + FlacStreamInfo::BYTES
        || !native.starts_with(MARKER)
        || native[4] & 0x7f != STREAMINFO
        || native[5..8] != [0, 0, FlacStreamInfo::BYTES as u8]
    {
        return Err(Error::Invalid("Ogg FLAC STREAMINFO"));
    }
    Ok((native, u16::from_be_bytes([header[2], header[3]])))
}

/// Writes the canonical configuration of `configuration` to `out`: a native stream
/// header or Matroska CodecPrivate as it is, an ISO BMFF `dfLa` box payload behind the
/// `fLaC` marker, or the native header inside the first packet of an Ogg FLAC stream.
/// A stream that starts at a frame header carries none; `out` stays empty and the
/// frames describe themselves.
///
/// Fails when the first metadata block is not a complete STREAMINFO, the `dfLa` or Ogg
/// mapping version is not supported, or the budget of `out` refuses the bytes.
/// An error leaves the previous configuration in `out`.
pub fn canonical_configuration(configuration: &[u8], out: &mut BudgetVec<u8>) -> Result<()> {
    if configuration.is_empty() {
        out.clear();
        return Ok(());
    }
    if configuration.starts_with(MARKER) {
        stream_info(configuration)?;
        return replace(out, &[configuration]);
    }
    if configuration.starts_with(b"\x7fFLAC") {
        let (native, _) = ogg_stream_header(configuration)?;
        stream_info(native)?;
        return replace(out, &[native]);
    }
    let blocks = dfla_blocks(configuration)?;
    stream_info_blocks(blocks)?;
    replace(out, &[MARKER, blocks])
}

/// How the block sizes of a stream vary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlacBlocking {
    /// The coded number counts frames.
    Fixed,
    /// The coded number counts samples.
    Variable,
}

/// How a frame codes its channels (RFC 9639 section 9.1.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlacChannelAssignment {
    /// 1 to 8 channels, each coded on its own.
    Independent(u8),
    /// Left and side (left minus right).
    LeftSide,
    /// Side and right.
    SideRight,
    /// Mid (the average, rounded down) and side.
    MidSide,
}

impl FlacChannelAssignment {
    /// Channels the frame codes.
    pub fn channels(self) -> u8 {
        match self {
            FlacChannelAssignment::Independent(count) => count,
            _ => 2,
        }
    }
}

/// A frame header (RFC 9639 section 9.1) with its CRC-8 checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlacFrameHeader {
    /// The blocking strategy, which says what `number` counts.
    pub blocking: FlacBlocking,
    /// Inter-channel samples in the frame, 1 to 65536.
    pub block_size: u32,
    /// Sample rate in Hz; `None` when the header defers to STREAMINFO.
    pub sample_rate: Option<u32>,
    /// How the frame codes its channels, and how many.
    pub channels: FlacChannelAssignment,
    /// Bits per sample; `None` when the header defers to STREAMINFO.
    pub bits_per_sample: Option<u8>,
    /// Frame number (fixed blocking) or first sample number (variable blocking).
    pub number: u64,
    /// Header bytes including the CRC-8.
    pub len: usize,
}

impl FlacFrameHeader {
    #[cfg(test)]
    fn first_sample(&self, max_block_size: u16) -> Option<u64> {
        match self.blocking {
            FlacBlocking::Variable => Some(self.number),
            FlacBlocking::Fixed => self.number.checked_mul(u64::from(max_block_size)),
        }
    }

    /// Parses the header at the start of `bytes`. `Err(Truncated)` asks for more bytes;
    /// any other error means no valid header starts here.
    pub fn parse(bytes: &[u8]) -> Result<FlacFrameHeader> {
        let fixed = bytes.get(..4).ok_or(Error::Truncated)?;
        if fixed[0] != 0xff || fixed[1] & 0xfe != 0xf8 {
            return Err(Error::Invalid("FLAC frame sync"));
        }
        let blocking = if fixed[1] & 1 == 0 {
            FlacBlocking::Fixed
        } else {
            FlacBlocking::Variable
        };
        let size_code = fixed[2] >> 4;
        let rate_code = fixed[2] & 15;
        let channels = match fixed[3] >> 4 {
            code @ 0..=7 => FlacChannelAssignment::Independent(code + 1),
            8 => FlacChannelAssignment::LeftSide,
            9 => FlacChannelAssignment::SideRight,
            10 => FlacChannelAssignment::MidSide,
            _ => return Err(Error::Invalid("FLAC reserved channel assignment")),
        };
        let depth_code = (fixed[3] >> 1) & 7;
        if size_code == 0 {
            return Err(Error::Invalid("FLAC reserved block size"));
        }
        if rate_code == 15 {
            return Err(Error::Invalid("FLAC invalid sample rate code"));
        }
        if depth_code == 3 {
            return Err(Error::Invalid("FLAC reserved sample size"));
        }
        if fixed[3] & 1 != 0 {
            return Err(Error::Invalid("FLAC reserved header bit"));
        }
        // Coded number: UTF-8-like, up to 7 bytes and 36 bits.
        let mut at = 4;
        let lead = *bytes.get(at).ok_or(Error::Truncated)?;
        at += 1;
        let extra = lead.leading_ones() as usize;
        let (mut number, extra) = match extra {
            0 => (u64::from(lead), 0),
            1 => return Err(Error::Invalid("FLAC coded number")),
            2..=7 => (u64::from(lead) & ((1 << (7 - extra)) - 1), extra - 1),
            _ => return Err(Error::Invalid("FLAC coded number")),
        };
        for _ in 0..extra {
            let byte = *bytes.get(at).ok_or(Error::Truncated)?;
            at += 1;
            if byte & 0xc0 != 0x80 {
                return Err(Error::Invalid("FLAC coded number"));
            }
            number = (number << 6) | u64::from(byte & 0x3f);
        }
        if blocking == FlacBlocking::Fixed && number >= 1 << 31 {
            return Err(Error::Invalid("FLAC frame number"));
        }
        let mut take = |count: usize| -> Result<u32> {
            let field = bytes.get(at..at + count).ok_or(Error::Truncated)?;
            at += count;
            Ok(field.iter().fold(0, |v, &b| (v << 8) | u32::from(b)))
        };
        let block_size = match size_code {
            1 => 192,
            2..=5 => 576 << (size_code - 2),
            6 => take(1)? + 1,
            7 => take(2)? + 1,
            _ => 256 << (size_code - 8),
        };
        let sample_rate = match rate_code {
            0 => None,
            1 => Some(88_200),
            2 => Some(176_400),
            3 => Some(192_000),
            4 => Some(8_000),
            5 => Some(16_000),
            6 => Some(22_050),
            7 => Some(24_000),
            8 => Some(32_000),
            9 => Some(44_100),
            10 => Some(48_000),
            11 => Some(96_000),
            12 => Some(take(1)? * 1000),
            13 => Some(take(2)?),
            _ => Some(take(2)? * 10),
        };
        let bits_per_sample = match depth_code {
            0 => None,
            1 => Some(8),
            2 => Some(12),
            4 => Some(16),
            5 => Some(20),
            6 => Some(24),
            _ => Some(32),
        };
        let crc = *bytes.get(at).ok_or(Error::Truncated)?;
        if Crc8::of(&bytes[..at]) != crc {
            return Err(Error::Invalid("FLAC frame header CRC"));
        }
        Ok(FlacFrameHeader {
            blocking,
            block_size,
            sample_rate,
            channels,
            bits_per_sample,
            number,
            len: at + 1,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_dfla_leaves_the_previous_configuration() {
        let pool = triergon_core::Budget::new(1024).unwrap();
        let mut output = BudgetVec::new(&pool);
        output.try_extend_from_slice(b"previous").unwrap();
        let empty_first_block = [0, 0, 0, 0, 0x80, 0, 0, 0];
        assert_eq!(
            canonical_configuration(&empty_first_block, &mut output),
            Err(Error::Truncated)
        );
        assert_eq!(&*output, b"previous");
    }

    fn streaminfo() -> [u8; 34] {
        let mut b = [0u8; 34];
        b[..4].copy_from_slice(&[0x10, 0, 0x10, 0]);
        // 44100 Hz, 2 channels, 16 bits, 1000 samples.
        let packed: u64 = (44100 << 44) + (1 << 41) + (15 << 36) + 1000;
        b[10..18].copy_from_slice(&packed.to_be_bytes());
        b
    }

    #[test]
    fn configurations_from_every_carrier_agree() {
        let mut native = b"fLaC\x80\0\0\x22".to_vec();
        native.extend_from_slice(&streaminfo());
        let info = stream_info(&native).unwrap();
        assert_eq!(
            (info.sample_rate, info.channels, info.bits_per_sample),
            (44100, 2, 16)
        );
        assert_eq!((info.max_block_size, info.total_samples), (4096, 1000));

        let budget = triergon_core::Budget::new(1 << 16).unwrap();
        let mut out = BudgetVec::new(&budget);
        canonical_configuration(&native, &mut out).unwrap();
        assert_eq!(out.as_slice(), native);

        let mut dfla = vec![0, 0, 0, 0];
        dfla.extend_from_slice(&native[4..]);
        canonical_configuration(&dfla, &mut out).unwrap();
        assert_eq!(out.as_slice(), native);

        let mut ogg = b"\x7fFLAC\x01\x00\x00\x01".to_vec();
        ogg.extend_from_slice(&native);
        canonical_configuration(&ogg, &mut out).unwrap();
        assert_eq!(out.as_slice(), native);
    }

    #[test]
    fn an_ogg_flac_identification_packet_has_exactly_one_streaminfo_block() {
        let pool = triergon_core::Budget::new(1024).unwrap();
        let mut output = BudgetVec::new(&pool);
        output.try_extend_from_slice(b"previous").unwrap();
        let mut packet = b"\x7fFLAC\x01\x00\x00\x00fLaC\x80\0\0\x22".to_vec();
        packet.extend_from_slice(&streaminfo());
        packet.push(0);
        assert_eq!(
            canonical_configuration(&packet, &mut output),
            Err(Error::Invalid("Ogg FLAC STREAMINFO"))
        );
        assert_eq!(&*output, b"previous");
    }

    #[test]
    fn a_stream_without_a_header_keeps_an_empty_configuration() {
        let budget = triergon_core::Budget::new(1 << 16).unwrap();
        let mut out = BudgetVec::try_filled(&budget, 1, 3).unwrap();
        canonical_configuration(&[], &mut out).unwrap();
        assert!(out.is_empty());
        assert!(canonical_configuration(b"fLa", &mut out).is_err());
    }

    #[test]
    fn frame_headers_check_their_crc() {
        // Fixed blocking, 4096 samples, 44.1 kHz, stereo, 16 bits, frame 0.
        let mut header = vec![0xff, 0xf8, 0xc9, 0x18, 0x00];
        header.push(Crc8::of(&header));
        let parsed = FlacFrameHeader::parse(&header).unwrap();
        assert_eq!(parsed.block_size, 4096);
        assert_eq!(parsed.sample_rate, Some(44100));
        assert_eq!(parsed.channels, FlacChannelAssignment::Independent(2));
        assert_eq!(parsed.bits_per_sample, Some(16));
        assert_eq!(parsed.len, 6);
        header[5] ^= 1;
        assert!(FlacFrameHeader::parse(&header).is_err());
        // Variable blocking, explicit 16-bit block size, two-byte coded number.
        let mut header = vec![0xff, 0xf9, 0x79, 0x08, 0xc2, 0x80, 0x01, 0x00];
        header.push(Crc8::of(&header));
        let parsed = FlacFrameHeader::parse(&header).unwrap();
        assert_eq!((parsed.number, parsed.block_size), (128, 257));
        assert_eq!(parsed.first_sample(4096), Some(128));
        assert!(matches!(
            FlacFrameHeader::parse(&header[..5]),
            Err(Error::Truncated)
        ));
    }
}
