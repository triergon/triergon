//! Layer III side information (ISO/IEC 11172-3 2.4.1.7, ISO/IEC 13818-3 2.4.1.7).

use triergon_bitstream::CachedBitReader;

use super::bands::Bands;

/// A granule's window sequence and the side information it uses. A mixed sequence
/// uses the normal window for its two lowest subbands.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Window {
    Long { bands: [u8; 2] },
    Start { mixed: bool },
    Short { mixed: bool, gain: [u8; 3] },
    Stop { mixed: bool },
}

impl Default for Window {
    fn default() -> Self {
        Self::Long { bands: [0; 2] }
    }
}

/// Side information of one channel in one granule.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct GranuleChannel {
    /// Bits of scalefactors and Huffman data.
    pub(crate) part2_3_length: usize,
    /// Spectral line pairs coded with the big-value tables.
    pub(crate) big_values: usize,
    pub(crate) global_gain: u8,
    pub(crate) scalefac_compress: u16,
    pub(crate) window: Window,
    /// Big-value table of each region.
    pub(crate) table_select: [u8; 3],
    /// Pre-emphasis of the high long bands; read here for MPEG-1, derived from
    /// `scalefac_compress` for the low sampling frequencies.
    pub(crate) preflag: bool,
    pub(crate) scalefac_scale: bool,
    /// Count1 region coded with table B instead of A.
    pub(crate) count1_table_b: bool,
}

impl GranuleChannel {
    /// End line of each big-value region.
    pub(crate) fn region_ends(&self, bands: &Bands) -> [usize; 3] {
        let end = self.big_values * 2;
        let (region1, region2) = match self.window {
            Window::Short { .. } => (3 * usize::from(bands.short[3]), 576),
            Window::Start { .. } | Window::Stop { .. } => (usize::from(bands.long[8]), 576),
            Window::Long {
                bands: [first, second],
            } => {
                let r0 = usize::from(first) + 1;
                let r1 = (r0 + usize::from(second) + 1).min(22);
                (usize::from(bands.long[r0]), usize::from(bands.long[r1]))
            }
        };
        [region1.min(end), region2.min(end), end]
    }
}

/// Side information of one frame.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SideInfo {
    /// Bytes of main data taken from earlier frames.
    pub(crate) main_data_begin: usize,
    /// Scalefactor selection information: granule 1 reuses group `g` of granule 0.
    pub(crate) scfsi: [[bool; 4]; 2],
    /// `granules[gr][ch]`.
    pub(crate) granules: [[GranuleChannel; 2]; 2],
}

/// Side information FFmpeg refuses: the frame decodes to nothing, but its main data
/// still joins the bit reservoir.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InvalidSideInfo {
    pub(crate) main_data_begin: usize,
    pub(crate) reason: &'static str,
}

impl SideInfo {
    /// Reads the side information of a frame with `channels` channels, one granule for
    /// the low sampling frequencies (`lsf`) and two otherwise.
    pub(crate) fn read(
        reader: &mut CachedBitReader<'_>,
        lsf: bool,
        channels: usize,
    ) -> Result<SideInfo, InvalidSideInfo> {
        let mut info = SideInfo::default();
        if lsf {
            info.main_data_begin = reader.read(8) as usize;
            reader.skip(channels);
        } else {
            info.main_data_begin = reader.read(9) as usize;
            reader.skip(if channels == 1 { 5 } else { 3 });
            for scfsi in &mut info.scfsi[..channels] {
                for group in scfsi {
                    *group = reader.bit();
                }
            }
        }
        for granule in &mut info.granules[..if lsf { 1 } else { 2 }] {
            for channel in &mut granule[..channels] {
                *channel = GranuleChannel::read(reader, lsf).map_err(|reason| InvalidSideInfo {
                    main_data_begin: info.main_data_begin,
                    reason,
                })?;
            }
        }
        Ok(info)
    }
}

impl GranuleChannel {
    fn read(reader: &mut CachedBitReader<'_>, lsf: bool) -> Result<GranuleChannel, &'static str> {
        let mut g = GranuleChannel {
            part2_3_length: reader.read(12) as usize,
            big_values: reader.read(9) as usize,
            global_gain: reader.read(8) as u8,
            scalefac_compress: reader.read(if lsf { 9 } else { 4 }) as u16,
            ..GranuleChannel::default()
        };
        if g.big_values > 288 {
            return Err("big_values beyond the granule");
        }
        g.window = if reader.bit() {
            let block = reader.read(2);
            if block == 0 {
                return Err("block type 0 with window switching");
            }
            let mixed = reader.bit();
            for table in &mut g.table_select[..2] {
                *table = reader.read(5) as u8;
            }
            let gain = core::array::from_fn(|_| reader.read(3) as u8);
            match block {
                1 => Window::Start { mixed },
                2 => Window::Short { mixed, gain },
                _ => Window::Stop { mixed },
            }
        } else {
            for table in &mut g.table_select {
                *table = reader.read(5) as u8;
            }
            Window::Long {
                bands: [reader.read(4) as u8, reader.read(3) as u8],
            }
        };
        if !lsf {
            g.preflag = reader.bit();
        }
        g.scalefac_scale = reader.bit();
        g.count1_table_b = reader.bit();
        Ok(g)
    }
}
