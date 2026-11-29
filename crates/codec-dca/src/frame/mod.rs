//! Frame decoding stages: core frame and channel set headers (Tables 5-1, 5-21), core
//! subframes, optional information, and the core-embedded XCh / X96 extensions
//! (clause 6), followed by output synthesis.

mod synthesis;

use std::sync::LazyLock;

use crate::bits::BitReader;
use crate::compat::ffmpeg::Policy;
use crate::header::{ArrangementMode, ExtensionAudio, FrameHeader, LfeInterpolation, SetHeader};
use crate::lfe::{Lfe2x, LfeFir, LfeState};
use crate::qmf::{Qmf, QmfState};
use crate::subframe::{self, SideInfo, SubBuf, SubframeParams};
use crate::{AudioFrame, DecodeError, Speaker, tables, x96};
use triergon_codec::{Budget, BudgetVec, Charged, Error, Reservation};

/// Maximum coded primary channels (core 5 + extension channels).
const MAX_SLOTS: usize = 8;
/// Output scale: core PCM is 24-bit integer domain.
const OUT_SCALE: f64 = 1.0 / 8_388_608.0;
/// Synthesis gain applied to the C.3.6 prototype: the 0.25 of the modulation stage times
/// 2^7.5. C.3.6 leaves its output `rScale` unspecified; 2^7.5 is the black-box
/// calibration against FFmpeg's float output.
const QMF_GAIN: f64 = 0.25 * 128.0 * std::f64::consts::SQRT_2;
/// X96 64-band synthesis gain (black-box calibration).
const QMF64_GAIN: f64 = 0.25 * 256.0 * std::f64::consts::SQRT_2;

static QMF_NONPERFECT: LazyLock<Qmf<512>> =
    LazyLock::new(|| Qmf::new::<32>(&tables::QMF_NONPERFECT, QMF_GAIN * OUT_SCALE));
static QMF_PERFECT: LazyLock<Qmf<512>> =
    LazyLock::new(|| Qmf::new::<32>(Policy::Specification.prototype(), QMF_GAIN * OUT_SCALE));
static QMF_REFERENCE: LazyLock<Qmf<512>> =
    LazyLock::new(|| Qmf::new::<32>(Policy::Reference.prototype(), QMF_GAIN * OUT_SCALE));
static QMF_X96: LazyLock<Qmf<1024>> =
    LazyLock::new(|| Qmf::new::<64>(&tables::X96_FIR, QMF64_GAIN * OUT_SCALE));
static LFE_FIR: LfeFir = LfeFir::new(OUT_SCALE);

fn perfect_bank(policy: Policy) -> &'static Qmf<512> {
    match policy {
        Policy::Specification => &QMF_PERFECT,
        Policy::Reference => &QMF_REFERENCE,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Config {
    audio_mode: ArrangementMode,
    lfe_mode: LfeInterpolation,
    perfect_reconstruction: bool,
    rate: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DecodedExtension {
    #[default]
    None,
    Xch,
    X96,
}

#[derive(Clone, Copy, Debug)]
struct PreviousFrame {
    config: Config,
    extension: DecodedExtension,
    /// Largest frame since the last configuration change in compatibility mode.
    max_blocks: u8,
}

/// 32-band synthesis history of one slot.
type History32 = QmfState<512>;

/// The X96 64-band filter bank, created when a stream first carries X96.
#[derive(Debug)]
struct X96Bank {
    qmf: &'static Qmf<1024>,
    /// One history per coded slot.
    state: BudgetVec<QmfState<1024>>,
}

/// Rows are allocated at the first supported X96 header. The synthesis bank
/// is charged only after the extension has decoded and the output fits.
#[derive(Debug)]
struct X96Rows {
    rows: SubBuf,
    bank: Option<Charged<Box<X96Bank>>>,
}

struct X96Ready<'a> {
    rows: &'a mut SubBuf,
    bank: &'a mut X96Bank,
}

impl X96Rows {
    fn ready(&mut self, budget: &Budget) -> Result<X96Ready<'_>, Error> {
        let bank = match &mut self.bank {
            Some(bank) => bank,
            slot => slot.insert(X96Bank::new(budget)?),
        };
        Ok(X96Ready {
            rows: &mut self.rows,
            bank,
        })
    }
}

#[derive(Debug)]
struct X96Decoder {
    rows: Option<X96Rows>,
    side: Box<x96::X96Side>,
    noise: x96::Noise,
}

struct X96Frame<'a> {
    rows: &'a mut X96Rows,
    noise: x96::Noise,
}

/// Frame decoding state apart from the normalization buffer.
#[derive(Debug)]
pub(crate) struct FrameDecoder {
    sub: SubBuf,
    side: Box<SideInfo>,
    previous: Option<PreviousFrame>,
    policy: Policy,
    x96: X96Decoder,
    synthesis: Synthesis,
    budget: Budget,
}

#[derive(Debug)]
struct Synthesis {
    qmf_np: &'static Qmf<512>,
    qmf_pr: &'static Qmf<512>,
    qstate: Box<[History32]>,
    lfe_state: LfeState,
    lfe_dec: [f32; 128],
    /// Time-major synthesis input of one slot (blocks x bands).
    tbuf: BudgetVec<f32>,
    lfe2x: Lfe2x,
    lfe48: BudgetVec<f32>,
    output_charge: Reservation,
}

impl X96Bank {
    fn new(budget: &Budget) -> Result<Charged<Box<Self>>, Error> {
        let state = BudgetVec::try_filled(budget, QmfState::new(), MAX_SLOTS)?;
        Charged::boxed(
            budget,
            Self {
                qmf: &QMF_X96,
                state,
            },
        )
    }

    fn reset(&mut self) {
        for q in self.state.iter_mut() {
            q.reset();
        }
    }
}

impl FrameDecoder {
    pub(crate) fn new(budget: &Budget, policy: Policy) -> Self {
        Self {
            sub: SubBuf::new(budget, MAX_SLOTS, 32),
            side: Box::new(SideInfo::new()),
            previous: None,
            policy,
            x96: X96Decoder {
                rows: None,
                side: Box::new(x96::X96Side::new()),
                noise: x96::Noise::INITIAL,
            },
            synthesis: Synthesis {
                qmf_np: &QMF_NONPERFECT,
                qmf_pr: perfect_bank(policy),
                qstate: (0..MAX_SLOTS).map(|_| QmfState::new()).collect(),
                lfe_state: LfeState::default(),
                lfe_dec: [0.0; 128],
                tbuf: BudgetVec::new(budget),
                lfe2x: Lfe2x::default(),
                lfe48: BudgetVec::new(budget),
                output_charge: Reservation::empty(budget),
            },
            budget: budget.clone(),
        }
    }

    pub(crate) fn set_policy(&mut self, policy: Policy) {
        if self.policy != policy {
            self.policy = policy;
            self.synthesis.qmf_pr = perfect_bank(policy);
            self.reset();
        }
    }

    pub(crate) fn reset(&mut self) {
        for q in &mut self.synthesis.qstate {
            q.reset();
        }
        if let Some(bank) = self
            .x96
            .rows
            .as_mut()
            .and_then(|x96| x96.bank.as_deref_mut())
        {
            bank.reset();
        }
        self.synthesis.lfe_state.reset();
        self.synthesis.lfe2x.reset();
        self.x96.noise = x96::Noise::INITIAL;
        self.previous = None;
    }
}

/// Per-frame values shared by the decoding stages.
struct CoreFrame<'a> {
    h: FrameHeader,
    set: SetHeader,
    /// The frame bytes (FSIZE).
    data: &'a [u8],
    /// Coded channel order of the core channels.
    speakers: &'static [Speaker],
    nsubfs: usize,
    /// Subsubframe count of each subframe.
    sf_nssc: [usize; 16],
    config: Config,
    config_changed: bool,
    previous_extension: DecodedExtension,
    max_blocks: u8,
    grows: bool,
    /// The subband history of the previous frame continues.
    keep: bool,
    params: SubframeParams,
}

impl FrameDecoder {
    // The split core and X96 parsers with inline stages save at least 0.000001% instructions.
    pub(crate) fn decode_normalized(
        &mut self,
        data: &[u8],
        out: &mut AudioFrame,
    ) -> Result<triergon_codec::Concealment, DecodeError> {
        use triergon_codec::Concealment;

        let (mut f, mut br) = self.begin_frame(data)?;
        let mut band_counts = [0u8; 8];
        band_counts[..f.set.channels].copy_from_slice(&f.set.coded_bands[..f.set.channels]);
        self.decode_core(&mut br, &mut f, &band_counts)?;
        let core_end = optional_info(&mut br, &f);

        // Core-embedded extensions (clause 6).
        if f.h.extension_present
            && f.h.extension_type == ExtensionAudio::Xxch
            && aligned_syncs(f.data, core_end, XXCH_SYNC, 4)
                .next()
                .is_some()
        {
            // XXCH inside the core substream (clause 6.5) is not implemented: no selected
            // vector carries it (every 7.1 vector puts XXCH in the extension substream).
            return Err(DecodeError::Unsupported(
                "XXCH channel extension in the core substream",
            ));
        }
        let mut nslots = f.set.channels;
        let mut xch = false;
        if f.h.extension_present
            && f.h.extension_type == ExtensionAudio::Xch
            && let Some(pos) = find_xch(f.data, core_end)
        {
            self.decode_xch(&f, pos, &mut band_counts)?;
            nslots += 1;
            xch = true;
        }
        let x96_pos = (f.h.extension_present && f.h.extension_type == ExtensionAudio::X96)
            .then(|| find_x96(f.data, core_end))
            .flatten();
        let x96 = match x96_pos {
            Some(pos) => self.x96.decode(&f, pos, &self.budget, self.policy)?,
            None => None,
        };
        let have_x96 = x96.is_some();
        // Charge all output and synthesis storage before committing any more history.
        let (plane_of, lfe_plane) = self.synthesis.output_layout(out, &f, xch, have_x96)?;
        let mut x96 = x96
            .map(|frame| {
                frame
                    .rows
                    .ready(&self.budget)
                    .map(|ready| (ready, frame.noise))
            })
            .transpose()?;
        self.synthesis.prepare_synthesis(
            &mut self.sub,
            &f,
            nslots,
            (xch && f.previous_extension != DecodedExtension::Xch).then_some(f.set.channels),
            x96.as_mut().map(|(ready, _)| ready),
        )?;
        synthesis::postprocess_subbands(
            &mut self.sub,
            &f,
            xch,
            x96.as_mut().map(|(ready, _)| &mut *ready.rows),
        );
        let next_noise = x96.as_ref().map(|(_, noise)| *noise);
        self.synthesis.synthesize(
            &self.sub,
            out,
            &f,
            nslots,
            x96.map(|(ready, _)| ready),
            &plane_of,
        );
        if let Some(noise) = next_noise {
            self.x96.noise = noise;
        } else if f.config_changed {
            self.x96.noise = x96::Noise::INITIAL;
        }
        self.previous = Some(PreviousFrame {
            config: f.config,
            extension: if xch {
                DecodedExtension::Xch
            } else if have_x96 {
                DecodedExtension::X96
            } else {
                DecodedExtension::None
            },
            max_blocks: f.max_blocks,
        });
        if let Some(lp) = lfe_plane {
            self.synthesis
                .synthesize_lfe(out, lp, &f, have_x96, self.policy);
        }

        let mut concealment = Concealment::default();
        if f.h.crc_present {
            concealment.insert(Concealment::CHECKSUM_UNVERIFIED);
        }
        if f.h.extension_present {
            match f.h.extension_type {
                ExtensionAudio::Xch if !xch => concealment.insert(Concealment::EXTENSION_MISSING),
                ExtensionAudio::X96 if !have_x96 => concealment.insert(if x96_pos.is_some() {
                    Concealment::EXTENSION_SKIPPED
                } else {
                    Concealment::EXTENSION_MISSING
                }),
                ExtensionAudio::Xxch => concealment.insert(Concealment::EXTENSION_MISSING),
                ExtensionAudio::Other => concealment.insert(Concealment::EXTENSION_SKIPPED),
                _ => {}
            }
        }
        Ok(concealment)
    }

    /// Frame header and primary audio coding header, and the history continuity rule.
    #[inline(always)]
    fn begin_frame<'a>(
        &mut self,
        data: &'a [u8],
    ) -> Result<(CoreFrame<'a>, BitReader<'a>), DecodeError> {
        let mut br = BitReader::new(data);
        let h = FrameHeader::parse(&mut br)?;
        if h.frame_bytes > data.len() {
            return Err(DecodeError::Invalid("frame shorter than FSIZE"));
        }
        let frame = &data[..h.frame_bytes];
        let mut br = {
            let pos = br.position();
            let mut b = BitReader::new(frame);
            b.seek(pos);
            b
        };
        let speakers = audio_mode_speakers(h.audio_mode).ok_or(DecodeError::Unsupported(
            "AMODE above 9 (more than 5 core channels)",
        ))?;
        if h.deficit_samples_minus_one != 31 {
            // FFmpeg (reference) refuses deficit-sample frames.
            return Err(DecodeError::Unsupported("deficit samples (SHORT != 31)"));
        }
        let nsubfs = br.read(4) as usize + 1;
        let set = SetHeader::parse(&mut br, h.crc_present)?;
        if set.channels != speakers.len() {
            return Err(DecodeError::Invalid("PCHS does not match AMODE"));
        }
        let cfg = Config {
            audio_mode: h.audio_mode,
            lfe_mode: h.lfe_mode,
            perfect_reconstruction: h.perfect_reconstruction,
            rate: h.sample_rate,
        };
        let previous = self.previous.filter(|frame| frame.config == cfg);
        let config_changed = previous.is_none();
        let previous_extension = previous.map_or(DecodedExtension::None, |frame| frame.extension);
        let max_blocks = previous.map_or(0, |frame| frame.max_blocks);
        // FFmpeg (reference) loses the ADPCM and LFE histories whenever a frame needs more
        // subband samples than any frame since the last reset (observed with the
        // `lfe_mixed` / `size_changes_adpcm` synthetic streams).
        let grows = h.blocks > usize::from(max_blocks) && self.policy == Policy::Reference;
        let keep = !config_changed && h.predictor_history && !grows;
        self.sub.start_frame(0..set.channels, h.blocks, keep)?;

        let params = SubframeParams {
            nssc: 0,
            sync_each_subsubframe: h.sync_each_subsubframe,
            crc_present: h.crc_present,
            lossless: h.rate == 0x1F,
            dynamic_range_present: h.dynamic_range_present,
            lfe_mode: h.lfe_mode,
        };
        let f = CoreFrame {
            h,
            set,
            data: frame,
            speakers,
            nsubfs,
            sf_nssc: [0; 16],
            config: cfg,
            config_changed,
            previous_extension,
            max_blocks: if grows { h.blocks as u8 } else { max_blocks },
            grows,
            keep,
            params,
        };
        Ok((f, br))
    }

    /// Core subframes of the primary channel set, with the decimated LFE samples.
    #[inline(always)]
    fn decode_core(
        &mut self,
        br: &mut BitReader<'_>,
        f: &mut CoreFrame<'_>,
        band_counts: &[u8; 8],
    ) -> Result<(), DecodeError> {
        let h = &f.h;
        let params_base = &f.params;
        let mut t0 = 0usize;
        let mut lfe_pos = 0usize;
        for sf in 0..f.nsubfs {
            let nssc = br.read(2) as usize + 1;
            // PSC (partial subsubframe sample count) is read and ignored, as FFmpeg does.
            let _psc = br.read(3);
            if t0 + nssc * 8 > h.blocks {
                return Err(DecodeError::Invalid("subframes exceed NBLKS"));
            }
            f.sf_nssc[sf] = nssc;
            let p = SubframeParams {
                nssc,
                ..*params_base
            };
            let lfe = if h.lfe_mode != LfeInterpolation::Off {
                Some(&mut self.synthesis.lfe_dec[lfe_pos..])
            } else {
                None
            };
            subframe::decode_subframe(
                br,
                &f.set,
                &mut self.side,
                &p,
                &mut self.sub,
                0,
                t0,
                lfe,
                band_counts,
            )?;
            t0 += nssc * 8;
            lfe_pos += h.lfe_mode.decimated_per_subsubframe() * nssc;
        }
        if t0 != h.blocks {
            return Err(DecodeError::Invalid("subframes do not fill NBLKS"));
        }
        Ok(())
    }

    /// XCh extension (clause 6.4): one extra channel decoded into the slot after the core.
    #[inline(always)]
    fn decode_xch(
        &mut self,
        f: &CoreFrame<'_>,
        pos: usize,
        band_counts: &mut [u8; 8],
    ) -> Result<(), DecodeError> {
        let (h, set) = (&f.h, &f.set);
        let mut xb = BitReader::new(f.data);
        xb.seek(pos + 32 + 10 + 4);
        let xset = SetHeader::parse(&mut xb, h.crc_present)?;
        if xset.channels != 1 {
            return Err(DecodeError::Unsupported("XCh with more than one channel"));
        }
        // History for the XCh slot follows the core's continuity rule.
        band_counts[set.channels] = xset.coded_bands[0];
        let xkeep = f.keep && f.previous_extension == DecodedExtension::Xch;
        self.sub
            .start_frame(set.channels..set.channels + 1, h.blocks, xkeep)?;
        let mut xt0 = 0;
        for &nssc in &f.sf_nssc[..f.nsubfs] {
            let p = SubframeParams {
                nssc,
                dynamic_range_present: false,
                lfe_mode: LfeInterpolation::Off,
                ..f.params
            };
            subframe::decode_subframe(
                &mut xb,
                &xset,
                &mut self.side,
                &p,
                &mut self.sub,
                set.channels,
                xt0,
                None,
                band_counts,
            )?;
            xt0 += nssc * 8;
        }
        Ok(())
    }
}

impl X96Decoder {
    /// Decodes the residual rows of a supported 64-band extension (clause 6.2.4).
    #[inline(always)]
    fn decode(
        &mut self,
        f: &CoreFrame<'_>,
        pos: usize,
        budget: &Budget,
        policy: Policy,
    ) -> Result<Option<X96Frame<'_>>, DecodeError> {
        let (h, set) = (&f.h, &f.set);
        let mut xb = BitReader::new(f.data);
        xb.seek(pos + 32);
        let Some(xh) = x96::X96Header::parse(&mut xb, set.channels, h.crc_present)? else {
            return Ok(None);
        };
        let x96 = self.rows.get_or_insert_with(|| X96Rows {
            rows: SubBuf::new(budget, 5, 64),
            bank: None,
        });
        x96.rows.start_frame(
            0..set.channels,
            h.blocks,
            f.keep && f.previous_extension == DecodedExtension::X96,
        )?;
        let mut noise = if f.config_changed {
            x96::Noise::INITIAL
        } else {
            self.noise
        };
        let mut xt0 = 0;
        for &nssc in &f.sf_nssc[..f.nsubfs] {
            x96::decode_subframe(
                &mut xb,
                &xh,
                &mut self.side,
                &SubframeParams { nssc, ..f.params },
                &mut x96.rows,
                xt0,
                (policy == Policy::Specification).then_some(&mut noise),
            )?;
            xt0 += nssc * 8;
        }
        Ok(Some(X96Frame { rows: x96, noise }))
    }
}

/// Optional information (Table 5-30). It carries nothing the output depends on, and
/// FFmpeg treats malformed auxiliary data as non-fatal; it only bounds the search for
/// the extensions that follow. Returns the bit position where the core data ends.
#[inline(always)]
fn optional_info(br: &mut BitReader<'_>, f: &CoreFrame<'_>) -> usize {
    let h = &f.h;
    if h.timestamp_present {
        br.skip(32);
    }
    if h.auxiliary_data_present {
        let auxct = br.read(6) as usize;
        br.align(32);
        br.skip(auxct * 8);
    }
    if h.crc_present && h.dynamic_range_present {
        br.skip(16);
    }
    if br.overrun() {
        f.data.len() * 8
    } else {
        br.position()
    }
}

/// Core audio channel arrangements supported (AMODE 0..=9, Table 5-4): coded channel
/// order mapped to speakers.
fn audio_mode_speakers(audio_mode: ArrangementMode) -> Option<&'static [Speaker]> {
    use ArrangementMode::{
        DualMono, Mono, Stereo, StereoBackCenter, StereoSurroundPair, SumDifference, ThreeFront,
        ThreeFrontBackCenter, ThreeFrontSurroundPair, TotalStereo, Unsupported,
    };
    use Speaker::{BackCenter, FrontCenter, FrontLeft, FrontRight, SideLeft, SideRight};
    Some(match audio_mode {
        Mono => &[FrontCenter],
        DualMono | Stereo | SumDifference | TotalStereo => &[FrontLeft, FrontRight],
        ThreeFront => &[FrontCenter, FrontLeft, FrontRight],
        StereoBackCenter => &[FrontLeft, FrontRight, BackCenter],
        ThreeFrontBackCenter => &[FrontCenter, FrontLeft, FrontRight, BackCenter],
        StereoSurroundPair => &[FrontLeft, FrontRight, SideLeft, SideRight],
        ThreeFrontSurroundPair => &[FrontCenter, FrontLeft, FrontRight, SideLeft, SideRight],
        Unsupported => return None,
    })
}

/// XCh sync word (Table 6-17).
const XCH_SYNC: u32 = 0x5A5A_5A5A;
/// XXCh sync word (clause 6.5).
const XXCH_SYNC: u32 = 0x4700_4A03;

/// Bit positions of the 32-bit aligned occurrences of `sync` at or after `from_bit` that
/// leave at least `room` bytes, the sync word included, in `frame`.
fn aligned_syncs(
    frame: &[u8],
    from_bit: usize,
    sync: u32,
    room: usize,
) -> impl Iterator<Item = usize> + '_ {
    (from_bit.div_ceil(32) * 4..)
        .step_by(4)
        .take_while(move |&byte| byte + room <= frame.len())
        .filter(move |&byte| frame[byte..byte + 4] == sync.to_be_bytes())
        .map(|byte| byte * 8)
}

/// The XCh sync whose distance to the frame end is XChFSIZE + 1 (or, for legacy
/// streams, XChFSIZE) bytes.
fn find_xch(frame: &[u8], from_bit: usize) -> Option<usize> {
    aligned_syncs(frame, from_bit, XCH_SYNC, 8).find(|&p| {
        let mut b = BitReader::new(frame);
        b.seek(p + 32);
        let fs = b.read(10) as usize;
        let dist = frame.len() - p / 8;
        dist == fs + 1 || dist == fs
    })
}

/// The X96 sync (SYNC96) whose distance to the frame end is FSIZE96 bytes.
fn find_x96(frame: &[u8], from_bit: usize) -> Option<usize> {
    aligned_syncs(frame, from_bit, x96::X96_SYNC, 8).find(|&p| {
        let mut b = BitReader::new(frame);
        b.seek(p + 32);
        let fsize96 = b.read(12) as usize + 1;
        frame.len() - p / 8 == fsize96
    })
}
