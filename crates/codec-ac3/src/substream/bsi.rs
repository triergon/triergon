//! Bit stream information (5.3.2, Annex E 2.3.1) and the E-AC-3 audio frame element
//! (Annex E 2.3.2).

use super::{CPL, DownmixCodes, E, ExpStrategy, FrameConfig, LFE, NCH, SnrOffsets, Substream, bad};
use crate::error::{DecodeError, Feature};
use crate::header::AudioCodingMode;
use crate::header::StreamType;
use crate::tables::{DEF_SPX_BNDSTRC, FRM_EXPSTR};
use crate::trace::Trace;
use triergon_bitstream::BitReader;

impl Substream {
    pub(super) fn parse_bsi_ac3(&mut self, br: &mut BitReader<'_>) -> Result<(), E> {
        let _crc1 = br.read(16);
        let fscod = br.read(2) as u8;
        let _frmsizecod = br.read(6);
        let bsid = br.read(5) as u8;
        let _bsmod = br.read(3);
        let mode = AudioCodingMode::from_bits(br.read(3) as u8);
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
        let lfeon = br.bit();
        let dialnorm = br.read(5) as u8;
        if br.bit() {
            br.skip(8); // compr
        }
        if br.bit() {
            br.skip(8); // langcod
        }
        if br.bit() {
            br.skip(7); // mixlevel, roomtyp
        }
        if mode == AudioCodingMode::DualMono {
            br.skip(5); // dialnorm2
            if br.bit() {
                br.skip(8);
            }
            if br.bit() {
                br.skip(8);
            }
            if br.bit() {
                br.skip(7);
            }
        }
        br.skip(2); // copyrightb, origbs
        // timecod1e/timecod2e, or for bsid 6 (Annex D) xbsi1e/xbsi2e: both carry 14 bits.
        if br.bit() {
            if bsid == 6 {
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
        if br.bit() {
            let addbsil = br.read(6) as usize;
            br.skip((addbsil + 1) * 8);
        }
        self.eac3 = false;
        self.stream_type = StreamType::Independent;
        let shift = crate::header::ac3_rate_shift(bsid);
        self.set_config(mode, lfeon, fscod, (fscod as usize, shift), 6, bsid);
        self.dialnorm = dialnorm;
        self.chanmap = None;
        self.downmix = dm;
        Ok(())
    }

    pub(super) fn parse_bsi_eac3(&mut self, br: &mut BitReader<'_>) -> Result<(), E> {
        let stream_type = StreamType::from_bits(br.read(2) as u8)?;
        let _substreamid = br.read(3);
        let _frmsiz = br.read(11);
        let fscod = br.read(2) as u8;
        let (numblkscod, hth_idx) = if fscod == 3 {
            let fscod2 = br.read(2) as usize;
            if fscod2 == 3 {
                return Err(DecodeError::Unsupported(Feature::ReservedSampleRate));
            }
            (3usize, fscod2)
        } else {
            (br.read(2) as usize, fscod as usize)
        };
        let num_blocks = [1, 2, 3, 6][numblkscod];
        let mode = AudioCodingMode::from_bits(br.read(3) as u8);
        let lfeon = br.bit();
        let bsid = br.read(5) as u8;
        let dialnorm = br.read(5) as u8;
        if br.bit() {
            br.skip(8); // compr
        }
        if mode == AudioCodingMode::DualMono {
            br.skip(5); // dialnorm2
            if br.bit() {
                br.skip(8); // compr2
            }
        }
        let mut chanmap = None;
        if stream_type == StreamType::Dependent && br.bit() {
            chanmap = Some(br.read(16) as u16);
        }
        let dm = Self::parse_mixing_metadata(br, mode, lfeon, stream_type, num_blocks);
        Self::skip_information_metadata(br, mode, fscod);
        if stream_type == StreamType::Independent && numblkscod != 3 {
            br.skip(1); // convsync
        }
        if stream_type == StreamType::Converted {
            let blkid = if numblkscod == 3 { true } else { br.bit() };
            if blkid {
                br.skip(6); // frmsizecod
            }
        }
        if br.bit() {
            let addbsil = br.read(6) as usize;
            br.skip((addbsil + 1) * 8);
        }
        self.eac3 = true;
        self.stream_type = stream_type;
        self.set_config(mode, lfeon, fscod, (hth_idx, 0), num_blocks, bsid);
        self.dialnorm = dialnorm;
        self.chanmap = chanmap;
        self.downmix = dm;
        Ok(())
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

    fn set_config(
        &mut self,
        mode: AudioCodingMode,
        lfeon: bool,
        fscod: u8,
        (hth_idx, rate_shift): (usize, u32),
        num_blocks: usize,
        bsid: u8,
    ) {
        let configuration = FrameConfig {
            mode,
            lfeon,
            rate_code: fscod,
            rate_shift: rate_shift as u8,
        };
        if self.configuration != Some(configuration) {
            for d in &mut self.delay {
                d.fill(0.0);
            }
            self.configuration = Some(configuration);
        }
        self.audio_coding_mode = mode;
        self.lfeon = lfeon;
        self.nfchans = mode.speakers().len();
        self.fscod = fscod;
        self.hth_idx = hth_idx;
        self.rate_shift = rate_shift;
        self.num_blocks = num_blocks;
        self.bsid = bsid;
    }

    pub(super) fn parse_audfrm(
        &mut self,
        br: &mut BitReader<'_>,
        frame_words: usize,
        trace: &mut Trace,
    ) -> Result<(), E> {
        let nblk = self.num_blocks;
        let nfch = self.nfchans;
        let (expstre, ahte) = if nblk == 6 {
            (br.bit(), br.bit())
        } else {
            (true, false)
        };
        self.audio_frame.aht_enabled = ahte;
        self.snr_offsets = match br.read(2) {
            0 => SnrOffsets::Frame,
            1 => SnrOffsets::Block,
            2 => SnrOffsets::Channel,
            _ => return Err(bad("reserved snroffststr")),
        };
        if let Some(t) = trace.cur() {
            t.transproce_bit = Some(br.position());
        }
        let transproce = br.bit();
        self.audio_frame.block_switches = br.bit();
        if let Some(t) = trace.cur() {
            t.dithflage_bit = Some(br.position());
        }
        self.audio_frame.dither_flags = br.bit();
        self.audio_frame.allocation_params = br.bit();
        self.audio_frame.fast_gain = br.bit();
        if let Some(t) = trace.cur() {
            t.dbaflde_bit = Some(br.position());
        }
        self.audio_frame.delta_allocation = br.bit();
        self.audio_frame.skip_fields = br.bit();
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
        self.aht = [false; NCH];
        self.aht_read = [false; NCH];
        if ahte {
            let ncplregs = (0..6)
                .filter(|&b| self.cplstre_blk[b] || self.expstr[CPL][b] != ExpStrategy::Reuse)
                .count();
            if ncplblks == 6 && ncplregs == 1 {
                self.aht[CPL] = br.bit();
            }
            for ch in 0..nfch {
                let nregs = (0..6)
                    .filter(|&b| self.expstr[ch][b] != ExpStrategy::Reuse)
                    .count();
                if nregs == 1 {
                    self.aht[ch] = br.bit();
                }
            }
            if self.lfeon {
                let nregs = (0..6)
                    .filter(|&b| self.expstr[LFE][b] != ExpStrategy::Reuse)
                    .count();
                if nregs == 1 {
                    self.aht[LFE] = br.bit();
                }
            }
            self.features.aht |= self.aht.iter().any(|&a| a);
        }
    }
}
