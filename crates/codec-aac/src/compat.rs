//! Optional AAC decoding policies.

/// Output conventions of the FFmpeg 9.0.2 AAC decoder.
pub mod ffmpeg {
    /// Access-unit, layout and recovery conventions for AAC.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Policy {
        /// Uses the standard channel mappings and leaves priming to the container.
        #[default]
        Specification,
        /// Selects the reference mappings, priming signatures and extension recovery.
        Reference,
    }

    /// Handling of in-band delay signatures when a container provides priming.
    pub mod priming {
        /// Source of leading PCM discard for ADTS.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub enum Policy {
            /// Apply the default delay signalled by a recognised encoder signature.
            #[default]
            EncoderSignature,
            /// Leave leading discard to the caller's container edit.
            Container,
        }
    }

    /// Recovery choices for damaged spectral band replication and Parametric Stereo.
    pub mod extensions {
        /// How to handle damaged extension data while keeping the core audio.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        #[repr(u8)]
        pub enum Policy {
            /// Use the last coded envelope and fill missing differential references with zero.
            /// Disable phase rotation after an invalid PS payload, and reset the carried
            /// high-band limits and envelope border on a frame without SBR.
            #[default]
            Conceal,
            /// Read differential references by envelope index. Retain the phase enable bit
            /// after damaged PS and the carried high-band limits and border without SBR.
            Reference,
        }
    }

    /// Channel mappings for fixed AAC-LC access units.
    ///
    /// `ConventionalSurround` uses the reference speaker mapping for packets with an
    /// explicit AudioSpecificConfig.
    pub mod layout {
        /// How to interpret the fixed channel configuration of a raw access unit.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub enum Policy {
            /// Speaker assignments in ISO/IEC 14496-3 Table 1.19.
            #[default]
            Specification,
            /// Use the back pair in configurations 5, 6, 11 and 14. Interpret
            /// configuration 7 as the conventional 7.1 back layout.
            ConventionalSurround,
        }
    }
}
