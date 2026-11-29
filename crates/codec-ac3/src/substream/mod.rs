//! Decoding of one syncframe of one substream: bsi, (E-AC-3) audfrm, audio blocks,
//! exponents, bit allocation, mantissas, coupling, rematrixing, spectral extension, AHT,
//! dynamic range and the inverse transform.

mod bit_allocation;
mod block;
mod bsi;
mod coupling;
mod exponents;
mod mantissas;
mod reconstruct;

pub(crate) use exponents::ExpStrategy;

use crate::DecoderOptions;
use core::num::NonZeroUsize;

use crate::bitalloc::{BaCache, BaParams, BaRerun, CouplingLeak, Dba};
use crate::compat::ffmpeg::Policy;
use crate::error::DecodeError;
use crate::header::{AudioCodingMode, BsiPrefix, EAC3_BSI, FrameHeader, StreamType, Syntax};
use crate::imdct::Imdct;
use crate::noise::Rng;
use crate::trace::{FrameTrace, Trace};
use triergon_bitstream::BitReader;

pub(crate) const CPL: usize = 5;
pub(crate) const LFE: usize = 6;
pub(crate) const NCH: usize = 7;

pub(crate) struct BlockFailure {
    pub(crate) blocks_written: usize,
    pub(crate) reason: DecodeError,
}

/// Noise behaviour (diagnostic switch; normal decoding uses `Normal`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum NoiseMode {
    /// Dither and SPX noise as the specification describes.
    #[default]
    Normal,
    /// Replace dither, SPX noise and AHT zero-bin noise by zero.
    Off,
}

/// Downmix metadata as transmitted (raw codes; `None` when the field is absent).
/// AC-3: cmixlev/surmixlev (Tables 5.9/5.10), and for bsid 6 the Annex D xbsi1 fields.
/// E-AC-3: the mixmdate fields of Annex E Table E1.2 (code tables of Annex D).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DownmixCodes {
    /// AC-3 center mix level code (Table 5.9).
    pub cmixlev: Option<u8>,
    /// AC-3 surround mix level code (Table 5.10).
    pub surmixlev: Option<u8>,
    /// Preferred stereo downmix mode (Table D2.2).
    pub dmixmod: Option<u8>,
    /// Lt/Rt center mix level code (Table D2.3).
    pub ltrtcmixlev: Option<u8>,
    /// Lt/Rt surround mix level code (Table D2.4).
    pub ltrtsurmixlev: Option<u8>,
    /// Lo/Ro center mix level code (Table D2.5).
    pub lorocmixlev: Option<u8>,
    /// Lo/Ro surround mix level code (Table D2.6).
    pub lorosurmixlev: Option<u8>,
    /// E-AC-3 LFE mix level code (Annex E 2.3.1.11: 10 - code dB).
    pub lfemixlevcod: Option<u8>,
}

/// Coding tools used by a syncframe (diagnostics).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameFeatures {
    /// Channel coupling.
    pub coupling: bool,
    /// Coupling phase flags.
    pub phase_flags: bool,
    /// Rematrixing with a set flag.
    pub rematrix: bool,
    /// Block switching to the short transform.
    pub block_switch: bool,
    /// Dither for zero-bit mantissas.
    pub dither: bool,
    /// Delta bit allocation.
    pub delta_ba: bool,
    /// A dynamic range word.
    pub dynrng: bool,
    /// E-AC-3 spectral extension.
    pub spx: bool,
    /// E-AC-3 spectral extension attenuation.
    pub spx_atten: bool,
    /// E-AC-3 adaptive hybrid transform.
    pub aht: bool,
    /// E-AC-3 gain-adaptive quantization.
    pub gaq: bool,
    /// E-AC-3 transient pre-noise processing data (parsed, not applied).
    pub tpnp: bool,
    /// E-AC-3 frame exponent strategy.
    pub frame_expstr: bool,
    /// Skip fields.
    pub skip_fields: bool,
    /// E-AC-3 enhanced coupling (refused).
    pub ecpl: bool,
    /// Some audio block read past the end of the syncframe (corrupt or patched data).
    pub overrun: bool,
}

/// Fields whose change invalidates the overlap lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C, align(4))]
struct FrameConfig {
    mode: AudioCodingMode,
    lfeon: bool,
    rate_code: u8,
    rate_shift: u8,
}

const _: () = assert!(size_of::<Option<FrameConfig>>() == 4);

#[derive(Debug, Default)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
struct SpectralExtension {
    range: Option<SpectralRange>,
    #[cfg(target_pointer_width = "64")]
    _range_padding: usize,
    bands: usize,
    band_lengths: [usize; 18],
    coordinates: [[f32; 18]; 5],
    noise_blend: [[f32; 18]; 5],
    signal_blend: [[f32; 18]; 5],
}

/// Band boundaries of active spectral extension. Its first band is always positive.
#[derive(Clone, Copy, Debug)]
struct SpectralRange {
    start: NonZeroUsize,
    end: usize,
    copy_start: usize,
}

#[derive(Debug, Default)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
struct Coupling {
    subbands: usize,
    bands: usize,
    /// Coupling coordinates in Q29 (1.0 = 2^29); every coordinate is exact in it.
    coordinates: [[i32; 18]; 5],
    start: usize,
    end: usize,
}

#[derive(Debug, Default)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
struct BitAllocation {
    params: BaParams,
    coarse_offset: u8,
    fine_offset: [u8; NCH],
    fast_gain: [u8; NCH],
    coupling_leak: CouplingLeak,
}

/// Placement of E-AC-3 fine SNR offsets (Annex E, snroffststr).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum SnrOffsets {
    Frame,
    Block,
    Channel,
}

/// Whether a channel uses AHT and whether its six blocks of mantissas are available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Aht {
    Off,
    Pending,
    Ready,
}

impl Aht {
    fn when(enabled: bool) -> Self {
        if enabled { Self::Pending } else { Self::Off }
    }

    fn enabled(self) -> bool {
        self != Self::Off
    }
}

#[derive(Clone, Copy, Debug, Default)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
struct AudioFrameFields {
    block_switches: bool,
    dither_flags: bool,
    allocation_params: bool,
    fast_gain: bool,
    delta_allocation: bool,
    skip_fields: bool,
    #[cfg(target_pointer_width = "64")]
    _padding: u8,
}

#[derive(Debug)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
pub(crate) struct Substream {
    #[cfg(feature = "reference-trace")]
    phsflginu_pos: Option<usize>,
    // Preserve the following state offsets in 64-bit builds without tracing.
    #[cfg(all(not(feature = "reference-trace"), target_pointer_width = "64"))]
    _trace_padding: [usize; 2],
    pub downmix: DownmixCodes,
    pub features: FrameFeatures,
    dba: [Dba; NCH],
    pub nfchans: usize,
    /// Index into the hearing-threshold table (fscod, or fscod2 for reduced rates).
    hth_idx: usize,
    pub num_blocks: usize,
    dynrng: [f32; 2],
    spectral: SpectralExtension,
    coupling: Coupling,
    nrematbd: usize,
    exps: [[u8; 256]; NCH],
    endmant: [usize; NCH],
    strtmant: [usize; NCH],
    bap: [[u8; 256]; NCH],
    ba_cache: [BaCache; NCH],
    /// AHT: dequantized and inverse-DCT'd mantissas [ch][blk][bin] (before exponents).
    aht_coef: [[[f32; 256]; 6]; NCH],
    /// Current block transform coefficients as Q23 integers after the exponent shift.
    icoef: [[i32; 256]; NCH],
    /// Current block transform coefficients (float, dynamic range applied).
    coef: [[f32; 256]; NCH],
    /// Leading bins of `coef` that may be nonzero; the bins above are zero.
    coef_end: [usize; NCH],
    /// Overlap-add delay lines per coded channel (index CPL unused).
    pub delay: [[f32; 256]; NCH],
    rematflg: [bool; 4],
    configuration: Option<FrameConfig>,
    /// Bit-allocation rate shift for AC-3 bsid 9/10. Zero at the full rate.
    rate_shift: u32,
    cplbegf: i32,
    cplendf: i32,
    cplstre_blk: [bool; 6],
    cplinu_blk: [bool; 6],
    spxbndstrc: [bool; 18],
    cplbndstrc: [bool; 18],
    phsflg: [bool; 18],
    /// Exponent strategy per channel (fbw, CPL, LFE) per block.
    expstr: [[ExpStrategy; 6]; NCH],
    /// Coupling band index of each coupling sub-band (relative to cplbegf).
    cpl_sb_band: [u8; 18],
    #[cfg(target_pointer_width = "64")]
    _syntax_padding: u8,
    pub lfeon: bool,
    audio_frame: Option<AudioFrameFields>,
    aht: [Aht; NCH],
    // Preserve the offsets of the following fields on 64-bit targets.
    #[cfg(target_pointer_width = "64")]
    _aht_padding: [u8; NCH],
    chinspxatten: [bool; 5],
    firstspxcos: [bool; 5],
    firstcplcos: [bool; 5],
    firstcplleak: bool,
    cplbndstrc_set_in_frame: bool,
    blksw: [bool; 5],
    dithflag: [bool; 5],
    #[cfg(target_pointer_width = "64")]
    _spx_padding: u8,
    chinspx: [bool; 5],
    // Niche-encoded coupling bounds add 3.515078% instructions on stereo AC-3.
    cplinu: bool,
    chincpl: [bool; 5],
    phsflginu: bool,
    pub stream_type: StreamType,
    /// Bit allocation stages to re-run per channel.
    ba_rerun: [BaRerun; NCH],
    pub audio_coding_mode: AudioCodingMode,
    pub dialnorm: u8,
    snr_offsets: SnrOffsets,
    frmcsnroffst: u8,
    frmfsnroffst: u8,
    spxattencod: [u8; 5],
    allocation: BitAllocation,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Substream>() == 80_512);

/// Output routing for one substream: coded channel -> plane index.
pub(crate) type PlaneMap = [Option<usize>; NCH];

pub(crate) struct BlockSink<'a> {
    pub planes: &'a mut [Vec<f32>],
    pub map: PlaneMap,
    pub scratch: &'a mut [f32; 256],
}

impl BlockSink<'_> {
    fn block(&mut self, channel: usize, block: usize) -> &mut [f32; 256] {
        match self.map[channel] {
            Some(plane) => &mut self.planes[plane].as_chunks_mut::<256>().0[block],
            None => self.scratch,
        }
    }
}

impl Substream {
    fn frame_fields(&self) -> AudioFrameFields {
        self.audio_frame.unwrap_or(AudioFrameFields {
            block_switches: true,
            dither_flags: true,
            allocation_params: true,
            fast_gain: false,
            delta_allocation: true,
            skip_fields: true,
            #[cfg(target_pointer_width = "64")]
            _padding: 0,
        })
    }

    pub(crate) fn is_eac3(&self) -> bool {
        self.audio_frame.is_some()
    }

    #[expect(
        clippy::large_stack_arrays,
        reason = "built once per substream, then boxed"
    )]
    pub(crate) fn new() -> Self {
        Substream {
            #[cfg(target_pointer_width = "64")]
            _syntax_padding: 0,
            stream_type: StreamType::Independent,
            audio_coding_mode: AudioCodingMode::DualMono,
            lfeon: false,
            nfchans: 0,
            hth_idx: 0,
            rate_shift: 0,
            num_blocks: 6,
            dialnorm: 0,
            downmix: DownmixCodes::default(),
            configuration: None,
            audio_frame: None,
            snr_offsets: SnrOffsets::Frame,
            cplstre_blk: [false; 6],
            cplinu_blk: [false; 6],
            expstr: [[ExpStrategy::Reuse; 6]; NCH],
            aht: [Aht::Off; NCH],
            #[cfg(target_pointer_width = "64")]
            _aht_padding: [0; NCH],
            frmcsnroffst: 0,
            frmfsnroffst: 0,
            chinspxatten: [false; 5],
            spxattencod: [0; 5],
            firstspxcos: [true; 5],
            firstcplcos: [true; 5],
            firstcplleak: true,
            cplbndstrc_set_in_frame: false,
            blksw: [false; 5],
            dithflag: [false; 5],
            dynrng: [1.0; 2],
            #[cfg(target_pointer_width = "64")]
            _spx_padding: 0,
            chinspx: [false; 5],
            spectral: SpectralExtension::default(),
            spxbndstrc: [false; 18],
            cplinu: false,
            chincpl: [false; 5],
            phsflginu: false,
            #[cfg(feature = "reference-trace")]
            phsflginu_pos: None,
            #[cfg(all(not(feature = "reference-trace"), target_pointer_width = "64"))]
            _trace_padding: [0; 2],
            cplbegf: 0,
            cplendf: 0,
            cplbndstrc: [false; 18],
            coupling: Coupling::default(),
            cpl_sb_band: [0; 18],
            phsflg: [false; 18],
            rematflg: [false; 4],
            nrematbd: 0,
            exps: [[0; 256]; NCH],
            endmant: [0; NCH],
            strtmant: [0; NCH],
            bap: [[0; 256]; NCH],
            ba_rerun: [BaRerun::Psd; NCH],
            ba_cache: Default::default(),
            allocation: BitAllocation::default(),
            dba: [Dba::default(); NCH],
            aht_coef: [[[0.0; 256]; 6]; NCH],
            icoef: [[0; 256]; NCH],
            coef: [[0.0; 256]; NCH],
            coef_end: [0; NCH],
            delay: [[0.0; 256]; NCH],
            features: FrameFeatures::default(),
        }
    }

    pub(crate) fn reset(&mut self) {
        for d in &mut self.delay {
            d.fill(0.0);
        }
        self.configuration = None;
        self.ba_rerun = [BaRerun::Psd; NCH];
    }

    /// Full-bandwidth channels followed by any requested coupling and LFE channels.
    fn channels(&self, coupling: bool) -> impl Iterator<Item = usize> + use<> {
        (0..self.nfchans)
            .chain(coupling.then_some(CPL))
            .chain(self.lfeon.then_some(LFE))
    }

    /// Decode one syncframe already copied (with zero padding) into `buf`.
    /// On error returns the number of blocks fully output before the error.
    #[expect(
        clippy::too_many_arguments,
        reason = "the decoder state a syncframe decodes against, borrowed field by field"
    )]
    pub(crate) fn decode_frame(
        &mut self,
        buf: &[u8],
        header: &FrameHeader,
        prefix: BsiPrefix,
        imdct: &mut Imdct,
        rng: &mut Rng,
        options: DecoderOptions,
        sink: &mut BlockSink<'_>,
        trace: &mut Trace,
        mixed_transform_pending: &mut bool,
    ) -> Result<(), BlockFailure> {
        let frame_bytes = header.frame_bytes;
        let eac3 = header.syntax == Syntax::Eac3;
        self.features = FrameFeatures::default();
        let mut br = match prefix {
            BsiPrefix::Ac3(prefix) => {
                let mut br = BitReader::at(buf, usize::from(prefix.end_bit));
                self.parse_bsi_ac3(&mut br, header, prefix);
                br
            }
            BsiPrefix::Eac3(prefix) => {
                let mut br = BitReader::at(buf, EAC3_BSI);
                let rate = if header.fscod == 3 {
                    (buf[4] >> 4) & 3
                } else {
                    header.fscod
                };
                self.parse_bsi_eac3(&mut br, header, prefix, usize::from(rate));
                br
            }
        };
        if trace.enabled() {
            trace.frames.push(FrameTrace {
                frame_bytes,
                eac3,
                num_blocks: self.num_blocks,
                nfchans: self.nfchans,
                ..Default::default()
            });
        }
        if eac3 {
            self.parse_audfrm(&mut br, frame_bytes / 2, trace)
                .map_err(|reason| BlockFailure {
                    blocks_written: 0,
                    reason,
                })?;
        }
        // Delta bit allocation and dynamic range do not persist across syncframes.
        for (d, rerun) in self.dba.iter_mut().zip(self.ba_rerun.iter_mut()) {
            if d.active {
                d.active = false;
                *rerun = (*rerun).max(BaRerun::Mask);
            }
        }
        self.dynrng = [1.0; 2];
        let frame_bits = frame_bytes * 8;
        for blk in 0..self.num_blocks {
            self.parse_block(&mut br, blk, rng, options, trace)
                .map_err(|reason| BlockFailure {
                    blocks_written: blk,
                    reason,
                })?;
            if br.position() > frame_bits {
                // The reference policy reads zeros past the end of the syncframe.
                self.features.overrun = true;
                if options.compat == Policy::Specification {
                    return Err(BlockFailure {
                        blocks_written: blk,
                        reason: DecodeError::Invalid("audio block overruns syncframe"),
                    });
                }
            }
            self.reconstruct(rng, options.noise);
            if *mixed_transform_pending
                && (1..self.nfchans).any(|ch| self.blksw[ch] != self.blksw[0])
            {
                *mixed_transform_pending = false;
                self.remap_mixed_transform_overlap();
            }
            self.synthesize(blk, imdct, sink);
        }
        if let Some(t) = trace.cur() {
            t.audio_end_bit = br.position();
            t.features = self.features;
        }
        Ok(())
    }
}

#[cfg(test)]
mod noise_tests {
    use super::*;
    use crate::tables::spx_band_start;

    #[test]
    fn coupled_bins_draw_at_the_first_channel_even_if_it_suppresses_noise() {
        let mut sub = Substream::new();
        sub.nfchans = 2;
        sub.cplinu = true;
        sub.coupling.start = 37;
        sub.coupling.end = 49;
        sub.coupling.subbands = 1;
        sub.chincpl[..2].fill(true);
        sub.endmant[..2].fill(37);
        sub.dithflag[1] = true;
        sub.coupling.coordinates[0][0] = 1 << 26;
        sub.coupling.coordinates[1][0] = 1 << 26;

        let mut rng = Rng::new(true);
        let mut reader = BitReader::new(&[0; crate::PAD]);
        sub.unpack_mantissas(
            &mut reader,
            0,
            &mut rng,
            DecoderOptions {
                compat: Policy::Reference,
                ..DecoderOptions::default()
            },
        );
        assert_eq!(reader.position(), 0);
        assert_eq!(sub.icoef[CPL][37], 4762085);
        assert_eq!(sub.icoef[1][0], -4643861);
        sub.reconstruct(&mut rng, NoiseMode::Normal);
        assert_eq!(sub.icoef[0][37..49], [0; 12]);
        assert_eq!(sub.icoef[1][37..49], sub.icoef[CPL][37..49]);
        assert_eq!(rng.dither_q23(), -374938);
    }

    #[test]
    fn spx_draws_in_channel_then_bin_order_even_for_a_zero_blend() {
        let mut sub = Substream::new();
        sub.audio_frame = Some(AudioFrameFields::default());
        sub.nfchans = 2;
        sub.chinspx[..2].fill(true);
        sub.spectral.range = Some(SpectralRange {
            start: NonZeroUsize::MIN,
            end: 2,
            copy_start: 0,
        });
        sub.spectral.bands = 1;
        sub.spectral.band_lengths[0] = 12;
        sub.spectral.coordinates[0][0] = 1.0 / 32.0;
        sub.spectral.coordinates[1][0] = 1.0 / 32.0;
        sub.spectral.noise_blend[1][0] = 1.0;
        let copy_start = spx_band_start(0);
        let extension_start = spx_band_start(1);
        sub.icoef[0][copy_start..extension_start].fill(1 << 23);
        sub.icoef[1][copy_start..extension_start].fill(1 << 23);
        sub.endmant[..2].fill(extension_start);
        let mut rng = Rng::new(true);

        sub.reconstruct(&mut rng, NoiseMode::Normal);
        assert!(
            sub.coef[0][extension_start..extension_start + 12]
                .iter()
                .all(|&v| v == 0.0)
        );
        assert_eq!(sub.coef[1][extension_start].to_bits(), 0xbe5e3a86);
        assert_eq!(sub.coef[1][extension_start + 11].to_bits(), 0x3f403f7b);
        assert_eq!(rng.dither_q23(), 555625);
    }
}
