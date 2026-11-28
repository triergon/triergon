//! One capture session: RGBA in, MPEG-1-in-TS bytes out.

use crate::{CaptureError, Result, SinkError};
use triergon_codec_mpeg1::{EncodedPicture, Encoder, EncoderConfig, FrameRate};
use triergon_mpegts::mux::{MuxConfig, Muxer};
#[cfg(feature = "reference-trace")]
use triergon_pixel::PictureView;
use triergon_pixel::{CodedPicture, Converter, MacroblockGeometry, Orientation};

/// Receives each frame's complete transport stream bytes.
pub trait Sink {
    /// Takes all of one frame's bytes.
    ///
    /// # Errors
    ///
    /// Returns [`SinkError`] if the bytes were refused or only partly written.
    /// The error closes the session.
    fn send(&mut self, bytes: &[u8]) -> std::result::Result<(), SinkError>;
}

impl Sink for Vec<u8> {
    /// Appends the bytes; never refuses.
    fn send(&mut self, bytes: &[u8]) -> std::result::Result<(), SinkError> {
        self.extend_from_slice(bytes);
        Ok(())
    }
}

/// The parameters of a capture session. [`Session::open`] refuses values outside
/// the ranges given here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionConfig {
    /// Frame width in pixels: even, 2 to 4094.
    pub width: u32,
    /// Frame height in pixels: even, 2 to 4094.
    pub height: u32,
    /// Average video rate in bit/s, as [`EncoderConfig::bit_rate`].
    pub bit_rate: u32,
    /// VBV fill rate in bit/s, as [`EncoderConfig::max_rate`].
    pub max_rate: u32,
    /// VBV buffer size in bits, as [`EncoderConfig::vbv_bits`].
    pub vbv_bits: u32,
    /// Intra period in frames, as [`EncoderConfig::gop`].
    pub gop: u32,
    /// Picture rate for the coded sequence and transport timestamps.
    pub frame_rate: FrameRate,
    /// The stream's program, PIDs and service description.
    pub mux: MuxConfig,
}

impl SessionConfig {
    /// A configuration with a fill rate of `bit_rate`·7/5 (saturating at
    /// `u32::MAX`), a buffer of `bit_rate`/7 bits, an intra period of 30
    /// pictures and the default multiplex.
    pub fn new(width: u32, height: u32, bit_rate: u32, frame_rate: FrameRate) -> SessionConfig {
        SessionConfig {
            width,
            height,
            bit_rate,
            max_rate: u32::try_from(u64::from(bit_rate) * 7 / 5).unwrap_or(u32::MAX),
            vbv_bits: bit_rate / 7,
            gop: 30,
            frame_rate,
            mux: MuxConfig::default(),
        }
    }
}

/// What [`Session::encode`] did with one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameReport {
    /// The coded picture.
    pub picture: EncodedPicture,
    /// Transport stream bytes handed to the sink, a multiple of 188.
    pub ts_bytes: usize,
}

/// A capture session: RGBA frames in, the transport stream of one MPEG-1 video
/// program out.
///
/// [`open`](Self::open) builds the converter, encoder and multiplexer. Each
/// [`encode`](Self::encode) converts, codes and multiplexes one frame and hands its
/// complete bytes to a [`Sink`] before it returns; the first frame's bytes start
/// with the service and program tables and a sequence-header I picture. The 90 kHz
/// clock starts with DTS 0 and advances by the configured frame period. PTS leads
/// DTS by one period. A conversion or encoder error leaves the session as it was.
/// A refused sink closes it, and every later call is [`CaptureError::Closed`].
#[derive(Debug)]
pub struct Session {
    converter: Converter,
    input: CodedPicture,
    encoder: Encoder,
    muxer: Muxer,
    es: Vec<u8>,
    ts: Vec<u8>,
    // Every MPEG-1 picture period is integral in quarters of a 90 kHz tick.
    frame_quarter_ticks: u64,
    closed: bool,
}

impl Session {
    /// A session converting with the chroma filter chosen by width
    /// ([`Converter::new`]). Fails with [`CaptureError::Pixel`] for a geometry
    /// outside the ranges of [`SessionConfig`], [`CaptureError::Encoder`] for rates
    /// or an intra period the encoder refuses, and [`CaptureError::Mux`] for a
    /// multiplex it cannot write.
    pub fn open(cfg: &SessionConfig) -> Result<Session> {
        Self::open_with_converter(cfg, Converter::new)
    }

    /// A session converting with the centre-sited chroma filter at every width
    /// ([`Converter::filtered`]); fails as [`open`](Self::open) does.
    pub fn open_filtered(cfg: &SessionConfig) -> Result<Session> {
        Self::open_with_converter(cfg, Converter::filtered)
    }

    fn open_with_converter(
        cfg: &SessionConfig,
        converter: fn(MacroblockGeometry) -> Converter,
    ) -> Result<Session> {
        let geometry = MacroblockGeometry::new(cfg.width, cfg.height)?;
        let (numerator, denominator) = cfg.frame_rate.ratio();
        let frame_quarter_ticks = u64::from(360_000 * denominator / numerator);
        let encoder = Encoder::new(EncoderConfig {
            frame_rate: cfg.frame_rate,
            geometry,
            bit_rate: cfg.bit_rate,
            max_rate: cfg.max_rate,
            vbv_bits: cfg.vbv_bits,
            gop: cfg.gop,
        })?;
        Ok(Session {
            converter: converter(geometry),
            input: CodedPicture::new(geometry),
            encoder,
            muxer: Muxer::new(&cfg.mux).map_err(CaptureError::Mux)?,
            es: Vec::new(),
            ts: Vec::new(),
            frame_quarter_ticks,
            closed: false,
        })
    }

    /// The frame size and the coded size it is padded to.
    pub fn geometry(&self) -> MacroblockGeometry {
        self.input.geometry()
    }

    /// Convert, encode and multiplex one frame of `width × height × 4` RGBA bytes
    /// (more are ignored), then hand its bytes to `sink`. Fails with
    /// [`CaptureError::Pixel`] for a shorter frame, [`CaptureError::Encoder`] when
    /// the encoder's storage is refused, [`CaptureError::Sink`] when the sink refuses
    /// the bytes, and [`CaptureError::Closed`] after that.
    pub fn encode(
        &mut self,
        rgba: &[u8],
        orientation: Orientation,
        sink: &mut impl Sink,
    ) -> Result<FrameReport> {
        if self.closed {
            return Err(CaptureError::Closed);
        }
        self.converter.convert(rgba, orientation, &mut self.input)?;
        let picture = self.encoder.encode(&self.input, &mut self.es)?;
        let dts_quarters = picture.index * self.frame_quarter_ticks;
        self.ts.clear();
        self.muxer.write_picture(
            &self.es,
            ((dts_quarters + self.frame_quarter_ticks) / 4) as i64,
            (dts_quarters / 4) as i64,
            picture.key,
            &mut self.ts,
        );
        if sink.send(&self.ts).is_err() {
            self.closed = true;
            return Err(CaptureError::Sink);
        }
        Ok(FrameReport {
            picture,
            ts_bytes: self.ts.len(),
        })
    }

    /// The last frame as converted to YUV 4:2:0, before encoding.
    #[cfg(feature = "reference-trace")]
    pub fn converted(&self) -> &CodedPicture {
        &self.input
    }

    /// What a decoder reconstructs from the last frame.
    #[cfg(feature = "reference-trace")]
    pub fn reconstruction(&self) -> PictureView<'_> {
        self.encoder.reconstruction()
    }

    /// Bits by which frames so far exceeded the encoder's modelled VBV occupancy,
    /// summed ([`Encoder::vbv_underflow_bits`]).
    #[cfg(feature = "reference-trace")]
    pub fn vbv_underflow_bits(&self) -> f64 {
        self.encoder.vbv_underflow_bits()
    }
}
