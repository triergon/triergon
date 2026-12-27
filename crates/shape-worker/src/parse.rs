//! The grammar of the worker's arguments and of the lines of its text files.

use std::ops::Range;
use triergon_shape::bidi::BaseDirection;
use triergon_shape::{Feature, Tag};

/// Code points of one text, as the reference bounds them.
const MAX_TEXT: usize = 65536;
const MAX_FEATURES: usize = 64;

/// One to six upper-case hex digits naming a Unicode scalar value.
pub(crate) fn scalar(digits: &[u8]) -> Option<u32> {
    if digits.is_empty() || digits.len() > 6 {
        return None;
    }
    let mut value = 0_u32;
    for &d in digits {
        let digit = match d {
            b'0'..=b'9' => d - b'0',
            b'A'..=b'F' => d - b'A' + 10,
            _ => return None,
        };
        value = value * 16 + u32::from(digit);
    }
    (value <= 0x10FFFF && !(0xD800..=0xDFFF).contains(&value)).then_some(value)
}

/// A decimal number of one to seven digits.
pub(crate) fn decimal(digits: &[u8]) -> Option<usize> {
    if digits.is_empty() || digits.len() > 7 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(
        digits
            .iter()
            .fold(0, |n, &d| n * 10 + usize::from(d - b'0')),
    )
}

/// Scalar values separated by single spaces: at least one, at most `MAX_TEXT`.
fn text(field: &[u8]) -> Option<Vec<char>> {
    let mut chars = Vec::new();
    for token in field.split(|&b| b == b' ') {
        if chars.len() == MAX_TEXT {
            return None;
        }
        chars.push(char::from_u32(scalar(token)?)?);
    }
    Some(chars)
}

/// A text argument, `[START,LENGTH:]CODE POINTS`: the text and its item.
pub(crate) fn item(arg: &str) -> Option<(Vec<char>, Range<usize>)> {
    let bytes = arg.as_bytes();
    let (head, points) = match bytes.iter().position(|&b| b == b':') {
        Some(colon) => (Some(&bytes[..colon]), &bytes[colon + 1..]),
        None => (None, bytes),
    };
    let text = text(points)?;
    let Some(head) = head else {
        let len = text.len();
        return Some((text, 0..len));
    };
    let comma = head.iter().position(|&b| b == b',')?;
    let (start, length) = (decimal(&head[..comma])?, decimal(&head[comma + 1..])?);
    (start <= text.len() && length <= text.len() - start).then_some((text, start..start + length))
}

pub(crate) fn tag(field: &[u8]) -> Option<[u8; 4]> {
    let tag: [u8; 4] = field.try_into().ok()?;
    tag.iter().all(|b| (0x20..=0x7E).contains(b)).then_some(tag)
}

/// `-`, or comma-separated `TAG=VALUE`.
pub(crate) fn features(field: &str) -> Option<Vec<Feature>> {
    if field == "-" {
        return Some(Vec::new());
    }
    let mut features = Vec::new();
    for feature in field.split(',') {
        if features.len() == MAX_FEATURES {
            return None;
        }
        let (name, value) = feature.split_once('=')?;
        features.push(Feature {
            tag: Tag::new(&tag(name.as_bytes())?),
            value: u32::try_from(decimal(value.as_bytes())?).ok()?,
        });
    }
    Some(features)
}

pub(crate) fn base(field: &str) -> Option<BaseDirection> {
    match field {
        "ltr" => Some(BaseDirection::LeftToRight),
        "rtl" => Some(BaseDirection::RightToLeft),
        "on" => Some(BaseDirection::Auto),
        _ => None,
    }
}

/// A text line, with `|` and comma-separated line starts in `1..len` when
/// `with_starts`.
pub(crate) fn bidi_line(line: &[u8], with_starts: bool) -> Option<(Vec<char>, Vec<usize>)> {
    let bar = with_starts
        .then(|| line.iter().position(|&b| b == b'|'))
        .flatten();
    let text = text(&line[..bar.unwrap_or(line.len())])?;
    let mut starts = Vec::new();
    if let Some(bar) = bar {
        for field in line[bar + 1..].split(|&b| b == b',') {
            let at = decimal(field)?;
            if at == 0 || at >= text.len() {
                return None;
            }
            starts.push(at);
        }
    }
    starts.sort_unstable();
    starts.dedup();
    Some((text, starts))
}
