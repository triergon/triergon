//! Arithmetic for coefficient tables evaluated at compile time.

/// Sine on [0, pi/2] through degree 19, with truncation error below 3e-16.
pub(crate) const fn sine_first_quadrant(x: f64) -> f64 {
    let mut term = x;
    let mut sum = term;
    let mut k = 1;
    while k < 10 {
        term *= -x * x / ((2 * k) * (2 * k + 1)) as f64;
        sum += term;
        k += 1;
    }
    sum
}
