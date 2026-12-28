//! The differential harness: run the same operation through a Triergon worker
//! and a reference worker (FFmpeg or FreeType), compare canonical output, and grade the
//! results against the feature contract. Failures are recorded, never dropped.

pub mod acceptance;
pub(crate) mod bounds;
pub mod build;
pub(crate) mod comparison;
pub mod diff;
pub mod features;
pub(crate) mod fold_refusal;
pub mod gate_build;
pub mod grade;
pub mod link_corpus;
pub mod link_order;
pub mod link_training;
pub mod linux;
#[cfg(test)]
mod linux_tests;
pub mod manifest;
pub mod measured;
pub mod memory;
pub mod oracle;
pub mod oracle_compare;
pub mod parity;
pub mod policy;
pub mod preflight;
pub mod provenance;
pub(crate) mod record;
pub mod registry;
pub mod report;
pub mod reuse;
pub mod screen;
#[cfg(test)]
mod tests;
pub mod timing;
pub(crate) mod validation;
pub mod vectors;
pub(crate) mod view_corpus;
pub mod worker;
