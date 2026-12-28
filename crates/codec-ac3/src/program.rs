//! The syncframes of program 0 in one access unit and where their channels go.

use crate::compat::ffmpeg::Policy;
use crate::header::{BsiPrefix, peek_eac3_prefix, syncframe_header};
use crate::substream::{LFE, NCH, PlaneMap};
use crate::{
    ChannelLayout, DecodeError, Feature, FrameHeader, MAX_CHANNELS, Speaker, StreamType, Syntax,
    parse_header,
};

/// Most syncframes the search for program 0's dependent substreams reads.
const MAX_FRAMES_PER_AU: usize = 64;

/// One syncframe of the program an access unit decodes.
#[derive(Clone, Copy)]
pub(crate) struct SyncframeRef {
    pub(crate) offset: usize,
    pub(crate) header: FrameHeader,
    pub(crate) prefix: BsiPrefix,
}

/// Independent substream 0 and the dependent substreams that extend it: at most one
/// per substream id.
const MAX_PROGRAM_FRAMES: usize = 9;

/// The syncframes of program 0 in one access unit.
pub(crate) struct Program {
    frames: [SyncframeRef; MAX_PROGRAM_FRAMES],
    len: usize,
    /// Sample rate reported for the access unit (see [`Program::read`]).
    pub(crate) sample_rate: u32,
}

/// Channel layout of a program and the plane each substream's coded channels write.
pub(crate) struct ProgramLayout {
    pub(crate) layout: ChannelLayout,
    pub(crate) maps: [PlaneMap; MAX_PROGRAM_FRAMES],
}

impl Program {
    pub(crate) fn frames(&self) -> &[SyncframeRef] {
        &self.frames[..self.len]
    }

    /// The syncframes of program 0 that `au` starts with: independent substream 0 and
    /// the dependent substreams that follow it, up to the next independent substream.
    pub(crate) fn read(au: &[u8], policy: Policy) -> Result<Self, DecodeError> {
        let (first, prefix) = syncframe_header(au)?;
        if first.syntax == Syntax::Ac3 && first.bsid > 8 && policy != Policy::Reference {
            return Err(DecodeError::Unsupported(Feature::BitstreamId(first.bsid)));
        }
        if first.stream_type == StreamType::Dependent || first.substream_id != 0 {
            return Err(DecodeError::MissingIndependentSubstream);
        }
        let mut program = Program {
            frames: [SyncframeRef {
                offset: 0,
                header: first,
                prefix,
            }; MAX_PROGRAM_FRAMES],
            len: 1,
            sample_rate: first.sample_rate,
        };
        let mut off = first.frame_bytes;
        let mut seen = 1;
        while off < au.len() && seen < MAX_FRAMES_PER_AU && program.len < MAX_PROGRAM_FRAMES {
            seen += 1;
            let Ok(h) = parse_header(&au[off..]) else {
                break;
            };
            if h.syntax == Syntax::Ac3 || h.stream_type != StreamType::Dependent {
                break;
            }
            if h.num_blocks != first.num_blocks || h.sample_rate != first.sample_rate {
                if policy != Policy::Reference {
                    return Err(DecodeError::Invalid(
                        "dependent substream block count/rate mismatch",
                    ));
                }
                // The reference policy drops a mismatched dependent and uses its rate
                // for the remaining independent substream only at bsid 9 or 10.
                if first.syntax == Syntax::Ac3 && first.bsid > 8 {
                    program.sample_rate = h.sample_rate;
                }
            } else {
                program.frames[program.len] = SyncframeRef {
                    offset: off,
                    header: h,
                    prefix: BsiPrefix::Eac3(None),
                };
                program.len += 1;
            }
            off += h.frame_bytes;
        }
        // Under the reference policy a reduced-rate E-AC-3 substream refuses the unit.
        if policy == Policy::Reference
            && program
                .frames()
                .iter()
                .any(|f| f.header.syntax == Syntax::Eac3 && f.header.fscod == 3)
        {
            return Err(DecodeError::Unsupported(Feature::Eac3ReducedSampleRate));
        }
        Ok(program)
    }

    /// The output layout in native order and the plane of every coded channel. A speaker
    /// written by a later substream replaces the earlier one.
    pub(crate) fn layout(&mut self, au: &[u8]) -> Result<ProgramLayout, DecodeError> {
        let too_many = DecodeError::Invalid("more than 16 channels");
        let mut mask = 0u64;
        let mut coded = [[None; NCH]; MAX_PROGRAM_FRAMES];
        for (i, f) in self.frames[..self.len].iter_mut().enumerate() {
            if i > 0 && f.offset + f.header.frame_bytes > au.len() {
                // A truncated dependent substream cannot be decoded.
                return Err(DecodeError::Truncated {
                    needed: f.offset + f.header.frame_bytes,
                    available: au.len(),
                });
            }
            if f.header.stream_type == StreamType::Dependent {
                let frame = &au[f.offset..f.offset + f.header.frame_bytes];
                f.prefix = BsiPrefix::Eac3(Some(peek_eac3_prefix(frame, &f.header)));
            }
            coded[i] = coded_speakers(f)?;
            for speaker in coded[i].iter().flatten() {
                mask |= speaker.mask();
            }
            if mask.count_ones() as usize > MAX_CHANNELS {
                return Err(too_many);
            }
        }
        let mut remaining = mask;
        let layout = ChannelLayout::new(core::iter::from_fn(move || {
            let bit = remaining.trailing_zeros();
            remaining &= remaining.wrapping_sub(1);
            Speaker::from_bit(bit as u8)
        }))
        .ok_or(too_many)?;
        let mut maps: [PlaneMap; MAX_PROGRAM_FRAMES] = [[None; NCH]; MAX_PROGRAM_FRAMES];
        let mut later = 0;
        for (map, coded) in maps.iter_mut().zip(&coded).take(self.len).rev() {
            let mut current = 0;
            for (plane, &speaker) in map.iter_mut().zip(coded) {
                if let Some(speaker) = speaker {
                    let bit = speaker.mask();
                    if later & bit == 0 {
                        *plane = Some((mask & (bit - 1)).count_ones() as usize);
                    }
                    current |= bit;
                }
            }
            later |= current;
        }
        Ok(ProgramLayout { layout, maps })
    }
}

/// Speakers of the E-AC-3 custom channel map bits 0..=14 (Annex E Table E2.5), most
/// significant bit first; bit 15 is the LFE.
const CHANMAP_SPEAKERS: [&[Speaker]; 15] = [
    &[Speaker::FrontLeft],
    &[Speaker::FrontCenter],
    &[Speaker::FrontRight],
    &[Speaker::SideLeft],
    &[Speaker::SideRight],
    &[Speaker::FrontLeftOfCenter, Speaker::FrontRightOfCenter],
    &[Speaker::BackLeft, Speaker::BackRight],
    &[Speaker::BackCenter],
    &[Speaker::TopCenter],
    &[Speaker::SurroundDirectLeft, Speaker::SurroundDirectRight],
    &[Speaker::WideLeft, Speaker::WideRight],
    &[Speaker::TopFrontLeft, Speaker::TopFrontRight],
    &[Speaker::TopFrontCenter],
    &[Speaker::TopSideLeft, Speaker::TopSideRight],
    &[Speaker::LowFrequency2],
];

/// Speaker of each coded channel of syncframe `f`: from a dependent substream's custom
/// channel map, else from acmod.
fn coded_speakers(f: &SyncframeRef) -> Result<[Option<Speaker>; NCH], DecodeError> {
    let h = &f.header;
    let mut speakers = [None; NCH];
    let chanmap = match f.prefix {
        BsiPrefix::Eac3(Some(prefix)) => prefix.channel_map,
        _ => None,
    };
    if let Some(map) = chanmap {
        let nf = h.audio_coding_mode().speakers().len();
        let mut n = 0;
        for (bit, group) in CHANMAP_SPEAKERS.iter().enumerate() {
            if map & (0x8000 >> bit) != 0 {
                for &sp in *group {
                    if n < nf {
                        speakers[n] = Some(sp);
                    }
                    n += 1;
                }
            }
        }
        if n != nf || (map & 1 != 0) != h.lfeon {
            return Err(DecodeError::Invalid("chanmap does not match acmod/lfeon"));
        }
    } else {
        for (c, &sp) in h.audio_coding_mode().speakers().iter().enumerate() {
            speakers[c] = Some(sp);
        }
    }
    if h.lfeon {
        speakers[LFE] = Some(Speaker::LowFrequency);
    }
    Ok(speakers)
}
