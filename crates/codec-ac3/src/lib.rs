#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(
    missing_docs,
    missing_debug_implementations,
    unreachable_pub,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used
)]
mod bitalloc;
pub mod compat;
mod downmix;
mod error;
mod header;
mod imdct;
mod noise;
mod quant;
mod spec_tables;
mod substream;
mod tables;
mod trace;

pub use downmix::{DownmixInfo, DownmixType};
pub use error::{DecodeError, Feature};
pub use header::{FrameHeader, StreamType, Syntax, access_unit_len, parse_header};
pub use substream::{DownmixCodes, FrameFeatures, NoiseMode};
use trace::Trace;
/// Syncframe and block bit positions recorded for comparisons.
#[cfg(feature = "reference-trace")]
pub mod reference_trace {
    pub use crate::trace::{BlockTrace, FrameTrace, Trace};
}
pub use triergon_codec::{AudioFrame, Budget, ChannelLayout, Error, Speaker};

use compat::ffmpeg::Policy;
use downmix::downmix_info;
use header::AudioCodingMode;
use header::{Eac3Prefix, check_crc, peek_eac3_prefix};
use quant::{GROUP_TABLES, GroupTables};
use substream::{BlockFailure, BlockSink, LFE, NCH, PlaneMap, Substream};
use triergon_codec::SampleFormat;
use triergon_codec::{AudioDecoder, Charged, Concealment, Decoded, Reservation};

/// Maximum number of output channels (A/52 Annex E 3.8.2: at most 16 per program).
pub const MAX_CHANNELS: usize = 16;
/// Bytes of zero padding kept after a frame in the decode buffer.
pub(crate) const PAD: usize = 16;
/// Largest syncframe: 2048 16-bit words (E-AC-3 frmsiz) / 1920 words (AC-3 32 kHz 640 kbps).
const MAX_FRAME_BYTES: usize = 4096;
/// Most syncframes the search for program 0's dependent substreams reads.
const MAX_FRAMES_PER_AU: usize = 64;

/// What to do with syncframes whose CRC does not check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CrcPolicy {
    /// Decode anyway and report `crc_ok = false` (FFmpeg 9.0.2's default behaviour).
    #[default]
    Report,
    /// Refuse an access unit whose CRC fails with [`DecodeError::CrcMismatch`], and an
    /// AC-3 syncframe cut short, whose CRC words are missing, with
    /// [`DecodeError::Truncated`].
    Reject,
}

/// Decoder configuration. The default follows A/52 and reports failed CRCs.
#[derive(Clone, Copy, Debug, Default)]
pub struct DecoderOptions {
    /// What to do with syncframes whose CRC does not check.
    pub crc: CrcPolicy,
    /// Whether dither, AHT zero-bin and spectral extension noise is generated.
    pub noise: NoiseMode,
    /// Which output conventions to follow where A/52 leaves a choice.
    pub compat: Policy,
}

/// Storage limits of one decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of storage that depends on the stream: dependent substream state and the
    /// output frame the decoder fills. The default, 4 MiB, holds eight dependent
    /// substreams and a 16-channel frame many times over.
    pub live_storage_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            live_storage_bytes: 4 << 20,
        }
    }
}

/// Summary of one decoded access unit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameInfo {
    /// Syntax of independent substream 0.
    pub syntax: Syntax,
    /// Bit stream identification of independent substream 0 (0..=16).
    pub bsid: u8,
    /// Audio coding mode of independent substream 0 (A/52 Table 5.8: 0 = 1+1 ..= 7 = 3/2).
    pub acmod: u8,
    /// Independent substream 0 carries an LFE channel.
    pub lfeon: bool,
    /// Dialogue normalization code of independent substream 0 (1..=31 = -1..=-31 dB,
    /// 0 reserved); reported even when a short AC-3 frame needs block concealment.
    pub dialnorm: u8,
    /// Output sample rate in Hz.
    pub sample_rate: u32,
    /// Samples per channel in the output frame.
    pub samples: usize,
    /// Speakers of the output planes, in plane order.
    pub layout: ChannelLayout,
    /// A 1+1 (dual mono) program: plane 0 is Ch1, plane 1 is Ch2.
    pub dual_mono: bool,
    /// Number of syncframes decoded (independent substream 0 plus its dependents).
    pub substreams: usize,
    /// False if any decoded syncframe failed its CRC check.
    pub crc_ok: bool,
    /// Set when some or all blocks were replaced by a repeat of the last decoded block
    /// (A/52 7.10 "block repeat" concealment, which FFmpeg 9.0.2 also applies).
    pub concealed: Option<DecodeError>,
    /// Combined report across every syncframe in the access unit.
    pub concealment: Concealment,
    /// Coding tools independent substream 0 used.
    pub features: FrameFeatures,
    /// Downmix metadata codes of independent substream 0 as transmitted.
    pub downmix_codes: DownmixCodes,
    /// Linear stereo downmix gains for programs with more than two channels.
    pub downmix: Option<DownmixInfo>,
}

/// One syncframe of the program an access unit decodes.
#[derive(Clone, Copy)]
struct SyncframeRef {
    offset: usize,
    header: FrameHeader,
    prefix: Option<Eac3Prefix>,
}

/// Independent substream 0 and the dependent substreams that extend it: at most one
/// per substream id.
const MAX_PROGRAM_FRAMES: usize = 9;

/// The syncframes of program 0 in one access unit.
struct Program {
    frames: [SyncframeRef; MAX_PROGRAM_FRAMES],
    len: usize,
    /// Sample rate reported for the access unit (see [`Decoder::program`]).
    sample_rate: u32,
}

impl Program {
    fn frames(&self) -> &[SyncframeRef] {
        &self.frames[..self.len]
    }
}

/// Channel layout of a program and the plane each substream's coded channels write.
struct ProgramLayout {
    layout: ChannelLayout,
    maps: [PlaneMap; MAX_PROGRAM_FRAMES],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BlockLayout {
    layout: ChannelLayout,
    dual_mono: bool,
}

/// AC-3 / E-AC-3 decoder.
#[derive(Debug)]
pub struct Decoder {
    opts: DecoderOptions,
    buf: Box<[u8]>,
    imdct: Box<imdct::Imdct>,
    groups: &'static GroupTables,
    rng: noise::Rng,
    indep: Box<Substream>,
    /// Dependent substreams by substream id, created and charged when a stream first
    /// names them.
    deps: [Option<Dependent>; 8],
    /// Pool of the stream-dependent storage.
    budget: Budget,
    /// Charge of the output frame the last access unit sized.
    output_charge: Reservation,
    last_block: Box<[[f32; 256]; MAX_CHANNELS]>,
    /// Layout and dual-mono flag of the last decoded block, for concealment.
    last_layout: Option<BlockLayout>,
    scratch: Box<[f32; 256]>,
    trace: Trace,
    mixed_transform_pending: bool,
    last_downmix: Option<DownmixInfo>,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl DecoderOptions {
    /// Noise follows the reference decoder's seed-zero stream.
    fn reference_noise(self) -> bool {
        self.compat == Policy::Reference && self.noise == NoiseMode::Normal
    }
}

impl Decoder {
    /// A decoder with the default options and a pool of the default limit.
    pub fn new() -> Self {
        #[expect(
            clippy::expect_used,
            reason = "the default limit is far above a pool's own charge"
        )]
        Self::with_limits(Limits::default()).expect("default storage budget")
    }

    /// A decoder with its own pool of `limits.live_storage_bytes`. Fails only for a
    /// limit below a pool's own charge.
    pub fn with_limits(limits: Limits) -> Result<Self, DecodeError> {
        Ok(Self::new_in(&Budget::new(limits.live_storage_bytes)?))
    }

    /// A decoder charging the caller's pool.
    pub fn new_in(budget: &Budget) -> Self {
        let opts = DecoderOptions::default();
        Decoder {
            opts,
            buf: vec![0u8; MAX_FRAME_BYTES + PAD].into_boxed_slice(),
            imdct: imdct::Imdct::new(),
            groups: &GROUP_TABLES,
            rng: noise::Rng::new(opts.reference_noise()),
            indep: Box::new(Substream::new()),
            deps: [const { None }; 8],
            budget: budget.clone(),
            output_charge: Reservation::empty(budget),
            last_block: Box::new([[0.0; 256]; MAX_CHANNELS]),
            last_layout: None,
            scratch: Box::new([0.0; 256]),
            trace: Trace::default(),
            mixed_transform_pending: opts.compat == Policy::Reference,
            last_downmix: None,
        }
    }

    /// The decoder with behaviour options `opts`, from its initial state.
    #[must_use]
    pub fn with_options(mut self, opts: DecoderOptions) -> Self {
        self.opts = opts;
        self.rng = noise::Rng::new(opts.reference_noise());
        self.mixed_transform_pending = opts.compat == Policy::Reference;
        self
    }

    /// Selects decoding conventions and starts a new noise sequence.
    #[must_use]
    pub fn with_policy(self, policy: Policy) -> Self {
        let mut opts = self.opts;
        opts.compat = policy;
        self.with_options(opts)
    }

    /// Drop overlap/delay history and restart the compatible noise stream.
    pub fn reset(&mut self) {
        self.rng.reset_compatible();
        self.indep.reset();
        for d in self.deps.iter_mut().flatten() {
            d.reset();
        }
        for b in &mut self.last_block {
            b.fill(0.0);
        }
        self.last_layout = None;
        self.mixed_transform_pending = self.opts.compat == Policy::Reference;
    }

    /// Size `out` for `len` samples per channel of `layout`, charging it first.
    fn prepare_output(
        &mut self,
        out: &mut AudioFrame,
        layout: &ChannelLayout,
        rate: u32,
        len: usize,
    ) -> Result<(), DecodeError> {
        out.try_resize(layout.channels(), len, &mut self.output_charge)?;
        out.layout = *layout;
        out.sample_rate = rate;
        out.samples_per_channel = len;
        out.sample_format = SampleFormat::Float;
        Ok(())
    }

    /// Record the bit positions of every following access unit (off by default).
    #[cfg(feature = "reference-trace")]
    pub fn set_trace(&mut self, on: bool) {
        self.trace.enabled = on;
    }

    /// The bit positions recorded for the last access unit.
    #[cfg(feature = "reference-trace")]
    pub fn trace(&self) -> &Trace {
        &self.trace
    }

    /// Decodes one AC-3 syncframe or one E-AC-3 independent substream and its dependents.
    /// Replaces `out`; a refusal leaves `samples_per_channel == 0`.
    ///
    /// # Errors
    ///
    /// Returns a typed refusal for an invalid or unsupported access unit or a storage
    /// limit. Under [`CrcPolicy::Reject`], a failing CRC or a truncated frame is refused.
    pub fn decode(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<FrameInfo, DecodeError> {
        let result = self.decode_access_unit(au, out);
        if result.is_err() {
            out.clear();
        }
        result
    }

    fn decode_access_unit(
        &mut self,
        au: &[u8],
        out: &mut AudioFrame,
    ) -> Result<FrameInfo, DecodeError> {
        let mut program = self.program(au)?;
        let first = program.frames[0].header;
        let ProgramLayout { layout, maps } =
            program_layout(au, &mut program.frames[..program.len])?;
        let dual_mono = first.audio_coding_mode() == AudioCodingMode::DualMono;
        let rate = program.sample_rate;
        let samples = first.samples();

        if first.frame_bytes > au.len() {
            let truncated = DecodeError::Truncated {
                needed: first.frame_bytes,
                available: au.len(),
            };
            // The CRC words of a frame cut short are missing, so under `Reject` the frame
            // is refused as unverifiable rather than concealed.
            if first.syntax == Syntax::Eac3 || self.opts.crc == CrcPolicy::Reject {
                return Err(truncated);
            }
            let dialnorm = header::ac3_dialnorm([au[6], au[7]], first.audio_coding_mode());
            return self.conceal_truncated(&first, layout, rate, truncated, dialnorm, out);
        }

        let crc_ok = self.check_crcs(au, &program)?;
        self.prepare_output(out, &layout, rate, samples)?;
        let mut info = FrameInfo::new(&first, layout, rate);
        info.crc_ok = crc_ok;
        if !crc_ok {
            info.concealment.insert(Concealment::CHECKSUM_FAILED);
        }
        self.decode_substreams(au, &program, &maps, out, &mut info)?;
        self.remember_last_block(out, dual_mono);
        if self.opts.compat == Policy::Specification {
            info.downmix = self.specification_downmix(first.syntax);
        }
        self.last_downmix = info.downmix;
        Ok(info)
    }

    #[inline(always)]
    fn check_crcs(&self, au: &[u8], program: &Program) -> Result<bool, DecodeError> {
        let mut crc_ok = true;
        for f in program.frames() {
            let (c1, c2) = check_crc(&au[f.offset..f.offset + f.header.frame_bytes], &f.header);
            if !(c1 && c2) {
                crc_ok = false;
                if self.opts.crc == CrcPolicy::Reject {
                    return Err(DecodeError::CrcMismatch {
                        crc1_ok: c1,
                        crc2_ok: c2,
                    });
                }
            }
        }
        Ok(crc_ok)
    }

    #[inline(always)]
    fn decode_substreams(
        &mut self,
        au: &[u8],
        program: &Program,
        maps: &[PlaneMap],
        out: &mut AudioFrame,
        info: &mut FrameInfo,
    ) -> Result<(), DecodeError> {
        self.trace.frames.clear();
        for (i, (f, &map)) in program.frames().iter().zip(maps).enumerate() {
            let h = f.header;
            let fb = &au[f.offset..f.offset + h.frame_bytes];
            self.buf[..fb.len()].copy_from_slice(fb);
            self.buf[fb.len()..fb.len() + PAD].fill(0);
            let sub: &mut Substream = if i == 0 {
                &mut self.indep
            } else {
                dependent(&mut self.deps, &self.budget, h.substream_id as usize)?
            };
            let mut sink = BlockSink {
                planes: &mut out.planes,
                map,
                scratch: &mut self.scratch,
            };
            let ntrace = self.trace.frames.len();
            let r = sub.decode_frame(
                &self.buf[..fb.len() + PAD],
                &h,
                f.prefix,
                &mut self.imdct,
                &mut self.rng,
                self.opts,
                self.groups,
                &mut sink,
                &mut self.trace,
                &mut self.mixed_transform_pending,
            );
            if let Some(t) = self.trace.frames.get_mut(ntrace) {
                t.offset = f.offset;
            }
            info.downmix = downmix_info(
                Policy::Reference,
                h.syntax == Syntax::Eac3,
                sub.audio_coding_mode,
                &sub.downmix,
            );
            if i == 0 {
                info.dialnorm = sub.dialnorm;
                info.features = sub.features;
                info.downmix_codes = sub.downmix;
            }
            info.substreams += 1;
            if let Err(BlockFailure {
                blocks_written,
                reason,
            }) = r
            {
                if self.opts.compat == Policy::Specification
                    && matches!(reason, DecodeError::Unsupported(Feature::EnhancedCoupling))
                {
                    return Err(reason);
                }
                info.report_repeat(reason);
                let layout = BlockLayout {
                    layout: info.layout,
                    dual_mono: info.dual_mono,
                };
                let last = (self.last_layout == Some(layout)).then_some(&*self.last_block);
                repeat_blocks(
                    out,
                    map.into_iter().flatten(),
                    blocks_written..h.num_blocks,
                    last,
                );
            }
        }
        Ok(())
    }

    #[inline(always)]
    fn remember_last_block(&mut self, out: &AudioFrame, dual_mono: bool) {
        let layout = out.layout;
        let last = out.samples_per_channel - 256;
        for p in 0..layout.channels() {
            self.last_block[p].copy_from_slice(&out.planes[p][last..last + 256]);
        }
        self.last_layout = Some(BlockLayout { layout, dual_mono });
    }

    /// The syncframes of program 0 that `au` starts with: independent substream 0 and
    /// the dependent substreams that follow it, up to the next independent substream.
    fn program(&self, au: &[u8]) -> Result<Program, DecodeError> {
        let first = parse_header(au)?;
        if first.syntax == Syntax::Ac3 && first.bsid > 8 && self.opts.compat != Policy::Reference {
            return Err(DecodeError::Unsupported(Feature::BitstreamId(first.bsid)));
        }
        if first.stream_type == StreamType::Dependent || first.substream_id != 0 {
            return Err(DecodeError::MissingIndependentSubstream);
        }
        let mut program = Program {
            frames: [SyncframeRef {
                offset: 0,
                header: first,
                prefix: None,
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
                if self.opts.compat != Policy::Reference {
                    return Err(DecodeError::Invalid(
                        "dependent substream block count/rate mismatch",
                    ));
                }
                // FFmpeg 9.0.2 drops a dependent whose rate or block count differs from the
                // independent substream ("non-compatible") and outputs the core alone, e.g.
                // a bsid 9 core (24 kHz) with a 48 kHz dependent. Behind a bsid 9/10 core
                // it then labels the output with the dependent's rate (an FFmpeg quirk,
                // black-box); behind any other core the core's rate is kept.
                if first.syntax == Syntax::Ac3 && first.bsid > 8 {
                    program.sample_rate = h.sample_rate;
                }
            } else {
                program.frames[program.len] = SyncframeRef {
                    offset: off,
                    header: h,
                    prefix: None,
                };
                program.len += 1;
            }
            off += h.frame_bytes;
        }
        // FFmpeg 9.0.2 refuses E-AC-3 reduced sample rates (fscod2) in any substream it would
        // decode and outputs nothing for the access unit (black-box).
        if self.opts.compat == Policy::Reference
            && program
                .frames()
                .iter()
                .any(|f| f.header.syntax == Syntax::Eac3 && f.header.fscod == 3)
        {
            return Err(DecodeError::Unsupported(Feature::Eac3ReducedSampleRate));
        }
        Ok(program)
    }

    // Keeps the Annex D projection out of the per-substream loop.
    #[inline(never)]
    fn specification_downmix(&self, syntax: Syntax) -> Option<DownmixInfo> {
        downmix_info(
            Policy::Specification,
            syntax == Syntax::Eac3,
            self.indep.audio_coding_mode,
            &self.indep.downmix,
        )
    }

    /// AC-3 frame cut short: six repeats of the last decoded block, or silence when the
    /// layout changed (FFmpeg-compatible concealment).
    fn conceal_truncated(
        &mut self,
        first: &FrameHeader,
        layout: ChannelLayout,
        rate: u32,
        truncated: DecodeError,
        dialnorm: u8,
        out: &mut AudioFrame,
    ) -> Result<FrameInfo, DecodeError> {
        let dual_mono = first.audio_coding_mode() == AudioCodingMode::DualMono;
        let samples = first.samples();
        self.prepare_output(out, &layout, rate, samples)?;
        let same = self.last_layout == Some(BlockLayout { layout, dual_mono });
        let last = same.then_some(&*self.last_block);
        repeat_blocks(out, 0..layout.channels(), 0..first.num_blocks, last);
        let mut info = FrameInfo {
            dialnorm,
            downmix_codes: self.indep.downmix,
            // The header of the truncated frame is not decoded; repeat the last info.
            downmix: if same {
                self.last_downmix
            } else {
                downmix_info(
                    self.opts.compat,
                    false,
                    first.audio_coding_mode(),
                    &DownmixCodes::default(),
                )
            },
            ..FrameInfo::new(first, layout, rate)
        };
        info.report_repeat(truncated);
        info.concealment.insert(Concealment::CHECKSUM_UNVERIFIED);
        Ok(info)
    }
}

impl FrameInfo {
    fn report_repeat(&mut self, reason: DecodeError) {
        self.concealed.get_or_insert(reason);
        self.concealment.insert(Concealment::FRAME_REPEATED);
        match reason {
            DecodeError::Truncated { .. } => self.concealment.insert(Concealment::INPUT_TRUNCATED),
            DecodeError::Unsupported(_) => self.concealment.insert(Concealment::UNSUPPORTED_TOOL),
            _ => {}
        }
    }

    /// The summary of an access unit led by `first`, before any syncframe is decoded.
    fn new(first: &FrameHeader, layout: ChannelLayout, sample_rate: u32) -> Self {
        FrameInfo {
            syntax: first.syntax,
            bsid: first.bsid,
            acmod: first.acmod,
            lfeon: first.lfeon,
            dialnorm: 0,
            sample_rate,
            samples: first.samples(),
            layout,
            dual_mono: first.audio_coding_mode() == AudioCodingMode::DualMono,
            substreams: 0,
            crc_ok: false,
            concealed: None,
            concealment: Concealment::default(),
            features: FrameFeatures::default(),
            downmix_codes: DownmixCodes::default(),
            downmix: None,
        }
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
    let chanmap = f.prefix.and_then(|prefix| prefix.channel_map);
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

/// The output layout of a program in native order and the plane of every coded channel.
/// A speaker written by a later substream replaces the earlier one.
fn program_layout(au: &[u8], frames: &mut [SyncframeRef]) -> Result<ProgramLayout, DecodeError> {
    let too_many = DecodeError::Invalid("more than 16 channels");
    let mut speakers = [Speaker::FrontCenter; MAX_CHANNELS];
    let mut nsp = 0usize;
    let mut mask = 0u64;
    let mut coded = [[None; NCH]; MAX_PROGRAM_FRAMES];
    for (i, f) in frames.iter_mut().enumerate() {
        if i > 0 && f.offset + f.header.frame_bytes > au.len() {
            // A truncated dependent substream cannot be decoded.
            return Err(DecodeError::Truncated {
                needed: f.offset + f.header.frame_bytes,
                available: au.len(),
            });
        }
        if f.header.stream_type == StreamType::Dependent {
            let frame = &au[f.offset..f.offset + f.header.frame_bytes];
            f.prefix = Some(peek_eac3_prefix(frame, &f.header));
        }
        coded[i] = coded_speakers(f)?;
        for sp in coded[i].iter().flatten() {
            if mask & sp.mask() == 0 {
                mask |= sp.mask();
                *speakers.get_mut(nsp).ok_or(too_many)? = *sp;
                nsp += 1;
            }
        }
    }
    // Native order; the speakers are unique by construction.
    speakers[..nsp].sort_unstable();
    let layout = ChannelLayout::new(speakers[..nsp].iter().copied()).ok_or(too_many)?;
    let mut maps: [PlaneMap; MAX_PROGRAM_FRAMES] = [[None; NCH]; MAX_PROGRAM_FRAMES];
    let mut later = 0;
    for (map, coded) in maps.iter_mut().zip(&coded).take(frames.len()).rev() {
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

/// Repeats the previous block over each selected plane (A/52 7.10).
/// At block zero, uses the last access unit's block or fills with silence.
fn repeat_blocks(
    out: &mut AudioFrame,
    planes: impl Iterator<Item = usize>,
    blocks: core::ops::Range<usize>,
    last: Option<&[[f32; 256]; MAX_CHANNELS]>,
) {
    if blocks.is_empty() {
        return;
    }
    for p in planes {
        let plane = &mut out.planes[p];
        if blocks.start == 0 {
            match last {
                Some(last) => plane[..256].copy_from_slice(&last[p]),
                None => plane[..256].fill(0.0),
            }
        }
        for b in blocks.start.max(1)..blocks.end {
            let dst = b * 256;
            plane.copy_within(dst - 256..dst, dst);
        }
    }
}

/// A dependent substream's state, charged to the decoder's pool.
type Dependent = Charged<Box<Substream>>;

/// Dependent substream `id`, created and charged the first time a stream names it.
fn dependent<'a>(
    deps: &'a mut [Option<Dependent>],
    budget: &Budget,
    id: usize,
) -> Result<&'a mut Substream, DecodeError> {
    Ok(match &mut deps[id] {
        Some(sub) => sub,
        slot => slot.insert(Charged::boxed(budget, Substream::new())?),
    })
}

impl AudioDecoder for Decoder {
    type Error = DecodeError;

    fn decode(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<Decoded, DecodeError> {
        let info = Decoder::decode(self, au, out)?;
        Ok(Decoded {
            downmix: info.downmix.map(|info| info.levels()),
            concealment: info.concealment,
        })
    }

    fn reset(&mut self) {
        Decoder::reset(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_dependent_substream_leaves_its_slot_empty() {
        let budget = Budget::new(64 * 1024).unwrap();
        let mut deps: Vec<Option<Dependent>> = (0..8).map(|_| None).collect();
        assert!(matches!(
            dependent(&mut deps, &budget, 3),
            Err(DecodeError::Budget(Error::Limit { .. }))
        ));
        assert!(deps[3].is_none());
        let budget = Budget::new(1 << 20).unwrap();
        dependent(&mut deps, &budget, 3).unwrap();
        let used = budget.used();
        dependent(&mut deps, &budget, 3).unwrap();
        assert_eq!(
            budget.used(),
            used,
            "an existing substream is not charged again"
        );
    }

    #[test]
    fn the_default_limit_holds_eight_dependents_and_a_full_frame() {
        let budget = Budget::new(Limits::default().live_storage_bytes).unwrap();
        let mut deps: Vec<Option<Dependent>> = (0..8).map(|_| None).collect();
        for id in 0..8 {
            dependent(&mut deps, &budget, id).unwrap();
        }
        let mut charge = Reservation::empty(&budget);
        AudioFrame::default()
            .try_resize(MAX_CHANNELS, 1536, &mut charge)
            .unwrap();
        assert!(budget.used() * 2 < budget.limit(), "{}", budget.used());
    }

    #[test]
    fn substream_state_stays_below_128_kib() {
        let size = size_of::<Substream>();
        assert!(size < 128 * 1024, "{size} bytes");
    }
}
