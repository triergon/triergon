//! Resynchronisation on ADTS frame headers.

use crate::AdtsHeader;

/// The next plausible ADTS frame in `data` at or after `from`, as its offset and header:
/// a valid header with a defined sampling frequency index. A complete frame at
/// `from` is accepted at its declared length. A complete frame found after junk
/// must be followed by another syncword, an ID3 or APEv2 tag, or the end of `data`.
/// A final frame that runs past the end is returned for truncation reporting.
pub fn find_frame(data: &[u8], from: usize) -> Option<(usize, AdtsHeader)> {
    triergon_framing::aac::find_adts_frame(data, from)
        .map(|(offset, header)| (offset, header.into()))
}

#[cfg(test)]
mod tests {
    use super::{AdtsHeader, find_frame};
    use crate::DecodeError;

    #[test]
    fn protected_headers_include_the_block_positions() {
        let mut prefix = [0xff, 0xf0, 0x50, 0x40, 0x01, 0x3f, 0xfd];
        assert_eq!(
            AdtsHeader::parse(&prefix),
            Err(DecodeError::Invalid("ADTS frame length"))
        );
        prefix[5] = 0x7f;
        assert_eq!(AdtsHeader::parse(&prefix).unwrap().header_len(), 11);
        assert!(find_frame(&prefix, usize::MAX).is_none());
    }

    #[test]
    fn finds_the_final_frame_before_an_ape_tag() {
        let frame = b"\xff\xf1\x50\x80\x01\x1f\xfc\x00";
        let data = [frame.as_slice(), b"APETAGEX"].concat();
        let (at, header) = find_frame(&data, 0).unwrap();
        assert_eq!((at, header.frame_length), (0, frame.len()));
        assert!(find_frame(&data, at + header.frame_length).is_none());
    }

    #[test]
    fn preserves_a_complete_frame_before_junk_and_resumes_after_its_payload() {
        let frame = b"\xff\xf1\x50\x80\x01\x7f\xfc\xff\xf1\x50\xaa";
        let data = [frame.as_slice(), b"\xde\xff\xf7\xbe\xef", frame].concat();
        let (at, header) = find_frame(&data, 0).unwrap();
        assert_eq!((at, header.frame_length), (0, 11));
        assert_eq!(&data[at..at + header.frame_length], frame);
        let (at, header) = find_frame(&data, at + header.frame_length).unwrap();
        assert_eq!((at, header.frame_length), (16, 11));
        assert_eq!(&data[at..at + header.frame_length], frame);
        assert!(find_frame(&data, at + header.frame_length).is_none());
    }
}
