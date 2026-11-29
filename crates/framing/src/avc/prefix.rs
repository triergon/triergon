//! The leading fields of H.264 parameter sets and slice headers that a container
//! reader needs without decoding: identifiers, the display raster, the VUI's
//! timing and its reorder limit (H.264 08/2024 §§7.3.2.1.1, 7.3.2.2, 7.3.3, E.1.1).
//!
//! Every reader takes the payload after the one-byte NAL header, reads `00 00 00`
//! to `00 00 02` inside it as data, and leaves the rest of the RBSP unread.

use super::picture::{AvcReading, Rbsp, sps_fields, vui_restriction, vui_timing};
use triergon_core::{Error, Result};

/// The display raster of an SPS: the coded frame after its frame cropping, in
/// luma samples. Neither side is zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvcRaster {
    /// Width in luma samples.
    pub width: u32,
    /// Height in luma samples, of the frame whether or not fields are coded.
    pub height: u32,
}

/// The timing fields of an SPS's VUI (H.264 E.1.1) as coded. They alone do not
/// establish presentation timestamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvcVuiTiming {
    /// Clock units per tick, as coded in `num_units_in_tick`.
    pub num_units_in_tick: u32,
    /// Clock units per second, as coded in `time_scale`.
    pub time_scale: u32,
    /// Whether consecutive output pictures have a constrained temporal distance.
    pub fixed_frame_rate_flag: bool,
}

/// The `seq_parameter_set_id` and display raster of an SPS payload. Fails when the SPS
/// is cut short, a field is out of range, the profile is not one whose SPS syntax is
/// known, the cropping exceeds the coded frame or the raster is empty.
pub fn read_sps_raster(raw: &[u8]) -> Result<(u8, AvcRaster)> {
    let (id, raster, _) = sps_prefix(&mut Rbsp::<true>::new(raw, AvcReading::Lenient))?;
    Ok((id, raster))
}

/// As [`read_sps_raster`], with the VUI's timing when the SPS has one. Also fails when
/// the VUI ends before its timing does.
pub fn read_sps_timing(raw: &[u8]) -> Result<(u8, AvcRaster, Option<AvcVuiTiming>)> {
    let mut r = Rbsp::<true>::new(raw, AvcReading::Lenient);
    let (id, raster, _) = sps_prefix(&mut r)?;
    let timing = if r.flag()? { vui_timing(&mut r)? } else { None };
    // The final set bit is rbsp_stop_one_bit. It cannot supply a VUI field.
    if r.0.stop_bit_consumed() {
        return Err(Error::Truncated);
    }
    Ok((id, raster, timing))
}

/// The `seq_parameter_set_id` of a frame-only SPS payload and the number of frames its
/// pictures may be reordered by: `max_num_reorder_frames`, or 0 for a Constrained
/// Baseline SPS that does not state it. Fails as [`read_sps_raster`] does; also
/// `Unsupported` when the SPS codes fields, or when it does not state the limit and is
/// not Constrained Baseline.
pub fn read_sps_reorder(raw: &[u8]) -> Result<(u8, u8)> {
    let mut r = Rbsp::<true>::new(raw, AvcReading::Lenient);
    let (id, _, frame_only) = sps_prefix(&mut r)?;
    if !frame_only {
        return Err(Error::Unsupported("AVC discovery field pictures"));
    }
    let constrained_baseline = raw[0] == 66 && raw[1] & 0x40 != 0;
    let reorder = if r.flag()? {
        vui_timing(&mut r)?;
        vui_restriction(&mut r)?.map(|(reorder, _)| reorder as u8)
    } else {
        None
    };
    if r.0.stop_bit_consumed() {
        return Err(Error::Truncated);
    }
    let reorder = match (constrained_baseline, reorder) {
        (true, None | Some(0)) => 0,
        (false, Some(reorder)) => reorder,
        _ => return Err(Error::Unsupported("AVC discovery reorder declaration")),
    };
    Ok((id, reorder))
}

fn sps_prefix(r: &mut Rbsp<'_, true>) -> Result<(u8, AvcRaster, bool)> {
    let (sps, mb_width, map_height) = sps_fields(r, |_, _| {})?;
    let id = sps.id;
    let chroma_array = sps.chroma_array_type;
    let field_factor = 2 - u32::from(sps.frame_mbs_only);
    if field_factor == 2 {
        r.flag()?;
    }
    r.flag()?;
    let coded_width = mb_width.checked_mul(16).ok_or(Error::Overflow)?;
    let coded_height = map_height
        .checked_mul(16 * field_factor)
        .ok_or(Error::Overflow)?;
    let (width, height) = if !r.flag()? {
        (coded_width, coded_height)
    } else {
        let crop_x = if matches!(chroma_array, 1 | 2) { 2 } else { 1 };
        let crop_y = if chroma_array == 1 {
            2 * field_factor
        } else {
            field_factor
        };
        let left = r.unsigned(u32::MAX)?;
        let right = r.unsigned(u32::MAX)?;
        let top = r.unsigned(u32::MAX)?;
        let bottom = r.unsigned(u32::MAX)?;
        let crop = |size: u32, first: u32, second: u32, unit: u32| {
            first
                .checked_add(second)
                .and_then(|sum| sum.checked_mul(unit))
                .and_then(|sum| size.checked_sub(sum))
                .ok_or(Error::Invalid("AVC crop exceeds coded raster"))
        };
        (
            crop(coded_width, left, right, crop_x)?,
            crop(coded_height, top, bottom, crop_y)?,
        )
    };
    if width == 0 || height == 0 {
        return Err(Error::Invalid("empty AVC display raster"));
    }
    Ok((id, AvcRaster { width, height }, field_factor == 1))
}

/// The `pic_parameter_set_id` and `seq_parameter_set_id` of a PPS payload. Fails when
/// the PPS is cut short or an identifier is out of range.
pub fn read_pps_ids(raw: &[u8]) -> Result<(u8, u8)> {
    let mut r = Rbsp::<true>::new(raw, AvcReading::Lenient);
    Ok((r.unsigned(255)? as u8, r.unsigned(31)? as u8))
}

/// The `first_mb_in_slice`, `slice_type % 5` (0 P, 1 B, 2 I, 3 SP, 4 SI) and
/// `pic_parameter_set_id` of a slice payload. Fails when the header is cut short or a
/// field is out of range.
pub fn read_slice_prefix(raw: &[u8]) -> Result<(u32, u32, u8)> {
    let mut r = Rbsp::<true>::new(raw, AvcReading::Lenient);
    let first_mb = r.unsigned(u32::MAX)?;
    let slice_type = r.unsigned(9)?;
    Ok((first_mb, slice_type % 5, r.unsigned(255)? as u8))
}

#[cfg(test)]
mod tests {
    use super::{AvcReading, Rbsp};
    use triergon_core::Result;

    #[test]
    fn fixed_fields_match_serial_bits_across_prevention_bytes_and_truncation() {
        let inputs: &[&[u8]] = &[
            &[],
            &[0xa5],
            &[0xa5, 0x81, 0x7e, 0x10, 0xff, 0],
            &[0, 0, 3, 0, 1, 0x80],
            &[0, 0, 3, 3, 0x55],
            &[0, 0, 3, 4],
            &[0, 0, 3],
        ];
        for input in inputs {
            for offset in 0..=input.len() * 8 {
                for width in 0..=32 {
                    let mut serial = Rbsp::<true>::new(input, AvcReading::Lenient);
                    let mut grouped = Rbsp::<true>::new(input, AvcReading::Lenient);
                    for _ in 0..offset {
                        assert_eq!(serial.flag(), grouped.flag());
                    }
                    let expected: Result<u32> = (0..width)
                        .try_fold(0, |value, _| Ok((value << 1) | u32::from(serial.flag()?)));
                    assert_eq!(grouped.fixed(width), expected);
                    assert_eq!(grouped.0, serial.0);
                }
            }
        }
    }
}
