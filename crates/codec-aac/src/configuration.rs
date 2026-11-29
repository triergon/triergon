//! Construction from the complete AudioSpecificConfig of a raw AAC track.

use crate::{RawLcConfig, RawLcDecoder, compat::ffmpeg::layout::Policy};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Bytes, Error, Result, blocking::SINGLE_SOURCE};
use triergon_framing::{
    aac::{AacAscParser, AacConfigLimits, AacSource},
    run_build,
};

impl RawLcDecoder {
    /// Creates a decoder for a complete AAC-LC AudioSpecificConfig of at most
    /// 4096 bytes, charging parsing and decoder storage to `budget`.
    /// `layout` selects the speaker mapping for fixed channel configurations.
    /// A program configuration supplies its own channel mapping.
    ///
    /// # Errors
    ///
    /// Refuses malformed or unsupported configuration, including 960-sample
    /// frames, explicit sampling rates, SBR/PS and unaligned program
    /// configurations. Reports refused storage from the shared pool.
    pub fn from_audio_specific_config_in(
        configuration: &[u8],
        layout: Policy,
        budget: &Budget,
    ) -> Result<Self> {
        let limits = AacConfigLimits {
            maximum_record_bytes: 4096,
            maximum_pce_elements: 64,
            maximum_comment_bytes: 255,
        };
        if configuration.len() > limits.maximum_record_bytes {
            return Err(Error::Limit {
                requested: configuration.len(),
                maximum: limits.maximum_record_bytes,
            });
        }
        let mut parser = AacAscParser::new(
            budget,
            AacSource {
                source: SINGLE_SOURCE,
                generation: 0,
                offset: 0,
            },
            Bytes::copy_from_slice(budget, configuration)?,
            limits,
        )?;
        let cancel = AtomicBool::new(false);
        let parsed = run_build(|work| parser.step(work, &cancel))?
            .ok_or(Error::Invalid("incomplete AAC AudioSpecificConfig"))?;
        let facts = parsed.facts();

        if facts.outer_object_type.code != 2
            || facts.core_object_type.code != 2
            || facts.core_frequency.explicit_hz.is_some()
            || facts.ga.frame_length_flag
            || facts.ga.core_coder_delay.is_some()
            || facts.ga.extension_flag3 == Some(true)
            || facts.sbr.is_present()
            || facts.ps.is_present()
        {
            return Err(Error::Unsupported("raw AAC-LC configuration"));
        }
        let frequency_index = facts.core_frequency.index;
        if let Some(program) = parsed.program_config() {
            let bits = program.facts().source_bits;
            if !bits.start_bit.is_multiple_of(8) || !bits.bit_count.is_multiple_of(8) {
                return Err(Error::Unsupported(
                    "unaligned raw AAC program configuration",
                ));
            }
            let start = bits.start_bit / 8;
            let end = start + bits.bit_count / 8;
            let source = parsed
                .source_bytes()
                .as_ref()
                .get(start..end)
                .ok_or(Error::Invalid("raw AAC program extent"))?;
            Ok(Self::with_program_config_in(
                frequency_index,
                source,
                budget,
            )?)
        } else {
            let channel_configuration = facts.channel_configuration;
            drop(parsed);
            Ok(Self::with_layout_in(
                RawLcConfig {
                    frequency_index,
                    channel_configuration,
                },
                layout,
                budget,
            )?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_aac_releases_configuration_before_allocating_decoder_state() {
        let wide = Budget::new(4 << 20).unwrap();
        let decoder = RawLcDecoder::new_in(
            RawLcConfig {
                frequency_index: 4,
                channel_configuration: 2,
            },
            &wide,
        )
        .unwrap();
        let storage = wide.used();
        drop(decoder);
        let exact = Budget::new(storage).unwrap();
        RawLcDecoder::from_audio_specific_config_in(&[0x12, 0x10], Policy::Specification, &exact)
            .unwrap();
    }

    #[test]
    fn raw_lc_refuses_a_960_sample_configuration() {
        let budget = Budget::new(4 << 20).unwrap();
        let result = RawLcDecoder::from_audio_specific_config_in(
            &[0x12, 0x14],
            Policy::Specification,
            &budget,
        );
        assert_eq!(
            result.unwrap_err(),
            Error::Unsupported("raw AAC-LC configuration")
        );
    }
}
