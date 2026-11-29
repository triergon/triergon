//! DVB DTS-HD access units in aligned PES (TS 102 114 F.4.3).
use super::{DtsAudioFrame, DtsExtensionFrame, aligned_audio};
use crate::pes::{Pes, stream_id};
use crate::psi::DvbDtsHd;
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_bitstream::crc::Crc16Ccitt;
use triergon_bitstream::{BitCursor, BitSource};
use triergon_core::{
    Budget, Error, InputCursor, InputRequest, InputWindow, Result, SourceCapabilities, SourceId,
    Step, Time, WorkBudget,
};
use triergon_framing::dts::{
    self, DtsCoreHeader, DtsExtensionSubstreamExtent, DtsFrameExtentLimits,
};

struct HeaderCrc {
    at: usize,
    end: usize,
    remainder: u16,
}

impl HeaderCrc {
    // §7.5.2 and Annex B cover the index through byte alignment.
    // The stored 16-bit checksum reduces this range to residue zero.
    fn new(start: usize, header_bytes: usize) -> Self {
        Self {
            at: start + 5,
            end: start + header_bytes,
            remainder: u16::MAX,
        }
    }

    fn step(&mut self, bytes: &[u8], work: &mut WorkBudget) -> Result<bool> {
        let end = self.at + work.take((self.end - self.at).min(256) as u64) as usize;
        self.remainder = Crc16Ccitt::of_seeded(self.remainder, &bytes[self.at..end]);
        self.at = end;
        if end < self.end {
            Ok(false)
        } else if self.remainder != 0 {
            Err(Error::Invalid("DTS-HD extension header CRC"))
        } else {
            Ok(true)
        }
    }
}

struct Validation {
    frame: aligned_audio::Frame<DtsCoreHeader>,
    offset: usize,
    remaining: u8,
    crc: Option<HeaderCrc>,
}

pub(super) struct Reader {
    input: aligned_audio::Reader<15, DtsCoreHeader>,
    extensions: u8,
    pes_bytes: usize,
    validation: Option<Validation>,
    incomplete: bool,
}

impl Reader {
    pub(super) fn new(
        pool: &Budget,
        source: SourceId,
        caps: SourceCapabilities,
        maximum: usize,
        window: usize,
        descriptor: DvbDtsHd<'_>,
    ) -> Result<Self> {
        let extensions = descriptor
            .extensions
            .iter()
            .enumerate()
            .fold(0_u8, |mask, (index, stream)| {
                mask | (u8::from(stream.is_some()) << index)
            });
        if descriptor.core.is_none() || extensions == 0 {
            return Err(Error::Unsupported("DVB DTS-HD core and extension layout"));
        }
        Ok(Self {
            input: aligned_audio::Reader::new(pool, source, caps, maximum, window)?,
            extensions,
            pes_bytes: 0,
            validation: None,
            incomplete: false,
        })
    }

    pub(super) fn check_pes(&self, pes: &Pes) -> Result<()> {
        if self.incomplete {
            return Err(Error::Truncated);
        }
        check_pes(pes, 15, self.input.maximum())
    }

    pub(super) fn begin_pes(&mut self, bytes: usize) {
        self.pes_bytes = bytes;
    }

    pub(super) fn input_wait_buffer_capacity(&self) -> usize {
        self.input.input_wait_buffer_capacity()
    }

    pub(super) fn provide(&mut self, window: InputWindow) -> Result<()> {
        self.input.provide(window)
    }

    pub(super) fn finish(&mut self, request: InputRequest) -> Result<()> {
        self.input.finish(request)
    }

    pub(super) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<DtsAudioFrame>> {
        if self.incomplete {
            return await_logical_end(self.input.input(), work, cancel);
        }
        let mut validation = if let Some(validation) = self.validation.take() {
            validation
        } else {
            let size = self.pes_bytes;
            let frame = match self.input.step(work, cancel, |prefix| {
                Ok((dts::probe_core_header(prefix)?, size))
            })? {
                Step::Ready(frame) => frame,
                Step::Yield => return Ok(Step::Yield),
                Step::NeedInput(request) => return Ok(Step::NeedInput(request)),
                Step::End(end) => return Ok(Step::End(end)),
                Step::Backpressure(never) => match never {},
            };
            Validation {
                offset: frame.header.frame_bytes,
                frame,
                remaining: self.extensions,
                crc: None,
            }
        };
        match validation.check(self.input.maximum(), work, cancel) {
            Ok(false) => {
                self.validation = Some(validation);
                return Ok(Step::Yield);
            }
            Err(Error::Truncated) => {
                self.incomplete = true;
                return await_logical_end(self.input.input(), work, cancel);
            }
            Err(error) => {
                self.validation = Some(validation);
                return Err(error);
            }
            Ok(true) => (),
        }
        let frame = validation.frame;
        Ok(Step::Ready(DtsAudioFrame {
            core_bytes: frame.header.frame_bytes,
            bytes: frame.bytes,
            offset: frame.offset,
            duration: frame.header.window,
        }))
    }
}

impl Validation {
    fn check(
        &mut self,
        maximum: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        let bytes = self.frame.bytes.as_ref();
        if !check_extensions(
            &mut self.crc,
            &mut self.offset,
            &mut self.remaining,
            bytes,
            maximum,
            work,
            cancel,
        )? {
            return Ok(false);
        }
        if self.offset != bytes.len() {
            return Err(Error::Invalid("DTS-HD PES access unit extent"));
        }
        Ok(true)
    }
}

// Confirm logical EOF so the lane can report an incomplete audio fragment.
fn await_logical_end<T>(
    input: &mut InputCursor,
    work: &mut WorkBudget,
    cancel: &AtomicBool,
) -> Result<Step<T>> {
    match input.read_discard(1, work, cancel)? {
        Step::NeedInput(request) => Ok(Step::NeedInput(request)),
        Step::Yield => Ok(Step::Yield),
        Step::End(_) => Err(Error::Truncated),
        Step::Ready(_) => Err(Error::Invalid("DTS-HD bytes beyond aligned PES")),
        Step::Backpressure(never) => match never {},
    }
}

fn check_pes(pes: &Pes, minimum: usize, maximum: usize) -> Result<()> {
    if pes.header.stream_id != stream_id::PRIVATE_STREAM_1
        || pes.header.declared_packet_length == 0
        || !pes.header.data_alignment_indicator
        || pes.payload_len < minimum
    {
        return Err(Error::Invalid("DTS-HD aligned PES"));
    }
    if pes.payload_len > maximum {
        return Err(crate::limit(pes.payload_len, maximum));
    }
    Ok(())
}

struct ExtensionPacket {
    crc: Option<HeaderCrc>,
    end: usize,
    duration: Option<Time>,
    remaining: u8,
}

struct Batch {
    frame: aligned_audio::Frame<()>,
    cursor: usize,
    current: Option<ExtensionPacket>,
}

// Annex F.4.3 allows multiple AUs in one PES only for a single substream.
pub(super) struct ExtensionReader {
    input: aligned_audio::Reader<10, ()>,
    extensions: u8,
    pes_bytes: usize,
    batch: Option<Batch>,
    incomplete: bool,
    duration: Option<Time>,
}

impl ExtensionReader {
    pub(super) fn new(
        pool: &Budget,
        source: SourceId,
        caps: SourceCapabilities,
        maximum: usize,
        window: usize,
        descriptor: DvbDtsHd<'_>,
    ) -> Result<Self> {
        let extensions = descriptor
            .extensions
            .iter()
            .enumerate()
            .fold(0_u8, |mask, (index, stream)| {
                mask | (u8::from(stream.is_some()) << index)
            });
        if extensions == 0 {
            return Err(Error::Invalid("DTS-HD extension substream"));
        }
        Ok(Self {
            input: aligned_audio::Reader::new(pool, source, caps, maximum, window)?,
            extensions,
            pes_bytes: 0,
            batch: None,
            incomplete: false,
            duration: None,
        })
    }

    pub(super) fn check_pes(&self, pes: &Pes) -> Result<()> {
        if self.incomplete {
            return Err(Error::Truncated);
        }
        check_pes(pes, 12, self.input.maximum())
    }

    pub(super) fn begin_pes(&mut self, bytes: usize) {
        self.pes_bytes = bytes;
    }

    pub(super) fn input_wait_buffer_capacity(&self) -> usize {
        self.input.input_wait_buffer_capacity()
    }

    pub(super) fn provide(&mut self, window: InputWindow) -> Result<()> {
        self.input.provide(window)
    }

    pub(super) fn finish(&mut self, request: InputRequest) -> Result<()> {
        self.input.finish(request)
    }

    pub(super) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<DtsExtensionFrame>> {
        if self.incomplete {
            return await_logical_end(self.input.input(), work, cancel);
        }
        let batch = if let Some(batch) = &mut self.batch {
            batch
        } else {
            let size = self.pes_bytes;
            let frame = match self.input.step(work, cancel, |_| Ok(((), size)))? {
                Step::Ready(frame) => frame,
                Step::Yield => return Ok(Step::Yield),
                Step::NeedInput(request) => return Ok(Step::NeedInput(request)),
                Step::End(end) => return Ok(Step::End(end)),
                Step::Backpressure(never) => match never {},
            };
            self.batch.insert(Batch {
                frame,
                cursor: 0,
                current: None,
            })
        };
        let bytes = batch.frame.bytes.as_ref();
        let mut pending = if let Some(pending) = batch.current.take() {
            pending
        } else {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(Step::Yield);
            }
            match next_extension(bytes, batch.cursor, self.input.maximum(), self.extensions) {
                Ok(pending) => pending,
                Err(Error::Truncated) => {
                    self.batch = None;
                    self.incomplete = true;
                    return await_logical_end(self.input.input(), work, cancel);
                }
                Err(error) => return Err(error),
            }
        };
        match pending.check(bytes, self.input.maximum(), work, cancel) {
            Ok(false) => {
                batch.current = Some(pending);
                return Ok(Step::Yield);
            }
            Err(Error::Truncated) => {
                self.batch = None;
                self.incomplete = true;
                return await_logical_end(self.input.input(), work, cancel);
            }
            Err(error) => {
                batch.current = Some(pending);
                return Err(error);
            }
            Ok(true) => (),
        }
        if self.extensions.count_ones() > 1 && pending.end != bytes.len() {
            batch.current = Some(pending);
            return Err(Error::Invalid("DTS-HD PES access unit extent"));
        }
        self.duration = pending.duration.or(self.duration);
        let unit = DtsExtensionFrame {
            bytes: batch.frame.bytes.slice(batch.cursor..pending.end)?,
            offset: batch.frame.offset + batch.cursor as u64,
            duration: self.duration,
        };
        batch.cursor = pending.end;
        if batch.cursor == bytes.len() {
            self.batch = None;
        }
        Ok(Step::Ready(unit))
    }
}

fn next_extension(
    bytes: &[u8],
    cursor: usize,
    maximum: usize,
    extensions: u8,
) -> Result<ExtensionPacket> {
    let tail = &bytes[cursor..];
    let extent = dts::probe_extension_substream_extent(
        tail,
        DtsFrameExtentLimits {
            maximum_header_bytes: 4096,
            maximum_frame_bytes: maximum,
        },
    )?;
    if u32::from(extent.substream_index) != extensions.trailing_zeros() {
        return Err(Error::Invalid("DTS-HD extension substream index"));
    }
    if extent.frame_bytes > tail.len() {
        return Err(Error::Truncated);
    }
    Ok(ExtensionPacket {
        crc: Some(HeaderCrc::new(cursor, extent.header_bytes)),
        end: cursor + extent.frame_bytes,
        duration: extension_duration(tail, extent)?,
        remaining: extensions & !(1 << extent.substream_index),
    })
}

// Keep the CRC loop out of the two readers that advance it.
#[inline(never)]
fn check_extensions(
    crc: &mut Option<HeaderCrc>,
    end: &mut usize,
    remaining: &mut u8,
    bytes: &[u8],
    maximum: usize,
    work: &mut WorkBudget,
    cancel: &AtomicBool,
) -> Result<bool> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if let Some(checksum) = crc.as_mut() {
            if !checksum.step(bytes, work)? {
                if work.remaining() == 0 {
                    return Ok(false);
                }
                continue;
            }
            *crc = None;
        }
        if *remaining == 0 {
            return Ok(true);
        }
        if !work.try_charge(1) {
            return Ok(false);
        }
        let aligned = end.next_multiple_of(4);
        if bytes
            .get(*end..aligned)
            .ok_or(Error::Truncated)?
            .iter()
            .any(|&byte| byte != 0)
        {
            return Err(Error::Invalid("DTS-HD substream alignment"));
        }
        let tail = bytes.get(aligned..).ok_or(Error::Truncated)?;
        let extent = dts::probe_extension_substream_extent(
            tail,
            DtsFrameExtentLimits {
                maximum_header_bytes: 4096,
                maximum_frame_bytes: maximum,
            },
        )?;
        if extent.frame_bytes > tail.len() {
            return Err(Error::Truncated);
        }
        if u32::from(extent.substream_index) != remaining.trailing_zeros() {
            return Err(Error::Invalid("DTS-HD extension substream order"));
        }
        *remaining &= !(1 << extent.substream_index);
        *crc = Some(HeaderCrc::new(aligned, extent.header_bytes));
        *end = aligned + extent.frame_bytes;
    }
}

impl ExtensionPacket {
    fn check(
        &mut self,
        bytes: &[u8],
        maximum: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        check_extensions(
            &mut self.crc,
            &mut self.end,
            &mut self.remaining,
            bytes,
            maximum,
            work,
            cancel,
        )
    }
}

fn extension_duration(bytes: &[u8], extent: DtsExtensionSubstreamExtent) -> Result<Option<Time>> {
    // Table 7-2 gives the fixed prefix, and Table 7-3 the available clocks.
    let header = &bytes[..extent.header_bytes - 2];
    let mut bits = BitCursor::at(header, if extent.long_sizes { 75 } else { 67 });
    let mut read = |width| bits.read(width).map_err(|_| Error::Truncated);
    if read(1)? == 0 {
        return Ok(None);
    }
    let clock = match read(2)? {
        0 => 32_000,
        1 => 44_100,
        2 => 48_000,
        _ => return Err(Error::Invalid("DTS-HD reference clock code")),
    };
    let samples = 512 * (read(3)? + 1);
    Time::new(i128::from(samples), clock).map(Some)
}
