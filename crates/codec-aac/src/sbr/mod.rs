//! Spectral Band Replication (ISO/IEC 14496-3 subpart 4, 4.4.2.8 syntax / 4.6.18 decoding)
//! for one SCE or CPE, including the Parametric Stereo extension (ps.rs).

mod freq;
pub(crate) mod ps;
mod qmf;
#[cfg(any(test, not(feature = "simd")))]
mod scalar;
#[cfg(feature = "simd")]
mod simd;
// The QMF, HF generation and hybrid filter passes: the `std::simd` forms with the `simd`
// feature, else the scalar ones.
#[cfg(not(feature = "simd"))]
use scalar as kernels;
#[cfg(feature = "simd")]
use simd as kernels;
pub(crate) mod tables;

pub(crate) use qmf::Modulation;

use crate::DecodeInfo;
use crate::compat::ffmpeg::extensions::Policy;
use crate::error::{DecodeError, Result};
use crate::fft::Cpx;
use crate::huffman::{Vlc, books};
use freq::FreqTables;
use tables::NOISE;
use triergon_bitstream::CachedBitReader;
use triergon_codec::{Budget, BudgetVec};

/// SBR envelope border classes (Table 4.69).
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum FrameClass {
    FixFix = 0,
    FixVar = 1,
    VarFix = 2,
    VarVar = 3,
}

impl FrameClass {
    fn read(br: &mut CachedBitReader<'_>) -> Self {
        match br.read(2) {
            0 => Self::FixFix,
            1 => Self::FixVar,
            2 => Self::VarFix,
            _ => Self::VarVar,
        }
    }
}

const NUM_TIME_SLOTS: usize = 16;
/// t_HFAdj (4.6.18.2): offset of the HF signals in QMF subsamples.
const T_HFADJ: usize = 2;
/// t_HFGen: history length of the low band buffer in QMF subsamples.
const T_HFGEN: usize = 8;
/// Length of the low band buffer: history + 32 current subsamples.
const XL_LEN: usize = T_HFGEN + 2 * NUM_TIME_SLOTS;

/// limGain (4.6.18.7.5).
const LIM_GAIN: [f32; 4] = [0.70795, 1.0, 1.41254, 10_000_000_000.0];
/// Smoothing window h_smooth (4.6.18.7.6).
#[expect(
    clippy::excessive_precision,
    reason = "the digits the specification prints"
)]
const H_SMOOTH: [f32; 5] = [
    0.33333333333333,
    0.30150283239582,
    0.21816949906249,
    0.11516383427084,
    0.03183050093751,
];
const EPS0: f32 = 1e-12;
/// Maximum boost factor G_boost,max = 10^(2/10) (1.584893192, 4.6.18.7.5).
#[expect(
    clippy::excessive_precision,
    reason = "the digits the specification prints"
)]
const BOOST_MAX: f32 = 1.584893192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) amp_res: bool,
    pub(crate) start_freq: u8,
    pub(crate) stop_freq: u8,
    pub(crate) xover_band: u8,
    pub(crate) freq_scale: u8,
    pub(crate) alter_scale: bool,
    pub(crate) noise_bands: u8,
    pub(crate) limiter_bands: u8,
    pub(crate) limiter_gains: u8,
    pub(crate) interpol_freq: bool,
    pub(crate) smoothing_mode: bool,
}

impl Header {
    fn changes_bands(self, previous: Self) -> bool {
        self.start_freq != previous.start_freq
            || self.stop_freq != previous.stop_freq
            || self.xover_band != previous.xover_band
            || self.freq_scale != previous.freq_scale
            || self.alter_scale != previous.alter_scale
            || self.noise_bands != previous.noise_bands
    }
}

impl Default for Header {
    fn default() -> Self {
        Header {
            amp_res: true,
            start_freq: 0,
            stop_freq: 0,
            xover_band: 0,
            freq_scale: 2,
            alter_scale: true,
            noise_bands: 2,
            limiter_bands: 2,
            limiter_gains: 2,
            interpol_freq: true,
            smoothing_mode: true,
        }
    }
}

/// Boundary after which a transient affects the high band.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
enum Transient {
    #[default]
    None = -1,
    AfterFirst = 1,
    AfterSecond = 2,
    AfterThird = 3,
    AfterFourth = 4,
    AfterFifth = 5,
}

impl Transient {
    fn from_border(border: usize) -> Self {
        match border {
            1 => Self::AfterFirst,
            2 => Self::AfterSecond,
            3 => Self::AfterThird,
            4 => Self::AfterFourth,
            5 => Self::AfterFifth,
            _ => Self::None,
        }
    }
}

/// A transient at the previous frame's last border starts the current one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
enum PreviousTransient {
    #[default]
    None = -1,
    First = 0,
}

/// Fields saved while reading a payload that can be refused.
#[derive(Clone, Copy, Default)]
#[cfg_attr(test, derive(Debug, PartialEq))]
struct SavedGrid {
    num_env: usize,
    t_env: [usize; 6],
    num_noise: usize,
    t_q: [usize; 3],
    transient: Transient,
    freq_res: [bool; 6],
    amp_res: bool,
}

/// Inverse filtering strength for a noise band.
#[derive(Clone, Copy, Debug, Default)]
#[cfg_attr(test, derive(PartialEq))]
#[repr(u8)]
enum InverseFilter {
    #[default]
    Off,
    Low,
    Mid,
    High,
}

impl InverseFilter {
    fn read(br: &mut CachedBitReader<'_>) -> Self {
        match br.read(2) {
            0 => Self::Off,
            1 => Self::Low,
            2 => Self::Mid,
            _ => Self::High,
        }
    }
}

/// Per-channel SBR data and state.
#[derive(Debug)]
// Grouping the live grid fields adds 0.251% instructions on HE-AAC stereo.
#[cfg_attr(target_pointer_width = "64", repr(C))]
pub(crate) struct Chan {
    analysis: qmf::Analysis,
    synthesis: qmf::Synthesis,
    /// low band history: xl[k][t], t < T_HFGEN valid
    xl: BudgetVec<[Cpx; XL_LEN]>,
    /// Y of the previous frame, slots 32..38 (high band contribution reaching into this frame)
    y_prev: BudgetVec<[Cpx; 64]>,
    xh: BudgetVec<[Cpx; 40]>,
    y: BudgetVec<[Cpx; 64]>,
    /// sinusoid mapping of the last envelope of the previous frame (per subband - kx)
    s_index_prev: [bool; 64],
    num_env: usize,
    t_env: [usize; 6],
    num_noise: usize,
    t_q: [usize; 3],
    /// quantised envelopes; [0] = last envelope of the previous frame
    env_q: [[i32; 49]; 6],
    q_orig: [[f32; 5]; 2],
    prev_t_env_last: usize,
    /// gain / noise smoothing history (4 slots) per subband
    g_hist: [[f32; 64]; 4],
    q_hist: [[f32; 64]; 4],
    index_noise: usize,
    index_sine: usize,
    /// kx / M used for the previous frame's high band
    kx_prev: usize,
    m_prev: usize,
    /// Scratch: the prediction coefficients of this frame's source bands, by band.
    alpha: [Prediction; 32],
    /// Transient border l_A of the current frame.
    l_a: Transient,
    bw_prev: [f32; 5],
    noise_q: [[i32; 5]; 3],
    e_orig: [[f32; 49]; 5],
    /// The previous transient border expressed relative to the current frame.
    l_a_prev: PreviousTransient,
    freq_res: [bool; 6],
    df_noise: [bool; 2],
    amp_res: bool,
    df_env: [bool; 5],
    /// frequency resolution of env_q[0]
    env_prev_res: bool,
    add_harmonic_flag: bool,
    add_harmonic: [bool; 49],
    invf: [InverseFilter; 5],
    invf_prev: [InverseFilter; 5],
}

impl Chan {
    #[cfg(test)]
    fn assert_same_state(&self, fresh: &Self) {
        assert_state_fields!(self, fresh; [s_index_prev, num_env, t_env, num_noise, t_q, env_q, q_orig, prev_t_env_last, g_hist, q_hist, index_noise, index_sine, kx_prev, m_prev, alpha, l_a, bw_prev, noise_q, e_orig, l_a_prev, freq_res, df_noise, amp_res, df_env, env_prev_res, add_harmonic_flag, add_harmonic, invf, invf_prev], [xl, y_prev, xh, y]);
        self.analysis.assert_same_state(&fresh.analysis);
        self.synthesis.assert_same_state(&fresh.synthesis);
    }

    /// The analysis, synthesis and high-band state of a coded channel.
    fn new(budget: &Budget) -> Result<Chan> {
        Ok(Chan {
            num_env: 0,
            t_env: [0; 6],
            freq_res: [false; 6],
            num_noise: 0,
            t_q: [0; 3],
            l_a: Transient::None,
            amp_res: false,
            df_env: [false; 5],
            df_noise: [false; 2],
            invf: [InverseFilter::Off; 5],
            invf_prev: [InverseFilter::Off; 5],
            bw_prev: [0.0; 5],
            env_q: [[0; 49]; 6],
            env_prev_res: false,
            noise_q: [[0; 5]; 3],
            add_harmonic_flag: false,
            add_harmonic: [false; 49],
            s_index_prev: [false; 64],
            e_orig: [[0.0; 49]; 5],
            q_orig: [[0.0; 5]; 2],
            prev_t_env_last: NUM_TIME_SLOTS,
            l_a_prev: PreviousTransient::None,
            analysis: qmf::Analysis::new(budget)?,
            synthesis: qmf::Synthesis::new(budget)?,
            xl: BudgetVec::try_filled(budget, [Cpx::default(); XL_LEN], 32)?,
            y_prev: BudgetVec::try_filled(budget, [Cpx::default(); 64], 8)?,
            g_hist: [[0.0; 64]; 4],
            q_hist: [[0.0; 64]; 4],
            index_noise: 0,
            index_sine: 0,
            kx_prev: 32,
            m_prev: 0,
            xh: BudgetVec::try_filled(budget, [Cpx::default(); 40], 64)?,
            y: BudgetVec::try_filled(budget, [Cpx::default(); 64], 40)?,
            alpha: [Prediction::default(); 32],
        })
    }

    fn save_grid(&self) -> SavedGrid {
        SavedGrid {
            num_env: self.num_env,
            t_env: self.t_env,
            num_noise: self.num_noise,
            t_q: self.t_q,
            transient: self.l_a,
            freq_res: self.freq_res,
            amp_res: self.amp_res,
        }
    }

    fn restore_grid(&mut self, grid: SavedGrid) {
        self.num_env = grid.num_env;
        self.t_env = grid.t_env;
        self.num_noise = grid.num_noise;
        self.t_q = grid.t_q;
        self.l_a = grid.transient;
        self.freq_res = grid.freq_res;
        self.amp_res = grid.amp_res;
    }

    /// Dequantises this channel's envelope and noise energies.
    fn dequantize(&mut self, ft: &FreqTables) {
        let alpha = if self.amp_res { 1.0f32 } else { 0.5 };
        for e in 0..self.num_env {
            let n = if self.freq_res[e] {
                ft.high_bands()
            } else {
                ft.low_bands()
            };
            for k in 0..n {
                self.e_orig[e][k] = (self.env_q[e + 1][k] as f32 * alpha + 6.0).exp2();
            }
        }
        for nn in 0..self.num_noise {
            for k in 0..ft.noise_bands() {
                self.q_orig[nn][k] = (6.0 - self.noise_q[nn + 1][k] as f32).exp2();
            }
        }
        self.save_envelopes();
    }

    /// Keeps the final envelope and noise floor as references for differential coding.
    fn save_envelopes(&mut self) {
        let ne = self.num_env;
        self.env_q[0] = self.env_q[ne];
        self.env_prev_res = self.freq_res[ne - 1];
        self.noise_q[0] = self.noise_q[self.num_noise];
    }

    fn reset_signal(&mut self) {
        self.analysis.reset();
        self.synthesis.reset();
        self.xl.fill([Cpx::default(); XL_LEN]);
        self.y_prev.fill([Cpx::default(); 64]);
        self.prev_t_env_last = NUM_TIME_SLOTS;
        self.l_a_prev = PreviousTransient::None;
        self.kx_prev = 32;
        self.m_prev = 0;
        self.env_q = [[0; 49]; 6];
        self.noise_q = [[0; 5]; 3];
        self.bw_prev = [0.0; 5];
        self.invf_prev = [InverseFilter::Off; 5];
        self.s_index_prev = [false; 64];
        self.index_noise = 0;
        self.index_sine = 0;
    }

    /// Resets the channel while keeping its allocations.
    fn renew(&mut self) {
        self.reset_signal();
        self.num_env = 0;
        self.t_env = [0; 6];
        self.freq_res = [false; 6];
        self.num_noise = 0;
        self.t_q = [0; 3];
        self.l_a = Transient::None;
        self.amp_res = false;
        self.df_env = [false; 5];
        self.df_noise = [false; 2];
        self.invf = [InverseFilter::Off; 5];
        self.env_prev_res = false;
        self.add_harmonic_flag = false;
        self.add_harmonic = [false; 49];
        self.e_orig = [[0.0; 49]; 5];
        self.q_orig = [[0.0; 5]; 2];
        self.g_hist = [[0.0; 64]; 4];
        self.q_hist = [[0.0; 64]; 4];
        self.xh.fill([Cpx::default(); 40]);
        self.y.fill([Cpx::default(); 64]);
    }
}

/// The analysed channels and the output bank needed by a single channel element.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "the enclosing SBR allocation charges both channels in place"
)]
enum Channels {
    Single {
        channel: Chan,
        right: qmf::Synthesis,
        stereo: ps::Stereo,
    },
    Pair([Chan; 2]),
}

impl Channels {
    fn analysed_mut(&mut self) -> &mut [Chan] {
        match self {
            Self::Single { channel, .. } => std::slice::from_mut(channel),
            Self::Pair(pair) => pair,
        }
    }
}

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
struct Running {
    header: Header,
    tables: FreqTables,
    /// A new frequency grid still needs to reset the high-band state.
    tables_changed: bool,
}

/// Whether the current block supplied a usable SBR payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Payload {
    Absent,
    Skipped,
    Independent,
    Coupled,
}

#[derive(Debug)]
pub(crate) struct Sbr {
    fs: u32,
    running: Option<Running>,
    channels: Channels,
    /// data of the current frame was parsed successfully
    payload: Payload,
    ps: ps::Ps,
    policy: Policy,
    // scratch
    x: BudgetVec<[Cpx; 64]>,
    #[cfg(feature = "reference-trace")]
    pub(crate) ps_input: Vec<f32>,
}

impl Sbr {
    #[cfg(test)]
    pub(crate) fn assert_same_state(&self, fresh: &Self) {
        assert_state_fields!(self, fresh; [fs, running, payload, policy, ps], [x]);
        #[cfg(feature = "reference-trace")]
        assert_eq!(self.ps_input, fresh.ps_input);
        match (&self.channels, &fresh.channels) {
            (Channels::Pair(chans), Channels::Pair(fresh)) => {
                for (channel, fresh) in chans.iter().zip(fresh) {
                    channel.assert_same_state(fresh);
                }
            }
            (
                Channels::Single {
                    channel,
                    right,
                    stereo,
                },
                Channels::Single {
                    channel: fresh,
                    right: fresh_right,
                    stereo: fresh_stereo,
                },
            ) => {
                channel.assert_same_state(fresh);
                right.assert_same_state(fresh_right);
                stereo.assert_same_state(fresh_stereo);
            }
            _ => panic!("renewal changed the channel element kind"),
        }
    }

    /// SBR state of a channel pair (`pair`) or of a single channel element, which holds
    /// what Parametric Stereo needs instead of a second analysed channel.
    pub(crate) fn new(core_rate: u32, pair: bool, budget: &Budget) -> Result<Sbr> {
        Ok(Sbr {
            fs: core_rate * 2,
            running: None,
            channels: if pair {
                Channels::Pair([Chan::new(budget)?, Chan::new(budget)?])
            } else {
                Channels::Single {
                    channel: Chan::new(budget)?,
                    right: qmf::Synthesis::new(budget)?,
                    stereo: ps::Stereo::new(budget)?,
                }
            },
            payload: Payload::Absent,
            ps: ps::Ps::new(),
            policy: Policy::default(),
            x: BudgetVec::try_filled(budget, [Cpx::default(); 64], 38)?,
            #[cfg(feature = "reference-trace")]
            ps_input: Vec::new(),
        })
    }

    pub(crate) fn set_policy(&mut self, policy: Policy) {
        self.policy = policy;
    }

    pub(crate) fn reset(&mut self) {
        for c in self.channels.analysed_mut() {
            c.reset_signal();
        }
        self.ps.reset();
        if let Channels::Single { right, stereo, .. } = &mut self.channels {
            right.reset();
            stereo.reset();
        }
    }

    /// Return to the state of `new` in place, header and frequency tables included.
    pub(crate) fn renew(&mut self) {
        self.running = None;
        self.payload = Payload::Absent;
        self.ps.renew();
        for channel in self.channels.analysed_mut() {
            channel.renew();
        }
        if let Channels::Single { right, stereo, .. } = &mut self.channels {
            right.reset();
            stereo.renew();
        }
        self.x.fill([Cpx::default(); 64]);
    }

    /// Reads one bounded SBR payload and reports an extension skipped before its first header.
    pub(crate) fn parse(
        &mut self,
        br: &mut CachedBitReader<'_>,
        crc: bool,
        bits: usize,
    ) -> Result<DecodeInfo> {
        let end = br.position() + bits;
        self.payload = Payload::Skipped;
        if crc {
            br.skip(10); // bs_sbr_crc_bits
        }
        if br.bit() {
            self.parse_with_header(br, end)?;
            return Ok(DecodeInfo::default());
        }
        if self.running.is_none() {
            if br.position() > end {
                return Err(DecodeError::Invalid("SBR data overrun"));
            }
            br.seek(end);
            return Ok(DecodeInfo::EXTENSION_SKIPPED);
        }
        self.parse_body(br, end)?;
        Ok(DecodeInfo::default())
    }

    // Keeps the frequency table update's stack frame out of headerless payloads.
    #[inline(never)]
    fn parse_with_header(&mut self, br: &mut CachedBitReader<'_>, end: usize) -> Result<()> {
        let hdr = Self::read_header(br);
        let previous = self.running.as_ref().map(|running| running.header);
        let needs_reset = previous.is_none_or(|header| hdr.changes_bands(header));
        let mut saved_bands = None;
        let mut saved_limiter = None;
        if needs_reset {
            let tables = freq::compute(&hdr, self.fs)?;
            saved_bands = self.running.replace(Running {
                header: hdr,
                tables,
                tables_changed: true,
            });
        } else if let Some(running) = &mut self.running {
            if hdr.limiter_bands != running.header.limiter_bands {
                let tables = &mut running.tables;
                let limiter = freq::limiter_table(
                    hdr.limiter_bands,
                    &tables.low,
                    tables.kx,
                    tables.patches.as_slice(),
                )?;
                saved_limiter = Some(core::mem::replace(&mut tables.lim, limiter));
            }
            running.header = hdr;
        }
        let result = self.parse_body(br, end);
        if result.is_err() {
            if needs_reset {
                self.running = saved_bands;
            } else if let (Some(running), Some(header)) = (&mut self.running, previous) {
                running.header = header;
                if let Some(limiter) = saved_limiter {
                    running.tables.lim = limiter;
                }
            }
        }
        result
    }

    fn parse_body(&mut self, br: &mut CachedBitReader<'_>, end: usize) -> Result<()> {
        let previous = match &self.channels {
            Channels::Single { channel, .. } => [channel.save_grid(), SavedGrid::default()],
            Channels::Pair(pair) => pair.each_ref().map(Chan::save_grid),
        };
        let Some(running) = &self.running else {
            return Err(DecodeError::Invalid("SBR data without a header"));
        };
        let result = match &mut self.channels {
            Channels::Single { channel, .. } => {
                Self::parse_sce(br, channel, &running.tables, running.header.amp_res)
                    .map(|()| Payload::Independent)
            }
            Channels::Pair(pair) => {
                Self::parse_cpe(br, pair, &running.tables, running.header.amp_res)
            }
        }
        .and_then(|payload| {
            self.parse_extended(br, end)?;
            if br.position() > end {
                Err(DecodeError::Invalid("SBR data overrun"))
            } else {
                Ok(payload)
            }
        });
        if let Ok(payload) = result {
            self.payload = payload;
            for (channel, grid) in self.channels.analysed_mut().iter_mut().zip(previous) {
                channel.l_a_prev = if grid.transient as i32 == grid.num_env as i32 {
                    PreviousTransient::First
                } else {
                    PreviousTransient::None
                };
            }
        } else {
            for (channel, grid) in self.channels.analysed_mut().iter_mut().zip(previous) {
                channel.restore_grid(grid);
            }
        }
        result.map(|_| ())
    }

    fn read_header(br: &mut CachedBitReader<'_>) -> Header {
        let mut h = Header {
            amp_res: br.bit(),
            start_freq: br.read(4) as u8,
            stop_freq: br.read(4) as u8,
            xover_band: br.read(3) as u8,
            ..Header::default()
        };
        br.skip(2); // bs_reserved
        let extra1 = br.bit();
        let extra2 = br.bit();
        if extra1 {
            h.freq_scale = br.read(2) as u8;
            h.alter_scale = br.bit();
            h.noise_bands = br.read(2) as u8;
        }
        if extra2 {
            h.limiter_bands = br.read(2) as u8;
            h.limiter_gains = br.read(2) as u8;
            h.interpol_freq = br.bit();
            h.smoothing_mode = br.bit();
        }
        h
    }

    fn parse_sce(
        br: &mut CachedBitReader<'_>,
        c: &mut Chan,
        ft: &FreqTables,
        amp: bool,
    ) -> Result<()> {
        if br.bit() {
            br.skip(4);
        }
        parse_grid(br, c)?;
        parse_dtdf(br, c);
        parse_invf(br, c, ft.noise_bands());
        parse_envelope(br, c, ft, amp, false)?;
        parse_noise(br, c, ft, false)?;
        parse_harmonics(br, c, ft.high_bands());
        Ok(())
    }

    fn parse_cpe(
        br: &mut CachedBitReader<'_>,
        [c0, c1]: &mut [Chan; 2],
        ft: &FreqTables,
        amp: bool,
    ) -> Result<Payload> {
        if br.bit() {
            br.skip(8);
        }
        let coupled = br.bit();
        parse_grid(br, c0)?;
        if coupled {
            c1.restore_grid(c0.save_grid());
        } else {
            parse_grid(br, c1)?;
        }
        parse_dtdf(br, c0);
        parse_dtdf(br, c1);
        parse_invf(br, c0, ft.noise_bands());
        if coupled {
            c1.invf = c0.invf;
        } else {
            parse_invf(br, c1, ft.noise_bands());
        }

        parse_envelope(br, c0, ft, amp, false)?;
        if coupled {
            parse_noise(br, c0, ft, false)?;
        }
        parse_envelope(br, c1, ft, amp, coupled)?;
        if !coupled {
            parse_noise(br, c0, ft, false)?;
        }
        parse_noise(br, c1, ft, coupled)?;
        parse_harmonics(br, c0, ft.high_bands());
        parse_harmonics(br, c1, ft.high_bands());
        Ok(if coupled {
            Payload::Coupled
        } else {
            Payload::Independent
        })
    }

    fn parse_extended(&mut self, br: &mut CachedBitReader<'_>, end: usize) -> Result<()> {
        let ext = br.bit();
        if ext {
            let mut cnt = br.read(4) as usize;
            if cnt == 15 {
                cnt += br.read(8) as usize;
            }
            let mut left = 8 * cnt as isize;
            if br.position() as isize + left > end as isize {
                return Err(DecodeError::Invalid("SBR extended data length"));
            }
            while left > 7 {
                let id = br.read(2);
                left -= 2;
                if id == 2 {
                    // EXTENSION_ID_PS
                    left -= self.ps.parse(br, left as usize, self.policy) as isize;
                } else {
                    br.skip(left.max(0) as usize);
                    left = 0;
                }
            }
            if left > 0 {
                br.skip(left as usize);
            }
        }
        Ok(())
    }

    fn accepted_payload(&self) -> bool {
        matches!(self.payload, Payload::Independent | Payload::Coupled)
    }

    /// Apply SBR (and PS) to one element. `l`/`r` hold 1024 core samples on input and
    /// receive 2048 output samples.
    pub(crate) fn process(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        ps: bool,
        qmf: &mut Modulation,
    ) -> DecodeInfo {
        let mut info = DecodeInfo::default();
        if self.payload == Payload::Absent {
            info.insert(DecodeInfo::EXTENSION_MISSING);
        }
        let accepted = self.accepted_payload();
        let running = self.running.as_mut().filter(|_| accepted);
        let ready = running.is_some();
        let conceal_missing = !ready && self.policy == Policy::Conceal;
        let (channels, mut stereo_output) = match &mut self.channels {
            Channels::Single {
                channel,
                right,
                stereo,
            } => (std::slice::from_mut(channel), ps.then_some((right, stereo))),
            Channels::Pair(pair) => (pair.as_mut_slice(), None),
        };
        if let Some(running) = &running {
            if self.payload == Payload::Coupled
                && let [left, right] = &mut *channels
            {
                dequantize_pair(left, right, &running.tables);
            } else {
                for channel in channels.iter_mut() {
                    channel.dequantize(&running.tables);
                }
            }
        }
        for (c, ch) in channels.iter_mut().enumerate() {
            let buf: &mut [f32] = if c == 0 { &mut l[..] } else { &mut r[..] };
            if conceal_missing {
                ch.prev_t_env_last = NUM_TIME_SLOTS;
                ch.kx_prev = 32;
                ch.m_prev = 0;
            }
            let (kx, m) = if let Some(running) = &running {
                (running.tables.kx, running.tables.m)
            } else {
                (32, 0)
            };
            analyse_core(ch, buf, kx, qmf);
            if let Some(running) = &running {
                hf_generate(ch, &running.tables);
                hf_adjust(ch, &running.tables, &running.header, running.tables_changed);
            }
            prepare_synthesis(ch, &mut self.x, (kx, m), ready);
            if let Some((right, stereo)) = stereo_output.take() {
                // look-ahead slots (low band only) for the PS hybrid filters
                for i in 32..38 {
                    let row = &mut self.x[i];
                    *row = [Cpx::default(); 64];
                    for k in 0..kx.min(32) {
                        row[k] = ch.xl[k][i + T_HFADJ];
                    }
                }
                #[cfg(feature = "reference-trace")]
                {
                    self.ps_input.clear();
                    self.ps_input
                        .extend(self.x.iter().flatten().flat_map(|v| [v.re, v.im]));
                }
                // Parametric Stereo: the mono QMF matrix becomes the left and right matrices (ps.rs)
                if self.ps.has_seen_extension() {
                    if self.ps.is_concealing() {
                        info.insert(DecodeInfo::STEREO_FALLBACK);
                    }
                    self.ps.apply(stereo, &mut self.x);
                    if !ready {
                        // Without SBR data, mute the PS output above kx, including the
                        // decorrelator's carry from earlier frames.
                        for row in self.x[..32].iter_mut().chain(stereo.right[..32].iter_mut()) {
                            row[kx..].fill(Cpx::default());
                        }
                    }
                } else {
                    // no PS data yet: both outputs carry the mono signal
                    for i in 0..32 {
                        stereo.right[i] = self.x[i];
                    }
                }
                for (x, out) in self.x[..32].iter().zip(l.as_chunks_mut::<64>().0) {
                    ch.synthesis.run(qmf, x, 1.0 / 32768.0, out);
                }
                for (x, out) in stereo.right[..32].iter().zip(r.as_chunks_mut::<64>().0) {
                    right.run(qmf, x, 1.0 / 32768.0, out);
                }
                continue;
            }
            let out: &mut [f32] = if c == 0 { &mut l[..] } else { &mut r[..] };
            for (x, out) in self.x[..32].iter().zip(out.as_chunks_mut::<64>().0) {
                ch.synthesis.run(qmf, x, 1.0 / 32768.0, out);
            }
        }
        if let Some(running) = running {
            running.tables_changed = false;
        }
        self.payload = Payload::Absent;
        info
    }
}

/// Analyses the core PCM into the QMF low bands and bounds the available history.
#[inline]
fn analyse_core(ch: &mut Chan, input: &[f32], kx: usize, qmf: &mut Modulation) {
    // QMF analysis of the core output (float scale -> 16-bit domain)
    let mut bands = [Cpx::default(); 32];
    for (t, input) in input[..1024].as_chunks::<32>().0.iter().enumerate() {
        ch.analysis.run(qmf, input, 32768.0, &mut bands);
        for (xl, band) in ch.xl.iter_mut().zip(bands) {
            xl[T_HFGEN + t] = band;
        }
    }
    // low band buffer: history (previous frame, k < kx_prev) + current (k < kx)
    for (k, xl) in ch.xl.iter_mut().enumerate() {
        if k >= ch.kx_prev {
            xl[..T_HFGEN].fill(Cpx::default());
        }
        if k >= kx {
            xl[T_HFGEN..T_HFGEN + 32].fill(Cpx::default());
        }
    }
}

/// Assembles the synthesis input and advances its low- and high-band carry.
#[inline]
fn prepare_synthesis(ch: &mut Chan, x: &mut [[Cpx; 64]], (kx, m): (usize, usize), ready: bool) {
    // assemble the synthesis input X(k, i), i < 32
    let i_temp = (2 * ch.prev_t_env_last).saturating_sub(32).min(8);
    for i in 0..32 {
        let row = &mut x[i];
        let (kxi, mi) = if i < i_temp {
            (ch.kx_prev, ch.m_prev)
        } else {
            (kx, m)
        };
        let low = kxi.min(32);
        for (r, xl) in row.iter_mut().zip(&ch.xl[..low]) {
            *r = xl[i + T_HFADJ];
        }
        let hf = kxi.min(64)..(kxi + mi).min(64);
        row[low..hf.start].fill(Cpx::default());
        // Early slots take the previous high band only when this frame has SBR data.
        if ready {
            let high = if i < i_temp { &ch.y_prev[i] } else { &ch.y[i] };
            row[hf.clone()].copy_from_slice(&high[hf.clone()]);
        } else {
            row[hf.clone()].fill(Cpx::default());
        }
        row[hf.end..].fill(Cpx::default());
    }
    // keep state for the next frame
    for xl in ch.xl.iter_mut() {
        xl.copy_within(32..32 + T_HFGEN, 0);
    }
    if ready {
        let last = ch.t_env[ch.num_env];
        for i in 0..8 {
            ch.y_prev[i] = if 32 + i < 2 * last {
                ch.y[32 + i]
            } else {
                [Cpx::default(); 64]
            };
        }
        ch.prev_t_env_last = last;
        ch.kx_prev = kx;
        ch.m_prev = m;
    } else {
        // The reference policy retains the previous border and band limits with a zero high band.
        ch.y_prev[..i_temp].fill([Cpx::default(); 64]);
    }
}

/// sbr_grid() and the derived time borders (4.6.18.3.3).
fn parse_grid(br: &mut CachedBitReader<'_>, channel: &mut Chan) -> Result<()> {
    channel.freq_res.fill(false);
    channel.t_env.fill(0);
    channel.t_q.fill(0);
    let class = FrameClass::read(br);
    let mut rel0 = [0usize; 4];
    let mut rel1 = [0usize; 4];
    let (mut nrel0, mut nrel1) = (0usize, 0usize);
    let (abs0, abs1);
    let mut pointer = 0usize;
    let num_env;
    match class {
        FrameClass::FixFix => {
            let tmp = br.read(2);
            num_env = 1usize << tmp;
            if num_env > 4 {
                return Err(DecodeError::Invalid("SBR FIXFIX envelopes"));
            }
            let fr = br.bit();
            channel.freq_res[..num_env].fill(fr);
            abs0 = 0;
            abs1 = NUM_TIME_SLOTS;
            nrel0 = num_env - 1;
            let rel = NUM_TIME_SLOTS / num_env;
            for r in rel0.iter_mut().take(nrel0) {
                *r = rel;
            }
        }
        FrameClass::FixVar => {
            abs1 = br.read(2) as usize + NUM_TIME_SLOTS;
            nrel1 = br.read(2) as usize;
            num_env = nrel1 + 1;
            for r in rel1.iter_mut().take(nrel1) {
                *r = 2 * br.read(2) as usize + 2;
            }
            pointer = br.read(ptr_bits(num_env)) as usize;
            for e in 0..num_env {
                channel.freq_res[num_env - 1 - e] = br.bit();
            }
            abs0 = 0;
        }
        FrameClass::VarFix => {
            abs0 = br.read(2) as usize;
            nrel0 = br.read(2) as usize;
            num_env = nrel0 + 1;
            for r in rel0.iter_mut().take(nrel0) {
                *r = 2 * br.read(2) as usize + 2;
            }
            pointer = br.read(ptr_bits(num_env)) as usize;
            for f in &mut channel.freq_res[..num_env] {
                *f = br.bit();
            }
            abs1 = NUM_TIME_SLOTS;
        }
        FrameClass::VarVar => {
            abs0 = br.read(2) as usize;
            abs1 = br.read(2) as usize + NUM_TIME_SLOTS;
            nrel0 = br.read(2) as usize;
            nrel1 = br.read(2) as usize;
            num_env = nrel0 + nrel1 + 1;
            if num_env > 5 {
                return Err(DecodeError::Invalid("SBR VARVAR envelopes"));
            }
            for r in rel0.iter_mut().take(nrel0) {
                *r = 2 * br.read(2) as usize + 2;
            }
            for r in rel1.iter_mut().take(nrel1) {
                *r = 2 * br.read(2) as usize + 2;
            }
            pointer = br.read(ptr_bits(num_env)) as usize;
            for f in &mut channel.freq_res[..num_env] {
                *f = br.bit();
            }
        }
    }
    if pointer > num_env {
        return Err(DecodeError::Invalid("SBR bs_pointer"));
    }
    channel.num_env = num_env;
    channel.t_env[0] = abs0;
    channel.t_env[num_env] = abs1;
    for l in 1..=nrel0 {
        channel.t_env[l] = channel.t_env[l - 1] + rel0[l - 1];
    }
    let mut l = num_env;
    for &r in &rel1[..nrel1] {
        l -= 1;
        channel.t_env[l] = channel.t_env[l + 1] - r.min(channel.t_env[l + 1]);
    }
    for l in 0..num_env {
        if channel.t_env[l] >= channel.t_env[l + 1] {
            return Err(DecodeError::Invalid("SBR time borders"));
        }
    }
    channel.num_noise = if num_env > 1 { 2 } else { 1 };
    channel.t_q[0] = channel.t_env[0];
    if num_env == 1 {
        channel.t_q[1] = channel.t_env[1];
    } else {
        let mid = match class {
            FrameClass::FixFix => num_env / 2,
            FrameClass::VarFix => {
                if pointer == 0 {
                    1
                } else if pointer == 1 {
                    num_env - 1
                } else {
                    pointer - 1
                }
            }
            FrameClass::FixVar | FrameClass::VarVar => {
                if pointer > 1 {
                    num_env + 1 - pointer
                } else {
                    num_env - 1
                }
            }
        };
        channel.t_q[1] = channel.t_env[mid];
        channel.t_q[2] = channel.t_env[num_env];
    }
    let transient = match class {
        FrameClass::VarFix if pointer > 1 => Transient::from_border(pointer - 1),
        FrameClass::FixVar | FrameClass::VarVar if pointer > 0 => {
            Transient::from_border(num_env + 1 - pointer)
        }
        _ => Transient::None,
    };
    channel.l_a = transient;
    // FIXFIX with a single envelope uses 1.5 dB resolution regardless of bs_amp_res
    channel.amp_res = !(class == FrameClass::FixFix && num_env == 1);
    Ok(())
}

fn ptr_bits(num_env: usize) -> u32 {
    usize::BITS - num_env.leading_zeros()
}

fn parse_dtdf(br: &mut CachedBitReader<'_>, c: &mut Chan) {
    for e in 0..c.num_env {
        c.df_env[e] = br.bit();
    }
    for n in 0..c.num_noise {
        c.df_noise[n] = br.bit();
    }
}

fn parse_harmonics(br: &mut CachedBitReader<'_>, channel: &mut Chan, bands: usize) {
    channel.add_harmonic_flag = br.bit();
    if channel.add_harmonic_flag {
        channel.add_harmonic[..bands].fill_with(|| br.bit());
    } else {
        channel.add_harmonic.fill(false);
    }
}

fn parse_invf(br: &mut CachedBitReader<'_>, c: &mut Chan, n_q: usize) {
    for v in &mut c.invf[..n_q] {
        *v = InverseFilter::read(br);
    }
}

fn huff(br: &mut CachedBitReader<'_>, v: &Vlc) -> Result<i32> {
    v.decode(br)
        .map(|s| s as i32)
        .ok_or(DecodeError::Invalid("SBR Huffman code"))
}

/// sbr_envelope() with delta decoding (4.6.18.3.4).
fn parse_envelope(
    br: &mut CachedBitReader<'_>,
    c: &mut Chan,
    ft: &FreqTables,
    hdr_amp: bool,
    balance: bool,
) -> Result<()> {
    let bk = &books().sbr;
    let amp = hdr_amp && c.amp_res;
    c.amp_res = amp;
    // tables: (t, f, lav, start bits)
    let (t, f, lav, bits) = match (amp, balance) {
        (false, false) => (&bk.envelope_fine_time, &bk.envelope_fine_frequency, 60, 7),
        (false, true) => (&bk.balance_fine_time, &bk.balance_fine_frequency, 24, 6),
        (true, false) => (
            &bk.envelope_coarse_time,
            &bk.envelope_coarse_frequency,
            31,
            6,
        ),
        (true, true) => (&bk.balance_coarse_time, &bk.balance_coarse_frequency, 12, 5),
    };
    let delta = if balance { 2 } else { 1 };
    let n_res = |r: bool| if r { ft.high_bands() } else { ft.low_bands() };
    for e in 0..c.num_env {
        let res = c.freq_res[e];
        let n = n_res(res);
        let prev_res = if e == 0 {
            c.env_prev_res
        } else {
            c.freq_res[e - 1]
        };
        if c.df_env[e] {
            for j in 0..n {
                let d = delta * (huff(br, t)? - lav);
                let base = if res == prev_res {
                    c.env_q[e][j]
                } else if res {
                    // high from low: f_low[k] <= f_high[j] < f_low[k + 1]
                    let k = (j + (ft.high_bands() & 1)) >> 1;
                    c.env_q[e][k]
                } else {
                    // low from high: f_high[k] == f_low[j]
                    let k = if j == 0 {
                        0
                    } else {
                        2 * j - (ft.high_bands() & 1)
                    };
                    c.env_q[e][k]
                };
                c.env_q[e + 1][j] = base.saturating_add(d);
            }
        } else {
            c.env_q[e + 1][0] = delta * br.read(bits) as i32;
            for j in 1..n {
                let d = delta * (huff(br, f)? - lav);
                c.env_q[e + 1][j] = c.env_q[e + 1][j - 1].saturating_add(d);
            }
        }
    }
    Ok(())
}

/// sbr_noise() with delta decoding.
fn parse_noise(
    br: &mut CachedBitReader<'_>,
    c: &mut Chan,
    ft: &FreqTables,
    balance: bool,
) -> Result<()> {
    let bk = &books().sbr;
    let (t, f, lav) = if balance {
        (&bk.noise_balance_time, &bk.balance_coarse_frequency, 12)
    } else {
        (&bk.noise_time, &bk.envelope_coarse_frequency, 31)
    };
    let delta = if balance { 2 } else { 1 };
    for n in 0..c.num_noise {
        if c.df_noise[n] {
            for j in 0..ft.noise_bands() {
                let d = delta * (huff(br, t)? - lav);
                c.noise_q[n + 1][j] = c.noise_q[n][j].saturating_add(d);
            }
        } else {
            c.noise_q[n + 1][0] = delta * br.read(5) as i32;
            for j in 1..ft.noise_bands() {
                let d = delta * (huff(br, f)? - lav);
                c.noise_q[n + 1][j] = c.noise_q[n + 1][j - 1].saturating_add(d);
            }
        }
    }
    Ok(())
}

/// Dequantises the level and balance into a pair's envelope and noise energies.
fn dequantize_pair(c0: &mut Chan, c1: &mut Chan, ft: &FreqTables) {
    let alpha = if c0.amp_res { 1.0f32 } else { 0.5 };
    let pan = if c0.amp_res { 12.0f32 } else { 24.0 };
    for e in 0..c0.num_env {
        let n = if c0.freq_res[e] {
            ft.high_bands()
        } else {
            ft.low_bands()
        };
        for k in 0..n {
            let t1 = (c0.env_q[e + 1][k] as f32 * alpha + 7.0).exp2();
            let t2 = ((pan - c1.env_q[e + 1][k] as f32) * alpha).exp2();
            c0.e_orig[e][k] = t1 / (1.0 + t2);
            c1.e_orig[e][k] = c0.e_orig[e][k] * t2;
        }
    }
    for nn in 0..c0.num_noise {
        for k in 0..ft.noise_bands() {
            let t1 = (6.0 - c0.noise_q[nn + 1][k] as f32 + 1.0).exp2();
            let t2 = (12.0 - c1.noise_q[nn + 1][k] as f32).exp2();
            c0.q_orig[nn][k] = t1 / (1.0 + t2);
            c1.q_orig[nn][k] = c0.q_orig[nn][k] * t2;
        }
    }
    c0.save_envelopes();
    c1.save_envelopes();
}

/// Chirp factors per noise band (4.6.18.6.2, Table 4.177/4.178).
fn chirp(c: &mut Chan, n_q: usize) -> [f32; 5] {
    let mut bw = [0f32; 5];
    for i in 0..n_q {
        let new = match (c.invf[i], c.invf_prev[i]) {
            (InverseFilter::Off, InverseFilter::Low) | (InverseFilter::Low, InverseFilter::Off) => {
                0.6
            }
            (InverseFilter::Off, _) => 0.0,
            (InverseFilter::Low, _) => 0.75,
            (InverseFilter::Mid, _) => 0.9,
            (InverseFilter::High, _) => 0.98,
        };
        let mut b = if new < c.bw_prev[i] {
            0.75 * new + 0.25 * c.bw_prev[i]
        } else {
            0.90625 * new + 0.09375 * c.bw_prev[i]
        };
        if b < 0.015625 {
            b = 0.0;
        }
        b = b.min(0.99609375);
        bw[i] = b;
        c.bw_prev[i] = b;
        c.invf_prev[i] = c.invf[i];
    }
    bw
}

/// HF generation (4.6.18.6): LPC estimation on the low band and patching.
fn hf_generate(c: &mut Chan, ft: &FreqTables) {
    let bw = chirp(c, ft.noise_bands());
    let s0 = 2 * c.t_env[0] + T_HFADJ;
    let s1 = 2 * c.t_env[c.num_env] + T_HFADJ;
    // the prediction coefficients of every source band, once each: patches can share
    // source bands
    let patches = ft.patches.as_slice();
    let first = patches.iter().map(|patch| patch.source).min().unwrap_or(0);
    let end = patches
        .iter()
        .map(|patch| patch.source + patch.width)
        .max()
        .unwrap_or(0);
    let alpha = &mut c.alpha;
    kernels::predictors(&c.xl[first..end], &mut alpha[first..end]);
    let mut k = ft.kx;
    for patch in patches {
        for src in patch.source..patch.source + patch.width {
            let Prediction {
                first: a0,
                second: a1,
            } = alpha[src];
            let mut g = 0;
            while g + 1 < ft.noise.len() - 1 && k >= ft.noise[g + 1] {
                g += 1;
            }
            let b = bw[g];
            let (a0, a1) = if b > 0.0 {
                (
                    Cpx::new(a0.re * b, a0.im * b),
                    Cpx::new(a1.re * b * b, a1.im * b * b),
                )
            } else {
                (Cpx::default(), Cpx::default())
            };
            let xl = &c.xl[src];
            let xh = &mut c.xh[k];
            for s in s0..s1 {
                let x0 = xl[s];
                let x1 = xl[s - 1];
                let x2 = xl[s - 2];
                xh[s] = Cpx::new(
                    x0.re + a0.re * x1.re - a0.im * x1.im + a1.re * x2.re - a1.im * x2.im,
                    x0.im + a0.re * x1.im + a0.im * x1.re + a1.re * x2.im + a1.im * x2.re,
                );
            }
            k += 1;
        }
    }
}

/// The covariances phi(i, j) = sum_{n=0}^{37} x\[n + 2 - i\] conj(x\[n + 2 - j\]) of one
/// band that the predictor needs (4.6.18.6.2).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Covariance {
    r01: Cpx,
    r02: Cpx,
    r11: f32,
    r12: Cpx,
    r22: f32,
}

/// Coefficients for the first and second delayed samples.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Prediction {
    first: Cpx,
    second: Cpx,
}

/// Covariance-method second order prediction coefficients (4.6.18.6.2).
fn predictor(sums: &Covariance) -> Prediction {
    let Covariance {
        r01,
        r02,
        r11,
        r12,
        r22,
    } = *sums;
    let det = r22 * r11 - (r12.re * r12.re + r12.im * r12.im) / (1.0 + 1e-6);
    let mut a1 = Cpx::default();
    if det != 0.0 {
        // alpha1 = (phi01 phi12 - phi02 phi11) / det
        a1.re = (r01.re * r12.re - r01.im * r12.im - r02.re * r11) / det;
        a1.im = (r01.im * r12.re + r01.re * r12.im - r02.im * r11) / det;
    }
    let mut a0 = Cpx::default();
    if r11 != 0.0 {
        // alpha0 = -(phi01 + alpha1 conj(phi12)) / phi11
        a0.re = -(r01.re + a1.re * r12.re + a1.im * r12.im) / r11;
        a0.im = -(r01.im + a1.im * r12.re - a1.re * r12.im) / r11;
    }
    if a0.re * a0.re + a0.im * a0.im >= 16.0 || a1.re * a1.re + a1.im * a1.im >= 16.0 {
        return Prediction::default();
    }
    Prediction {
        first: a0,
        second: a1,
    }
}

/// Maps envelope energy, noise and sinusoids to QMF bands (4.6.18.7.2).
#[inline]
fn map_envelopes(
    c: &Chan,
    ft: &FreqTables,
    e_orig_m: &mut [[f32; 64]; 5],
    q_m: &mut [[f32; 64]; 5],
    s_idx: &mut [[bool; 64]; 5],
    s_map: &mut [[bool; 64]; 5],
) {
    let kx = ft.kx;
    let ne = c.num_env;
    for e in 0..ne {
        let table: &[usize] = if c.freq_res[e] { &ft.high } else { &ft.low };
        let n = table.len() - 1;
        for i in 0..n {
            for mm in table[i]..table[i + 1] {
                e_orig_m[e][mm - kx] = c.e_orig[e][i];
            }
        }
        let nf = usize::from(c.num_noise > 1 && c.t_env[e] >= c.t_q[1]);
        for i in 0..ft.noise_bands() {
            for mm in ft.noise[i]..ft.noise[i + 1] {
                q_m[e][mm - kx] = c.q_orig[nf][i];
            }
        }
        for i in 0..ft.high_bands() {
            let mid = (ft.high[i] + ft.high[i + 1]) >> 1;
            // a sinusoid starts at the transient envelope, or continues from the last
            // envelope of the previous frame (4.6.18.7.2)
            s_idx[e][mid - kx] = c.add_harmonic[i]
                && (c.l_a == Transient::None
                    || e as i32 >= c.l_a as i32
                    || c.s_index_prev[mid - kx]);
        }
        for i in 0..n {
            let any = (table[i]..table[i + 1]).any(|mm| s_idx[e][mm - kx]);
            for mm in table[i]..table[i + 1] {
                s_map[e][mm - kx] = any;
            }
        }
    }
}

/// Estimates the energy of the generated HF bands (4.6.18.7.3).
#[inline]
fn estimate_envelope_energies(
    c: &Chan,
    ft: &FreqTables,
    interpolate: bool,
    e_curr: &mut [[f32; 64]; 5],
) {
    let kx = ft.kx;
    let m = ft.m;
    let ne = c.num_env;
    for e in 0..ne {
        let lb = 2 * c.t_env[e] + T_HFADJ;
        let ub = 2 * c.t_env[e + 1] + T_HFADJ;
        if interpolate {
            let inv = 1.0 / (ub - lb) as f32;
            for mm in 0..m {
                let s: f32 = c.xh[mm + kx][lb..ub]
                    .iter()
                    .map(|v| v.re * v.re + v.im * v.im)
                    .sum();
                e_curr[e][mm] = s * inv;
            }
        } else {
            let table: &[usize] = if c.freq_res[e] { &ft.high } else { &ft.low };
            for i in 0..table.len() - 1 {
                let mut s = 0f32;
                for xh in &c.xh[table[i]..table[i + 1]] {
                    for v in &xh[lb..ub] {
                        s += v.re * v.re + v.im * v.im;
                    }
                }
                s /= ((ub - lb) * (table[i + 1] - table[i])) as f32;
                for k in table[i]..table[i + 1] {
                    e_curr[e][k - kx] = s;
                }
            }
        }
    }
}

/// HF adjustment (4.6.18.7): mapping, gains, limiter, smoothing, noise and sinusoids.
fn hf_adjust(c: &mut Chan, ft: &FreqTables, hdr: &Header, reset: bool) {
    let kx = ft.kx;
    let m = ft.m;
    let ne = c.num_env;
    let mut e_orig_m = [[0f32; 64]; 5];
    let mut q_m = [[0f32; 64]; 5];
    let mut s_idx = [[false; 64]; 5];
    let mut s_map = [[false; 64]; 5];
    let mut e_curr = [[0f32; 64]; 5];
    map_envelopes(c, ft, &mut e_orig_m, &mut q_m, &mut s_idx, &mut s_map);
    estimate_envelope_energies(c, ft, hdr.interpol_freq, &mut e_curr);
    // gains (4.6.18.7.4) and limiter (4.6.18.7.5)
    let mut gain = [[0f32; 64]; 5];
    let mut qm = [[0f32; 64]; 5];
    let mut sm = [[0f32; 64]; 5];
    // Limiter pruning can drop the final low-band boundary after a short
    // patch is discarded. No gain, noise, or sinusoid is defined above
    // the last retained limiter boundary.
    let adjusted_bands = ft.lim[ft.limiter_bands()] - kx;
    for e in 0..ne {
        let delta = !(e as i32 == c.l_a as i32 || e as i32 == c.l_a_prev as i32);
        for mm in 0..adjusted_bands {
            let eo = e_orig_m[e][mm];
            let q = q_m[e][mm];
            let ec = e_curr[e][mm];
            let t = eo / (1.0 + q);
            qm[e][mm] = (t * q).sqrt();
            sm[e][mm] = if s_idx[e][mm] { t.sqrt() } else { 0.0 };
            gain[e][mm] = if !s_map[e][mm] {
                (eo / ((1.0 + ec) * (1.0 + if delta { q } else { 0.0 }))).sqrt()
            } else {
                (eo * q / ((1.0 + ec) * (1.0 + q))).sqrt()
            };
        }
        limit_gains(
            ft,
            LIM_GAIN[hdr.limiter_gains as usize],
            delta,
            [&e_orig_m[e], &e_curr[e]],
            [&mut gain[e], &mut qm[e], &mut sm[e]],
        );
    }
    assemble_high_bands(c, ft, &gain, &qm, &sm, !hdr.smoothing_mode, reset);
    for mm in 0..64 {
        c.s_index_prev[mm] = if mm < m { s_idx[ne - 1][mm] } else { false };
    }
}

/// Apply the limiter and energy boost to one envelope (4.6.18.7.5).
#[inline]
fn limit_gains(
    ft: &FreqTables,
    ceiling: f32,
    noise_allowed: bool,
    [target, current]: [&[f32; 64]; 2],
    [gain, noise, sine]: [&mut [f32; 64]; 3],
) {
    for k in 0..ft.limiter_bands() {
        let lo = ft.lim[k] - ft.kx;
        let hi = ft.lim[k + 1] - ft.kx;
        let (mut target_sum, mut current_sum) = (0f32, 0f32);
        for band in lo..hi {
            target_sum += target[band];
            current_sum += current[band];
        }
        let max_gain = (ceiling * ((EPS0 + target_sum) / (EPS0 + current_sum)).sqrt()).min(1.0e5);
        for band in lo..hi {
            let max_noise = noise[band] * max_gain / gain[band];
            if max_noise < noise[band] {
                noise[band] = max_noise;
            }
            gain[band] = gain[band].min(max_gain);
        }
        let mut adjusted_sum = 0f32;
        for band in lo..hi {
            adjusted_sum += current[band] * gain[band] * gain[band]
                + sine[band] * sine[band]
                + if noise_allowed && sine[band] == 0.0 {
                    noise[band] * noise[band]
                } else {
                    0.0
                };
        }
        let boost = ((EPS0 + target_sum) / (EPS0 + adjusted_sum))
            .sqrt()
            .min(BOOST_MAX);
        for band in lo..hi {
            gain[band] *= boost;
            noise[band] *= boost;
            sine[band] *= boost;
        }
    }
}

/// Assemble gain, noise and sine components over all envelope time slots (4.6.18.7.6).
fn assemble_high_bands(
    c: &mut Chan,
    ft: &FreqTables,
    gain: &[[f32; 64]; 5],
    qm: &[[f32; 64]; 5],
    sm: &[[f32; 64]; 5],
    smooth: bool,
    reset: bool,
) {
    let (kx, m, ne) = (ft.kx, ft.m, c.num_env);
    let h_sl = if smooth { 4 } else { 0 };
    if reset {
        for j in 0..4 {
            c.g_hist[j][..m].copy_from_slice(&gain[0][..m]);
            c.q_hist[j][..m].copy_from_slice(&qm[0][..m]);
        }
    }
    let mut idx_noise = c.index_noise;
    let mut idx_sine = c.index_sine;
    // the smoothed gains of one slot (bands below m)
    let mut gf = [0f32; 64];
    let mut qf = [0f32; 64];
    for e in 0..ne {
        let transient = e as i32 == c.l_a as i32 || e as i32 == c.l_a_prev as i32;
        for i in 2 * c.t_env[e]..2 * c.t_env[e + 1] {
            let xh_t = i + T_HFADJ;
            if h_sl > 0 && !transient {
                for mm in 0..m {
                    let mut g = gain[e][mm] * H_SMOOTH[0];
                    let mut q = qm[e][mm] * H_SMOOTH[0];
                    for j in 0..4 {
                        g += c.g_hist[3 - j][mm] * H_SMOOTH[j + 1];
                        q += c.q_hist[3 - j][mm] * H_SMOOTH[j + 1];
                    }
                    gf[mm] = g;
                    qf[mm] = q;
                }
            } else {
                gf[..m].copy_from_slice(&gain[e][..m]);
                qf[..m].copy_from_slice(&qm[e][..m]);
            }
            // shift the smoothing history (newest last)
            for j in 0..3 {
                c.g_hist[j] = c.g_hist[j + 1];
                c.q_hist[j] = c.q_hist[j + 1];
            }
            c.g_hist[3][..m].copy_from_slice(&gain[e][..m]);
            c.q_hist[3][..m].copy_from_slice(&qm[e][..m]);
            let y = &mut c.y[i];
            for mm in 0..m {
                let k = mm + kx;
                let xh = c.xh[k][xh_t];
                let mut v = Cpx::new(xh.re * gf[mm], xh.im * gf[mm]);
                let sv = sm[e][mm];
                if sv != 0.0 {
                    // sinusoid phase phi(f_IndexSine) with (-1)^k on the imaginary part
                    let sgn = if k & 1 == 1 { -1.0 } else { 1.0 };
                    match idx_sine {
                        0 => v.re += sv,
                        1 => v.im += sv * sgn,
                        2 => v.re -= sv,
                        _ => v.im -= sv * sgn,
                    }
                } else if !transient {
                    let n = NOISE[(idx_noise + mm + 1) & 511];
                    v.re += qf[mm] * n[0];
                    v.im += qf[mm] * n[1];
                }
                y[k] = v;
            }
            idx_noise = (idx_noise + m) & 511;
            idx_sine = (idx_sine + 1) & 3;
        }
    }
    c.index_noise = idx_noise;
    c.index_sine = idx_sine;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_payload_preserves_the_last_header_and_grid() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut sbr = Sbr::new(24_000, false, &budget).unwrap();
        let previous = Header {
            start_freq: 2,
            stop_freq: 14,
            freq_scale: 0,
            alter_scale: false,
            noise_bands: 1,
            ..Header::default()
        };
        let tables = freq::compute(&previous, 48_000).unwrap();
        let expected_bands = (tables.kx, tables.m);
        sbr.running = Some(Running {
            header: previous,
            tables,
            tables_changed: false,
        });
        let grid = SavedGrid {
            num_env: 1,
            t_env: [0, 19, 0, 0, 0, 0],
            transient: Transient::AfterFirst,
            ..SavedGrid::default()
        };
        sbr.channels.analysed_mut()[0].restore_grid(grid);
        let no_header = [0; 8]; // FIXFIX, one envelope, absolute deltas
        let new_header = [0x8b, 0x81, 0x04, 0, 0, 0, 0, 0]; // new start frequency
        for (data, bits) in [
            (&no_header, 5),
            (&no_header, 8),
            (&no_header, 15),
            (&new_header, 23),
        ] {
            let mut reader = CachedBitReader::with_end(data, bits);
            assert!(matches!(
                sbr.parse(&mut reader, false, bits),
                Err(DecodeError::Invalid(_))
            ));
            assert_eq!(sbr.channels.analysed_mut()[0].save_grid(), grid);
            assert_eq!(
                sbr.channels.analysed_mut()[0].l_a_prev,
                PreviousTransient::None
            );
            let running = sbr.running.as_ref().unwrap();
            assert_eq!(running.header, previous);
            assert_eq!((running.tables.kx, running.tables.m), expected_bands);
            assert!(!sbr.accepted_payload());
            assert!(!running.tables_changed);
        }
    }

    #[test]
    fn time_differences_saturate_instead_of_overflowing() {
        let header = Header {
            start_freq: 2,
            stop_freq: 14,
            freq_scale: 0,
            alter_scale: false,
            noise_bands: 1,
            ..Header::default()
        };
        let bands = freq::compute(&header, 48_000).unwrap();
        let mut moved = false;
        for (fill, carried) in [
            (0x00, i32::MAX),
            (0x00, i32::MIN),
            (0xff, i32::MAX),
            (0xff, i32::MIN),
        ] {
            let data = [fill; 256];
            let mut channel = Chan::new(&Budget::new(1 << 20).unwrap()).unwrap();
            channel.num_env = 1;
            channel.num_noise = 1;
            channel.df_env[0] = true;
            channel.df_noise[0] = true;
            channel.env_q[0] = [carried; 49];
            channel.noise_q[0] = [carried; 5];
            let mut reader = CachedBitReader::new(&data);
            parse_envelope(&mut reader, &mut channel, &bands, false, false).unwrap();
            parse_noise(&mut reader, &mut channel, &bands, false).unwrap();
            assert_eq!(channel.env_q[1][0].signum(), carried.signum());
            assert_eq!(channel.noise_q[1][0].signum(), carried.signum());
            moved |= channel.env_q[1][0] != carried;
        }
        // one of the two constant streams codes a non-zero difference in each direction
        assert!(moved);
    }

    #[test]
    fn renew_returns_an_sbr_to_its_new_state() {
        let budget = Budget::new(1 << 30).unwrap();
        for pair in [false, true] {
            let fresh = || Sbr::new(44_100, pair, &budget).unwrap();
            let mut s = fresh();
            let header = Header {
                start_freq: 2,
                stop_freq: 14,
                freq_scale: 0,
                alter_scale: false,
                noise_bands: 1,
                ..Header::default()
            };
            s.running = Some(Running {
                header,
                tables: freq::compute(&header, 48_000).unwrap(),
                tables_changed: true,
            });
            s.payload = if pair {
                Payload::Coupled
            } else {
                Payload::Independent
            };
            for c in s.channels.analysed_mut() {
                (c.num_env, c.l_a, c.kx_prev, c.index_sine) = (2, Transient::AfterFirst, 9, 3);
                c.g_hist[1][3] = 1.0;
                c.xl[0][0].re = 2.0;
            }
            s.x[2][5].re = 3.0;
            s.renew();
            s.assert_same_state(&fresh());
        }
    }

    #[test]
    fn short_final_patch_does_not_synthesize_noise_past_the_limiter() {
        let header = Header {
            start_freq: 2,
            stop_freq: 14,
            freq_scale: 0,
            alter_scale: false,
            noise_bands: 1,
            ..Header::default()
        };
        let bands = freq::compute(&header, 48_000).unwrap();
        assert_eq!(*bands.lim, [10, 12, 18]);
        assert_eq!(bands.kx + bands.m, 20);

        let mut channel = Chan::new(&Budget::new(1 << 20).unwrap()).unwrap();
        channel.num_env = 1;
        channel.num_noise = 1;
        channel.t_env[1] = NUM_TIME_SLOTS;
        channel.e_orig[0][..bands.low_bands()].fill(4096.0);
        channel.q_orig[0][0] = 0.25;
        hf_adjust(&mut channel, &bands, &header, true);

        let has_noise = |sample: &Cpx| sample.re != 0.0 || sample.im != 0.0;
        let output = &channel.y[..2 * NUM_TIME_SLOTS];
        assert!(output.iter().any(|slot| slot[10..18].iter().any(has_noise)));
        assert!(
            output
                .iter()
                .all(|slot| !slot[18..20].iter().any(has_noise))
        );
    }

    #[test]
    fn a_frame_without_sbr_data_retains_the_border_only_in_reference_mode() {
        let budget = Budget::new(1 << 30).unwrap();
        for kx in [20, 32] {
            for policy in [Policy::Conceal, Policy::Reference] {
                let mut sbr = Sbr::new(24_000, false, &budget).unwrap();
                sbr.set_policy(policy);
                let ch = &mut sbr.channels.analysed_mut()[0];
                let previous = (NUM_TIME_SLOTS + 3, kx, 12);
                (ch.prev_t_env_last, ch.kx_prev, ch.m_prev) = previous;
                ch.y_prev[0][kx].re = 1.0;
                ch.xl[24][T_HFADJ].re = 1.0;
                let (mut left, mut right) = ([0f32; 2048], [0f32; 2048]);
                sbr.process(&mut left, &mut right, false, &mut Modulation::new());
                assert_eq!(
                    left.iter().any(|&sample| sample != 0.0),
                    kx == 32 || policy == Policy::Conceal
                );
                let ch = &sbr.channels.analysed_mut()[0];
                let expected = match policy {
                    Policy::Conceal => (NUM_TIME_SLOTS, 32, 0),
                    Policy::Reference => previous,
                };
                assert_eq!((ch.prev_t_env_last, ch.kx_prev, ch.m_prev), expected);
            }
        }
    }
}
