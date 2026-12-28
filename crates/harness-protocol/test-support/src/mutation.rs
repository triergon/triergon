//! Repeatable damage for robustness tests.
use std::ops::Range;

/// A xorshift64 generator (shifts 13, 7, 17), so a seed names one run. The seed
/// must not be zero.
#[derive(Clone, Debug)]
pub struct Rng(pub u64);

impl Rng {
    /// The next value.
    #[allow(
        clippy::should_implement_trait,
        reason = "the name the generator's users call; it never ends"
    )]
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// The next value reduced below `n`; zero when `n` is zero.
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// The sizes of [`mutate`]'s edits. Changing one changes the inputs a seed explores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edits {
    /// Bit flips: between one and this many.
    pub flips: usize,
    /// Overwritten burst: fewer bytes than this.
    pub burst: usize,
    /// Removed range: `least_cut` bytes and fewer than this many more.
    pub cut: usize,
    /// The fewest bytes a removal takes.
    pub least_cut: usize,
}

/// Applies one of four edits to `data`, chosen by `round % 4` and placed within
/// `range`: bit flips, a truncation of the whole to a length in the range, an
/// overwritten burst, a removed range. An empty range leaves `data` as it is.
/// `range` must lie within `data`.
pub fn mutate(data: &mut Vec<u8>, range: Range<usize>, rng: &mut Rng, round: usize, edits: Edits) {
    if range.is_empty() {
        return;
    }
    let pick = |rng: &mut Rng| range.start + rng.below(range.len());
    match round % 4 {
        0 => {
            for _ in 0..1 + rng.below(edits.flips) {
                let at = pick(rng);
                data[at] ^= 1 << rng.below(8);
            }
        }
        1 => {
            let len = pick(rng);
            data.truncate(len);
        }
        2 => {
            let at = pick(rng);
            for k in 0..rng.below(edits.burst) {
                if let Some(byte) = data.get_mut(at + k) {
                    *byte = rng.next() as u8;
                }
            }
        }
        _ => {
            let at = pick(rng);
            let end = (at + edits.least_cut + rng.below(edits.cut)).min(data.len());
            data.drain(at..end);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDITS: Edits = Edits {
        flips: 8,
        burst: 16,
        cut: 32,
        least_cut: 1,
    };

    #[test]
    fn the_generator_repeats_its_sequence_for_a_seed() {
        let mut rng = Rng(1);
        assert_eq!(rng.next(), 0x4082_2041);
        let mut again = Rng(1);
        again.next();
        assert_eq!(rng.next(), again.next());
        assert_ne!(Rng(2).next(), Rng(3).next());
        assert_eq!(Rng(7).below(0), 0);
    }

    #[test]
    fn each_round_applies_its_edit_inside_the_range_and_repeats() {
        let original: Vec<u8> = (0..=255).collect();
        for round in 0..4 {
            let mut first = original.clone();
            let mut second = original.clone();
            mutate(&mut first, 64..128, &mut Rng(9), round, EDITS);
            mutate(&mut second, 64..128, &mut Rng(9), round, EDITS);
            assert_eq!(first, second);
            assert_eq!(first[..64], original[..64]);
            match round {
                0 | 2 => assert_eq!(first.len(), original.len()),
                1 => assert!((64..128).contains(&first.len())),
                _ => assert!((256 - 32..256).contains(&first.len())),
            }
        }
        let mut untouched = original.clone();
        mutate(&mut untouched, 5..5, &mut Rng(9), 0, EDITS);
        assert_eq!(untouched, original);
    }
}
