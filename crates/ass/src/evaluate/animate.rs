//! The values animated tags take at one time: colours, alphas, `\move` and `\fade`.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use crate::Rgba;
use crate::number::dtoi32;
use crate::tags::{Fade, Move};

/// `(1 - pwr) * old + new * pwr` truncated by `dtoi32`.
fn anim(new: u32, old: u32, pwr: f64) -> i32 {
    dtoi32((1.0 - pwr) * f64::from(old) + f64::from(new) * pwr)
}

/// `colour` with the low byte of its animated alpha.
fn change_alpha(colour: Rgba, new: u32, pwr: f64) -> Rgba {
    colour.with_alpha(anim(new, colour.a().into(), pwr) as u8)
}

/// `\alpha` or `\1a` to `\4a`: animates to `alpha`, or takes `style`'s.
pub(super) fn set_alpha(colour: &mut Rgba, style: Rgba, alpha: Option<i32>, pwr: f64) {
    *colour = match alpha {
        Some(alpha) => change_alpha(*colour, alpha as u32, pwr),
        None => change_alpha(*colour, style.a().into(), 1.0),
    };
}

/// Each of red, green and blue animated in its own byte position, alpha kept.
pub(super) fn change_colour(colour: Rgba, new: Rgba, pwr: f64) -> Rgba {
    let (old, new) = (colour.0.swap_bytes(), new.0.swap_bytes());
    let mixed = [0xff_0000_u32, 0xff00, 0xff]
        .into_iter()
        .fold(0, |acc, mask| {
            acc | (anim(new & mask, old & mask, pwr) as u32 & mask)
        });
    Rgba((mixed & 0xff_ffff).swap_bytes() | u32::from(colour.a()))
}

/// The position of a `\move` at `t` milliseconds into an event of `duration`.
pub(super) fn move_position(m: Move, t: i32, duration: i32) -> (f64, f64) {
    let (t1, t2) = if m.t1 <= 0 && m.t2 <= 0 {
        (0, duration)
    } else {
        (m.t1, m.t2)
    };
    let k = if t <= t1 {
        0.0
    } else if t >= t2 {
        1.0
    } else {
        f64::from(t.wrapping_sub(t1)) / f64::from(t2.wrapping_sub(t1))
    };
    (
        k * (m.to.0 - m.from.0) + m.from.0,
        k * (m.to.1 - m.from.1) + m.from.1,
    )
}

/// The alpha of `\fad`/`\fade` at `now` milliseconds into an event of
/// `duration`.
pub(super) fn fade_alpha(fade: Fade, now: i64, duration: i32) -> i32 {
    let ramps = |[a1, a2, a3]: [i32; 3], fade_in, fade_out| {
        let t3 = duration.wrapping_sub(fade_out);
        (a1, a2, a3, 0, fade_in, t3, duration)
    };
    let (a1, a2, a3, t1, t2, t3, t4) = match fade {
        Fade::InOut { fade_in, fade_out } => ramps([255, 0, 255], fade_in, fade_out),
        Fade::Full {
            a1,
            a2,
            a3,
            t1,
            t2,
            t3,
            t4,
        } => (a1, a2, a3, t1, t2, t3, t4),
        Fade::Relative {
            a1,
            a2,
            a3,
            fade_in,
            fade_out,
        } => ramps([a1, a2, a3], fade_in, fade_out),
    };
    let fraction = |from: i32, to: i32| {
        f64::from((now as u32).wrapping_sub(from as u32) as i32)
            / f64::from((to as u32).wrapping_sub(from as u32) as i32)
    };
    let between = |a: i32, b: i32, cf: f64| (f64::from(a) * (1.0 - cf) + f64::from(b) * cf) as i32;
    if now < t1.into() {
        a1
    } else if now < t2.into() {
        between(a1, a2, fraction(t1, t2))
    } else if now < t3.into() {
        a2
    } else if now < t4.into() {
        between(a2, a3, fraction(t3, t4))
    } else {
        a3
    }
}

#[cfg(test)]
mod tests {
    use super::{Fade, Rgba, change_alpha, change_colour, fade_alpha};
    use crate::tags::{Tag, Tags};

    #[test]
    fn colours_animate_per_channel() {
        let red = Rgba(0xff00_0000);
        let blue = Rgba(0x0000_ff80);
        assert_eq!(change_colour(red, blue, 0.5), Rgba(0x7f00_7f00));
        assert_eq!(change_alpha(red, 0xff, 1.0), Rgba(0xff00_00ff));
        // A negative alpha converts as a huge unsigned value: dtoi32 gives
        // i32::MIN, whose low byte is 0.
        assert_eq!(change_alpha(red, -1_i32 as u32, 1.0), red);
    }

    #[test]
    fn fades_are_piecewise_linear() {
        let fad = Fade::InOut {
            fade_in: 100,
            fade_out: 100,
        };
        assert_eq!(fade_alpha(fad, 0, 1000), 255);
        assert_eq!(fade_alpha(fad, 50, 1000), 127);
        assert_eq!(fade_alpha(fad, 500, 1000), 0);
        assert_eq!(fade_alpha(fad, 1000, 1000), 255);
        let full = Fade::Full {
            a1: 255,
            a2: 0,
            a3: 255,
            t1: 0,
            t2: 100,
            t3: 900,
            t4: 1000,
        };
        assert_eq!(fade_alpha(full, 50, 1000), 127);

        let tag = br"\fade(180,80,160,-1,100,100,-1)";
        let Some(Tag::Fade(relative @ Fade::Relative { .. })) = Tags::new(tag, 0..tag.len()).next()
        else {
            panic!("seven-argument relative fade");
        };
        assert_eq!(fade_alpha(relative, 50, 1000), 130);
        assert_eq!(fade_alpha(relative, 950, 1000), 120);
    }
}
