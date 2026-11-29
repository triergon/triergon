//! Trace projections available with the `reference-trace` feature.
//!
//! [`Colour::trace_fields`](crate::colour::Colour::trace_fields) encodes a track's
//! colour properties, content light level and mastering display metadata in the
//! colour trace's 32 integer fields.

pub use crate::reader::blocking::seek_initial_trim;

/// The reader's zlib decoding of one complete stream.
pub mod zlib {
    pub use crate::zlib::{InflateLimits, decompress};
}
