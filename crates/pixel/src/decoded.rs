use crate::{Colour, FrameRef, PictureView, Plane, SampleAspectRatio};
use triergon_core::container::{ColourDescription as MediaColour, ColourRange, Origin, Sourced};

/// Colour information from a video stream's usability information.
/// Colour code points follow Rec. ITU-T H.273 (2 means unspecified).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColourDescription {
    /// Colour primaries.
    pub primaries: u8,
    /// Transfer characteristics.
    pub transfer: u8,
    /// Matrix coefficients.
    pub matrix: u8,
    /// Samples use full range.
    pub full_range: bool,
    /// The stream supplied the video signal type and range.
    pub video_signal_type_present: bool,
    /// The stream supplied the three colour code points.
    pub colour_description_present: bool,
}

impl Default for ColourDescription {
    fn default() -> Self {
        Self {
            primaries: 2,
            transfer: 2,
            matrix: 2,
            full_range: false,
            video_signal_type_present: false,
            colour_description_present: false,
        }
    }
}

impl From<ColourDescription> for Colour {
    #[inline]
    fn from(colour: ColourDescription) -> Self {
        Self {
            matrix: colour.matrix,
            full_range: colour.full_range,
        }
    }
}

impl From<ColourDescription> for MediaColour {
    fn from(colour: ColourDescription) -> Self {
        let code = |value| {
            if colour.colour_description_present {
                Sourced::new(u64::from(value), Origin::Bitstream)
            } else {
                Sourced::new(2, Origin::SpecificationDefault)
            }
        };
        let range = match (colour.video_signal_type_present, colour.full_range) {
            (true, true) => Sourced::new(ColourRange::Full, Origin::Bitstream),
            (true, false) => Sourced::new(ColourRange::Limited, Origin::Bitstream),
            (false, _) => Sourced::new(ColourRange::Limited, Origin::SpecificationDefault),
        };
        Self {
            primaries: code(colour.primaries),
            transfer: code(colour.transfer),
            matrix: code(colour.matrix),
            range,
            chroma_siting: None,
            mastering: None,
            content_light: None,
        }
    }
}

/// The visible samples of one row, in the frame's storage width.
#[derive(Clone, Copy, Debug)]
pub enum Row<'a> {
    /// Byte samples.
    U8(&'a [u8]),
    /// Word samples in the low bits.
    U16(&'a [u16]),
}

/// One visible plane, sharing the charged storage of its decoded frame.
#[derive(Clone, Debug)]
pub struct PlaneRef {
    frame: FrameRef,
    index: usize,
    x: usize,
    y: usize,
    /// Visible samples per row.
    pub width: usize,
    /// Visible rows.
    pub height: usize,
}

impl PlaneRef {
    /// The plane's whole backing storage with its stride and visible origin.
    #[inline]
    pub fn view(&self) -> Plane<'_> {
        match &self.frame {
            FrameRef::U8(frame) => {
                let plane = &frame.planes[self.index];
                Plane::U8 {
                    data: &plane.data,
                    stride: plane.stride,
                    offset: self.y * plane.stride + self.x,
                }
            }
            FrameRef::U16(frame) => {
                let plane = &frame.planes[self.index];
                Plane::U16 {
                    data: &plane.data,
                    stride: plane.stride,
                    offset: self.y * plane.stride + self.x,
                }
            }
        }
    }

    /// The visible samples of row `y`. Panics if `y` reaches past the visible height.
    #[inline]
    pub fn row(&self, y: usize) -> Row<'_> {
        assert!(y < self.height);
        match self.view() {
            Plane::U8 {
                data,
                stride,
                offset,
            } => {
                let start = offset + y * stride;
                Row::U8(&data[start..start + self.width])
            }
            Plane::U16 {
                data,
                stride,
                offset,
            } => {
                let start = offset + y * stride;
                Row::U16(&data[start..start + self.width])
            }
        }
    }

    /// Append the visible samples row by row as bytes or little-endian words.
    pub fn write_raw(&self, out: &mut Vec<u8>) {
        match self.view() {
            Plane::U8 {
                data,
                stride,
                offset,
            } => {
                if stride == self.width {
                    out.extend_from_slice(&data[offset..offset + self.width * self.height]);
                } else {
                    for y in 0..self.height {
                        let start = offset + y * stride;
                        out.extend_from_slice(&data[start..start + self.width]);
                    }
                }
            }
            Plane::U16 {
                data,
                stride,
                offset,
            } => {
                let start = out.len();
                let row_bytes = self.width * 2;
                out.resize(start + row_bytes * self.height, 0);
                for y in 0..self.height {
                    let first = offset + y * stride;
                    let src = &data[first..first + self.width];
                    let dest = start + y * row_bytes;
                    let dest = &mut out[dest..dest + row_bytes];
                    for (dest, &sample) in dest.as_chunks_mut::<2>().0.iter_mut().zip(src) {
                        *dest = sample.to_le_bytes();
                    }
                }
            }
        }
    }
}

/// Output properties of a decoded frame.
#[derive(Clone, Copy, Debug)]
pub struct PictureInfo {
    /// Bits per sample, 8 through 16.
    pub bit_depth: u8,
    /// Presentation time in the caller's ticks.
    pub pts: Option<i64>,
    /// Stream sample aspect ratio, when present.
    pub sar: Option<SampleAspectRatio>,
    /// Stream colour description.
    pub colour: ColourDescription,
    /// The decoder assembled the frame from separately coded fields.
    pub field_coded: bool,
}

/// An owned decoded 4:2:0 picture in output order. Its planes keep the sample
/// storage charged until the last holder releases it.
#[derive(Clone, Debug)]
pub struct Picture {
    /// Visible width in luma samples.
    pub width: usize,
    /// Visible height in luma rows.
    pub height: usize,
    /// Bits per sample, 8 through 16.
    pub bit_depth: u8,
    /// The three visible Y, Cb and Cr planes.
    pub planes: [PlaneRef; 3],
    /// Presentation time in the caller's ticks.
    pub pts: Option<i64>,
    /// Stream sample aspect ratio, when present.
    pub sar: Option<SampleAspectRatio>,
    /// Stream colour description.
    pub colour: ColourDescription,
    /// The decoder assembled the frame from separately coded fields.
    pub field_coded: bool,
    #[cfg_attr(
        not(feature = "reference-trace"),
        expect(
            dead_code,
            reason = "the order count is read only by comparison consumers"
        )
    )]
    poc: i32,
}

impl Picture {
    /// Share a frame cropped to `[left, top, width, height]` in luma samples.
    /// Returns `None` if a visible plane exceeds its coded geometry or backing samples.
    #[inline]
    pub fn from_frame(
        frame: FrameRef,
        [x, y, width, height]: [usize; 4],
        info: PictureInfo,
        poc: i32,
    ) -> Option<Self> {
        fn fits<P>(planes: &[crate::FramePlane<P>; 3], crop: [[usize; 4]; 3]) -> bool {
            planes.iter().zip(crop).all(|(plane, [x, y, w, h])| {
                x <= plane.width
                    && w <= plane.width - x
                    && y <= plane.height
                    && h <= plane.height - y
                    && x + w <= plane.stride
                    && (y + h.saturating_sub(1))
                        .checked_mul(plane.stride)
                        .and_then(|row| row.checked_add(if h == 0 { x } else { x + w }))
                        .is_some_and(|end| end <= plane.data.len())
            })
        }
        let chroma = [x / 2, y / 2, width.div_ceil(2), height.div_ceil(2)];
        let crop = [[x, y, width, height], chroma, chroma];
        let fits = match &frame {
            FrameRef::U8(frame) => fits(&frame.planes, crop),
            FrameRef::U16(frame) => fits(&frame.planes, crop),
        };
        if !fits {
            return None;
        }
        let plane = |frame, index: usize| {
            let [x, y, width, height] = crop[index];
            PlaneRef {
                frame,
                index,
                x,
                y,
                width,
                height,
            }
        };
        let planes = [
            plane(frame.clone(), 0),
            plane(frame.clone(), 1),
            plane(frame, 2),
        ];
        Some(Self {
            width,
            height,
            bit_depth: info.bit_depth,
            planes,
            pts: info.pts,
            sar: info.sar,
            colour: info.colour,
            field_coded: info.field_coded,
            poc,
        })
    }

    /// Borrow the cropped picture without copying samples.
    #[inline]
    pub fn view(&self) -> PictureView<'_> {
        PictureView {
            width: self.width,
            height: self.height,
            bit_depth: self.bit_depth,
            planes: [
                self.planes[0].view(),
                self.planes[1].view(),
                self.planes[2].view(),
            ],
            pts: self.pts,
            sar: self.sar,
            colour: self.colour.into(),
        }
    }

    /// The codec's picture order count, for comparison traces.
    #[cfg(feature = "reference-trace")]
    pub fn picture_order_count(&self) -> i32 {
        self.poc
    }
}
