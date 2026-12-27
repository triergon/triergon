//! A four-byte-start-code AVC feed, over complete length-prefixed samples.
use crate::nal::annexb::{START_CODE, SampleScan, add_nal_bytes, sample_nals};
use crate::{
    BuildStep,
    avc::{AvcConfigArrayKind, AvcConfigNal, AvcConfiguration, PPS, SPS},
    nal::Codec,
};
use std::sync::atomic::AtomicBool;
use triergon_core::{Error, Result, WorkBudget};

/// `nal_unit_type` of a sequence parameter set extension.
const SPS_EXTENSION: u8 = 13;

/// Holds one bounded record. A random-access feed uses its SPS and PPS arrays.
#[derive(Debug)]
pub struct AvcAnnexBConfig {
    record: AvcConfiguration,
    parameter_bytes: usize,
}

impl AvcAnnexBConfig {
    /// Prepares `record` for [`AvcAnnexBJob`]: samples have NAL length fields of the
    /// width it declares, and an IDR access unit starts with its SPS and PPS NAL units.
    /// Fails when a NAL unit is not of the type its array holds (ISO/IEC 14496-15
    /// §5.3.3.1: 7, 8 and 13), or the Annex B size of the SPS and PPS overflows `usize`.
    pub fn new(record: AvcConfiguration) -> Result<Self> {
        let mut parameter_bytes = 0usize;
        for nal in record.nals() {
            let held = match nal.array_kind() {
                AvcConfigArrayKind::Sequence => SPS,
                AvcConfigArrayKind::Picture => PPS,
                AvcConfigArrayKind::SequenceExtension => SPS_EXTENSION,
            };
            if nal.header().nal_unit_type() != held {
                return Err(Error::Invalid("avcC parameter-set declaration"));
            }
            if parameter_set(&nal) {
                parameter_bytes = add_nal_bytes(parameter_bytes, nal.source_bytes().len())?;
            }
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
        let parameters = self
            .idr
            .then_some(self.config)
            .into_iter()
            .flat_map(|config| {
                config
                    .record
                    .nals()
                    .filter(parameter_set)
                    .map(|nal| nal.source_bytes())
            });
        parameters
            .chain(self.source_nals())
            .flat_map(|nal| [START_CODE.as_slice(), nal])
    }

    /// The configuration the job was created with.
    pub fn configuration(&self) -> &AvcAnnexBConfig {
        self.config
    }

    /// The sample's NAL units without their length fields, in sample order.
    pub fn source_nals(&self) -> impl Iterator<Item = &[u8]> {
        sample_nals(self.sample, self.config.record.sample_length_size())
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
        Ok(self
            .scan
            .step(Codec::Avc, width, self.config.parameter_bytes, work, cancel)?
            .map(|(idr, bytes)| AvcAnnexBAccessUnit {
                config: self.config,
                sample: self.sample,
                idr,
                bytes,
            }))
    }
}
