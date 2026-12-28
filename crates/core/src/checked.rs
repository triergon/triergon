//! Checked random access to byte slices and sorted tables.

use std::cmp::Ordering;

/// Copies `N` bytes at `offset`, or returns `None` if they do not fit.
pub fn array_at<const N: usize>(data: &[u8], offset: usize) -> Option<[u8; N]> {
    data.get(offset..)?.first_chunk().copied()
}

/// Reads the unsigned big-endian 16-bit value at `offset`, if it fits.
pub fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    array_at(data, offset).map(u16::from_be_bytes)
}

/// Reads the unsigned big-endian 32-bit value at `offset`, if it fits.
pub fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    array_at(data, offset).map(u32::from_be_bytes)
}

/// Searches `count` items ordered by `compare(index)` relative to the key.
/// Each probe is at the floor midpoint of the remaining closed range.
/// Returns `None` when no probe matches or `count` exceeds `isize::MAX`.
pub fn bsearch(count: usize, compare: impl Fn(usize) -> Ordering) -> Option<usize> {
    let (mut min, mut max) = (0_isize, isize::try_from(count).ok()? - 1);
    while min <= max {
        let mid = ((min as usize + max as usize) / 2) as isize;
        match compare(mid as usize) {
            Ordering::Greater => max = mid - 1,
            Ordering::Less => min = mid + 1,
            Ordering::Equal => return Some(mid as usize),
        }
    }
    None
}
