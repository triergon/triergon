//! Parametric Stereo (PS, the HE-AAC v2 tool): `ps_data()` parsing, the parameter state
//! over frames, and the stereo synthesis of the mono QMF matrix (in `ps/synth.rs`).
//!
//! Sources: H. Purnhagen, "Low complexity parametric stereo coding in MPEG-4", DAFx 2004
//! (the mixing matrix of eq. 4-8, the hybrid filterbank, the decorrelator structure and the
//! linear interpolation of the matrices); J. Breebaart et al., "Parametric coding of stereo
//! audio", EURASIP JASP 2005:9 (the rotation-and-scale mixing used for ICC modes 3..5,
//! IPD/OPD as row phases); 3GPP TS 26.405 V19.0.0 (hybrid prototypes Table 1, the 20-band
//! map Table 2). ISO/IEC 14496-3 is not available: the `ps_data()` syntax, the Huffman
//! books and every table and rule these documents do not print were recovered from the
//! FFmpeg 9.0.2 decoder's output on crafted streams by the scripts in
//! `harness/codecs/aac/ps` (regenerated and checked with `cargo xtask codecs
//! aac-ps-tables`). Rules that no available text gives are observed behaviour, documented
//! with the probes that establish them: the behaviour over frames below, the IPD/OPD
//! smoothing (`Ps::smooth`), the decorrelator's lead delay and coefficient taper
//! (`synth.rs`) and the transient ducking (`Synth::ducking`; Purnhagen section 4.2 names
//! transient reduction in the decoder but gives no form).
//!
//! Syntax: `enable_ps_header` (1); with it `enable_iid` (1) and `iid_mode` (3),
//! `enable_icc` (1) and `icc_mode` (3), `enable_ext` (1). Then `frame_class` (1) and
//! `num_env_idx` (2): class 0 has 0, 1, 2 or 4 envelopes, class 1 has `num_env_idx + 1`,
//! each with a 5-bit border. Per envelope a dt flag and one codeword per band, first for IID
//! (all envelopes), then for ICC. Modes 0..5 give 10, 20, 34, 10, 20, 34 bands, IID modes
//! 3..5 the fine grid; IID modes 6 and 7 are reserved. With `enable_ext`, a 4-bit count (an
//! 8-bit escape at 15) of extension bytes holding 2-bit ids; id 0 carries IPD/OPD: an enable
//! bit, per envelope a dt flag and 5, 11 or 17 IPD codewords (by the last IID mode) and the
//! same for OPD, then one reserved bit.
//!
//! Behaviour over frames, observed behaviour of the reference decoder (probe ids as in
//! `harness/codecs/aac/ps/README.md`; `signal/time/recover_time.py` there reruns the t
//! probes):
//! - The decoder runs 34 bands when an enabled IID or ICC mode is 2 or 5, else 20; 10 band
//!   values apply to two bands each, 20 band values map onto 34 bands by copying or by the
//!   mean of two indices truncated toward zero (h05, h06, t13, t29).
//! - The matrix entries ramp linearly over each envelope from the previous target to the
//!   envelope's target, reached at its last slot (class 0: slot 32(e + 1)/n - 1; class 1:
//!   the coded border, with one more envelope to slot 31 when the last border is lower). A
//!   frame starts from the target stored at the index of the previous frame's last
//!   envelope; the first PS frame starts from the zero matrix (t01..t03, t07, t09, t21,
//!   t23).
//! - IPD/OPD apply to 11 of 20 or 17 of 34 bands; above them the real parts of the
//!   matrices are not turned and the stored imaginary parts are kept. Values coded for 34
//!   bands in a 20-band frame (IID last ran 34 bands) take the truncated means of the
//!   34-band rows the start conversion averages (m09, m21, m29, p07, p08, p12, o21).
//! - A frame without PS data repeats the last PS frame; a header-less frame uses the last
//!   header; a header with IID or ICC disabled resets those values to index 0 (t04..t07,
//!   t12, t17..t19).
//! - With the reference policy, a time-differential envelope reads the values kept per envelope index: each coded
//!   envelope writes the first entries of its band count into its index's array, and
//!   envelope 0 reads the array of the previous frame's last coded envelope, whose entries
//!   above that frame's band count come from the last frame that wrote them at that index
//!   (t29, o41, o43).
//! - A frame with an invalid value, a decreasing border, a reserved mode or more data than
//!   its extension holds outputs the mono signal on both channels, keeps the signal state
//!   and resets the values. The reference policy retains the last IPD/OPD enable bit;
//!   PS stays off until the next header (t08, t09, t11, t20, t21, o41, o42).
//! - A frame whose configuration differs from that of the frame read before it converts
//!   its start matrices to the new layout, restarts the decorrelator and resets the
//!   IPD/OPD smoothing history; a frame without PS after it does so again (t13, t14,
//!   t25..t27, o20, o21).
//! - A frame that runs in another layout than the last frame that ran, the change having
//!   been registered while the PS was off (by a header-less frame read after an error, or
//!   by a frame that overran its extension), reads its start matrices and the IPD/OPD
//!   history as stored and clears none of the decorrelator's state: each band takes the
//!   state of the old layout's band on the same line (`synth.rs`; o01, o04, o05, o12, o13,
//!   o21, o22).
//! - In a frame without its SBR element the PS runs as in any frame without PS data, and
//!   its output in the QMF bands from 32 up is zero in both channels, the decorrelated
//!   signal of earlier frames included; the decorrelator's state advances on the zero input
//!   there (o00, o31, o32; only kx = 32 is probed).

mod synth;
#[rustfmt::skip] // Laid out by the table generator.
mod tables;
#[cfg(test)]
mod tests;

use self::synth::{MAX_PAR, SLOTS, Synth, layouts};
use self::tables as t;
use crate::compat::ffmpeg::extensions::Policy;
use crate::error::Result;
use crate::fft::Cpx;
use crate::huffman::books;
use std::sync::LazyLock;
use triergon_bitstream::CachedBitReader;
use triergon_codec::{Budget, BudgetVec};

/// Envelopes of a frame, the extra envelope of class 1 included.
const MAX_ENV: usize = 5;
/// IPD/OPD bands by the band count of the last IID mode.
const fn ipd_bands(nb: usize) -> usize {
    match nb {
        10 => 5,
        20 => 11,
        _ => 17,
    }
}
/// Values of up to four coded envelopes.
type Values = [[i8; MAX_PAR]; 4];
/// One envelope of coded differences across time or frequency.
#[derive(Clone, Copy, Debug)]
struct Coded<T> {
    time_differential: bool,
    values: T,
}

impl<T> Coded<T> {
    const fn frequency(values: T) -> Self {
        Self {
            time_differential: false,
            values,
        }
    }
}

/// The IPD/OPD extension as read.
#[derive(Debug)]
struct PhaseData {
    enabled: bool,
    envelopes: [[Coded<[u8; 17]>; 2]; 4],
}
/// Mixing matrices per (procedure, grid, IID index + 15, ICC index).
type MatrixTable = [[[[[f32; 4]; 8]; 31]; 2]; 2];
type Matrix = [[f32; 4]; MAX_PAR];

#[derive(Clone, Copy, Debug)]
struct MatrixParts<T> {
    re: T,
    im: T,
}

/// Row phases (cos, sin) per parameter band.
type Phases = [(f64, f64); MAX_PAR];

/// The parameter grid used by the synthesis bank.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Bands {
    Twenty,
    ThirtyFour,
}

#[derive(Clone, Copy, Debug)]
#[repr(u8)]
enum IidGrid {
    Coarse,
    Fine,
}

#[derive(Clone, Copy, Debug)]
#[repr(u8)]
enum Mixing {
    A,
    B,
}

/// An IID or ICC mode: one of three band counts in either coding family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Mode {
    A10,
    A20,
    A34,
    B10,
    B20,
    B34,
}

impl Mode {
    fn from_bits(bits: u8) -> core::result::Result<Self, ()> {
        [
            Self::A10,
            Self::A20,
            Self::A34,
            Self::B10,
            Self::B20,
            Self::B34,
        ]
        .get(usize::from(bits))
        .copied()
        .ok_or(())
    }

    fn band_count(self) -> usize {
        match self {
            Self::A10 | Self::B10 => 10,
            Self::A20 | Self::B20 => 20,
            Self::A34 | Self::B34 => 34,
        }
    }

    fn second_family(self) -> bool {
        self as u8 >= Self::B10 as u8
    }
}

/// The last header's flags and modes (`None`: parameter disabled).
#[derive(Clone, Copy, Debug, Default)]
struct Header {
    iid: Option<Mode>,
    icc: Option<Mode>,
    ext: bool,
}

impl Header {
    /// 34 bands when an enabled mode is 2 or 5; `None` with IID and ICC disabled.
    fn bands(&self) -> Option<Bands> {
        if self.iid.is_none() && self.icc.is_none() {
            return None;
        }
        if [self.iid, self.icc]
            .into_iter()
            .flatten()
            .any(|mode| matches!(mode, Mode::A34 | Mode::B34))
        {
            Some(Bands::ThirtyFour)
        } else {
            Some(Bands::Twenty)
        }
    }
}

/// The parameters of the last PS frame read without error, on the configuration it runs.
#[derive(Clone, Copy, Debug)]
struct Frame {
    envelopes: usize,
    last_slot: [u8; MAX_ENV],
    iid: [[i8; MAX_PAR]; MAX_ENV],
    icc: [[i8; MAX_PAR]; MAX_ENV],
    bands: Bands,
    iid_grid: IidGrid,
    mixing: Mixing,
}

impl Frame {
    fn new() -> Frame {
        Frame {
            envelopes: 0,
            last_slot: [0; MAX_ENV],
            iid: [[0; MAX_PAR]; MAX_ENV],
            icc: [[0; MAX_PAR]; MAX_ENV],
            bands: Bands::Twenty,
            iid_grid: IidGrid::Coarse,
            mixing: Mixing::A,
        }
    }
}

/// One frame's fields as read, before they are resolved against the state.
#[derive(Debug)]
struct Raw {
    header: Option<Header>,
    class1: bool,
    coded_env: usize,
    borders: [u8; 4],
    iid: [Coded<[i8; MAX_PAR]>; 4],
    icc: [Coded<[i8; MAX_PAR]>; 4],
    /// IPD/OPD extension: enable bit and per envelope (dt, values) for IPD and OPD.
    ipd: Option<PhaseData>,
}

/// Whether PS has a header and a frame usable for synthesis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Running {
    /// No header has been read.
    Never,
    /// An invalid frame disables synthesis until the next header.
    Off,
    /// A discontinuity cleared the frame, but the header remains valid.
    AwaitingFrame,
    /// The last accepted frame can be synthesized or repeated.
    On,
}

impl Running {
    fn accepts_headerless(self) -> bool {
        matches!(self, Self::AwaitingFrame | Self::On)
    }
}

/// Error frames differ in the envelope count they leave.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// Found while reading: the coded count.
    Read(usize),
    /// The data overran the extension: the count with the extra envelope.
    Length(usize, Bands),
}

/// Mixing matrices per (procedure, grid, IID index + 15, ICC index): h11, h12, h21, h22.
fn matrices() -> &'static MatrixTable {
    static M: LazyLock<MatrixTable> = LazyLock::new(|| {
        let sq2 = std::f64::consts::SQRT_2;
        std::array::from_fn(|second| {
            std::array::from_fn(|fine| {
                std::array::from_fn(|i| {
                    std::array::from_fn(|c| {
                        let idx = i as isize - 15;
                        let grid: &[f64] = if fine == 1 {
                            &t::IID_FINE
                        } else {
                            &t::IID_COARSE
                        };
                        let db = grid
                            .get(idx.unsigned_abs())
                            .map_or(0.0, |&v| v * idx.signum() as f64);
                        let g = 10f64.powf(db / 20.0);
                        let rho = t::ICC[c];
                        let h = if second == 0 {
                            let cl = sq2 * g / (1.0 + g * g).sqrt();
                            let cr = sq2 / (1.0 + g * g).sqrt();
                            let alpha = rho.acos() / 2.0;
                            let beta = alpha * (cr - cl) / sq2;
                            [
                                cl * (beta + alpha).cos(),
                                cl * (beta + alpha).sin(),
                                cr * (beta - alpha).cos(),
                                cr * (beta - alpha).sin(),
                            ]
                        } else {
                            let rho = rho.max(t::ICC_FLOOR_B);
                            let a = if idx == 0 {
                                std::f64::consts::FRAC_PI_4
                            } else {
                                (0.5 * (2.0 * g * rho / (g * g - 1.0)).atan())
                                    .rem_euclid(std::f64::consts::FRAC_PI_2)
                            };
                            let q = g + 1.0 / g;
                            // the reference output matches mu^2 and mu rounded to single precision (m05)
                            let mu2 = f64::from((1.0 + (4.0 * rho * rho - 4.0) / (q * q)) as f32);
                            let mu = f64::from(mu2.sqrt() as f32);
                            let gam = ((1.0 - mu) / (1.0 + mu)).sqrt().atan();
                            [
                                sq2 * a.cos() * gam.cos(),
                                -sq2 * a.sin() * gam.sin(),
                                sq2 * a.sin() * gam.cos(),
                                sq2 * a.cos() * gam.sin(),
                            ]
                        };
                        h.map(|v| v as f32)
                    })
                })
            })
        })
    });
    &M
}

/// Unit phasors of the IPD/OPD indices (steps of pi/4).
fn phasor(i: u8) -> (f64, f64) {
    const H: f64 = std::f64::consts::FRAC_1_SQRT_2;
    const P: [(f64, f64); 8] = [
        (1.0, 0.0),
        (H, H),
        (0.0, 1.0),
        (-H, H),
        (-1.0, 0.0),
        (-H, -H),
        (0.0, -1.0),
        (H, -H),
    ];
    P[usize::from(i & 7)]
}

/// A parameter index type (IID and ICC `i8`, IPD/OPD `u8`).
trait Index: Copy + Default + Into<i32> {
    /// The mean of `n` indices summing to `sum`, truncated toward zero: an index again.
    fn mean(sum: i32, n: i32) -> Self;
}

impl Index for i8 {
    fn mean(sum: i32, n: i32) -> i8 {
        (sum / n) as i8
    }
}

impl Index for u8 {
    fn mean(sum: i32, n: i32) -> u8 {
        (sum / n) as u8
    }
}

/// Coded values of `nb` bands onto the synthesis grid. Only IPD/OPD
/// meet 34 coded bands in the 20-band configuration (IID last ran 34 bands, the frame has
/// IID disabled): band b takes the mean of the 34-band rows `CONV_34_20` lists, truncated.
fn to_config<T: Index>(src: &[T], nb: usize, bands: Bands, out: &mut [T; MAX_PAR]) {
    *out = [T::default(); MAX_PAR];
    let mut v20 = [T::default(); 20];
    match nb {
        10 => v20
            .iter_mut()
            .enumerate()
            .for_each(|(j, v)| *v = src[j / 2]),
        20 => v20.copy_from_slice(&src[..20]),
        _ if bands == Bands::ThirtyFour => {
            out.copy_from_slice(&src[..MAX_PAR]);
            return;
        }
        _ => {
            for (v, list) in v20.iter_mut().zip(&t::CONV_34_20) {
                let sum: i32 = list.iter().map(|&r| src[usize::from(r)].into()).sum();
                *v = T::mean(sum, list.len() as i32);
            }
        }
    }
    if bands == Bands::ThirtyFour {
        for (o, &(a, b)) in out.iter_mut().zip(&t::MAP_20_34) {
            let s = v20[a as usize].into() + v20[b as usize].into();
            *o = T::mean(s, 2);
        }
    } else {
        out[..20].copy_from_slice(&v20);
    }
}

#[derive(Debug)]
pub(crate) struct Ps {
    header: Header,
    running: Running,
    /// The most recent mode that enabled IID, including across disabled frames.
    last_iid: Option<Mode>,
    /// Values per envelope index, the time-differential reference: a frame writes the first
    /// entries of its band count in the array of each envelope it codes, the entries above
    /// keep older values; envelope 0 reads the array of the previous frame's last coded
    /// envelope, `kept_env`, which a frame without coded envelopes also reads (o41, o43).
    kept_iid: Values,
    kept_icc: Values,
    kept_env: usize,
    last_ipd: [[u8; 17]; 2],
    /// IPD/OPD: enabled by the last extension; values per envelope index as coded, with
    /// their band count (mapped onto the configuration each frame); smoothing history by
    /// parameter band (two previous envelopes, newest first).
    phase_on: bool,
    phase: [[[u8; MAX_PAR]; 2]; MAX_ENV],
    phase_bands: [usize; MAX_ENV],
    phase_history: [[[u8; MAX_PAR]; 2]; 2],
    /// Envelope counts of the last two frames read and their configurations (20 bands
    /// before any).
    count: usize,
    count_before: usize,
    bands: Option<Bands>,
    previous_bands: Option<Bands>,
    frame: Frame,
    /// Target matrices per envelope index, real and imaginary parts, and the start
    /// matrix of the last frame that ran (read when the frame before counted no envelope).
    stored: MatrixParts<[Matrix; MAX_ENV]>,
    start: MatrixParts<Matrix>,
}

/// What a single channel element holds to output Parametric Stereo: the stereo synthesis
/// and the right channel's QMF matrix of 38 slots.
#[derive(Debug)]
pub(crate) struct Stereo {
    synth: Synth,
    pub(crate) right: BudgetVec<[Cpx; 64]>,
}

impl Stereo {
    pub(crate) fn new(budget: &Budget) -> Result<Stereo> {
        Ok(Stereo {
            synth: Synth::new(budget)?,
            right: BudgetVec::try_filled(budget, [Cpx::default(); 64], 38)?,
        })
    }

    /// Drop the signal history (after a discontinuity).
    pub(crate) fn reset(&mut self) {
        self.synth.reset();
    }

    /// Return to the state of `new`.
    pub(crate) fn renew(&mut self) {
        self.synth.reset();
        self.right.fill([Cpx::default(); 64]);
    }
}

impl Ps {
    /// PS state of an SBR element. Every element reads the PS extensions it carries; only a
    /// single channel element holds the [`Stereo`] output that applies them.
    pub(crate) fn new() -> Ps {
        Ps {
            header: Header::default(),
            running: Running::Never,
            last_iid: None,
            kept_iid: [[0; MAX_PAR]; 4],
            kept_icc: [[0; MAX_PAR]; 4],
            kept_env: 0,
            last_ipd: [[0; 17]; 2],
            phase_on: false,
            phase: [[[0; MAX_PAR]; 2]; MAX_ENV],
            phase_bands: [10; MAX_ENV],
            phase_history: [[[0; MAX_PAR]; 2]; 2],
            count: 0,
            count_before: 0,
            bands: Some(Bands::Twenty),
            previous_bands: None,
            frame: Frame::new(),
            stored: MatrixParts {
                re: [[[0.0; 4]; MAX_PAR]; MAX_ENV],
                im: [[[0.0; 4]; MAX_PAR]; MAX_ENV],
            },
            start: MatrixParts {
                re: [[0.0; 4]; MAX_PAR],
                im: [[0.0; 4]; MAX_PAR],
            },
        }
    }

    fn iid_bands(&self) -> usize {
        self.last_iid.map_or(10, Mode::band_count)
    }

    /// Drop the signal history and the stored matrices (after a discontinuity); the next
    /// PS frame starts as the first one of a stream.
    pub(crate) fn reset(&mut self) {
        self.stored.re = [[[0.0; 4]; MAX_PAR]; MAX_ENV];
        self.stored.im = [[[0.0; 4]; MAX_PAR]; MAX_ENV];
        self.start.re = [[0.0; 4]; MAX_PAR];
        self.start.im = [[0.0; 4]; MAX_PAR];
        self.phase_history = [[[0; MAX_PAR]; 2]; 2];
        self.count = 0;
        self.count_before = 0;
        self.bands = Some(Bands::Twenty);
        self.previous_bands = None;
        if self.running == Running::On {
            self.running = Running::AwaitingFrame;
        }
    }

    /// Return to the state of `new`.
    pub(crate) fn renew(&mut self) {
        self.reset();
        self.header = Header::default();
        self.running = Running::Never;
        self.last_iid = None;
        self.kept_iid = [[0; MAX_PAR]; 4];
        self.kept_icc = [[0; MAX_PAR]; 4];
        self.kept_env = 0;
        self.last_ipd = [[0; 17]; 2];
        self.phase_on = false;
        self.phase = [[[0; MAX_PAR]; 2]; MAX_ENV];
        self.phase_bands = [10; MAX_ENV];
        self.frame = Frame::new();
    }

    /// Read one PS extension of `bits_left` bits and leave `br` after it; returns the bits
    /// it takes. Malformed data makes an error frame, never an error.
    #[inline(never)] // kept out of the SBR loops, which run without PS too
    pub(crate) fn parse(
        &mut self,
        br: &mut CachedBitReader<'_>,
        bits_left: usize,
        policy: Policy,
    ) -> usize {
        let start = br.position();
        let raw = self.read(br);
        let used = br.position() - start;
        let taken = match raw {
            None => {
                // reserved mode: nothing after the header is read
                self.fault(None, policy);
                bits_left
            }
            Some(raw) if raw.header.is_none() && !self.running.accepts_headerless() => {
                if self.running == Running::Off {
                    self.read_only(&raw, used > bits_left, policy);
                }
                // before any header the extension is skipped
                bits_left
            }
            Some(raw) => {
                if self.apply_raw(&raw, used > bits_left, policy) {
                    used.min(bits_left)
                } else {
                    bits_left
                }
            }
        };
        br.seek(start + taken);
        taken
    }

    /// Read the fields of `ps_data()`; `None` for a reserved mode.
    fn read(&self, br: &mut CachedBitReader<'_>) -> Option<Raw> {
        let header = if br.bit() {
            let iid = br.bit().then(|| br.read(3) as u8);
            let icc = br.bit().then(|| br.read(3) as u8);
            let ext = br.bit();
            Some(Header {
                iid: iid.map(Mode::from_bits).transpose().ok()?,
                icc: icc.map(Mode::from_bits).transpose().ok()?,
                ext,
            })
        } else {
            None
        };
        let h = header.unwrap_or(self.header);
        let iid_bands = h.iid.map_or(self.iid_bands(), Mode::band_count);
        let class1 = br.bit();
        let idx = br.read(2) as usize;
        let coded_env = if class1 { idx + 1 } else { [0, 1, 2, 4][idx] };
        let mut raw = Raw {
            header,
            class1,
            coded_env,
            borders: [0; 4],
            iid: [Coded::frequency([0; MAX_PAR]); 4],
            icc: [Coded::frequency([0; MAX_PAR]); 4],
            ipd: None,
        };
        if class1 {
            for b in &mut raw.borders[..coded_env] {
                *b = br.read(5) as u8;
            }
        }
        let b = &books().ps;
        // books: IID df/dt, fine IID df/dt, ICC df/dt; symbols are values + 14, 30 or 7
        if let Some(mode) = h.iid {
            let (book, off) = if mode.second_family() {
                (2, 30)
            } else {
                (0, 14)
            };
            Self::read_values(
                br,
                &mut raw.iid[..coded_env],
                mode.band_count(),
                [&b[book], &b[book + 1]],
                off,
            );
        }
        if let Some(mode) = h.icc {
            Self::read_values(
                br,
                &mut raw.icc[..coded_env],
                mode.band_count(),
                [&b[4], &b[5]],
                7,
            );
        }
        if h.ext {
            let mut cnt = br.read(4) as isize;
            if cnt == 15 {
                cnt += br.read(8) as isize;
            }
            let mut left = 8 * cnt;
            while left > 7 {
                let id = br.read(2);
                left -= 2;
                let before = br.position();
                if id == 0 {
                    let nb = ipd_bands(iid_bands);
                    let on = br.bit();
                    let mut env = [[Coded::frequency([0u8; 17]); 2]; 4];
                    if on {
                        for e in env.iter_mut().take(coded_env) {
                            for (
                                k,
                                Coded {
                                    time_differential,
                                    values,
                                },
                            ) in e.iter_mut().enumerate()
                            {
                                *time_differential = br.bit();
                                let vlc = &b[6 + 2 * k + usize::from(*time_differential)];
                                for v in &mut values[..nb] {
                                    *v = vlc.decode(br).unwrap_or(0) as u8;
                                }
                            }
                        }
                    }
                    br.skip(1);
                    raw.ipd = Some(PhaseData {
                        enabled: on,
                        envelopes: env,
                    });
                    left -= (br.position() - before) as isize;
                } else {
                    br.skip(left as usize);
                    left = 0;
                }
            }
            if left > 0 {
                br.skip(left as usize);
            }
        }
        Some(raw)
    }

    /// Per envelope a dt flag and `nb` codewords of the df or dt book.
    fn read_values(
        br: &mut CachedBitReader<'_>,
        out: &mut [Coded<[i8; MAX_PAR]>],
        nb: usize,
        book: [&crate::huffman::Vlc; 2],
        offset: i32,
    ) {
        for Coded {
            time_differential,
            values,
        } in out
        {
            *time_differential = br.bit();
            let vlc = book[usize::from(*time_differential)];
            for v in &mut values[..nb] {
                // complete prefix codes: decoding fails only past the end of the data
                *v = (vlc.decode(br).map_or(0, |s| s as i32 - offset)) as i8;
            }
        }
    }

    /// The last slot of every envelope (class 1: one more envelope to slot 31 when the last
    /// border is lower); `None` when the borders decrease.
    fn borders(raw: &Raw) -> Option<([u8; MAX_ENV], usize)> {
        let mut out = [0u8; MAX_ENV];
        let n = raw.coded_env;
        if n == 0 {
            out[0] = 31;
            return Some((out, 1));
        }
        if !raw.class1 {
            for (e, o) in out.iter_mut().enumerate().take(n) {
                *o = (SLOTS * (e + 1) / n - 1) as u8;
            }
            return Some((out, n));
        }
        out[..n].copy_from_slice(&raw.borders[..n]);
        if out[..n].windows(2).any(|w| w[1] < w[0]) {
            return None;
        }
        if out[n - 1] < 31 {
            out[n] = 31;
            return Some((out, n + 1));
        }
        Some((out, n))
    }

    /// Resolve dt/df coded values against `last`; `None` when a value leaves `lo..=hi`.
    fn resolve(
        coded: &[Coded<[i8; MAX_PAR]>; 4],
        n: usize,
        nb: usize,
        last: &[i8; MAX_PAR],
        lo: i8,
        hi: i8,
    ) -> Option<Values> {
        let mut out = [[0i8; MAX_PAR]; 4];
        for e in 0..n {
            let Coded {
                time_differential,
                values,
            } = &coded[e];
            let mut prev = 0i16;
            for b in 0..nb {
                let base = if *time_differential {
                    i16::from(if e == 0 { last[b] } else { out[e - 1][b] })
                } else {
                    prev
                };
                let v = base + i16::from(values[b]);
                if v < i16::from(lo) || v > i16::from(hi) {
                    return None;
                }
                out[e][b] = v as i8;
                prev = v;
            }
        }
        Some(out)
    }

    /// The configuration of a frame with header `h`: a header with IID and ICC disabled
    /// keeps the previous one (20 bands at the start).
    fn config(&self, h: Header) -> Bands {
        h.bands().or(self.bands).unwrap_or(Bands::Twenty)
    }

    /// Records the grid of the frame just read.
    fn read_config(&mut self, bands: Bands) {
        self.previous_bands = self.bands;
        self.bands = Some(bands);
    }

    /// Keep the values of the `coded` (at least one) envelopes read: the first entries of
    /// the frame's band counts in each envelope's array.
    fn keep(&mut self, h: Header, iid: &Values, icc: &Values, coded: usize, policy: Policy) {
        if policy == Policy::Reference {
            for (kept, values, mode) in [
                (&mut self.kept_iid, iid, h.iid),
                (&mut self.kept_icc, icc, h.icc),
            ] {
                if let Some(m) = mode {
                    let n = m.band_count();
                    for (kept, values) in kept.iter_mut().zip(values).take(coded) {
                        kept[..n].copy_from_slice(&values[..n]);
                    }
                }
            }
            self.kept_env = coded - 1;
        } else {
            self.kept_iid[0] = iid[coded - 1];
            self.kept_icc[0] = icc[coded - 1];
            self.kept_env = 0;
        }
    }

    /// Conceals an error frame as mono and resets the parameters until the next header.
    fn fault(&mut self, fault: Option<Fault>, policy: Policy) {
        match fault {
            Some(Fault::Read(n)) => {
                self.count_before = self.count;
                self.count = n;
            }
            Some(Fault::Length(n, bands)) => {
                self.count_before = self.count;
                self.count = n;
                self.read_config(bands);
            }
            None => {}
        }
        self.kept_iid = [[0; MAX_PAR]; 4];
        self.kept_icc = [[0; MAX_PAR]; 4];
        self.last_ipd = [[0; 17]; 2];
        self.phase = [[[0; MAX_PAR]; 2]; MAX_ENV];
        if policy == Policy::Conceal {
            self.phase_on = false;
        }
        self.running = Running::Off;
    }

    /// The values of envelopes read with the current modes, or `None` on an invalid value.
    fn values(&self, raw: &Raw, h: Header) -> Option<(Values, Values)> {
        let n = raw.coded_env;
        let mut iid = [[0; MAX_PAR]; 4];
        let mut icc = [[0; MAX_PAR]; 4];
        if let Some(m) = h.iid {
            let lim = if m.second_family() { 15 } else { 7 };
            let last = &self.kept_iid[self.kept_env];
            iid = Self::resolve(&raw.iid, n, m.band_count(), last, -lim, lim)?;
        }
        if let Some(m) = h.icc {
            let last = &self.kept_icc[self.kept_env];
            icc = Self::resolve(&raw.icc, n, m.band_count(), last, 0, 7)?;
        }
        Some((iid, icc))
    }

    /// A header-less frame read while the PS is off after an error: its count, values and
    /// configuration count, nothing is applied; more data than its extension holds makes it
    /// an error frame.
    fn read_only(&mut self, raw: &Raw, overrun: bool, policy: Policy) {
        let Some((_, n)) = Self::borders(raw) else {
            self.fault(Some(Fault::Read(raw.coded_env)), policy);
            return;
        };
        if raw.coded_env > 0 {
            let Some((iid, icc)) = self.values(raw, self.header) else {
                self.fault(Some(Fault::Read(raw.coded_env)), policy);
                return;
            };
            if !overrun {
                self.keep(self.header, &iid, &icc, raw.coded_env, policy);
            }
        }
        if overrun {
            self.fault(Some(Fault::Length(n, self.config(self.header))), policy);
            return;
        }
        self.count_before = self.count;
        self.count = n;
        self.read_config(self.config(self.header));
    }

    /// Resolve a frame read with a header or while the PS runs; false for an error frame.
    fn apply_raw(&mut self, raw: &Raw, overrun: bool, policy: Policy) -> bool {
        if let Some(h) = raw.header {
            self.header = h;
            if let Some(m) = h.iid {
                self.last_iid = Some(m);
            }
        }
        let h = self.header;
        let Some((last_slot, envelopes)) = Self::borders(raw) else {
            self.fault(Some(Fault::Read(raw.coded_env)), policy);
            return false;
        };
        let bands = self.config(h);
        if h.iid.is_none() {
            self.kept_iid = [[0; MAX_PAR]; 4];
        }
        if h.icc.is_none() {
            self.kept_icc = [[0; MAX_PAR]; 4];
        }
        let n = raw.coded_env;
        let (iid, icc) = if n == 0 {
            // one envelope holding the last values; kept fine values on the coarse grid fail
            let kept = &self.kept_iid[self.kept_env][..h.iid.map_or(0, Mode::band_count)];
            if h.iid.is_some_and(|mode| !mode.second_family()) && kept.iter().any(|v| v.abs() > 7) {
                self.fault(Some(Fault::Read(n)), policy);
                return false;
            }
            let mut a = [[0; MAX_PAR]; 4];
            let mut c = [[0; MAX_PAR]; 4];
            a[0] = self.kept_iid[self.kept_env];
            c[0] = self.kept_icc[self.kept_env];
            (a, c)
        } else {
            let Some(v) = self.values(raw, h) else {
                self.fault(Some(Fault::Read(n)), policy);
                return false;
            };
            v
        };
        if overrun {
            self.fault(Some(Fault::Length(envelopes, bands)), policy);
            return false;
        }
        let coded = n.max(1);
        let f = &mut self.frame;
        f.envelopes = envelopes;
        f.last_slot = last_slot;
        f.bands = bands;
        f.iid_grid = if h.iid.is_some_and(Mode::second_family) {
            IidGrid::Fine
        } else {
            IidGrid::Coarse
        };
        f.mixing = if h.icc.is_some_and(Mode::second_family) {
            Mixing::B
        } else {
            Mixing::A
        };
        for e in 0..envelopes {
            let src = e.min(coded - 1);
            f.iid[e] = [0; MAX_PAR];
            f.icc[e] = [0; MAX_PAR];
            if let Some(m) = h.iid {
                to_config(&iid[src], m.band_count(), bands, &mut f.iid[e]);
            }
            if let Some(m) = h.icc {
                to_config(&icc[src], m.band_count(), bands, &mut f.icc[e]);
            }
        }
        // a frame without coded envelopes repeats the kept values and writes none
        if n > 0 {
            self.keep(h, &iid, &icc, n, policy);
        }
        if let Some(PhaseData {
            enabled,
            envelopes: coded,
        }) = &raw.ipd
        {
            self.phase_on = *enabled;
            if *enabled {
                let iid_bands = self.iid_bands();
                let nb = ipd_bands(iid_bands);
                let mut vals = [[[0u8; 17]; 2]; 4];
                for e in 0..n {
                    for k in 0..2 {
                        let Coded {
                            time_differential,
                            values,
                        } = &coded[e][k];
                        let mut prev = 0u8;
                        for b in 0..nb {
                            let base = match (*time_differential, e) {
                                (false, _) => prev,
                                (true, 0) => self.last_ipd[k][b],
                                (true, _) => vals[e - 1][k][b],
                            };
                            vals[e][k][b] = (base + values[b]) & 7;
                            prev = vals[e][k][b];
                        }
                        let mut full = [0u8; MAX_PAR];
                        full[..17].copy_from_slice(&vals[e][k]);
                        self.phase[e][k] = full;
                    }
                }
                if n > 0 {
                    self.last_ipd = vals[n - 1];
                }
                self.phase_bands[..n].fill(iid_bands);
                for e in n.max(1)..envelopes {
                    self.phase[e] = self.phase[e - 1];
                    self.phase_bands[e] = self.phase_bands[e - 1];
                }
            } else {
                self.phase = [[[0; MAX_PAR]; 2]; MAX_ENV];
                self.last_ipd = [[0; 17]; 2];
            }
        }
        self.count_before = self.count;
        self.count = envelopes;
        self.read_config(bands);
        self.running = Running::On;
        true
    }

    pub(crate) fn is_concealing(&self) -> bool {
        self.running == Running::Off
    }

    /// Run the PS on one frame: `x` (38 slots) becomes the left channel, `stereo.right`
    /// the right.
    #[inline(never)] // kept out of the SBR loops, which run without PS too
    pub(crate) fn apply(&mut self, stereo: &mut Stereo, x: &mut BudgetVec<[Cpx; 64]>) {
        let Stereo { synth, right: x_r } = stereo;
        if self.running != Running::On {
            for i in 0..SLOTS {
                x_r[i] = x[i];
            }
            return;
        }
        // a frame whose configuration differs from that of the frame read before it (or a
        // repeat of it) restarts the decorrelator and the ducking, and the IPD/OPD smoothing
        // history starts again from index 0 (o20, o21)
        if self.changed() {
            synth.restart();
            self.phase_history = [[[0; MAX_PAR]; 2]; 2];
        }
        self.matrices(synth);
        let big = self.frame.bands == Bands::ThirtyFour;
        synth.run(big, &mut x[..], &mut x_r[..]);
    }

    fn changed(&self) -> bool {
        matches!((self.previous_bands, self.bands), (Some(a), Some(b)) if a != b)
    }

    // Separating the slot interpolation over paired slices adds 0.077% instructions on HE-AAC v2 stereo.
    /// Write the frame's per-slot matrices into the synthesis scratch.
    fn matrices(&mut self, synth: &mut Synth) {
        let f = self.frame;
        let pars = layouts()[f.bands as usize].pars;
        let image_pars = layouts()[f.bands as usize].image_pars;
        let table = matrices();
        let has_phase = self.phase_on && self.last_iid.is_some();
        // start of the first envelope: the target stored at the previous frame's last index,
        // or the last start when that frame counted no envelope (zero before any frame ran)
        let (mut re0, mut im0) = match self.count_before.checked_sub(1) {
            Some(s) => (self.stored.re[s], self.stored.im[s]),
            None => (self.start.re, self.start.im),
        };
        if self.changed() {
            let old = self.previous_bands == Some(Bands::ThirtyFour);
            convert(&mut re0, old);
            convert(&mut im0, old);
        }
        self.start.re = re0;
        self.start.im = im0;
        // phases reach the bands IPD/OPD can cover (11 of 20, 17 of 34); above them the real
        // part is the unphased entry and the stored imaginary part is neither computed nor
        // replaced (p12, o21)
        let phased = ipd_bands(if f.bands == Bands::ThirtyFour { 34 } else { 20 });
        let mut first = 0usize;
        for e in 0..f.envelopes {
            if e > 0 {
                re0 = self.stored.re[e - 1];
                im0 = self.stored.im[e - 1];
            }
            let mut re1 = [[0f32; 4]; MAX_PAR];
            let mut im1 = [[0f32; 4]; MAX_PAR];
            // unit phasors above the phased bands: the entries stay unturned
            let (pl, pr) = if has_phase {
                self.smooth(e, phased, f.bands)
            } else {
                ([(1.0, 0.0); MAX_PAR], [(1.0, 0.0); MAX_PAR])
            };
            for b in 0..pars {
                let h = table[f.mixing as usize][f.iid_grid as usize]
                    [(i32::from(f.iid[e][b]) + 15) as usize][f.icc[e][b] as usize];
                for (i, &v) in h.iter().enumerate() {
                    let (c, s) = if i < 2 { pl[b] } else { pr[b] };
                    re1[b][i] = (f64::from(v) * c) as f32;
                    im1[b][i] = if b < phased {
                        (f64::from(v) * s) as f32
                    } else {
                        self.stored.im[e][b][i]
                    };
                }
            }
            self.stored.re[e][..pars].copy_from_slice(&re1[..pars]);
            if has_phase {
                self.stored.im[e][..phased].copy_from_slice(&im1[..phased]);
            }
            let last = usize::from(f.last_slot[e]);
            if last + 1 > first {
                let width = (last + 1 - first) as f32;
                let matrix = &mut synth.matrix;
                for slot in first..=last {
                    let w = (slot + 1 - first) as f32 / width;
                    let row = &mut matrix[slot];
                    for b in 0..pars {
                        let m = &mut row[b];
                        for i in 0..4 {
                            let (r0, r1) = (re0[b][i], re1[b][i]);
                            m.re[i] = r0 + (r1 - r0) * w;
                            if has_phase {
                                let (i0, i1) = (im0[b][i], im1[b][i]);
                                m.im[i] = i0 + (i1 - i0) * w;
                                if image_pars[b] {
                                    m.image_im[i] = -i0 + (i1 + i0) * w;
                                }
                            } else {
                                m.im[i] = 0.0;
                                m.image_im[i] = 0.0;
                            }
                        }
                    }
                }
                first = last + 1;
            }
        }
        synth.complex = has_phase;
    }

    /// Smoothed row phases (cos, sin) of envelope `e` in the first `phased` parameter bands,
    /// unit phasors above; advances the smoothing history of those bands.
    ///
    /// Observed behaviour, given by no available text: each IPD and OPD phase applied is
    /// arg(u0 + u1 / 2 + u2 / 4) of the unit phasors of the envelope's index and of the two
    /// envelopes before it (`PHASE_WEIGHTS`); the history runs across frames, starts at
    /// index 0 and does not advance in envelopes without IPD/OPD. Probes m07 (weights),
    /// m27, m28, m30 and m31 (history, on/off, storage); `signal/mix/recover_mix.py` in
    /// `harness/codecs/aac/ps` refits the weights (step C) and checks the model (step F).
    /// The history is kept by parameter band: a registered 20 <-> 34 change resets it to
    /// index 0 (`apply`), a layout change registered while the PS was off reads it as
    /// stored, and only the IPD bands of the frame's layout advance it, so the rows above
    /// keep their values for a later layout with more IPD bands. Probes o20, o21 and o22
    /// (`signal/open` in `harness/codecs/aac/ps`); they reject the history converted or
    /// kept at a registered change and zeroed or converted at a corner.
    fn smooth(&mut self, e: usize, phased: usize, bands: Bands) -> (Phases, Phases) {
        let mut out = [[(1.0, 0.0); MAX_PAR]; 2];
        let mut unit = [[(1.0, 0.0); MAX_PAR]; 2];
        let mut cur = [[0u8; MAX_PAR]; 2];
        for (c, coded) in cur.iter_mut().zip(&self.phase[e]) {
            to_config(coded, self.phase_bands[e], bands, c);
        }
        for k in 0..2 {
            for b in 0..phased {
                let w = &t::PHASE_WEIGHTS;
                let p = [
                    phasor(cur[k][b]),
                    phasor(self.phase_history[0][k][b]),
                    phasor(self.phase_history[1][k][b]),
                ];
                let re: f64 = p.iter().zip(w).map(|(p, w)| p.0 * w).sum();
                let im: f64 = p.iter().zip(w).map(|(p, w)| p.1 * w).sum();
                // the phase of the weighted sum (it is never zero: |4u0| > |2u1| + |u2|)
                let n = re.hypot(im);
                unit[k][b] = (re / n, im / n);
            }
            let [newer, older] = &mut self.phase_history;
            older[k][..phased].copy_from_slice(&newer[k][..phased]);
            newer[k][..phased].copy_from_slice(&cur[k][..phased]);
        }
        // row 1 turns by the OPD, row 2 by OPD - IPD
        let (ipd, opd) = (unit[0], unit[1]);
        for b in 0..phased {
            out[0][b] = opd[b];
            out[1][b] = (
                opd[b].0 * ipd[b].0 + opd[b].1 * ipd[b].1,
                opd[b].1 * ipd[b].0 - opd[b].0 * ipd[b].1,
            );
        }
        (out[0], out[1])
    }
}

/// Stored rows of the other configuration's layout read as start matrices: the mean of
/// the listed rows, entry by entry.
fn convert(rows: &mut [[f32; 4]; MAX_PAR], old_big: bool) {
    let src = *rows;
    let mean = |list: &[u8]| {
        let mut acc = [0f32; 4];
        for &r in list {
            for (a, v) in acc.iter_mut().zip(&src[usize::from(r)]) {
                *a += v;
            }
        }
        acc.map(|v| v / list.len() as f32)
    };
    if old_big {
        for (row, list) in rows.iter_mut().zip(&t::CONV_34_20) {
            *row = mean(list);
        }
    } else {
        for (row, &(a, b)) in rows.iter_mut().zip(&t::MAP_20_34) {
            *row = mean(&[a, b]);
        }
    }
}
