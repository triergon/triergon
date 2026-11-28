//! ISO BMFF box encoding and bounded reads for authored fixtures.

use std::ops::Range;

type R<T> = Result<T, String>;

pub fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(8 + body.len());
    bytes.extend(
        u32::try_from(8 + body.len())
            .expect("fixture box length")
            .to_be_bytes(),
    );
    bytes.extend(kind);
    bytes.extend(body);
    bytes
}

pub fn number(data: &[u8], at: usize) -> R<u32> {
    let word = data.get(at..at + 4).ok_or("short ISO BMFF word")?;
    Ok(u32::from_be_bytes(
        word.try_into().map_err(|_| "short ISO BMFF word")?,
    ))
}

type BoxSlice<'a> = ([u8; 4], &'a [u8]);

fn extent(data: &[u8]) -> R<([u8; 4], usize, usize)> {
    let size = number(data, 0)?;
    let kind = data.get(4..8).ok_or("short ISO BMFF box header")?;
    let (size, header) = match size {
        0 => (data.len(), 8),
        1 => {
            let size = (u64::from(number(data, 8)?) << 32) | u64::from(number(data, 12)?);
            (usize::try_from(size).map_err(|_| "box size overflow")?, 16)
        }
        size => (size as usize, 8),
    };
    if !(header..=data.len()).contains(&size) {
        return Err("invalid ISO BMFF box length".into());
    }
    Ok((
        kind.try_into().map_err(|_| "short ISO BMFF box kind")?,
        size,
        header,
    ))
}

pub fn boxes(mut data: &[u8]) -> R<Vec<BoxSlice<'_>>> {
    let mut boxes = Vec::new();
    while !data.is_empty() {
        let (kind, size, header) = extent(data)?;
        boxes.push((kind, &data[header..size]));
        data = &data[size..];
    }
    Ok(boxes)
}

pub fn find<'a>(boxes: &[BoxSlice<'a>], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes
        .iter()
        .find(|(tag, _)| tag == kind)
        .map(|(_, data)| *data)
}

pub fn locate<'a>(mut data: &'a [u8], path: &[[u8; 4]]) -> R<&'a [u8]> {
    for kind in path {
        data = find(&boxes(data)?, kind)
            .ok_or_else(|| format!("missing {}", String::from_utf8_lossy(kind)))?;
    }
    Ok(data)
}

pub fn locate_ranges(bytes: &[u8], path: &[[u8; 4]]) -> R<Vec<Range<usize>>> {
    let mut ranges = Vec::new();
    let mut parent = 0..bytes.len();
    for tag in path {
        let mut cursor = parent.start;
        let range = loop {
            if cursor + 8 > parent.end {
                return Err(format!(
                    "missing fixture box {}",
                    String::from_utf8_lossy(tag)
                ));
            }
            let data = &bytes[cursor..parent.end];
            let (kind, size, header) = extent(data).map_err(|_| "invalid fixture box size")?;
            if header != 8 || data[..4] == [0; 4] {
                return Err("invalid fixture box size".into());
            }
            if &kind == tag {
                break cursor..cursor + size;
            }
            cursor += size;
        };
        parent = range.start + 8..range.end;
        ranges.push(range);
    }
    Ok(ranges)
}

pub fn replace(movie: &mut Vec<u8>, path: &[[u8; 4]], payload: &[u8]) -> R<()> {
    let ranges = locate_ranges(movie, path)?;
    let leaf = ranges.last().ok_or("empty fixture path")?;
    for range in &ranges {
        let size = range.len() + payload.len() + 8 - leaf.len();
        movie[range.start..range.start + 4].copy_from_slice(&(size as u32).to_be_bytes());
    }
    movie.splice(leaf.start + 8..leaf.end, payload.iter().copied());
    Ok(())
}

/// Replaces a fixed field in an authored variant, including a box with damaged lengths.
pub fn patch_marker(data: &mut [u8], kind: &[u8; 4], offset: usize, value: &[u8]) -> R<()> {
    let tag = data
        .windows(4)
        .position(|bytes| bytes == kind)
        .ok_or("missing variant box")?;
    let at = tag + 4 + offset;
    data.get_mut(at..at + value.len())
        .ok_or("short variant table")?
        .copy_from_slice(value);
    Ok(())
}
