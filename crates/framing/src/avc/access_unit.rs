//! A four-byte-start-code AVC feed, over complete length-prefixed samples.
use crate::nal::annexb::{START_CODE, SampleScan, add_nal_bytes};
use crate::{
    BuildStep,
    avc::{AvcConfigArrayKind, AvcConfigNal, AvcConfiguration},
    nal::{Codec, split_length_prefixed},
};
use std::sync::atomic::AtomicBool;
use triergon_core::{Result, WorkBudget};

/// Holds one bounded record. A random-access feed uses its SPS and PPS arrays.
#[derive(Debug)]
pub struct AvcAnnexBConfig {
    record: AvcConfiguration,
    parameter_bytes: usize,
}

impl AvcAnnexBConfig {
    /// Prepares `record` for [`AvcAnnexBJob`]: samples have NAL length fields of the
    /// width it declares, and an IDR access unit starts with its SPS and PPS NAL units.
    /// Fails when the Annex B size of those parameter sets overflows `usize`.
    pub fn new(record: AvcConfiguration) -> Result<Self> {
        let mut parameter_bytes = 0usize;
        for nal in record.nals().filter(parameter_set) {
            parameter_bytes = add_nal_bytes(parameter_bytes, nal.source_bytes().len())?;
        }
        Ok(Self {
            record,
            parameter_bytes,
        })
    }

    /// The record given to [`Self::new`].
    pub fn record(&self) -> &AvcConfiguration {
        &self.record
    }
}

fn parameter_set(nal: &AvcConfigNal<'_>) -> bool {
    matches!(
        nal.array_kind(),
        AvcConfigArrayKind::Sequence | AvcConfigArrayKind::Picture
    )
}

/// The bounds of one sample's conversion to an Annex B access unit. Each must be above 0.
#[derive(Clone, Copy, Debug)]
pub struct AvcAnnexBLimits {
    /// Largest sample accepted, in bytes.
    pub maximum_packet_bytes: usize,
    /// Largest access unit produced, in bytes, counting its start codes and the
    /// parameter sets put before a random access point.
    pub maximum_output_bytes: usize,
    /// Most NAL units in one sample.
    pub maximum_nals: usize,
}

/// A complete feed view. Parameter sets precede an IDR access unit and every
/// NAL keeps its original bytes. The container's key flag is a separate fact.
#[derive(Debug)]
pub struct AvcAnnexBAccessUnit<'a> {
    config: &'a AvcAnnexBConfig,
    sample: &'a [u8],
    idr: bool,
    bytes: usize,
}

impl AvcAnnexBAccessUnit<'_> {
    /// Whether the sample holds a NAL unit of type 5, a slice of an IDR picture.
    pub const fn is_idr(&self) -> bool {
        self.idr
    }

    /// Total length of [`Self::segments`] in bytes.
    pub const fn byte_len(&self) -> usize {
        self.bytes
    }

    /// The access unit as Annex B, in pieces to write one after another: a
    /// four-byte start code and then a NAL unit, for the record's SPS and PPS NAL
    /// units when [`Self::is_idr`] and then for each NAL unit of the sample.
    /// Iterating rereads only the length fields; it allocates and copies nothing.
    #[inline]
    pub fn segments(&self) -> impl Iterator<Item = &[u8]> {
        AnnexBSegments {
            configuration: self.idr.then_some(&self.config.record),
            parameter_index: 0,
            sample: self.sample,
            length_width: usize::from(self.config.record.sample_length_size().bytes()),
            pending_payload: None,
        }
    }

    /// The configuration the job was created with.
    pub fn configuration(&self) -> &AvcAnnexBConfig {
        self.config
    }

    /// The sample's NAL units without their length fields, in sample order.
    pub fn source_nals(&self) -> impl Iterator<Item = &[u8]> {
        let width = usize::from(self.config.record.sample_length_size().bytes());
        let mut rest = self.sample;
        std::iter::from_fn(move || {
            let (nal, tail) = split_length_prefixed(rest, width)?;
            rest = tail;
            Some(nal)
        })
    }
}

struct AnnexBSegments<'a> {
    configuration: Option<&'a AvcConfiguration>,
    parameter_index: usize,
    sample: &'a [u8],
    length_width: usize,
    pending_payload: Option<&'a [u8]>,
}

impl<'a> AnnexBSegments<'a> {
    fn next_parameter_set(&mut self) -> Option<&'a [u8]> {
        let record = self.configuration?;
        while let Some(nal) = record.nal(self.parameter_index) {
            self.parameter_index += 1;
            if parameter_set(&nal) {
                return Some(nal.source_bytes());
            }
        }
        self.configuration = None;
        None
    }
}

impl<'a> Iterator for AnnexBSegments<'a> {
    type Item = &'a [u8];

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if let Some(payload) = self.pending_payload.take() {
            return Some(payload);
        }
        let payload = if let Some(nal) = self.next_parameter_set() {
            nal
        } else {
            let (nal, tail) = split_length_prefixed(self.sample, self.length_width)?;
            self.sample = tail;
            nal
        };
        self.pending_payload = Some(payload);
        Some(&START_CODE)
    }
}

/// Converts one complete length-prefixed sample to an [`AvcAnnexBAccessUnit`]. It
/// checks every length field and NAL header of the sample and copies nothing.
#[derive(Debug)]
pub struct AvcAnnexBJob<'a> {
    config: &'a AvcAnnexBConfig,
    sample: &'a [u8],
    scan: SampleScan<'a>,
}

impl<'a> AvcAnnexBJob<'a> {
    /// Starts the conversion of `sample`, whose NAL units each follow a length field of
    /// the width the record of `config` declares. Fails when a limit is zero, or the
    /// sample is empty or longer than `limits.maximum_packet_bytes`.
    pub fn new(
        config: &'a AvcAnnexBConfig,
        sample: &'a [u8],
        limits: AvcAnnexBLimits,
    ) -> Result<Self> {
        Ok(Self {
            config,
            sample,
            scan: SampleScan::new(sample, limits, Codec::Avc)?,
        })
    }

    /// Advances by at most the units in `work`, one per length field and NAL header,
    /// and returns the access unit once the whole sample is checked.
    ///
    /// Fails when `cancel` is set, a length field or NAL unit runs past the end of the
    /// sample, a NAL unit is empty or has `forbidden_zero_bit` set, or a limit is
    /// exceeded. Every later call returns the same error.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<AvcAnnexBAccessUnit<'a>>> {
        let width = usize::from(self.config.record.sample_length_size().bytes());
        Ok(
            match self
                .scan
                .step(Codec::Avc, width, self.config.parameter_bytes, work, cancel)?
            {
                BuildStep::Ready((idr, bytes)) => BuildStep::Ready(AvcAnnexBAccessUnit {
                    config: self.config,
                    sample: self.sample,
                    idr,
                    bytes,
                }),
                BuildStep::Yield => BuildStep::Yield,
                BuildStep::Complete => BuildStep::Complete,
            },
        )
    }
}
