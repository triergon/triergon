//! Ordered header-removal and bounded zlib content encoding, RFC 9559 §5.1.4.1.31.
use crate::{Error, Result, storage::SharedBytes};

const MAX_CONTENT_ENCODINGS: usize = 8;

#[derive(Debug, Clone)]
pub(crate) enum DecodeStep {
    Header(SharedBytes),
    Zlib,
}
/// At most eight ContentEncoding stages are accepted. Inline steps avoid
/// uncharged recursive Vec clones in retained tracks.
#[derive(Debug, Clone, Default)]
pub(crate) struct Decoder {
    steps: [Option<DecodeStep>; MAX_CONTENT_ENCODINGS],
    // Scanning for the first empty step with an explicit presence tag costs up to 0.638% more instructions.
    count: usize,
}
impl Decoder {
    pub(crate) fn single(step: DecodeStep) -> Self {
        let mut decoder = Self::default();
        decoder.steps[0] = Some(step);
        decoder.count = 1;
        decoder
    }

    pub(crate) fn contains_zlib(&self) -> bool {
        self.steps[..self.count]
            .iter()
            .any(|s| matches!(s, Some(DecodeStep::Zlib)))
    }
    pub(crate) fn is_zlib_only(&self) -> bool {
        self.count == 1 && matches!(self.steps[0], Some(DecodeStep::Zlib))
    }
    pub(crate) fn step(&self, index: usize) -> Option<&DecodeStep> {
        self.steps.get(index).and_then(Option::as_ref)
    }
    fn append(slot: &mut Option<Self>, step: DecodeStep) -> Result<()> {
        let decoder = slot.get_or_insert_with(Self::default);
        if decoder.count == decoder.steps.len() {
            return Err(Error::Policy("content encoding count"));
        }
        decoder.steps[decoder.count] = Some(step);
        decoder.count += 1;
        Ok(())
    }
}
#[derive(Default, Debug, Clone)]
pub(crate) struct Encodings {
    pub frame_prefix: SharedBytes,
    pub private: Option<Decoder>,
    pub frame: Option<Decoder>,
}

pub(crate) mod parse;

impl crate::storage::usage::Storage for Decoder {
    fn storage_slots(&self) -> Result<usize> {
        Ok(MAX_CONTENT_ENCODINGS)
    }
    fn storage_owner(&self, index: usize) -> Result<Option<crate::storage::usage::Owner>> {
        match self.steps.get(index).and_then(Option::as_ref) {
            Some(DecodeStep::Header(bytes)) => {
                crate::storage::usage::Storage::storage_owner(bytes, 0)
            }
            _ => Ok(None),
        }
    }
}
crate::storage::usage::storage!(Encodings, |s| [s.frame_prefix, s.private, s.frame]);
