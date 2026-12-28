use triergon_core::{Error, Result};

pub(super) const PALETTE: u8 = 0x14;
pub(super) const OBJECT: u8 = 0x15;
pub(super) const COMPOSITION: u8 = 0x16;
const WINDOW: u8 = 0x17;
pub(super) const END: u8 = 0x80;

/// How the segments of a byte stream are framed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Envelope {
    /// Three-byte segment header; clocks belong to the enclosing packet.
    Packet,
    /// Thirteen-byte PG header with raw, wrapping 90 kHz source clocks.
    Sup,
}

/// The clocks of a SUP segment header, raw: 90 kHz ticks that wrap at 2³².
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SupClock {
    /// Presentation time stamp, in 90 kHz ticks.
    pub pts: u32,
    /// Decoding time stamp, in 90 kHz ticks.
    pub dts: u32,
}

/// One segment, borrowed from the input.
#[derive(Clone, Copy, Debug)]
pub struct Segment<'a> {
    /// Byte offset of the segment's first header byte in the input.
    pub offset: usize,
    /// Segment type: 0x14 PDS, 0x15 ODS, 0x16 PCS, 0x17 WDS, 0x80 END; any
    /// other value is kept as it is.
    pub kind: u8,
    /// The SUP header's clocks; `None` in packet framing.
    pub clock: Option<SupClock>,
    /// The whole segment, its headers included.
    pub raw: &'a [u8],
    /// The segment body: the bytes its 16-bit length counts.
    pub payload: &'a [u8],
}

/// The segments of a packet or SUP stream, in order, borrowed without
/// allocating. Segments of unknown types are returned like any other.
///
/// A header that does not read ends the iteration with one error:
/// `Error::Truncated` for a segment cut short, `Error::Invalid` for a SUP
/// header without its `PG` magic. No later header is searched for.
#[derive(Debug)]
pub struct SegmentIter<'a> {
    input: &'a [u8],
    at: usize,
    envelope: Envelope,
    failed: bool,
}

impl<'a> SegmentIter<'a> {
    /// The segments of `input`, framed as `envelope` says.
    pub fn new(input: &'a [u8], envelope: Envelope) -> Self {
        Self {
            input,
            at: 0,
            envelope,
            failed: false,
        }
    }

    fn parse(&mut self) -> Result<Segment<'a>> {
        let start = self.at;
        let mut rest = &self.input[start..];
        let mut clock = None;
        if self.envelope == Envelope::Sup {
            let (magic, header) = fields::<2>(rest)?;
            if magic != *b"PG" {
                return Err(Error::Invalid("PGS SUP magic"));
            }
            let ([p0, p1, p2, p3, d0, d1, d2, d3], header) = fields(header)?;
            clock = Some(SupClock {
                pts: u32::from_be_bytes([p0, p1, p2, p3]),
                dts: u32::from_be_bytes([d0, d1, d2, d3]),
            });
            rest = header;
        }
        let ([kind, l0, l1], rest) = fields(rest)?;
        let length = usize::from(be16(l0, l1));
        let payload = rest.get(..length).ok_or(Error::Truncated)?;
        self.at = self.input.len() - rest.len() + length;
        Ok(Segment {
            offset: start,
            kind,
            clock,
            raw: &self.input[start..self.at],
            payload,
        })
    }
}

impl<'a> Iterator for SegmentIter<'a> {
    type Item = Result<Segment<'a>>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.at == self.input.len() {
            return None;
        }
        let result = self.parse();
        self.failed = result.is_err();
        Some(result)
    }
}

/// The next `N` bytes of `input` and what follows them.
fn fields<const N: usize>(input: &[u8]) -> Result<([u8; N], &[u8])> {
    let (fields, rest) = input.split_first_chunk().ok_or(Error::Truncated)?;
    Ok((*fields, rest))
}

fn be16(high: u8, low: u8) -> u16 {
    u16::from_be_bytes([high, low])
}

/// The body of a segment of type `kind`.
fn body(segment: Segment<'_>, kind: u8) -> Result<&[u8]> {
    if segment.kind != kind {
        return Err(Error::Invalid("PGS unexpected typed segment"));
    }
    Ok(segment.payload)
}

/// Refuses bytes after the last field of a segment.
fn finish(rest: &[u8]) -> Result<()> {
    if rest.is_empty() {
        Ok(())
    } else {
        Err(Error::Invalid("PGS trailing typed segment fields"))
    }
}

/// One 5-byte entry of a PDS, as stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaletteEntry {
    /// The pixel value the entry colours.
    pub id: u8,
    /// Luma (Y').
    pub y: u8,
    /// Red-difference chroma.
    pub cr: u8,
    /// Blue-difference chroma.
    pub cb: u8,
    /// Opacity, as the PGS receiver uses it: 0 is transparent, 255 opaque.
    pub alpha: u8,
}

/// A palette definition segment (PDS).
#[derive(Clone, Copy, Debug)]
pub struct Palette<'a> {
    /// The palette's id, which a composition selects.
    pub id: u8,
    /// The palette version number, as stored.
    pub version: u8,
    entries: &'a [u8],
}

impl<'a> Palette<'a> {
    /// Reads a PDS.
    ///
    /// # Errors
    ///
    /// `Error::Invalid` when the segment is not a PDS (type 0x14) or its
    /// entries are not whole 5-byte records; `Error::Truncated` without the
    /// id and version.
    pub fn parse(segment: Segment<'a>) -> Result<Self> {
        let ([id, version], entries) = fields(body(segment, PALETTE)?)?;
        if entries.len() % 5 != 0 {
            return Err(Error::Invalid("PGS partial palette entry"));
        }
        Ok(Self {
            id,
            version,
            entries,
        })
    }

    /// The entries in segment order, repeated pixel values included. A PDS
    /// may update only some entries; merging them into a palette is the
    /// receiver's work.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = PaletteEntry> + '_ {
        self.entries.chunks_exact(5).map(|b| PaletteEntry {
            id: b[0],
            y: b[1],
            cr: b[2],
            cb: b[3],
            alpha: b[4],
        })
    }
}

/// The fields that open an object's first fragment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectStart {
    /// The object's data bytes over all its fragments, from the width on: the
    /// four size bytes count, the 24-bit length field itself does not. At
    /// least 4.
    pub data_length: u32,
    /// Object width in pixels.
    pub width: u16,
    /// Object height in pixels.
    pub height: u16,
}

/// An object definition segment (ODS): one fragment of an object's
/// run-length coded bitmap.
#[derive(Clone, Copy, Debug)]
pub struct ObjectFragment<'a> {
    /// The object's id, which composition objects refer to.
    pub id: u16,
    /// The object version number, as stored.
    pub version: u8,
    /// Sequence flags: 0x80 first fragment, 0x40 last; other bits as stored.
    pub flags: u8,
    /// The object's size and data length in a first fragment; `None`
    /// otherwise.
    pub first: Option<ObjectStart>,
    /// Whether this is the object's last fragment (flag 0x40).
    pub last: bool,
    /// The fragment's RLE bytes.
    pub data: &'a [u8],
}

impl<'a> ObjectFragment<'a> {
    /// Reads an ODS.
    ///
    /// # Errors
    ///
    /// `Error::Invalid` when the segment is not an ODS (type 0x15) or a first
    /// fragment's data length is below 4; `Error::Truncated` when a field is
    /// cut short.
    pub fn parse(segment: Segment<'a>) -> Result<Self> {
        let (id, version, flags, data) =
            object_header(body(segment, OBJECT)?).ok_or(Error::Truncated)?;
        let (first, data) = if flags & OBJECT_FIRST != 0 {
            let (data_length, dimensions) = object_length(data).ok_or(Error::Truncated)?;
            if data_length < 4 {
                return Err(Error::Invalid("PGS object length excludes dimensions"));
            }
            let (width, height, data) = object_dimensions(dimensions).ok_or(Error::Truncated)?;
            (
                Some(ObjectStart {
                    data_length,
                    width,
                    height,
                }),
                data,
            )
        } else {
            (None, data)
        };
        Ok(Self {
            id,
            version,
            flags,
            first,
            last: flags & 0x40 != 0,
            data,
        })
    }
}

pub(super) const OBJECT_FIRST: u8 = 0x80;

pub(super) fn object_header(body: &[u8]) -> Option<(u16, u8, u8, &[u8])> {
    let (&[hi, lo, version, flags], data) = body.split_first_chunk::<4>()?;
    Some((u16::from_be_bytes([hi, lo]), version, flags, data))
}

pub(super) fn object_length(body: &[u8]) -> Option<(u32, &[u8])> {
    let (&[high, middle, low], dimensions) = body.split_first_chunk::<3>()?;
    Some((u32::from_be_bytes([0, high, middle, low]), dimensions))
}

pub(super) fn object_dimensions(body: &[u8]) -> Option<(u16, u16, &[u8])> {
    let (&[w0, w1, h0, h1], data) = body.split_first_chunk::<4>()?;
    Some((
        u16::from_be_bytes([w0, w1]),
        u16::from_be_bytes([h0, h1]),
        data,
    ))
}

/// The cropping rectangle of a composition object, as stored. The PGS
/// receiver presents the whole object whatever its crop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crop {
    /// Left column.
    pub x: u16,
    /// Top row.
    pub y: u16,
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
}

/// One composition object of a PCS: which object a display shows, in which
/// window and where.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompositionObject {
    /// The id of the object shown.
    pub id: u16,
    /// The id of the window it is shown in.
    pub window: u8,
    /// Flags: 0x80 cropped (a [`Crop`] follows), 0x40 forced; other bits as
    /// stored.
    pub flags: u8,
    /// Column of the object's top-left corner on the canvas.
    pub x: u16,
    /// Row of the object's top-left corner on the canvas.
    pub y: u16,
    /// The cropping rectangle, present when flag 0x80 is set.
    pub crop: Option<Crop>,
}

impl CompositionObject {
    /// Whether the forced flag (0x40) is set: the object is shown even when
    /// only forced subtitles are.
    pub fn forced(&self) -> bool {
        self.flags & 0x40 != 0
    }
}

/// The composition object `input` starts with, and the bytes after it.
fn composition_object(input: &[u8]) -> Result<(CompositionObject, &[u8])> {
    let ([i0, i1, window, flags, x0, x1, y0, y1], mut rest) = fields(input)?;
    let mut crop = None;
    if flags & 0x80 != 0 {
        let ([x0, x1, y0, y1, w0, w1, h0, h1], after) = fields(rest)?;
        crop = Some(Crop {
            x: be16(x0, x1),
            y: be16(y0, y1),
            width: be16(w0, w1),
            height: be16(h0, h1),
        });
        rest = after;
    }
    let object = CompositionObject {
        id: be16(i0, i1),
        window,
        flags,
        x: be16(x0, x1),
        y: be16(y0, y1),
        crop,
    };
    Ok((object, rest))
}

/// A presentation composition segment (PCS): the canvas, the composition
/// state, the palette and the composition objects of a display.
#[derive(Clone, Copy, Debug)]
pub struct Composition<'a> {
    /// Canvas width in pixels.
    pub width: u16,
    /// Canvas height in pixels.
    pub height: u16,
    /// The frame rate code, as stored.
    pub frame_rate: u8,
    /// The composition number, as stored.
    pub number: u16,
    /// The composition state. Either of its two high bits marks an epoch
    /// start or an acquisition point, at which the PGS receiver drops its
    /// cached objects and palettes.
    pub state: u8,
    /// The palette update flag byte, as stored; the PGS receiver does not
    /// read it.
    pub palette_update_flags: u8,
    /// The id of the palette the display's objects are coloured with.
    pub palette_id: u8,
    /// The number of composition objects that follow.
    pub object_count: u8,
    objects: &'a [u8],
}

impl<'a> Composition<'a> {
    /// Reads a PCS and checks its composition objects.
    ///
    /// # Errors
    ///
    /// `Error::Invalid` when the segment is not a PCS (type 0x16) or bytes
    /// follow its last composition object; `Error::Truncated` when a field
    /// or an object is cut short.
    pub fn parse(segment: Segment<'a>) -> Result<Self> {
        let (fixed, objects) = fields::<11>(body(segment, COMPOSITION)?)?;
        let [
            w0,
            w1,
            h0,
            h1,
            frame_rate,
            n0,
            n1,
            state,
            update,
            palette_id,
            object_count,
        ] = fixed;
        let mut rest = objects;
        for _ in 0..object_count {
            (_, rest) = composition_object(rest)?;
        }
        finish(rest)?;
        Ok(Self {
            width: be16(w0, w1),
            height: be16(h0, h1),
            frame_rate,
            number: be16(n0, n1),
            state,
            palette_update_flags: update,
            palette_id,
            object_count,
            objects,
        })
    }

    /// The composition objects, in segment order. [`parse`](Self::parse)
    /// has checked that each reads.
    pub fn objects(&self) -> CompositionObjects<'a> {
        CompositionObjects {
            rest: self.objects,
            remaining: self.object_count,
        }
    }
}

/// The composition objects of a [`Composition`], in segment order.
#[derive(Debug)]
pub struct CompositionObjects<'a> {
    rest: &'a [u8],
    remaining: u8,
}

impl Iterator for CompositionObjects<'_> {
    type Item = Result<CompositionObject>;
    fn next(&mut self) -> Option<Self::Item> {
        self.remaining = self.remaining.checked_sub(1)?;
        Some(composition_object(self.rest).map(|(object, rest)| {
            self.rest = rest;
            object
        }))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = usize::from(self.remaining);
        (n, Some(n))
    }
}

impl ExactSizeIterator for CompositionObjects<'_> {}

/// One window of a WDS: an area of the canvas that objects are shown in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// The window's id, which composition objects refer to.
    pub id: u8,
    /// Column of the window's top-left corner on the canvas.
    pub x: u16,
    /// Row of the window's top-left corner on the canvas.
    pub y: u16,
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
}

/// A window definition segment (WDS).
#[derive(Clone, Copy, Debug)]
pub struct Windows<'a> {
    entries: &'a [u8],
}

impl<'a> Windows<'a> {
    /// Reads a WDS.
    ///
    /// # Errors
    ///
    /// `Error::Invalid` when the segment is not a WDS (type 0x17) or bytes
    /// follow its last window; `Error::Truncated` when its count or the
    /// windows it declares are cut short.
    pub fn parse(segment: Segment<'a>) -> Result<Self> {
        let ([count], windows) = fields(body(segment, WINDOW)?)?;
        let (entries, rest) = windows
            .split_at_checked(usize::from(count) * 9)
            .ok_or(Error::Truncated)?;
        finish(rest)?;
        Ok(Self { entries })
    }
    /// The windows, in segment order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = Window> + '_ {
        self.entries.chunks_exact(9).map(|b| Window {
            id: b[0],
            x: be16(b[1], b[2]),
            y: be16(b[3], b[4]),
            width: be16(b[5], b[6]),
            height: be16(b[7], b[8]),
        })
    }
}
