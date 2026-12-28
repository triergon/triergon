//! Access units of a complete Annex B stream, split where FFmpeg's H.264 and HEVC
//! parsers split it: at a leading NAL unit or a first slice that follows a slice.
use crate::{
    avc, hevc,
    nal::{Codec, NalHeader, start_code},
};

/// Splits a complete Annex B stream using slice prefixes and leading NAL unit
/// types. The slices include start codes and preserve all input bytes. For strict
/// incremental framing with checked source extents, use
/// [`RawAnnexBReader`](crate::nal::RawAnnexBReader).
#[derive(Debug)]
pub struct AccessUnitSplitter<'a> {
    data: &'a [u8],
    pos: usize,
    codec: Codec,
}

impl<'a> AccessUnitSplitter<'a> {
    /// A splitter over `data` in decode order. An empty stream yields no units.
    pub fn new(codec: Codec, data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            codec,
        }
    }
}

/// What a NAL unit says about where access units start.
struct Role {
    slice: bool,
    /// Whether the unit starts an access unit when a slice came before it.
    begins: bool,
}

/// The role of the NAL unit at the start of `nal`; `None` for one that has none.
fn role(codec: Codec, nal: &[u8]) -> Option<Role> {
    let header = NalHeader::parse(codec, nal).ok()?;
    let kind = header.nal_unit_type();
    match header {
        NalHeader::Avc { .. } => {
            let slice = matches!(kind, avc::SLICE | avc::IDR);
            let first = slice && nal.get(1).is_some_and(|&byte| byte & 0x80 != 0);
            let leading = matches!(kind, avc::SEI..=avc::AUD);
            Some(Role {
                slice,
                begins: first || leading,
            })
        }
        NalHeader::Hevc { layer_id: 0, .. } => {
            if hevc::is_slice(kind) {
                return Some(Role {
                    slice: true,
                    begins: nal.get(2).is_some_and(|&byte| byte & 0x80 != 0),
                });
            }
            // A leading unit at source end needs a byte beyond its fixed header.
            Some(Role {
                slice: false,
                begins: nal.len() > 2 && hevc::begins_access_unit(kind),
            })
        }
        NalHeader::Hevc { .. } => None,
    }
}

impl<'a> Iterator for AccessUnitSplitter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.data.len() {
            return None;
        }
        let start = self.pos;
        let mut seen_slice = false;
        let mut from = start;
        while let Some(code) = start_code(self.data, from) {
            let nal_start = code + 3;
            if let Some(role) = role(self.codec, &self.data[nal_start..]) {
                if seen_slice && role.begins {
                    let end = if code > start && self.data[code - 1] == 0 {
                        code - 1
                    } else {
                        code
                    };
                    self.pos = end;
                    return Some(&self.data[start..end]);
                }
                seen_slice |= role.slice;
            }
            from = nal_start;
        }
        self.pos = self.data.len();
        Some(&self.data[start..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avc_keeps_a_parameter_only_tail_and_an_incomplete_start_code() {
        let stream = [0, 0, 1, 0x65, 0x80, 0, 0, 0, 1, 0x67, 0x80, 0, 0, 1];
        let units: Vec<_> = AccessUnitSplitter::new(Codec::Avc, &stream).collect();
        assert_eq!(units, [&stream[..5], &stream[5..]]);
    }

    /// A reserved VCL type (10 to 15) neither starts an access unit nor counts
    /// as its slice, as in FFmpeg's HEVC parser.
    #[test]
    fn reserved_vcl_types_do_not_split_access_units() {
        // TRAIL_R (type 1) with first_slice_segment_in_pic_flag set.
        let trail = [0, 0, 1, 0x02, 0x01, 0x80];
        for reserved in 10..=15 {
            let mut stream = trail.to_vec();
            stream.extend_from_slice(&[0, 0, 1, reserved << 1, 0x01, 0x80]);
            stream.extend_from_slice(&trail);
            let units: Vec<&[u8]> = AccessUnitSplitter::new(Codec::Hevc, &stream).collect();
            assert_eq!(units, [&stream[..12], &stream[12..]], "type {reserved}");
            // Alone, the reserved unit is not a picture to close.
            let alone = [0, 0, 1, reserved << 1, 0x01, 0x80, 0, 0, 1, 0x40, 0x01, 0];
            assert_eq!(
                AccessUnitSplitter::new(Codec::Hevc, &alone).count(),
                1,
                "type {reserved}"
            );
        }
    }

    /// An end of sequence or bitstream starts the next access unit, as in
    /// FFmpeg's HEVC parser, which looks at a unit once a byte after its header
    /// is in: one ending the stream stays in the last access unit unless a
    /// trailing zero byte follows it.
    #[test]
    fn end_of_sequence_and_bitstream_start_access_units() {
        let trail = [0, 0, 1, 0x02, 0x01, 0x80];
        for end in [hevc::EOS, hevc::EOB] {
            let mut stream = trail.to_vec();
            stream.extend_from_slice(&[0, 0, 1, end << 1, 0x01]);
            stream.extend_from_slice(&trail);
            stream.extend_from_slice(&[0, 0, 1, end << 1, 0x01]);
            let units: Vec<&[u8]> = AccessUnitSplitter::new(Codec::Hevc, &stream).collect();
            assert_eq!(units, [&stream[..6], &stream[6..]], "type {end}");
            stream.push(0);
            let units: Vec<&[u8]> = AccessUnitSplitter::new(Codec::Hevc, &stream).collect();
            assert_eq!(
                units,
                [&stream[..6], &stream[6..17], &stream[17..]],
                "type {end}"
            );
        }
    }
}
