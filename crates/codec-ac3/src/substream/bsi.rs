//! Bit stream information (5.3.2, Annex E 2.3.1) and the E-AC-3 audio frame element
//! (Annex E 2.3.2).

use super::{
    Aht, AudioFrameFields, CPL, DownmixCodes, ExpStrategy, FrameConfig, LFE, NCH, SnrOffsets,
    Substream,
};
use crate::error::DecodeError;
use crate::header::{
    Ac3Prefix, AudioCodingMode, BsiPrefix, EAC3_BSI, Eac3Prefix, FrameHeader, StreamType,
    ac3_rate_shift, read_eac3_prefix,
};
use crate::tables::{DEF_SPX_BNDSTRC, FRM_EXPSTR};
use crate::trace::Trace;
use triergon_bitstream::BitReader;

struct Bsi {
    dialnorm: u8,
    downmix: DownmixCodes,
}

impl Substream {
    pub(super) fn parse_bsi<'a>(
        &mut self,
        buf: &'a [u8],
        header: &FrameHeader,
        prefix: BsiPrefix,
    ) -> BitReader<'a> {
        let (mut br, metadata, rate_index, shift) = match prefix {
            BsiPrefix::Ac3(prefix) => {
                self.audio_frame = None;
                self.aht = [Aht::Off; NCH];
                let mut br = BitReader::at(buf, usize::from(prefix.end_bit));
                let metadata = Self::read_bsi_ac3(&mut br, header, prefix);
                (br, metadata, header.fscod, ac3_rate_shift(header.bsid))
            }
            BsiPrefix::Eac3(prefix) => {
                let mut br = BitReader::at(buf, EAC3_BSI);
                let metadata = Self::read_bsi_eac3(&mut br, header, prefix);
                let fscod = header.fscod;
                let rate_index = if fscod == 3 { (buf[4] >> 4) & 3 } else { fscod };
                (br, metadata, rate_index, 0)
            }
        };
        skip_additional_bsi(&mut br);
        self.stream_type = header.stream_type;
        self.set_config(header, usize::from(rate_index), shift);
        self.dialnorm = metadata.dialnorm;
        self.downmix = metadata.downmix;
        br
    }

    fn read_bsi_ac3(br: &mut BitReader<'_>, header: &FrameHeader, prefix: Ac3Prefix) -> Bsi {
        let mode = header.audio_coding_mode();
        let mut dm = DownmixCodes {
            cmixlev: prefix.center_mix,
            surmixlev: prefix.surround_mix,
            ..DownmixCodes::default()
        };
        // Each program may carry compr, langcod and production information.
        for program in 0..=u8::from(mode == AudioCodingMode::DualMono) {
            if program != 0 {
                br.skip(5); // dialnorm2
            }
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
        Bsi {
            dialnorm: prefix.dialnorm,
            downmix: dm,
        }
    }

    fn read_bsi_eac3(
        br: &mut BitReader<'_>,
        header: &FrameHeader,
        prefix: Option<Eac3Prefix>,
    ) -> Bsi {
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
        Bsi {
            dialnorm,
            downmix: dm,
        }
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
                skip_present::<6>(br); // pgmscl
                if mode == AudioCodingMode::DualMono {
                    skip_present::<6>(br); // pgmscl2
                }
                skip_present::<6>(br); // extpgmscl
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
                    skip_present::<14>(br); // panmean, paninfo
                    if mode == AudioCodingMode::DualMono {
                        skip_present::<14>(br); // panmean2, paninfo2
                    }
                }
                if br.bit() {
                    // frmmixcfginfoe
                    if num_blocks == 1 {
                        br.skip(5);
                    } else {
                        for _ in 0..num_blocks {
                            skip_present::<5>(br);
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
            skip_present::<8>(br); // mixlevel, roomtyp, adconvtyp
            if mode == AudioCodingMode::DualMono {
                skip_present::<8>(br);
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
            rate_code: if header.fscod == 3 {
                // Codes 3–5 distinguish the three reduced E-AC-3 rates.
                3 + hth_idx as u8
            } else {
                header.fscod
            },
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
        self.threshold_column = hth_idx;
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
        let mut fields = AudioFrameFields {
            block_switches: br.bit(),
            ..AudioFrameFields::default()
        };
        if let Some(t) = trace.cur() {
            t.dithflage_bit = Some(br.position());
        }
        fields.dither_flags = br.bit();
        fields.allocation_params = br.bit();
        fields.fast_gain = br.bit();
        if let Some(t) = trace.cur() {
            t.dbaflde_bit = Some(br.position());
        }
        fields.delta_allocation = br.bit();
        fields.skip_fields = br.bit();
        self.audio_frame = Some(fields);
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
        self.read_hybrid_transform_flags(br, ahte, ncplblks);
        if self.snr_offsets == SnrOffsets::Frame {
            self.allocation.frame_coarse_offset = br.read(6) as u8;
            self.allocation.frame_fine_offset = br.read(4) as u8;
        }
        if let Some(t) = trace.cur() {
            t.transproc_data_bit = Some(br.position());
        }
        if transproce {
            // Transient pre-noise processing is not applied.
            self.features.tpnp = true;
            for _ in 0..nfch {
                skip_present::<18>(br); // transprocloc, transproclen
            }
        }
        self.spectral.attenuated = [false; 5];
        if spxattene {
            for ch in 0..nfch {
                self.spectral.attenuated[ch] = br.bit();
                if self.spectral.attenuated[ch] {
                    self.spectral.attenuation_codes[ch] = br.read(5) as u8;
                }
            }
        }
        if nblk != 1 && br.bit() {
            // blkstrtinfo: 4 + ceil(log2(words per frame)) bits for every block but the first.
            let word_bits = frame_words.next_power_of_two().trailing_zeros() as usize;
            br.skip((nblk - 1) * (4 + word_bits));
        }
        self.spectral.first_coordinates = [true; 5];
        self.coupling.first_coordinates = [true; 5];
        self.coupling.first_leak = true;
        self.coupling.band_structure_set = false;
        self.spectral.band_structure[..17].copy_from_slice(&DEF_SPX_BNDSTRC);
        Ok(())
    }

    /// Each block's coupling strategy and whether it uses coupling.
    #[inline(always)]
    fn read_coupling_strategy(&mut self, br: &mut BitReader<'_>, nblk: usize) -> usize {
        if self.audio_coding_mode.has_front_pair() {
            self.coupling.new_strategy[0] = true;
            self.coupling.active_blocks[0] = br.bit();
            for blk in 1..nblk {
                self.coupling.new_strategy[blk] = br.bit();
                self.coupling.active_blocks[blk] = if self.coupling.new_strategy[blk] {
                    br.bit()
                } else {
                    self.coupling.active_blocks[blk - 1]
                };
            }
        } else {
            // Annex E Table E1.3 implies no coupling in mono and dual mono.
            self.coupling.active = false;
            self.coupling.new_strategy = [false; 6];
            self.coupling.active_blocks = [false; 6];
        }
        self.coupling.active_blocks[..nblk]
            .iter()
            .filter(|&&c| c)
            .count()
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
                self.exponent_strategies[CPL][blk] = if self.coupling.active_blocks[blk] {
                    ExpStrategy::from_code(br.read(2))
                } else {
                    ExpStrategy::Reuse
                };
                for ch in 0..nfch {
                    self.exponent_strategies[ch][blk] = ExpStrategy::from_code(br.read(2));
                }
            }
        } else {
            self.features.frame_expstr = true;
            if self.audio_coding_mode.has_front_pair() && ncplblks > 0 {
                let s = br.read(5) as usize;
                self.exponent_strategies[CPL] = FRM_EXPSTR[s];
            } else {
                self.exponent_strategies[CPL] = [ExpStrategy::Reuse; 6];
            }
            for ch in 0..nfch {
                let s = br.read(5) as usize;
                self.exponent_strategies[ch] = FRM_EXPSTR[s];
            }
        }
        if self.lfeon {
            for blk in 0..nblk {
                self.exponent_strategies[LFE][blk] = ExpStrategy::from_code(br.read(1));
            }
        }
    }

    /// Adaptive hybrid transform flags of the channels eligible to use it.
    #[inline(always)]
    fn read_hybrid_transform_flags(&mut self, br: &mut BitReader<'_>, ahte: bool, ncplblks: usize) {
        self.aht = [Aht::Off; NCH];
        if ahte {
            let ncplregs = (0..6)
                .filter(|&b| {
                    self.coupling.new_strategy[b]
                        || self.exponent_strategies[CPL][b] != ExpStrategy::Reuse
                })
                .count();
            if ncplblks == 6 && ncplregs == 1 {
                self.aht[CPL] = Aht::when(br.bit());
            }
            for ch in self.channels(false) {
                let nregs = (0..6)
                    .filter(|&b| self.exponent_strategies[ch][b] != ExpStrategy::Reuse)
                    .count();
                if nregs == 1 {
                    self.aht[ch] = Aht::when(br.bit());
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::syncframe_header;

    /// The hybrid transform is E-AC-3 syntax: its per-channel state must not reach an
    /// AC-3 syncframe that follows on the same decoder.
    #[test]
    fn an_ac3_syncframe_after_eac3_does_not_inherit_the_hybrid_transform() {
        let mut decoder = Substream::new();
        decoder.aht = [Aht::Ready; NCH];
        let data = [
            0x0b, 0x77, 0, 0, 0x1c, 0x40, 0xe1, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        let (header, prefix) = syncframe_header(&data).unwrap();
        decoder.parse_bsi(&data, &header, prefix);
        assert_eq!(decoder.aht, [Aht::Off; NCH]);
    }

    #[test]
    fn reduced_eac3_rate_changes_clear_overlap() {
        let mut decoder = Substream::new();
        let mut data = [0; 16];
        data[..6].copy_from_slice(&[0x0b, 0x77, 0, 7, 0xc2, 0x80]);
        let (header, prefix) = syncframe_header(&data).unwrap();
        assert_eq!(header.sample_rate, 24_000);
        decoder.parse_bsi(&data, &header, prefix);
        decoder.delay[0][0] = 1.0;

        decoder.parse_bsi(&data, &header, prefix);
        assert_eq!(decoder.delay[0][0], 1.0);

        data[4] |= 0x10;
        let (header, prefix) = syncframe_header(&data).unwrap();
        assert_eq!(header.sample_rate, 22_050);
        decoder.parse_bsi(&data, &header, prefix);
        assert_eq!(decoder.delay[0], [0.0; 256]);
    }
}
