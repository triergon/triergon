use std::fmt;
use triergon_pixel::MacroblockGeometry;

/// The result of building an encoder or coding a picture.
pub type Result<T> = std::result::Result<T, EncodeError>;

/// Why an encoder refused a configuration or a picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// `bit_rate` is zero, or `max_rate` is zero or above the 104,856,800 bit/s the
    /// sequence header's bit_rate field states as a rate; carries the refused rate in
    /// bit/s.
    BitRate(u32),
    /// `vbv_bits` is zero, cannot hold one picture at the average bit rate, or exceeds
    /// the sequence header's 16,760,832-bit limit. Carries the refused size in bits.
    VbvBuffer(u32),
    /// `gop` is zero: an intra period holds at least one picture.
    Gop(u32),
    /// The input picture's geometry differs from the configured one.
    PictureGeometry {
        /// The configured geometry.
        expected: MacroblockGeometry,
        /// The input picture's geometry.
        actual: MacroblockGeometry,
    },
    /// Storage the encoder needs does not fit its budget: a limit when it is built,
    /// backpressure before a picture is coded. The picture size bound reports through
    /// this variant too, as an overflow or a policy error; no accepted configuration
    /// reaches either.
    Budget(triergon_core::Error),
}

impl From<triergon_core::Error> for EncodeError {
    fn from(error: triergon_core::Error) -> Self {
        EncodeError::Budget(error)
    }
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::BitRate(bps) => write!(f, "unsupported bit rate {bps} bps"),
            EncodeError::VbvBuffer(bits) => write!(f, "unsupported VBV buffer size {bits} bits"),
            EncodeError::Gop(g) => write!(f, "unsupported intra period {g}"),
            EncodeError::PictureGeometry { expected, actual } => write!(
                f,
                "picture geometry {}x{} does not match {}x{}",
                actual.width(),
                actual.height(),
                expected.width(),
                expected.height()
            ),
            EncodeError::Budget(error) => write!(f, "storage budget: {error}"),
        }
    }
}

impl std::error::Error for EncodeError {}
