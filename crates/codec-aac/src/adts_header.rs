//! ADTS header (`adts_fixed_header()` and `adts_variable_header()` of ISO/IEC 14496-3
//! and ISO/IEC 13818-7).

use crate::error::{DecodeError, Result};
use triergon_codec::Error;
use triergon_framing::aac::{AacAdtsHeader, parse_adts_header};

/// The fixed and variable header of one ADTS frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtsHeader {
    /// 0 = MPEG-4, 1 = MPEG-2.
    pub id: u8,
    /// No CRC follows the header (and, with several raw data blocks, none follows each
    /// block).
    pub protection_absent: bool,
    /// profile_ObjectType (audio object type - 1): 0 Main, 1 LC, 2 SSR, 3 LTP.
    pub profile: u8,
    /// sampling_frequency_index, 0 to 15 (13 to 15 are reserved).
    pub frequency_index: u8,
    /// channel_configuration, 0 to 7; 0 means a PCE in the payload gives the layout.
    pub channel_config: u8,
    /// Total frame length in bytes, header included.
    pub frame_length: usize,
    /// adts_buffer_fullness, 0x7ff for a variable-rate stream.
    pub buffer_fullness: u16,
    /// number_of_raw_data_blocks_in_frame + 1.
    pub raw_data_blocks: u8,
}

impl AdtsHeader {
    /// Bytes before the first raw block: seven bytes, plus two per block when the
    /// header carries its CRC and the positions of the blocks after the first.
    pub fn header_len(&self) -> usize {
        if self.protection_absent {
            7
        } else {
            7 + 2 * usize::from(self.raw_data_blocks)
        }
    }

    /// Parse the 7-byte fixed and variable header at the start of `b`.
    ///
    /// # Errors
    /// `Truncated` when `b` is shorter than 7 bytes; `Invalid` for a wrong syncword
    /// or layer, or a frame length shorter than the header.
    pub fn parse(b: &[u8]) -> Result<AdtsHeader> {
        parse_adts_header(b)
            .map(Self::from)
            .map_err(|error| match error {
                Error::Truncated => DecodeError::Truncated,
                Error::Invalid(field) => DecodeError::Invalid(field),
                other => DecodeError::from(other),
            })
    }
}

impl From<AacAdtsHeader> for AdtsHeader {
    fn from(header: AacAdtsHeader) -> Self {
        Self {
            id: u8::from(header.mpeg2_id()),
            protection_absent: header.protection_absent(),
            profile: header.profile_code(),
            frequency_index: header.frequency_index(),
            channel_config: header.channel_configuration(),
            frame_length: usize::from(header.frame_length()),
            buffer_fullness: header.buffer_fullness(),
            raw_data_blocks: header.raw_blocks_minus_one() + 1,
        }
    }
}
