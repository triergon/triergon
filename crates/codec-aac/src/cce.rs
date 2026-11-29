//! coupling_channel_element() (ISO/IEC 14496-3 4.4.2.1 Table 4.8, decoding 4.6.8.3).
//!
//! Dependently switched CCEs are added to their targets' spectra before or after the
//! target's TNS (cc_domain 0 / 1); independently switched CCEs are added in the time domain
//! after the target's filterbank. The coupling channel's own spectrum is TNS-filtered first.

use crate::decoder::{Core, ElementId, Framing};
use crate::error::{DecodeError, Result};
use crate::huffman::books;
use crate::ics::{BandType, ChannelData, CoreCfg, MAX_SFB, WindowShape, parse_ics};
use triergon_bitstream::CachedBitReader;
use triergon_codec::{Budget, BudgetVec, Charged};

/// cc_scale for gain_element_scale 0..3: 2^(1/8), 2^(1/4), 2^(1/2), 2.
const CC_SCALE: [f64; 4] = [
    1.090_507_732_665_257_7,
    1.189_207_115_002_721,
    std::f64::consts::SQRT_2,
    2.0,
];

/// The element and channel addressed by a coupling target.
#[derive(Clone, Copy)]
pub(crate) struct Channel {
    pub(crate) kind: ElementId,
    pub(crate) tag: u8,
    pub(crate) index: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
enum Gains {
    #[default]
    Single,
    Shared,
    Right,
    Left,
    Separate,
}

#[derive(Clone, Copy, Debug, Default)]
struct Target {
    tag: u8,
    gains: Gains,
}

impl Target {
    fn read(br: &mut CachedBitReader<'_>) -> Self {
        let pair = br.bit();
        let tag = br.read(4) as u8;
        let gains = if pair {
            [Gains::Shared, Gains::Right, Gains::Left, Gains::Separate][br.read(2) as usize]
        } else {
            Gains::Single
        };
        Self { tag, gains }
    }
}

/// Where the coupling signal is added to its target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum CouplingPoint {
    BeforeTns,
    AfterTns,
    AfterFilterbank,
}

#[derive(Debug)]
pub(crate) struct CceState {
    tag: u8,
    pub(crate) point: Option<CouplingPoint>,
    targets: BudgetVec<Target>,
    /// gains[list][g * MAX_SFB + sfb]; for independent coupling only [list][0] is used.
    gains: BudgetVec<[f32; 8 * MAX_SFB]>,
    cd: Charged<Box<ChannelData>>,
    overlap: [f32; 1024],
    prev_shape: WindowShape,
    time: [f32; 1024],
}

impl CceState {
    pub(crate) fn new(budget: &Budget, tag: u8) -> Result<CceState> {
        Ok(CceState {
            tag,
            point: None,
            targets: BudgetVec::new(budget),
            gains: BudgetVec::try_filled(budget, [0.0; 8 * MAX_SFB], 16)?,
            cd: Charged::boxed(budget, ChannelData::new())?,
            overlap: [0.0; 1024],
            prev_shape: WindowShape::Sine,
            time: [0.0; 1024],
        })
    }

    pub(crate) fn reset(&mut self) {
        self.overlap.fill(0.0);
        self.prev_shape = WindowShape::Sine;
    }
}

/// Gain list of the first target matching the element and tag.
fn list_for(c: &CceState, channel: Channel) -> Option<usize> {
    let mut index = 0;
    for target in c.targets.iter() {
        let kind = if target.gains == Gains::Single {
            ElementId::Sce
        } else {
            ElementId::Cpe
        };
        if target.tag == channel.tag && kind == channel.kind {
            return match target.gains {
                Gains::Single | Gains::Left => (channel.index == 0).then_some(index),
                Gains::Right => (channel.index == 1).then_some(index),
                Gains::Shared => Some(index),
                Gains::Separate => Some(index + channel.index),
            };
        }
        index += 1 + usize::from(target.gains == Gains::Separate);
    }
    None
}

/// Spectral-domain (dependently switched) coupling into a target channel.
pub(crate) fn apply_spectral(
    cce: &[Charged<Box<CceState>>],
    channel: Channel,
    cd: &mut ChannelData,
    point: CouplingPoint,
) {
    for c in cce {
        if c.point != Some(point) {
            continue;
        }
        let Some(list) = list_for(c, channel) else {
            continue;
        };
        let gains = &c.gains[list];
        for group in c.cd.info.groups() {
            for band in group.bands() {
                let i = band.index;
                if c.cd.band_type[i] == BandType::Zero {
                    continue;
                }
                let gain = gains[i];
                for range in band.coefficients() {
                    for (out, &source) in cd.coef[range.clone()].iter_mut().zip(&c.cd.coef[range]) {
                        *out += gain * source;
                    }
                }
            }
        }
    }
}

/// Time-domain (independently switched) coupling into a target channel's output.
pub(crate) fn apply_time(cce: &[Charged<Box<CceState>>], channel: Channel, out: &mut [f32]) {
    for c in cce {
        if c.point != Some(CouplingPoint::AfterFilterbank) {
            continue;
        }
        let Some(list) = list_for(c, channel) else {
            continue;
        };
        let gain = c.gains[list][0];
        for (o, s) in out.iter_mut().zip(c.time.iter()) {
            *o += gain * *s;
        }
    }
}

impl Core {
    pub(crate) fn parse_coupling<F: Framing>(
        &mut self,
        br: &mut CachedBitReader<'_>,
        cfg: &CoreCfg,
    ) -> Result<()> {
        let tag = br.read(4) as u8;
        let ci = if let Some(i) = self.cce.iter().position(|c| c.tag == tag) {
            i
        } else {
            if self.cce.len() >= 16 {
                return Err(DecodeError::Policy("coupling channel elements"));
            }
            let mut c = CceState::new(&self.budget, tag)?;
            if F::RAW {
                c.targets.try_reserve_exact(8)?;
            }
            self.cce.push(Charged::boxed(&self.budget, c)?);
            self.cce.len() - 1
        };
        let c: &mut CceState = &mut self.cce[ci];
        let independent = br.bit();
        let n = br.read(3) as usize + 1;
        c.targets.clear();
        c.targets.try_resize(n, Target::default())?;
        let mut lists = 0;
        for target in c.targets.iter_mut() {
            *target = Target::read(br);
            lists += 1 + usize::from(target.gains == Gains::Separate);
        }
        let after_tns = br.bit();
        let point = match (independent, after_tns) {
            (true, _) => CouplingPoint::AfterFilterbank,
            (false, true) => CouplingPoint::AfterTns,
            (false, false) => CouplingPoint::BeforeTns,
        };
        let sign = br.bit();
        let scale = CC_SCALE[br.read(2) as usize];
        parse_ics(br, cfg, false, &mut c.cd, &mut self.random)?;
        let vlc = &books().scalefactor;
        let info = c.cd.info;
        for list in 0..lists {
            let g0 = &mut c.gains[list];
            if list == 0 {
                for v in g0.iter_mut() {
                    *v = 1.0;
                }
                continue;
            }
            let cge = independent || br.bit();
            if cge {
                let a = vlc
                    .decode(br)
                    .ok_or(DecodeError::Invalid("cce gain code"))? as i32
                    - 60;
                let gain = scale.powi(-a) as f32;
                for v in g0.iter_mut() {
                    *v = gain;
                }
            } else {
                let mut acc = 0i32;
                let mut cur = 1.0f32;
                for group in info.groups() {
                    for i in group.indices() {
                        if c.cd.band_type[i] == BandType::Zero {
                            continue;
                        }
                        let t = vlc
                            .decode(br)
                            .ok_or(DecodeError::Invalid("cce gain code"))?
                            as i32
                            - 60;
                        if t != 0 {
                            acc += t;
                            let (mut a, mut s) = (acc, 1.0f32);
                            if sign {
                                if a & 1 != 0 {
                                    s = -1.0;
                                }
                                a >>= 1;
                            }
                            cur = s * scale.powi(-a) as f32;
                        }
                        g0[i] = cur;
                    }
                }
            }
        }
        c.point = Some(point);
        Ok(())
    }

    /// Synthesizes independently switched coupling channels after their TNS.
    pub(crate) fn process_coupling(&mut self) {
        let cfg = self.spectral_config();
        for c in &mut self.cce {
            let c: &mut CceState = c;
            let Some(point) = c.point else {
                continue;
            };
            crate::ics::apply_tns(&mut c.cd, &cfg);
            if point == CouplingPoint::AfterFilterbank {
                let info = c.cd.info;
                self.fb.synth(
                    &c.cd.coef,
                    info.window_sequence,
                    info.window_shape,
                    c.prev_shape,
                    &mut c.overlap,
                    &mut c.time,
                );
                c.prev_shape = info.window_shape;
            }
        }
    }
}
