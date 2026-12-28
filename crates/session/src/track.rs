//! Decoding the packets of one container audio track.
use triergon_codec::{AudioDecoder, AudioFrame, Budget, Decoded, DynAudioDecoder};
use triergon_core::container::{PacketInfo, TrackInfo};
use triergon_core::{BudgetVec, Error};

use crate::compat::aac::Policy;
use crate::discard::decode_discarding;
use crate::{AudioCodec, Discard, audio_codec, audio_configuration, audio_decoder_in};

/// The decoder of one container audio track. It chooses the decoder from the track's
/// codec and configuration, and drops the decoded samples each packet's container marks
/// for discarding ([`Discard`]), and at least the decoder's own start delay
/// ([`AudioDecoder::delay`]) at the start of the stream.
pub struct TrackDecoder {
    codec: AudioCodec,
    decoder: Box<DynAudioDecoder>,
    /// Samples of the decoder's start delay not discarded yet.
    delay: usize,
}

impl core::fmt::Debug for TrackDecoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TrackDecoder")
            .field("codec", &self.codec)
            .finish_non_exhaustive()
    }
}

impl TrackDecoder {
    /// The capacity of the pool [`TrackDecoder::new`] creates, equal to the default
    /// limit for AAC and Vorbis. Use [`Self::new_in`] with a larger pool as needed.
    pub const DEFAULT_STORAGE_BYTES: usize = 32 << 20;

    /// The decoder for `track`. AAC uses raw LC packets when the track supplies an
    /// AudioSpecificConfig, and ADTS otherwise. Unsupported codecs and invalid or
    /// unsupported configurations are refused.
    pub fn new(track: &dyn TrackInfo) -> Result<TrackDecoder, Error> {
        Self::new_in(track, &Budget::new(Self::DEFAULT_STORAGE_BYTES)?)
    }

    /// [`TrackDecoder::new`] charging the configuration and the decoder to `budget`.
    pub fn new_in(track: &dyn TrackInfo, budget: &Budget) -> Result<TrackDecoder, Error> {
        let codec = audio_codec(track.codec()).ok_or(Error::Unsupported("track codec"))?;
        let source = track.configuration();
        if codec == AudioCodec::Aac && !source.is_empty() {
            return Self::aac_access_units_in(source, budget);
        }
        let mut configuration = BudgetVec::new(budget);
        audio_configuration(codec, source, &mut configuration)?;
        let decoder = audio_decoder_in(codec, &configuration, budget)?;
        Ok(TrackDecoder {
            codec,
            delay: decoder.delay(),
            decoder,
        })
    }

    /// Decode raw AAC-LC from the selected sample description's AudioSpecificConfig.
    /// Use this when the packet's sample description differs from the track's
    /// default configuration. Use [`Self::new_in`] for ADTS packets.
    pub fn aac_access_units_in(configuration: &[u8], budget: &Budget) -> Result<Self, Error> {
        Self::aac_access_units_with_layout_in(configuration, Policy::Specification, budget)
    }

    /// Decode configured AAC-LC with a speaker mapping for fixed layouts.
    /// An explicit program layout uses the element tags in AudioSpecificConfig.
    pub fn aac_access_units_with_layout_in(
        configuration: &[u8],
        layout: Policy,
        budget: &Budget,
    ) -> Result<Self, Error> {
        let decoder = triergon_codec_aac::RawLcDecoder::from_audio_specific_config_in(
            configuration,
            layout,
            budget,
        )?
        .boxed();
        Ok(Self {
            codec: AudioCodec::Aac,
            delay: decoder.delay(),
            decoder,
        })
    }

    /// The codec being decoded.
    pub fn codec(&self) -> AudioCodec {
        self.codec
    }

    /// Replace `out` with the presented output of `packet` and return the access
    /// unit's report, even when trimming removes all its samples.
    pub fn decode(
        &mut self,
        packet: &impl PacketInfo,
        out: &mut AudioFrame,
    ) -> Result<Decoded, Error> {
        decode_discarding(
            self.decoder.as_mut(),
            packet.payload(),
            out,
            &mut self.delay,
            || Discard::of(packet),
        )
        .map(|(decoded, _)| decoded)
    }

    /// End of stream: replace `out` with the samples the decoder still holds back.
    pub fn flush(&mut self, out: &mut AudioFrame) -> Result<(), Error> {
        self.decoder.flush(out)
    }

    /// Discontinuity: drop the decoder's signal history.
    pub fn reset(&mut self) {
        self.decoder.reset();
    }

    /// The decoder, for a session that paces it ([`crate::AudioSession::load`]).
    pub fn into_decoder(self) -> Box<DynAudioDecoder> {
        self.decoder
    }
}
