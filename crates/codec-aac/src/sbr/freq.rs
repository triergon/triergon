//! SBR frequency band tables (ISO/IEC 14496-3 4.6.18.3.2), patch construction
//! (4.6.18.6.3) and the limiter frequency band table.

use super::Header;
use crate::error::{DecodeError, Result};

/// A band table: at most 65 QMF subband edges (`compute` refuses kx + M > 64).
#[derive(Clone, Copy, Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub(crate) struct Bands {
    len: usize,
    v: [usize; 65],
}

impl Bands {
    fn push(&mut self, value: usize) -> Result<()> {
        *self
            .v
            .get_mut(self.len)
            .ok_or(DecodeError::Invalid("SBR band table"))? = value;
        self.len += 1;
        Ok(())
    }

    fn remove(&mut self, index: usize) {
        self.v.copy_within(index + 1..self.len, index);
        self.len -= 1;
    }

    fn from_slice(v: &[usize]) -> Result<Bands> {
        let mut b = Bands::default();
        b.v.get_mut(..v.len())
            .ok_or(DecodeError::Invalid("SBR band table"))?
            .copy_from_slice(v);
        b.len = v.len();
        Ok(b)
    }
}

impl Default for Bands {
    fn default() -> Bands {
        Bands { len: 0, v: [0; 65] }
    }
}

impl std::ops::Deref for Bands {
    type Target = [usize];

    fn deref(&self) -> &[usize] {
        &self.v[..self.len]
    }
}

/// A run of source bands copied consecutively into the high bands.
#[derive(Clone, Copy, Debug, Default)]
#[cfg_attr(test, derive(PartialEq))]
pub(super) struct Patch {
    pub(super) source: usize,
    pub(super) width: usize,
}

#[derive(Clone, Debug, Default)]
#[cfg_attr(test, derive(PartialEq))]
pub(super) struct Patches {
    entries: [Patch; 7],
    count: usize,
}

impl Patches {
    pub(super) fn as_slice(&self) -> &[Patch] {
        &self.entries[..self.count]
    }
}

/// The band tables of one SBR header, at the output rate.
#[derive(Clone, Default, Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub(crate) struct FreqTables {
    pub(crate) kx: usize,
    pub(crate) m: usize,
    pub(crate) high: Bands,
    pub(crate) low: Bands,
    pub(crate) noise: Bands,
    pub(crate) lim: Bands,
    pub(super) patches: Patches,
}

impl FreqTables {
    pub(super) fn high_bands(&self) -> usize {
        self.high.len().saturating_sub(1)
    }

    pub(super) fn low_bands(&self) -> usize {
        self.low.len().saturating_sub(1)
    }

    pub(super) fn noise_bands(&self) -> usize {
        self.noise.len().saturating_sub(1)
    }

    pub(super) fn limiter_bands(&self) -> usize {
        self.lim.len().saturating_sub(1)
    }
}

/// startMin / stopMin offset table (ISO/IEC 14496-3 Table 4.82) rows by fs_SBR.
const START_OFFSET: [[i32; 16]; 6] = [
    [-8, -7, -6, -5, -4, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7],
    [-5, -4, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13],
    [-5, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16],
    [-6, -4, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16],
    [-4, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16, 20],
    [-2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16, 20, 24],
];

fn nint(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

/// Append to `master` the borders that `widths` step through from its last border.
fn push_widths(master: &mut Bands, widths: &[i64]) -> Result<()> {
    let mut border = master.last().map_or(0, |&b| b as i64);
    for &width in widths {
        border += width;
        master.push(border as usize)?;
    }
    Ok(())
}

/// Geometrically spaced band widths sorted ascending (4.6.18.3.2.1).
fn geometric_dk(start: usize, stop: usize, widths: &mut [i64]) {
    let start = start as f64;
    let ratio = stop as f64 / start;
    let bands = widths.len() as f64;
    let mut previous = start as i64;
    for (i, width) in widths.iter_mut().enumerate() {
        let border = nint(start * ratio.powf((i + 1) as f64 / bands));
        *width = border - previous;
        previous = border;
    }
    widths.sort_unstable();
}

fn band_limits(h: &Header, fs: u32) -> Result<(usize, usize)> {
    let fs_i = fs as i64;
    let row = match fs {
        16000 => 0,
        22050 => 1,
        24000 => 2,
        32000 => 3,
        44100..=64000 => 4,
        _ if fs > 64000 => 5,
        _ => return Err(DecodeError::Invalid("SBR sample rate")),
    };
    let temp = if fs < 32000 {
        3000
    } else if fs < 64000 {
        4000
    } else {
        5000
    };
    let start_min = ((temp * 128) + fs_i / 2) / fs_i;
    // stopMin uses twice the startMin frequency (6 / 8 / 10 kHz by fs_SBR range)
    let stop_min = ((2 * temp * 128) + fs_i / 2) / fs_i;
    let k0 = (start_min + START_OFFSET[row][h.start_freq as usize] as i64) as usize;
    let k2 = if h.stop_freq < 14 {
        let mut dk = [0; 13];
        geometric_dk(stop_min as usize, 64, &mut dk);
        let s: i64 = dk[..h.stop_freq as usize].iter().sum();
        (stop_min + s).min(64) as usize
    } else if h.stop_freq == 14 {
        (2 * k0).min(64)
    } else {
        (3 * k0).min(64)
    };
    if k0 >= k2 || k0 == 0 {
        return Err(DecodeError::Invalid("SBR k0/k2"));
    }
    let max_diff = if fs <= 32000 {
        48
    } else if fs == 44100 {
        35
    } else {
        32
    };
    if k2 - k0 > max_diff {
        return Err(DecodeError::Invalid("SBR k2 - k0 too large"));
    }
    Ok((k0, k2))
}

fn master_table(h: &Header, k0: usize, k2: usize) -> Result<Bands> {
    let mut master = Bands::default();
    master.push(k0)?;
    let mut widths = [0i64; 64];
    if h.freq_scale == 0 {
        let dk: i64 = if h.alter_scale { 2 } else { 1 };
        let num_bands = 2 * nint((k2 - k0) as f64 / (dk as f64 * 2.0));
        let num_bands = if h.alter_scale {
            num_bands
        } else {
            2 * (((k2 - k0) as i64) / 2)
        };
        if num_bands <= 0 {
            return Err(DecodeError::Invalid("SBR master bands"));
        }
        let vdk = &mut widths[..num_bands as usize];
        vdk.fill(dk);
        let mut k2_diff = k2 as i64 - (k0 as i64 + num_bands * dk);
        let (incr, mut k): (i64, i64) = if k2_diff < 0 {
            (1, 0)
        } else {
            (-1, num_bands - 1)
        };
        while k2_diff != 0 {
            vdk[k as usize] -= incr;
            k += incr;
            k2_diff += incr;
        }
        push_widths(&mut master, vdk)?;
    } else {
        let bands = [12.0f64, 10.0, 8.0][h.freq_scale as usize - 1];
        let warp = if h.alter_scale { 1.3 } else { 1.0 };
        let two_regions = (k2 as f64 / k0 as f64) > 2.2449;
        let k1 = if two_regions { 2 * k0 } else { k2 };
        let n0 = 2 * nint(bands * (k1 as f64 / k0 as f64).ln() / (2.0 * 2f64.ln()));
        if n0 <= 0 {
            return Err(DecodeError::Invalid("SBR master bands"));
        }
        let dk0 = &mut widths[..n0 as usize];
        geometric_dk(k0, k1, dk0);
        if dk0.iter().any(|&d| d <= 0) {
            return Err(DecodeError::Invalid("SBR master band width"));
        }
        push_widths(&mut master, dk0)?;
        let widest = dk0[dk0.len() - 1];
        if two_regions {
            let n1 = 2 * nint(bands * (k2 as f64 / k1 as f64).ln() / (2.0 * 2f64.ln() * warp));
            if n1 > 0 {
                let dk1 = &mut widths[..n1 as usize];
                geometric_dk(k1, k2, dk1);
                if dk1[0] < widest {
                    let change = widest - dk1[0];
                    dk1[0] += change;
                    let l = dk1.len() - 1;
                    dk1[l] -= change;
                    dk1.sort_unstable();
                }
                if dk1.iter().any(|&d| d <= 0) {
                    return Err(DecodeError::Invalid("SBR master band width"));
                }
                push_widths(&mut master, dk1)?;
            }
        }
    }
    Ok(master)
}

fn derived_tables(h: &Header, master: &[usize], k2: usize) -> Result<FreqTables> {
    if usize::from(h.xover_band) >= master.len() - 1 {
        return Err(DecodeError::Invalid("SBR xover band"));
    }
    let high = Bands::from_slice(&master[h.xover_band as usize..])?;
    let n_high = high.len() - 1;
    let n_low = (n_high >> 1) + (n_high - ((n_high >> 1) << 1));
    let odd = n_high & 1;
    let mut low = Bands::default();
    low.push(high[0])?;
    for k in 1..=n_low {
        low.push(high[2 * k - odd])?;
    }
    let kx = high[0];
    let m = high[n_high] - high[0];
    if kx > 32 || kx + m > 64 || m == 0 {
        return Err(DecodeError::Invalid("SBR kx / M"));
    }
    let nq = (h.noise_bands as f64 * (k2 as f64 / kx as f64).ln() / 2f64.ln()).max(0.0);
    let n_q = nint(nq).max(1) as usize;
    if n_q > 5 {
        return Err(DecodeError::Invalid("SBR noise bands"));
    }
    let mut noise = Bands::default();
    let mut i = 0usize;
    noise.push(low[0])?;
    for k in 1..=n_q {
        i += (n_low - i) / (n_q + 1 - k);
        noise.push(low[i])?;
    }
    Ok(FreqTables {
        kx,
        m,
        high,
        low,
        noise,
        ..FreqTables::default()
    })
}

fn patches(master: &[usize], kx: usize, m: usize, fs: u32) -> Result<Patches> {
    let k0 = master[0];
    let n_master = master.len() - 1;
    let goal_sb = nint(2.048e6 / fs as f64) as usize;
    let mut msb = k0;
    let mut usb = kx;
    let mut patches = Patches::default();
    let mut k = if goal_sb < kx + m {
        let mut i = 0;
        while master[i] < goal_sb {
            i += 1;
        }
        i
    } else {
        n_master
    };
    let mut guard = 0;
    loop {
        let mut j = k + 1;
        let mut sb;
        let mut odd;
        loop {
            j -= 1;
            sb = master[j];
            odd = (sb + k0 - 2) % 2;
            if sb <= k0 - 1 + msb - odd || j == 0 {
                break;
            }
        }
        let num = sb.saturating_sub(usb);
        if num > 0 {
            *patches
                .entries
                .get_mut(patches.count)
                .ok_or(DecodeError::Invalid("SBR patches"))? = Patch {
                source: k0.saturating_sub(odd + num),
                width: num,
            };
            patches.count += 1;
            usb = sb;
            msb = sb;
        } else {
            msb = kx;
        }
        if master[k] - sb < 3 {
            k = n_master;
        }
        guard += 1;
        if sb == kx + m || guard > 64 {
            break;
        }
    }
    if patches.count > 1 && patches.entries[patches.count - 1].width < 3 {
        patches.count -= 1;
    }
    // A sixth patch is accepted for streams that exceed the five-patch limit.
    if !(1..=6).contains(&patches.count) {
        return Err(DecodeError::Invalid("SBR patches"));
    }
    Ok(patches)
}

pub(crate) fn compute(h: &Header, fs: u32) -> Result<FreqTables> {
    let (k0, k2) = band_limits(h, fs)?;
    let master = master_table(h, k0, k2)?;
    let mut tables = derived_tables(h, &master, k2)?;
    tables.patches = patches(&master, tables.kx, tables.m, fs)?;
    tables.lim = limiter_table(
        h.limiter_bands,
        &tables.low,
        tables.kx,
        tables.patches.as_slice(),
    )?;
    Ok(tables)
}

pub(super) fn limiter_table(
    limiter_bands: u8,
    low: &[usize],
    kx: usize,
    patches: &[Patch],
) -> Result<Bands> {
    let n_low = low.len() - 1;
    if limiter_bands == 0 {
        return Bands::from_slice(&[low[0], low[n_low]]);
    }
    let lim_bands = [1.2f64, 2.0, 3.0][limiter_bands as usize - 1];
    let mut borders = Bands::default();
    borders.push(kx)?;
    let mut border = kx;
    for patch in patches {
        border += patch.width;
        borders.push(border)?;
    }
    let mut t = Bands::from_slice(low)?;
    for &border in &borders[1..borders.len() - 1] {
        t.push(border)?;
    }
    t.v[..t.len].sort_unstable();
    let is_border = |v: usize| borders.contains(&v);
    let mut k = 1;
    while k < t.len() {
        let n_oct = (t[k] as f64 / t[k - 1] as f64).log2();
        if n_oct * lim_bands < 0.49 {
            if t[k] == t[k - 1] {
                t.remove(k);
            } else if is_border(t[k]) {
                if is_border(t[k - 1]) {
                    k += 1;
                } else {
                    t.remove(k - 1);
                }
            } else {
                t.remove(k);
            }
        } else {
            k += 1;
        }
    }
    Ok(t)
}
