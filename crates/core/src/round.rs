//! Ordered floating-point comparison.

/// Returns `left` if it is strictly greater than `right`, and `right` on a
/// tie (including signed zeros) or an unordered comparison.
#[inline(always)]
pub fn ordered_max(left: f64, right: f64) -> f64 {
    if left > right { left } else { right }
}
