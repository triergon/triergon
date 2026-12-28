#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(
    missing_docs,
    missing_debug_implementations,
    unreachable_pub,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used
)]

// Unit and integration tests share fixtures that import this crate by name.
#[cfg(test)]
extern crate self as triergon_shape;

pub mod bidi;
mod buffer;
mod cff;
mod cmap;
pub mod compat;
mod face;
mod fallback;
mod language;
mod metrics;
mod normalize;
mod ot;
mod plan;
mod props;
mod shape;
mod shapers;
mod tag;
pub mod unicode;
mod work;

pub use buffer::{Buffer, Glyph, Position};
pub use face::Face;
pub use language::Language;
pub use metrics::{Extents, Metrics, OtMetrics, Scale};
pub use plan::{Feature, Plan};
pub use shape::shape;
pub use tag::{Direction, Script, Tag};
pub use work::Limits;
