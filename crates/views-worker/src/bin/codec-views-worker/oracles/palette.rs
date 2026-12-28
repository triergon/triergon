use triergon_harness_runner::Operation;
use triergon_pixel::{ChannelRounding, YcbcrMatrix};
use views_worker::{Result, require, view, words};

pub(crate) fn prepare<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let [matrix, rounding] = arguments else {
        return Err("expected palette matrix and rounding".into());
    };
    let matrix = match *matrix {
        "bt601" => YcbcrMatrix::BT601,
        "bt709" => YcbcrMatrix::BT709,
        _ => return Err("unknown palette matrix".into()),
    };
    let rounding = match *rounding {
        "nearest" => ChannelRounding::Nearest,
        "half-down" => ChannelRounding::HalfDown,
        _ => return Err("unknown palette rounding".into()),
    };
    let (colors, remainder) = input.as_chunks::<4>();
    require(remainder.is_empty(), "truncated Y'/Cr/Cb/alpha input tuple")?;
    view("ycbcr-palette", move |rows| {
        for &[y, cr, cb, alpha] in colors {
            let rgb = matrix.rgb(y, cr, cb, rounding);
            let argb = matrix.argb(y, cr, cb, alpha, rounding);
            rows.row(3, &words![y, cr, cb, alpha, rgb, argb])?;
        }
        Ok(())
    })
}
