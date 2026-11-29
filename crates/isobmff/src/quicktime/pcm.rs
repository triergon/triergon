use crate::{
    fields,
    movie::{SampleDescription, TrackHeader},
    quicktime::{
        PcmEncoding, SoundDescriptionV0, SoundV1Source, check_sound_description,
        sound_v2_extensions,
    },
};
use triergon_core::{Error, Result};

/// A QuickTime sound entry with a checked PCM frame layout.
#[derive(Clone, Debug)]
pub struct PcmDescription {
    source: SampleDescription,
    encoding: PcmEncoding,
    channels: u32,
    frame_bytes: usize,
    sample_rate: f64,
    revision: u16,
    vendor: [u8; 4],
}

impl PcmDescription {
    pub(crate) fn parse(header: &TrackHeader, entry: &SampleDescription) -> Result<Self> {
        let body = entry.raw().payload();
        let version = fields::u16_at(body, 8)?;
        let prefix = match version {
            0 | 1 => SoundDescriptionV0::parse_prefix(header, entry, version)?,
            2 => return Self::parse_lpcm(header, entry),
            _ => return Err(Error::Unsupported("QT sound description version1/2")),
        };
        let layout = prefix.pcm_layout()?;
        let channels = u32::from(layout.channels());
        let frame_bytes = layout.frame_bytes();
        if version == 1 {
            // QuickTime treats the extended sizes as unused when samplesPerPacket is zero.
            let sound = SoundV1Source::parse(entry)?;
            let channel_bytes = (frame_bytes / channels as usize) as u32;
            if sound.samples_per_packet != 0
                && (sound.samples_per_packet != 1
                    || sound.bytes_per_packet != channel_bytes
                    || sound.bytes_per_frame as usize != frame_bytes
                    || sound.bytes_per_sample != channel_bytes)
            {
                return Err(Error::Unsupported("QT version-1 PCM packet layout"));
            }
        }
        Ok(Self {
            revision: prefix.revision(),
            vendor: prefix.vendor(),
            source: entry.clone(),
            encoding: layout.encoding(),
            channels,
            frame_bytes,
            sample_rate: f64::from(layout.sample_rate_16_16()) / 65_536.0,
        })
    }

    fn parse_lpcm(header: &TrackHeader, entry: &SampleDescription) -> Result<Self> {
        check_sound_description(header, entry)?;
        sound_v2_extensions(entry)?;
        if entry.format != *b"lpcm" {
            return Err(Error::Unsupported("QT version-2 PCM entry other than lpcm"));
        }
        let body = entry.raw().payload();
        let channels = fields::u32_at(body, 40)?;
        let bits = fields::u32_at(body, 48)?;
        // The non-mixable hint does not affect the layout of packed samples.
        let flags = fields::u32_at(body, 52)? & !0x40;
        let encoding = match (bits, flags) {
            (8, 0x08 | 0x0a) => PcmEncoding::Unsigned8,
            (8, 0x0c | 0x0e) => PcmEncoding::Signed8,
            (16, 0x0e) => PcmEncoding::Signed16BigEndian,
            _ => return Err(Error::Unsupported("QT version-2 LPCM sample layout")),
        };
        // Formed in 64 bits, where any channel count fits, before the packet size bounds it.
        let frame_bytes = u64::from(channels) * u64::from(bits / 8);
        let packet_bytes = fields::u32_at(body, 56)?;
        let frames = fields::u32_at(body, 60)?;
        if frames != 1 || u64::from(packet_bytes) != frame_bytes {
            return Err(Error::Unsupported("QT version-2 LPCM packet layout"));
        }
        let frame_bytes = usize::try_from(packet_bytes).map_err(|_| Error::Overflow)?;
        Ok(Self {
            source: entry.clone(),
            encoding,
            channels,
            frame_bytes,
            sample_rate: f64::from_bits(fields::u64_at(body, 32)?),
            revision: fields::u16_at(body, 10)?,
            vendor: fields::fourcc(body, 12)?,
        })
    }

    /// The sample entry as stored, including its sound description version and extensions.
    pub fn source(&self) -> &SampleDescription {
        &self.source
    }

    /// Encoding of a single channel sample.
    pub fn encoding(&self) -> PcmEncoding {
        self.encoding
    }

    /// Number of channels in one interleaved frame.
    pub fn channels(&self) -> u32 {
        self.channels
    }

    /// Bytes in one interleaved frame.
    pub fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    /// Sound description's sample rate in Hz.
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    pub(crate) fn revision(&self) -> u16 {
        self.revision
    }

    pub(crate) fn vendor(&self) -> [u8; 4] {
        self.vendor
    }
}
