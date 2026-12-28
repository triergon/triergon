//! Matroska Colour and static HDR source facts (RFC 9559 §5.1.4.1.28).
//! No decoder, display policy or native library belongs in this module.
pub(crate) mod parse;

pub(crate) use crate::ids::COLOUR;

/// All ten source floats as written, without rational quantization or filling absent
/// fields. Values outside the schema's ranges (chromaticity 0 to 1, luminance at least
/// 0) are reported, not refused.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MasteringMetadata {
    /// CIE xy coordinates in R, G, B, white-point order.
    pub chromaticity: [Option<f64>; 8],
    /// LuminanceMax: peak mastering display luminance in cd/m².
    pub luminance_max: Option<f64>,
    /// LuminanceMin: minimum mastering display luminance in cd/m².
    pub luminance_min: Option<f64>,
}

/// Numeric colour identifiers stay numeric, including future registry values.
/// Defaults apply only to elements for which the Matroska schema defines them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Colour {
    /// MatrixCoefficients code point (ITU-T H.273); 2 (unspecified) when absent or empty.
    pub matrix_coefficients: u64,
    /// BitsPerChannel per colour component; 0 (unspecified) when absent.
    pub bits_per_channel: u64,
    /// ChromaSubsamplingHorz and ChromaSubsamplingVert: pixels removed from Cr and Cb
    /// per pixel kept, in horizontal, vertical order; `None` when absent.
    pub chroma_subsampling: [Option<u64>; 2],
    /// CbSubsamplingHorz and CbSubsamplingVert: pixels removed from Cb on top of the
    /// chroma subsampling, in horizontal, vertical order; `None` when absent.
    pub cb_subsampling: [Option<u64>; 2],
    /// ChromaSitingHorz and ChromaSitingVert in horizontal, vertical order: 0
    /// unspecified (the default), 1 collocated, 2 half.
    pub chroma_siting: [u64; 2],
    /// Range: 0 unspecified (the default), 1 broadcast, 2 full, 3 defined by the
    /// matrix and transfer characteristics.
    pub range: u64,
    /// TransferCharacteristics code point (ITU-T H.273); 2 (unspecified) when absent or empty.
    pub transfer_characteristics: u64,
    /// Primaries code point (ITU-T H.273); 2 (unspecified) when absent or empty.
    pub primaries: u64,
    /// MaxCLL: maximum content light level in cd/m², `None` when absent.
    pub max_cll: Option<u64>,
    /// MaxFALL: maximum frame-average light level in cd/m², `None` when absent.
    pub max_fall: Option<u64>,
    /// The MasteringMetadata child, `None` when absent.
    pub mastering: Option<MasteringMetadata>,
}

impl Default for Colour {
    fn default() -> Self {
        Self {
            matrix_coefficients: 2,
            bits_per_channel: 0,
            chroma_subsampling: [None; 2],
            cb_subsampling: [None; 2],
            chroma_siting: [0; 2],
            range: 0,
            transfer_characteristics: 2,
            primaries: 2,
            max_cll: None,
            max_fall: None,
            mastering: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Result;
    use crate::ebml_kit::element as e;
    use crate::step::ParseStep;
    use std::sync::atomic::AtomicBool;
    use triergon_core::WorkBudget;
    /// Run the typed Colour job over one Colour element payload.
    fn parse(data: &[u8]) -> Result<Colour> {
        let pool = triergon_core::Budget::new(1 << 20)?;
        let source = crate::storage::SharedBytes::try_from_vec(&pool, data.to_vec())?;
        let mut job = parse::ColourJob::new(source, 0..data.len());
        loop {
            match job.step(&mut WorkBudget::new(u64::MAX), &AtomicBool::new(false))? {
                ParseStep::Event(colour) => return Ok(colour),
                ParseStep::Yield => continue,
                other => panic!("unexpected colour step {other:?}"),
            }
        }
    }
    #[test]
    fn defaults_zero_widths_future_values_and_source_precision() {
        let data = [
            e(0x55b1, &[]),
            e(0x55ba, &[]),
            e(0x55bb, &[]),
            e(0x55b2, &[12]),
            e(0x55b3, &[1]),
            e(0x55bc, &[0]),
            e(
                0x55d0,
                &[e(0x55d1, &0.68_f32.to_be_bytes()), e(0x55da, &[])].concat(),
            ),
        ]
        .concat();
        let c = parse(&data).unwrap();
        assert_eq!(c.matrix_coefficients, 2);
        assert_eq!(c.transfer_characteristics, 2);
        assert_eq!(c.primaries, 2);
        assert_eq!(c.bits_per_channel, 12);
        assert_eq!(c.chroma_subsampling, [Some(1), None]);
        assert_eq!(c.max_cll, Some(0));
        assert_eq!(c.max_fall, None);
        let m = c.mastering.unwrap();
        assert_eq!(m.chromaticity[0], Some(f64::from(0.68_f32)));
        assert_ne!(m.chromaticity[0], Some(0.68));
        assert_eq!(m.luminance_min, Some(0.));
        assert_eq!(m.luminance_max, None);
        let c = parse(&e(0x55bb, &u64::MAX.to_be_bytes())).unwrap();
        assert_eq!(c.primaries, u64::MAX);
        #[cfg(feature = "reference-trace")]
        assert!(c.trace_fields().is_err());
    }
    #[test]
    fn malformed_widths_and_elements_fail() {
        for data in [
            e(0x55b1, &[0; 9]),
            e(0x55d0, &e(0x55d1, &[1, 2, 3])),
            vec![0x55, 0xb1, 0x82, 0],
        ] {
            assert!(parse(&data).is_err(), "{data:?}");
        }
    }
    #[test]
    fn repeated_children_keep_the_first_and_values_are_reported_as_written() {
        let c = parse(&[e(0x55b1, &[1]), e(0x55b1, &[2])].concat()).unwrap();
        assert_eq!(c.matrix_coefficients, 1);
        let mastering = |luminance: f64| e(0x55d0, &e(0x55d9, &luminance.to_be_bytes()));
        let c = parse(&[mastering(5.), mastering(7.)].concat()).unwrap();
        assert_eq!(c.mastering.unwrap().luminance_max, Some(5.));
        let c = parse(&e(
            0x55d0,
            &[e(0x55d1, &[]), e(0x55d1, &0.5_f64.to_be_bytes())].concat(),
        ))
        .unwrap();
        assert_eq!(c.mastering.unwrap().chromaticity[0], Some(0.));
        for (id, value) in [
            (0x55d1, 1.0001),
            (0x55d1, -1.),
            (0x55d9, f64::INFINITY),
            (0x55da, f64::NEG_INFINITY),
            (0x55d9, f64::MAX),
            (0x55da, f64::NAN),
        ] {
            let m = parse(&e(0x55d0, &e(id, &value.to_be_bytes())))
                .unwrap()
                .mastering
                .unwrap();
            let read = match id {
                0x55d1 => m.chromaticity[0],
                0x55d9 => m.luminance_max,
                _ => m.luminance_min,
            };
            assert_eq!(read.map(f64::to_bits), Some(value.to_bits()), "{id:x}");
        }
    }
}
