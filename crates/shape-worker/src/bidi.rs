//! The operations over the lines of a text file: bidi resolution and libass's
//! simple shaping.

use crate::Result;
use crate::parse::bidi_line;
use crate::record::{Record, Records};
use triergon_core::Budget;
use triergon_harness_runner::byte_lines;
use triergon_shape::Direction;
use triergon_shape::bidi::{self, BaseDirection, BidiClass, Bracket, Level, Resolver};

/// Levels per paragraph, then each line reordered with its paragraph's
/// direction, as libass resolves a whole event.
fn resolve(
    resolver: &mut Resolver,
    text: &[char],
    starts: &[usize],
    base: BaseDirection,
    brackets: bool,
) -> triergon_core::Result<(Vec<Direction>, Vec<Level>, Vec<usize>)> {
    let classes: Vec<BidiClass> = text.iter().map(|&c| BidiClass::of(c)).collect();
    let pairs: Option<Vec<Option<Bracket>>> =
        brackets.then(|| text.iter().map(|&c| Bracket::of(c)).collect());
    let mut levels = vec![Level::default(); text.len()];
    let mut directions = Vec::new();
    for paragraph in bidi::paragraphs(&classes) {
        let pairs = pairs.as_deref().map(|p| &p[paragraph.clone()]);
        let classes = &classes[paragraph.clone()];
        directions.push(resolver.resolve(classes, pairs, base, &mut levels[paragraph])?);
    }
    let mut map: Vec<usize> = (0..text.len()).collect();
    let (mut start, mut paragraph) = (0, 0);
    for end in 1..=text.len() {
        let separator = classes[end - 1] == BidiClass::B;
        if end < text.len() && !separator && starts.binary_search(&end).is_err() {
            continue;
        }
        let line = start..end;
        let direction = directions[paragraph];
        bidi::reorder_line(
            &classes[line.clone()],
            direction,
            &mut levels[line.clone()],
            &mut map[line],
        )?;
        start = end;
        if separator && paragraph + 1 < directions.len() {
            paragraph += 1;
        }
    }
    Ok((directions, levels, map))
}

pub(crate) fn shape_bidi(
    data: &[u8],
    budget: &Budget,
    base: BaseDirection,
    brackets: bool,
    sink: &mut impl Records,
) -> Result<()> {
    let mut resolver = Resolver::new(budget);
    for (index, line) in byte_lines(data).enumerate() {
        let Some((text, starts)) = bidi_line(line, true) else {
            sink.record(Record::BidiLineError(index))?;
            continue;
        };
        let Ok((directions, levels, map)) = resolve(&mut resolver, &text, &starts, base, brackets)
        else {
            sink.record(Record::BidiLineError(index))?;
            continue;
        };
        sink.record(Record::BidiLine(text.len()))?;
        for direction in directions {
            sink.record(Record::Paragraph(direction == Direction::RightToLeft))?;
        }
        for level in levels {
            sink.record(Record::Level(level.get()))?;
        }
        for at in map {
            sink.record(Record::Map(at))?;
        }
        sink.count(1, text.len());
    }
    Ok(())
}

pub(crate) fn shape_simple(
    data: &[u8],
    budget: &Budget,
    base: BaseDirection,
    sink: &mut impl Records,
) -> Result<()> {
    let mut resolver = Resolver::new(budget);
    for (index, line) in byte_lines(data).enumerate() {
        let Some((mut text, _)) = bidi_line(line, false) else {
            sink.record(Record::SimpleLineError(index))?;
            continue;
        };
        let classes: Vec<BidiClass> = text.iter().map(|&c| BidiClass::of(c)).collect();
        let mut levels = vec![Level::default(); text.len()];
        let shaped = resolver
            .resolve(&classes, None, base, &mut levels)
            .and_then(|_| bidi::shape_simple(&mut text, &classes, &levels));
        if shaped.is_err() {
            sink.record(Record::SimpleLineError(index))?;
            continue;
        }
        sink.record(Record::SimpleLine(text.len()))?;
        for c in &text {
            sink.record(Record::Char(u32::from(*c)))?;
        }
        sink.count(1, text.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{BaseDirection, Budget, shape_bidi, shape_simple};
    use triergon_harness_runner::records::Dump;

    /// A short line, one that needs more storage than the budget has, and the
    /// short line again.
    fn lines() -> Vec<u8> {
        let long = vec!["0041"; 4096].join(" ");
        format!("0041\n{long}\n0041\n").into_bytes()
    }

    #[test]
    fn a_line_the_resolver_refuses_is_recorded_and_the_next_one_read() {
        let budget = Budget::new(8192).unwrap();
        let base = BaseDirection::LeftToRight;
        let mut dump = Dump(Vec::new());
        shape_bidi(&lines(), &budget, base, true, &mut dump).unwrap();
        let resolved = "line 1\nparagraph 0\nlevel 0\nmap 0\n";
        assert_eq!(
            String::from_utf8(dump.0).unwrap(),
            format!("{resolved}line-error 1\n{resolved}")
        );
    }

    #[test]
    fn a_line_simple_shaping_refuses_is_recorded_and_the_next_one_read() {
        let budget = Budget::new(1024).unwrap();
        let mut dump = Dump(Vec::new());
        shape_simple(&lines(), &budget, BaseDirection::LeftToRight, &mut dump).unwrap();
        assert_eq!(
            String::from_utf8(dump.0).unwrap(),
            "line 1\nchar 65\nline-error 1\nline 1\nchar 65\n"
        );
    }
}
