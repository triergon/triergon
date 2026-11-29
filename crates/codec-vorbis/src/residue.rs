//! Residue decode (Vorbis I section 8): partitioned, classified VQ of the spectral fine
//! structure.

use triergon_bitstream::LsbReader;
use triergon_codec::{Budget, BudgetVec};

use crate::DecodeError;
use crate::codebook::Codebook;
use crate::setup::push;
use crate::spectra::Spectra;

/// How a residue lays its VQ vectors out over the coded vectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    /// Type 0: the scalars of each VQ vector are spread across its partition.
    Strided,
    /// Type 1: VQ vectors follow each other within a partition.
    Sequential,
    /// Type 2: type 1 over one vector interleaving all channels of the submap.
    Interleaved,
}

#[derive(Debug)]
pub(crate) struct Residue {
    format: Format,
    begin: usize,
    end: usize,
    partition_size: usize,
    classbook: u8,
    /// The book of each pass, per classification.
    books: BudgetVec<[Option<u8>; 8]>,
    /// One more than the last pass any classification codes; at least 1, as pass 0 also
    /// reads the classifications.
    passes: usize,
    /// How far the last VQ vector of a partition may reach past it: the largest
    /// dimension of a book that does not divide the partition size, else 0.
    overhang: usize,
    /// `floor(2^32 / classifications) + 1`, for classifications above one: `(word *
    /// reciprocal) >> 32` is `word / classifications` for every word below 2^26
    /// (Granlund and Montgomery, "Division by invariant integers using multiplication",
    /// 1994), and classbook entries are below 2^24. Codewords are split by it, as a
    /// run-time division is a library call on ARMv7.
    reciprocal: u32,
}

/// A channel of a submap and whether its residue is coded in this packet.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Member {
    pub(crate) channel: u8,
    pub(crate) coded: bool,
}

/// Residue types 0 and 1 code separate vectors. Type 2 interleaves one bundle.
enum Bundle<'a> {
    Interleaved(&'a mut [f32]),
    Planar {
        spectra: &'a mut Spectra,
        members: &'a [Member],
        len: usize,
    },
}

impl Bundle<'_> {
    fn count(&self) -> usize {
        match self {
            Bundle::Interleaved(_) => 1,
            Bundle::Planar { members, .. } => members.len(),
        }
    }

    fn coded(&self, vector: usize) -> bool {
        match self {
            Bundle::Interleaved(_) => true,
            Bundle::Planar { members, .. } => members[vector].coded,
        }
    }

    fn get(&mut self, vector: usize) -> &mut [f32] {
        match self {
            Bundle::Interleaved(samples) => samples,
            Bundle::Planar {
                spectra,
                members,
                len,
            } => &mut spectra.channel_mut(usize::from(members[vector].channel))[..*len],
        }
    }
}

impl Residue {
    /// Reads a residue configuration of type 0, 1 or 2 (section 8.6.1).
    pub(crate) fn read(
        r: &mut LsbReader<'_>,
        codebooks: &[Codebook],
        budget: &Budget,
    ) -> Result<Residue, DecodeError> {
        let format = match r.read(16) {
            0 => Format::Strided,
            1 => Format::Sequential,
            2 => Format::Interleaved,
            _ => return Err(DecodeError::Invalid("residue type")),
        };
        let begin = r.read(24) as usize;
        let end = r.read(24) as usize;
        let partition_size = r.read(24) as usize + 1;
        let classifications = r.read(6) + 1;
        let classbook = r.read(8) as u8;
        let mut cascade = [0u32; 64];
        let cascade = &mut cascade[..classifications as usize];
        for pattern in &mut *cascade {
            let low = r.read(3);
            let high = if r.bit() { r.read(5) } else { 0 };
            *pattern = high << 3 | low;
        }
        let mut books = BudgetVec::new(budget);
        books.try_reserve_exact(cascade.len())?;
        for &pattern in &*cascade {
            let mut passes = [None; 8];
            for (pass, slot) in passes.iter_mut().enumerate() {
                if pattern & 1 << pass != 0 {
                    let book = r.read(8) as u8;
                    if !codebooks
                        .get(usize::from(book))
                        .is_some_and(Codebook::has_vectors)
                    {
                        return Err(DecodeError::Invalid("residue codebook"));
                    }
                    *slot = Some(book);
                }
            }
            push(&mut books, passes)?;
        }
        if r.overrun() {
            return Err(DecodeError::Invalid("truncated residue"));
        }
        let classes = codebooks
            .get(usize::from(classbook))
            .ok_or(DecodeError::Invalid("residue classbook"))?;
        let per_word = classes.dimensions();
        let words = (0..per_word).try_fold(1u64, |words, _| {
            Some(words * u64::from(classifications)).filter(|&w| w <= u64::from(classes.entries()))
        });
        if per_word == 0 || words.is_none() {
            return Err(DecodeError::Invalid("residue classbook"));
        }
        let overhang = books
            .iter()
            .flatten()
            .flatten()
            .map(|&book| codebooks[usize::from(book)].dimensions())
            .filter(|&dimensions| {
                format != Format::Strided && !partition_size.is_multiple_of(dimensions)
            })
            .max()
            .unwrap_or(0);
        let passes = books
            .iter()
            .filter_map(|passes| passes.iter().rposition(Option::is_some))
            .max()
            .map_or(1, |last| last + 1);
        Ok(Residue {
            format,
            begin,
            end,
            partition_size,
            classbook,
            books,
            passes,
            overhang,
            reciprocal: ((1u64 << 32) / u64::from(classifications.max(2)) + 1) as u32,
        })
    }

    /// Classification storage a decode of up to `channels` vectors of `half` values each
    /// may need.
    pub(crate) fn class_slots(&self, channels: usize, half: usize) -> usize {
        match self.format {
            Format::Interleaved => self.coded(channels.saturating_mul(half)).1,
            _ => channels.saturating_mul(self.coded(half).1),
        }
    }

    /// True for type 2, which decodes through an interleaved vector.
    pub(crate) fn interleaves(&self) -> bool {
        self.format == Format::Interleaved
    }

    /// Decodes the residue vectors of the `members` of a submap into the first `half`
    /// values of their `spectra` (section 8.6.2), clearing what decode does not set.
    /// Returns how many leading values of each vector decode may have set; the rest are
    /// zero.
    pub(crate) fn decode<const ZERO_EXTEND: bool>(
        &self,
        r: &mut LsbReader<'_>,
        codebooks: &[Codebook],
        half: usize,
        members: &[Member],
        spectra: &mut Spectra,
        scratch: &mut Scratch,
    ) -> usize {
        let mut clear = |from: usize| {
            for member in members {
                spectra.channel_mut(usize::from(member.channel))[from..half].fill(0.0);
            }
        };
        if !members.iter().any(|member| member.coded) {
            clear(0);
            return 0;
        }
        let count = members.len();
        if self.format == Format::Interleaved {
            // The spread of the interleaved vector sets the first `extent` values.
            let extent = self.reach(count * half).div_ceil(count).min(half);
            clear(extent);
            let vector = &mut scratch.interleaved[..count * half];
            vector[..extent * count].fill(0.0);
            self.decode_bundle::<ZERO_EXTEND>(
                r,
                codebooks,
                &mut Bundle::Interleaved(vector),
                &mut scratch.classes,
            );
            deinterleave(&vector[..extent * count], members, half, spectra);
            extent
        } else {
            clear(0);
            let mut bundle = Bundle::Planar {
                spectra,
                members,
                len: half,
            };
            self.decode_bundle::<ZERO_EXTEND>(r, codebooks, &mut bundle, &mut scratch.classes);
            self.reach(half)
        }
    }

    /// The first value and the number of partitions decode codes in a vector of `len`.
    fn coded(&self, len: usize) -> (usize, usize) {
        let begin = self.begin.min(len);
        (
            begin,
            self.end.min(len).saturating_sub(begin) / self.partition_size,
        )
    }

    /// The end of the values decode may set in a vector of `len`.
    fn reach(&self, len: usize) -> usize {
        let (begin, partitions) = self.coded(len);
        if partitions == 0 {
            return 0;
        }
        (begin + partitions * self.partition_size + self.overhang).min(len)
    }

    #[inline(always)]
    fn decode_bundle<const ZERO_EXTEND: bool>(
        &self,
        r: &mut LsbReader<'_>,
        codebooks: &[Codebook],
        vectors: &mut Bundle<'_>,
        classes: &mut [u8],
    ) {
        let (begin, partitions) = self.coded(vectors.get(0).len());
        if partitions == 0 {
            return;
        }
        let classbook = &codebooks[usize::from(self.classbook)];
        let per_word = classbook.dimensions();
        let count = vectors.count();
        // Setup allocates classifications for the largest bundle at the long block size.
        let Some(classes) = classes.get_mut(..count * partitions) else {
            return;
        };
        for pass in 0..self.passes {
            let mut start = 0;
            while start < partitions {
                let stop = (start + per_word).min(partitions);
                if pass == 0 {
                    for (j, rows) in classes.chunks_exact_mut(partitions).enumerate() {
                        if !vectors.coded(j) {
                            continue;
                        }
                        let Some(word) = classbook.scalar(r) else {
                            return;
                        };
                        if !ZERO_EXTEND && r.overrun() {
                            return;
                        }
                        self.unpack_classes(word, per_word, &mut rows[start..stop]);
                    }
                }
                for partition in start..stop {
                    let offset = begin + partition * self.partition_size;
                    for (j, row) in classes.chunks_exact(partitions).enumerate() {
                        if !vectors.coded(j) {
                            continue;
                        }
                        let Some(book) = self.books[usize::from(row[partition])][pass] else {
                            continue;
                        };
                        let book = &codebooks[usize::from(book)];
                        let out = &mut vectors.get(j)[offset..];
                        if !self.read_partition::<ZERO_EXTEND>(book, r, out) {
                            return;
                        }
                    }
                }
                start = stop;
            }
        }
    }

    /// The classifications of one codeword, most significant digit first, for the
    /// partitions still to read.
    fn unpack_classes(&self, mut word: u32, per_word: usize, slots: &mut [u8]) {
        let classifications = self.books.len() as u32;
        if classifications == 1 {
            slots.fill(0);
            return;
        }
        // At most 24 digits: `classifications^per_word` fits the classbook's entries.
        for digit in (0..per_word).rev() {
            let quotient = ((u64::from(word) * u64::from(self.reciprocal)) >> 32) as u32;
            if let Some(slot) = slots.get_mut(digit) {
                *slot = (word - quotient * classifications) as u8;
            }
            word = quotient;
        }
    }

    /// Adds one partition's VQ vectors to `out`, which starts at the partition and runs
    /// to the end of its vector. False if a codeword does not decode.
    #[inline]
    fn read_partition<const ZERO_EXTEND: bool>(
        &self,
        book: &Codebook,
        r: &mut LsbReader<'_>,
        out: &mut [f32],
    ) -> bool {
        let size = self.partition_size;
        let dimensions = book.dimensions();
        if self.format == Format::Strided {
            let step = size / dimensions;
            let out = &mut out[..size];
            let mut offset = 0;
            return book.vectors::<ZERO_EXTEND>(r, step, |vector| {
                for (slot, &value) in out[offset..].iter_mut().step_by(step).zip(vector) {
                    *slot += value;
                }
                offset += 1;
            });
        }
        // Without an overhang every book divides the partition: no remainder to compute.
        if self.overhang != 0 && !size.is_multiple_of(dimensions) {
            // A last vector that overhangs the partition spills into the next.
            let mut chunks = out.chunks_mut(dimensions).take(size.div_ceil(dimensions));
            return book
                .vectors::<ZERO_EXTEND>(r, chunks.len(), |vector| add(chunks.next(), vector));
        }
        let out = &mut out[..size];
        match dimensions {
            1 => add_vectors::<1, ZERO_EXTEND>(book, r, out),
            2 => add_vectors::<2, ZERO_EXTEND>(book, r, out),
            3 => add_vectors::<3, ZERO_EXTEND>(book, r, out),
            4 => add_vectors::<4, ZERO_EXTEND>(book, r, out),
            5 => add_vectors::<5, ZERO_EXTEND>(book, r, out),
            8 => add_vectors::<8, ZERO_EXTEND>(book, r, out),
            _ => {
                let mut chunks = out.chunks_exact_mut(dimensions);
                book.vectors::<ZERO_EXTEND>(r, chunks.len(), |vector| add(chunks.next(), vector))
            }
        }
    }
}

/// Adds `vector` to `chunk`, if there is one.
#[inline(always)]
fn add(chunk: Option<&mut [f32]>, vector: &[f32]) {
    for (slot, &value) in chunk.into_iter().flatten().zip(vector) {
        *slot += value;
    }
}

/// Adds consecutive VQ vectors of `book`, of `D` values each, over `out`. False if a
/// codeword does not decode.
#[inline(always)]
fn add_vectors<const D: usize, const ZERO_EXTEND: bool>(
    book: &Codebook,
    r: &mut LsbReader<'_>,
    out: &mut [f32],
) -> bool {
    let mut chunks = out.chunks_exact_mut(D);
    book.vectors::<ZERO_EXTEND>(r, chunks.len(), |vector| {
        // Both the chunk width and the vector dimension are D.
        if let (Some(chunk), Ok(vector)) = (chunks.next(), <&[f32; D]>::try_from(vector)) {
            for (slot, &value) in chunk.iter_mut().zip(vector) {
                *slot += value;
            }
        }
    })
}

/// Spreads type 2's interleaved vector over the members' spectra.
fn deinterleave(vector: &[f32], members: &[Member], half: usize, spectra: &mut Spectra) {
    match members.len() {
        2 => spread::<2>(vector, members, half, spectra),
        3 => spread::<3>(vector, members, half, spectra),
        4 => spread::<4>(vector, members, half, spectra),
        5 => spread::<5>(vector, members, half, spectra),
        6 => spread::<6>(vector, members, half, spectra),
        7 => spread::<7>(vector, members, half, spectra),
        8 => spread::<8>(vector, members, half, spectra),
        count => {
            for (j, member) in members.iter().enumerate() {
                let channel = &mut spectra.channel_mut(usize::from(member.channel))[..half];
                for (out, frame) in channel.iter_mut().zip(vector.chunks_exact(count)) {
                    *out = frame[j];
                }
            }
        }
    }
}

/// [`deinterleave`] for `C` members, frame by frame.
fn spread<const C: usize>(vector: &[f32], members: &[Member], half: usize, spectra: &mut Spectra) {
    let channels: [usize; C] = core::array::from_fn(|j| usize::from(members[j].channel));
    // The mapping assigns each channel to exactly one position in its submap.
    let Some(mut channels) = spectra.disjoint_mut(channels) else {
        return;
    };
    for (i, frame) in vector.chunks_exact(C).take(half).enumerate() {
        for (channel, &value) in channels.iter_mut().zip(frame) {
            channel[i] = value;
        }
    }
}

/// Working storage of residue decode, sized at setup.
#[derive(Debug)]
pub(crate) struct Scratch {
    /// Type 2's interleaved vector.
    pub(crate) interleaved: BudgetVec<f32>,
    /// Classification of each partition of each vector.
    pub(crate) classes: BudgetVec<u8>,
}
