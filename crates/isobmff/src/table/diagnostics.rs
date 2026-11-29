use triergon_core::Error;

/// The timing table a [`RunCoverage`] describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunKind {
    /// Decode deltas (`stts`).
    Decode,
    /// Composition offsets (`ctts`).
    Composition,
}
/// How far one timing table's runs overrun the sample count. The raw table, unused runs
/// included, is retained independently of the reported coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunCoverage {
    /// The table that overruns.
    pub kind: RunKind,
    pub(crate) first_excess_row: u32,
    /// Absolute file offset of the `sample_count` field of the first row whose run passes
    /// the sample count.
    pub count_field_start: u64,
    /// Absolute file offset just past that 4-byte field.
    pub count_field_end: u64,
    /// Samples all runs of the table cover together.
    pub declared_samples: u64,
    /// Samples the sample sizes declare; the runs are read up to this count.
    pub bounded_samples: u64,
    /// `declared_samples` minus `bounded_samples`; never zero.
    pub surplus_samples: u64,
    pub(crate) strict_error: Error,
}
/// The first `stss` entry strict parsing rejects: one not after the entry before it, or
/// past the last sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncDiagnostic {
    /// 0-based row of the entry in `stss`.
    pub first_bad_row: u32,
    /// The entry's stated 1-based sample number.
    pub source_value: u32,
    pub(crate) field_start: u64,
    pub(crate) field_end: u64,
    pub(crate) strict_error: Error,
}

/// The zero description index in the first `stsc` row and the replacement used to
/// read the first chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitialDescriptionDiagnostic {
    /// Absolute file offset of the row's `sample_description_index` field.
    pub field_start: u64,
    /// Absolute file offset just past that 4-byte field.
    pub field_end: u64,
    /// The stated index; always 0.
    pub raw_description: u32,
    /// `samples_per_chunk` declared by the first row.
    pub declared_first_chunk_samples: u32,
    /// `samples_per_chunk` of the second row, used to read the first chunk.
    pub observed_first_chunk_samples: u32,
    /// 1-based replacement description index for the samples; always 1.
    pub demux_catalogue_entry: u32,
    pub(crate) strict_error: Error,
}
