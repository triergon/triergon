//! Bit stream information (5.3.2, Annex E 2.3.1) and the E-AC-3 audio frame element
//! (Annex E 2.3.2).

use super::{
    Aht, AudioFrameFields, CPL, DownmixCodes, ExpStrategy, FrameConfig, LFE, NCH, SnrOffsets,
    Substream,
};
use crate::error::DecodeError;
use crate::header::{AudioCodingMode, Eac3Prefix, FrameHeader, StreamType, read_eac3_prefix};
use crate::tables::{DEF_SPX_BNDSTRC, FRM_EXPSTR};
use crate::trace::Trace;
use triergon_bitstream::BitReader;

impl Substream {
    pub(super) fn parse_bsi_ac3(&mut self, br: &mut BitReader<'_>, header: &FrameHeader) {
        let mode = header.audio_coding_mode();
        let mut dm = DownmixCodes::default();
        if mode.has_center_mix() {
            dm.cmixlev = Some(br.read(2) as u8);
        }
        if mode.has_surround() {
            dm.surmixlev = Some(br.read(2) as u8);
        }
        if mode == AudioCodingMode::Stereo {
            br.skip(2); // dsurmod
        }
        br.skip(1); // lfeon, already in the header
        let dialnorm = br.read(5) as u8;
        // Each program may carry compr, langcod and production information.
        skip_present::<8>(br);
        skip_present::<8>(br);
        skip_present::<7>(br);
        if mode == AudioCodingMode::DualMono {
            br.skip(5); // dialnorm2
            skip_present::<8>(br);
            skip_present::<8>(br);
            skip_present::<7>(br);
        }
        br.skip(2); // copyrightb, origbs
        // timecod1e/timecod2e, or for bsid 6 (Annex D) xbsi1e/xbsi2e: both carry 14 bits.
        if br.bit() {
            if header.bsid == 6 {
                dm.dmixmod = Some(br.read(2) as u8);
                dm.ltrtcmixlev = Some(br.read(3) as u8);
                dm.ltrtsurmixlev = Some(br.read(3) as u8);
                dm.lorocmixlev = Some(br.read(3) as u8);
                dm.lorosurmixlev = Some(br.read(3) as u8);
            } else {
                br.skip(14);
            }
        }
        if br.bit() {
            br.skip(14);
        }
        skip_additional_bsi(br);
        self.audio_frame = None;
        self.stream_type = StreamType::Independent;
        let shift = crate::header::ac3_rate_shift(header.bsid);
        self.set_config(header, usize::from(header.fscod), shift);
        self.dialnorm = dialnorm;
        self.downmix = dm;
    }

    pub(super) fn parse_bsi_eac3(
        &mut self,
        br: &mut BitReader<'_>,
        header: &FrameHeader,
        prefix: Option<Eac3Prefix>,
        rate_index: usize,
    ) {
        let mode = header.audio_coding_mode();
        let stream_type = header.stream_type;
        let dialnorm = if let Some(prefix) = prefix {
            br.skip(usize::from(prefix.end_bit) - br.position());
            prefix.dialnorm
        } else {
            read_eac3_prefix(br, mode, stream_type).dialnorm
        };
        let dm =
            Self::parse_mixing_metadata(br, mode, header.lfeon, stream_type, header.num_blocks);
        Self::skip_information_metadata(br, mode, header.fscod);
        if stream_type == StreamType::Independent && header.num_blocks != 6 {
            br.skip(1); // convsync
        }
        if stream_type == StreamType::Converted {
            let blkid = header.num_blocks == 6 || br.bit();
            if blkid {
                br.skip(6); // frmsizecod
            }
        }
        skip_additional_bsi(br);
        self.stream_type = stream_type;
        self.set_config(header, rate_index, 0);
        self.dialnorm = dialnorm;
        self.downmix = dm;
    }

    /// mixmdate: downmix coefficients and per-program mixing data (Annex E 2.3).
    #[inline(always)]
    fn parse_mixing_metadata(
        br: &mut BitReader<'_>,
        mode: AudioCodingMode,
        lfeon: bool,
        stream_type: StreamType,
        num_blocks: usize,
    ) -> DownmixCodes {
        let mut dm = DownmixCodes::default();
        if br.bit() {
            if mode.is_multichannel() {
                dm.dmixmod = Some(br.read(2) as u8);
            }
            if mode.has_center_mix() {
                dm.ltrtcmixlev = Some(br.read(3) as u8);
                dm.lorocmixlev = Some(br.read(3) as u8);
            }
            if mode.has_surround() {
                dm.ltrtsurmixlev = Some(br.read(3) as u8);
                dm.lorosurmixlev = Some(br.read(3) as u8);
            }
            if lfeon && br.bit() {
                dm.lfemixlevcod = Some(br.read(5) as u8);
            }
            if stream_type == StreamType::Independent {
                if br.bit() {
                    br.skip(6); // pgmscl
                }
                if mode == AudioCodingMode::DualMono && br.bit() {
                    br.skip(6); // pgmscl2
                }
                if br.bit() {
                    br.skip(6); // extpgmscl
                }
                match br.read(2) {
                    1 => br.skip(5),
                    2 => br.skip(12),
                    3 => {
                        // mixdeflen gives the length (2..=33 bytes) of the mixdata field,
                        // which begins with mixdeflen itself (Annex E 2.3.1.22, 3.10.4).
                        let start = br.position();
                        let mixdeflen = br.read(5) as usize;
                        let end = start + 8 * (mixdeflen + 2);
                        br.skip(end - br.position());
                    }
                    _ => {}
                }
                if !mode.has_front_pair() {
                    if br.bit() {
                        br.skip(14); // panmean, paninfo
                    }
                    if mode == AudioCodingMode::DualMono && br.bit() {
                        br.skip(14); // panmean2, paninfo2
                    }
                }
                if br.bit() {
                    // frmmixcfginfoe
                    if num_blocks == 1 {
                        br.skip(5);
                    } else {
                        for _ in 0..num_blocks {
                            if br.bit() {
                                br.skip(5);
                            }
                        }
                    }
                }
            }
        }
        dm
    }

    /// infomdate: production and source properties (Annex E 2.3).
    #[inline(always)]
    fn skip_information_metadata(br: &mut BitReader<'_>, mode: AudioCodingMode, fscod: u8) {
        if br.bit() {
            br.skip(5); // bsmod, copyrightb, origbs
            if mode == AudioCodingMode::Stereo {
                br.skip(4); // dsurmod, dheadphonmod
            }
            if mode.has_surround_pair() {
                br.skip(2); // dsurexmod
            }
            if br.bit() {
                br.skip(8); // mixlevel, roomtyp, adconvtyp
            }
            if mode == AudioCodingMode::DualMono && br.bit() {
                br.skip(8);
            }
            if fscod < 3 {
                br.skip(1); // sourcefscod
            }
        }
    }

    fn set_config(&mut self, header: &FrameHeader, hth_idx: usize, rate_shift: u32) {
        let mode = header.audio_coding_mode();
        let configuration = FrameConfig {
            mode,
            lfeon: header.lfeon,
            rate_code: header.fscod,
            rate_shift: rate_shift as u8,
        };
        if self.configuration != Some(configuration) {
            for d in &mut self.delay {
                d.fill(0.0);
            }
            self.configuration = Some(configuration);
        }
        self.audio_coding_mode = mode;
        self.lfeon = header.lfeon;
        self.nfchans = mode.speakers().len();
        self.hth_idx = hth_idx;
        self.rate_shift = rate_shift;
        self.num_blocks = header.num_blocks;
    }

    pub(super) fn parse_audfrm(
        &mut self,
        br: &mut BitReader<'_>,
        frame_words: usize,
        trace: &mut Trace,
    ) -> Result<(), DecodeError> {
        let nblk = self.num_blocks;
        let nfch = self.nfchans;
        let (expstre, ahte) = if nblk == 6 {
            (br.bit(), br.bit())
        } else {
            (true, false)
        };
        self.snr_offsets = match br.read(2) {
            0 => SnrOffsets::Frame,
            1 => SnrOffsets::Block,
            2 => SnrOffsets::Channel,
            _ => return Err(DecodeError::Invalid("reserved snroffststr")),
        };
        if let Some(t) = trace.cur() {
            t.transproce_bit = Some(br.position());
        }
        let transproce = br.bit();
        let block_switches = br.bit();
        if let Some(t) = trace.cur() {
            t.dithflage_bit = Some(br.position());
        }
        let dither_flags = br.bit();
        let allocation_params = br.bit();
        let fast_gain = br.bit();
        if let Some(t) = trace.cur() {
            t.dbaflde_bit = Some(br.position());
        }
        let delta_allocation = br.bit();
        let skip_fields = br.bit();
        self.audio_frame = Some(AudioFrameFields {
            block_switches,
            dither_flags,
            allocation_params,
            fast_gain,
            delta_allocation,
            skip_fields,
            #[cfg(target_pointer_width = "64")]
            _padding: 0,
        });
        let spxattene = br.bit();
        let ncplblks = self.read_coupling_strategy(br, nblk);
        self.read_frame_exponents(br, expstre, nblk, nfch, ncplblks);
        // Converter exponent strategy.
        if self.stream_type == StreamType::Independent {
            let convexpstre = if nblk != 6 { br.bit() } else { true };
            if convexpstre {
                br.skip(5 * nfch);
            }
        }
        self.read_hybrid_transform_flags(br, ahte, nfch, ncplblks);
        if self.snr_offsets == SnrOffsets::Frame {
            self.frmcsnroffst = br.read(6) as u8;
            self.frmfsnroffst = br.read(4) as u8;
        }
        if let Some(t) = trace.cur() {
            t.transproc_data_bit = Some(br.position());
        }
        if transproce {
            // Transient pre-noise processing data: parsed, not applied (FFmpeg 9.0.2 does
            // not apply it either).
            self.features.tpnp = true;
            for _ in 0..nfch {
                if br.bit() {
                    br.skip(18); // transprocloc, transproclen
                }
            }
        }
        self.chinspxatten = [false; 5];
        if spxattene {
            for ch in 0..nfch {
                self.chinspxatten[ch] = br.bit();
                if self.chinspxatten[ch] {
                    self.spxattencod[ch] = br.read(5) as u8;
                }
            }
        }
        let blkstrtinfoe = if nblk != 1 { br.bit() } else { false };
        if blkstrtinfoe {
            let mut lg = 0usize;
            while (1usize << lg) < frame_words {
                lg += 1;
            }
            br.skip((nblk - 1) * (4 + lg));
        }
        self.firstspxcos = [true; 5];
        self.firstcplcos = [true; 5];
        self.firstcplleak = true;
        self.cplbndstrc_set_in_frame = false;
        self.spxbndstrc[..17].copy_from_slice(&DEF_SPX_BNDSTRC);
        Ok(())
    }

    /// Each block's coupling strategy and whether it uses coupling.
    #[inline(always)]
    fn read_coupling_strategy(&mut self, br: &mut BitReader<'_>, nblk: usize) -> usize {
        if self.audio_coding_mode.has_front_pair() {
            self.cplstre_blk[0] = true;
            self.cplinu_blk[0] = br.bit();
            for blk in 1..nblk {
                self.cplstre_blk[blk] = br.bit();
                self.cplinu_blk[blk] = if self.cplstre_blk[blk] {
                    br.bit()
                } else {
                    self.cplinu_blk[blk - 1]
                };
            }
        } else {
            // Annex E Table E1.3 implies no coupling in mono and dual mono.
            self.cplinu = false;
            self.cplstre_blk = [false; 6];
            self.cplinu_blk = [false; 6];
        }
        self.cplinu_blk[..nblk].iter().filter(|&&c| c).count()
    }

    /// Explicit or frame-coded exponent strategy of each channel and block.
    #[inline(always)]
    fn read_frame_exponents(
        &mut self,
        br: &mut BitReader<'_>,
        expstre: bool,
        nblk: usize,
        nfch: usize,
        ncplblks: usize,
    ) {
        if expstre {
            for blk in 0..nblk {
                self.expstr[CPL][blk] = if self.cplinu_blk[blk] {
                    ExpStrategy::from_code(br.read(2))
                } else {
                    ExpStrategy::Reuse
                };
                for ch in 0..nfch {
                    self.expstr[ch][blk] = ExpStrategy::from_code(br.read(2));
                }
            }
        } else {
            self.features.frame_expstr = true;
            if self.audio_coding_mode.has_front_pair() && ncplblks > 0 {
                let s = br.read(5) as usize;
                for blk in 0..6 {
                    self.expstr[CPL][blk] = FRM_EXPSTR[s][blk];
                }
            } else {
                self.expstr[CPL] = [ExpStrategy::Reuse; 6];
            }
            for ch in 0..nfch {
                let s = br.read(5) as usize;
                self.expstr[ch] = FRM_EXPSTR[s];
            }
        }
        if self.lfeon {
            for blk in 0..nblk {
                self.expstr[LFE][blk] = ExpStrategy::from_code(br.read(1));
            }
        }
    }

    /// Adaptive hybrid transform flags of the channels eligible to use it.
    #[inline(always)]
    fn read_hybrid_transform_flags(
        &mut self,
        br: &mut BitReader<'_>,
        ahte: bool,
        nfch: usize,
        ncplblks: usize,
    ) {
        self.aht = [Aht::Off; NCH];
        if ahte {
            let ncplregs = (0..6)
                .filter(|&b| self.cplstre_blk[b] || self.expstr[CPL][b] != ExpStrategy::Reuse)
                .count();
            if ncplblks == 6 && ncplregs == 1 {
                self.aht[CPL] = Aht::when(br.bit());
            }
            for ch in 0..nfch {
                let nregs = (0..6)
                    .filter(|&b| self.expstr[ch][b] != ExpStrategy::Reuse)
                    .count();
                if nregs == 1 {
                    self.aht[ch] = Aht::when(br.bit());
                }
            }
            if self.lfeon {
                let nregs = (0..6)
                    .filter(|&b| self.expstr[LFE][b] != ExpStrategy::Reuse)
                    .count();
                if nregs == 1 {
                    self.aht[LFE] = Aht::when(br.bit());
                }
            }
            self.features.aht |= self.aht.iter().copied().any(Aht::enabled);
        }
    }
}

#[inline(always)]
fn skip_present<const BITS: usize>(br: &mut BitReader<'_>) {
    if br.bit() {
        br.skip(BITS);
    }
}

fn skip_additional_bsi(br: &mut BitReader<'_>) {
    if br.bit() {
        let addbsil = br.read(6) as usize;
        br.skip((addbsil + 1) * 8);
    }
}
