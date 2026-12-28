//! Opus identification header and packet durations.
//!
//! [`OpusHead`] is the identification header of RFC 7845 section 5.1, which Ogg carries as
//! its first packet and Matroska as CodecPrivate; ISO BMFF carries the same fields
//! big-endian in a `dOps` box ([`OpusHead::from_dops`]). [`packet_samples`] reads the
//! duration of a packet from its TOC (RFC 6716 section 3.1).
use crate::canonical::replace;
use triergon_core::{BudgetVec, Error, Result};

/// Opus decodes at 48 kHz whatever the input rate was.
pub const SAMPLE_RATE: u32 = 48_000;

/// Decoder parameters from an Opus identification header. Writing the header
/// also preserves the encoder's informational input sample rate.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct OpusHead {
    version: u8,
    /// Output channels, 1 to 255; 1 or 2 with mapping family 0.
    pub channels: u8,
    /// Samples at 48 kHz to discard from the start of the decoded stream.
    pub pre_skip: u16,
    input_sample_rate: u32,
    /// Output gain in Q7.8 dB.
    pub output_gain: i16,
    /// Channel mapping family: 0 for mono or stereo in one stream, 1 for the
    /// Vorbis channel order, 255 for channels without a defined meaning.
    pub mapping_family: u8,
    /// Opus streams in each packet, at least 1; 1 with mapping family 0.
    pub streams: u8,
    /// How many of the streams are coupled (stereo), at most `streams`.
    pub coupled_streams: u8,
    mapping: [u8; 255],
}

impl core::fmt::Debug for OpusHead {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OpusHead")
            .field("version", &self.version)
            .field("channels", &self.channels)
            .field("pre_skip", &self.pre_skip)
            .field("input_sample_rate", &self.input_sample_rate)
            .field("output_gain", &self.output_gain)
            .field("mapping_family", &self.mapping_family)
            .field("streams", &self.streams)
            .field("coupled_streams", &self.coupled_streams)
            .field("mapping", &self.mapping())
            .finish()
    }
}

impl OpusHead {
    /// Parses an `OpusHead` packet (RFC 7845 section 5.1). Bytes after the mapping table
    /// are ignored, as the specification requires of a version 0 header. Fails when the
    /// magic is missing, the packet ends before a field or the mapping table, the
    /// version is above 15, the channel count is 0 or, in family 0, above 2, or the
    /// stream counts or a mapping index are out of range; `Unsupported` for mapping
    /// family 3, whose header holds a demixing matrix instead of a mapping table.
    pub fn parse(bytes: &[u8]) -> Result<OpusHead> {
        let body = bytes
            .strip_prefix(b"OpusHead")
            .ok_or(Error::Invalid("Opus identification header magic"))?;
        Self::parse_fields::<false>(body)
    }

    /// Parses the payload of an ISO BMFF `dOps` box (Opus in ISO BMFF, section 4.3.2):
    /// the same fields, big-endian, without the magic. Fails when the box version is
    /// not 0, and as [`parse`](Self::parse) for the fields.
    pub fn from_dops(bytes: &[u8]) -> Result<OpusHead> {
        match bytes.first() {
            Some(0) => Self::parse_fields::<true>(bytes),
            Some(_) => Err(Error::Unsupported("dOps version")),
            None => Err(Error::Truncated),
        }
    }

    fn parse_fields<const BIG_ENDIAN: bool>(bytes: &[u8]) -> Result<Self> {
        let (header, table) = bytes.split_first_chunk::<11>().ok_or(Error::Truncated)?;
        let [
            version,
            channels,
            skip0,
            skip1,
            rate0,
            rate1,
            rate2,
            rate3,
            gain0,
            gain1,
            family,
        ] = *header;
        let (version, pre_skip, input_sample_rate, output_gain) = if BIG_ENDIAN {
            // The identification header version a dOps box describes is 1.
            (
                1,
                u16::from_be_bytes([skip0, skip1]),
                u32::from_be_bytes([rate0, rate1, rate2, rate3]),
                i16::from_be_bytes([gain0, gain1]),
            )
        } else {
            (
                version,
                u16::from_le_bytes([skip0, skip1]),
                u32::from_le_bytes([rate0, rate1, rate2, rate3]),
                i16::from_le_bytes([gain0, gain1]),
            )
        };
        Self::finish(
            version,
            channels,
            pre_skip,
            input_sample_rate,
            output_gain,
            family,
            table,
        )
    }

    fn finish(
        version: u8,
        channels: u8,
        pre_skip: u16,
        input_sample_rate: u32,
        output_gain: i16,
        mapping_family: u8,
        table: &[u8],
    ) -> Result<OpusHead> {
        // RFC 7845: major version 0 (values 0-15) is the only one a decoder may accept.
        if version > 15 {
            return Err(Error::Unsupported("Opus identification header version"));
        }
        if channels == 0 {
            return Err(Error::Invalid("Opus channel count"));
        }
        // RFC 8486 section 3.2: a demixing matrix takes the place of the mapping table.
        if mapping_family == 3 {
            return Err(Error::Unsupported("Opus projection mapping table"));
        }
        let mut mapping = [0u8; 255];
        let (streams, coupled_streams) = if mapping_family == 0 {
            if channels > 2 {
                return Err(Error::Invalid("Opus family 0 channel count"));
            }
            mapping[0] = 0;
            mapping[1] = 1;
            (1, channels - 1)
        } else {
            let streams = *table.first().ok_or(Error::Truncated)?;
            let coupled = *table.get(1).ok_or(Error::Truncated)?;
            if streams == 0 || coupled > streams || u16::from(streams) + u16::from(coupled) > 255 {
                return Err(Error::Invalid("Opus stream counts"));
            }
            let table = table
                .get(2..2 + usize::from(channels))
                .ok_or(Error::Truncated)?;
            for (slot, &index) in mapping.iter_mut().zip(table) {
                if index != 255 && u16::from(index) >= u16::from(streams) + u16::from(coupled) {
                    return Err(Error::Invalid("Opus channel mapping index"));
                }
                *slot = index;
            }
            (streams, coupled)
        };
        Ok(OpusHead {
            version,
            channels,
            pre_skip,
            input_sample_rate,
            output_gain,
            mapping_family,
            streams,
            coupled_streams,
            mapping,
        })
    }

    /// For each output channel, the decoded stream channel it takes (255: silence).
    /// Index `i < 2 * coupled_streams` is channel `i % 2` of coupled stream `i / 2`; a
    /// later index is the mono stream `i - coupled_streams`.
    pub fn mapping(&self) -> &[u8] {
        &self.mapping[..usize::from(self.channels)]
    }

    /// Bytes of the longest `OpusHead` packet: 21 header bytes and 255 mapping entries.
    pub const MAX_BYTES: usize = 21 + 255;

    /// Writes the header as an `OpusHead` packet, the canonical configuration the decoder
    /// takes, to the start of `out`; returns its length.
    pub fn write(&self, out: &mut [u8; Self::MAX_BYTES]) -> usize {
        out[..8].copy_from_slice(b"OpusHead");
        out[8] = self.version;
        out[9] = self.channels;
        out[10..12].copy_from_slice(&self.pre_skip.to_le_bytes());
        out[12..16].copy_from_slice(&self.input_sample_rate.to_le_bytes());
        out[16..18].copy_from_slice(&self.output_gain.to_le_bytes());
        out[18] = self.mapping_family;
        if self.mapping_family == 0 {
            return 19;
        }
        let mapping = self.mapping();
        out[19] = self.streams;
        out[20] = self.coupled_streams;
        out[21..21 + mapping.len()].copy_from_slice(mapping);
        21 + mapping.len()
    }
}

/// Samples per frame at 48 kHz for a TOC byte's configuration (RFC 6716 Table 2).
fn frame_samples(toc: u8) -> u32 {
    let config = toc >> 3;
    match config {
        // SILK-only: 10, 20, 40, 60 ms.
        0..=11 => [480, 960, 1920, 2880][usize::from(config & 3)],
        // Hybrid: 10, 20 ms.
        12..=15 => [480, 960][usize::from(config & 1)],
        // CELT-only: 2.5, 5, 10, 20 ms.
        _ => [120, 240, 480, 960][usize::from(config & 3)],
    }
}

/// Frames in a packet from its TOC and frame-count byte (RFC 6716 section 3.2). Fails
/// when the packet is empty, or is a code 3 packet without its frame-count byte or with
/// a count of 0.
fn packet_frames(packet: &[u8]) -> Result<u32> {
    let toc = *packet.first().ok_or(Error::Truncated)?;
    Ok(match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => {
            let count = u32::from(*packet.get(1).ok_or(Error::Truncated)? & 0x3f);
            if count == 0 {
                return Err(Error::Invalid("Opus frame count"));
            }
            count
        }
    })
}

/// Duration of a packet at 48 kHz. A packet longer than 120 ms is invalid (RFC 6716
/// section 3.2.5). Fails when the packet is empty, is a code 3 packet without its
/// frame-count byte or with a count of 0, or its frames add up to more than 5760
/// samples.
pub fn packet_samples(packet: &[u8]) -> Result<u32> {
    let frames = packet_frames(packet)?;
    let samples = frames * frame_samples(packet[0]);
    if samples > 5760 {
        return Err(Error::Invalid("Opus packet duration"));
    }
    Ok(samples)
}

/// Writes the canonical configuration of `configuration` to `out`: the `OpusHead`
/// packet of an `OpusHead` packet (Ogg, Matroska CodecPrivate) or of an ISO BMFF `dOps`
/// box payload. Fails when `configuration` is neither, or the budget of `out` refuses
/// the bytes.
pub fn canonical_configuration(configuration: &[u8], out: &mut BudgetVec<u8>) -> Result<()> {
    let head = if configuration.starts_with(b"OpusHead") {
        OpusHead::parse(configuration)?
    } else {
        OpusHead::from_dops(configuration)?
    };
    let mut packet = [0u8; OpusHead::MAX_BYTES];
    let len = head.write(&mut packet);
    replace(out, &[&packet[..len]])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_zero_and_one_headers_round_trip() {
        let mut head = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
        let parsed = OpusHead::parse(&head).unwrap();
        assert_eq!(
            (parsed.channels, parsed.pre_skip, parsed.input_sample_rate),
            (2, 312, 48000)
        );
        assert_eq!((parsed.streams, parsed.coupled_streams), (1, 1));
        assert_eq!(parsed.mapping(), &[0, 1]);
        let mut out = [0; OpusHead::MAX_BYTES];
        let len = parsed.write(&mut out);
        assert_eq!(out[..len], head);

        head[9] = 6;
        head[18] = 1;
        head.extend_from_slice(&[4, 2, 0, 4, 1, 2, 3, 5]);
        let six = OpusHead::parse(&head).unwrap();
        assert_eq!(six.mapping(), &[0, 4, 1, 2, 3, 5]);
        let mut dops = vec![0, 6, 0x01, 0x38, 0, 0, 0xbb, 0x80, 0, 0, 1, 4, 2];
        dops.extend_from_slice(&[0, 4, 1, 2, 3, 5]);
        assert_eq!(OpusHead::from_dops(&dops).unwrap(), six);
        head[9] = 3;
        head[18] = 0;
        assert!(OpusHead::parse(&head).is_err());
    }

    #[test]
    fn a_projection_header_is_unsupported_not_invalid() {
        // RFC 8486 section 3.2: four channels from two coupled streams, then a matrix of
        // four columns of four signed 16-bit values, here the identity.
        let mut head = b"OpusHead\x01\x04\x38\x01\x80\xbb\x00\x00\x00\x00\x03\x02\x02".to_vec();
        let mut dops = vec![0, 4, 0x01, 0x38, 0, 0, 0xbb, 0x80, 0, 0, 3, 2, 2];
        for entry in 0..16 {
            let value = if entry % 5 == 0 { i16::MAX } else { 0 };
            head.extend_from_slice(&value.to_le_bytes());
            dops.extend_from_slice(&value.to_le_bytes());
        }
        let refusal = Err(Error::Unsupported("Opus projection mapping table"));
        assert_eq!(OpusHead::parse(&head), refusal);
        assert_eq!(OpusHead::from_dops(&dops), refusal);
    }

    #[test]
    fn packet_durations_follow_the_toc() {
        assert_eq!(packet_samples(&[0x00]).unwrap(), 480); // SILK NB 10 ms
        assert_eq!(packet_samples(&[0x19]).unwrap(), 2880 * 2); // SILK 60 ms, two frames
        assert_eq!(packet_samples(&[0x78 | 2]).unwrap(), 960 * 2); // hybrid FB 20 ms, two frames
        assert_eq!(packet_samples(&[0xf8 | 3, 6]).unwrap(), 960 * 6);
        assert_eq!(packet_samples(&[0x80 | 3, 48]).unwrap(), 120 * 48);
        assert!(packet_samples(&[0xf8 | 3, 7]).is_err());
        assert!(packet_samples(&[0xf8 | 3, 0]).is_err());
        assert!(packet_samples(&[]).is_err());
    }
}
