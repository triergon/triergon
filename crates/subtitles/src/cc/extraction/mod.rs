//! FFmpeg's caption data of decoded video: which frames carry which bytes, in
//! which order and at which time.
//!
//! [`CaptionExtractor`] takes the stream in decode order, one
//! [`VideoPacket`] at a time, and hands out [`CaptionFrame`]s in FFmpeg's
//! output order as soon as they are settled; [`CaptionExtractor::finish`]
//! releases the rest at the end of the stream.
//!
//! FFmpeg's video decoders attach to each output frame the caption constructs
//! of the pictures behind it, and the frames leave in presentation order:
//!
//! * **Bytes.** ATSC A/53 `cc_data` constructs are kept as sent, every
//!   `GA94` user data or T.35 SEI message of the picture in stream order. An
//!   SCTE 20 pair becomes a construct `04` (field 1 data) or `05` (field 2
//!   data) and its two bytes: field numbers 1 and 3 are field 1 data when the
//!   picture's top field comes first and field 2 data otherwise, field number
//!   2 the other way round; a pair of field number 0 becomes `00 00 00`. DVD
//!   caption blocks (two words each) become two constructs, `FC` for a word
//!   marked odd that stands first when `caption_odd_field_first` says so (or
//!   second when it does not), `FD` otherwise; Dish Network pairs become `FC`
//!   constructs. An MPEG-2 stream keeps the format of its first caption user
//!   data that is kept (SCTE 20 user data announcing no pairs is not) and
//!   ignores user data of the others. An MPEG-2 frame keeps at most 6000
//!   caption bytes: user data that would pass that is left out.
//! * **MPEG-2.** A B picture decoded before two reference pictures (the
//!   leading B pictures of an open GOP at the start) is not output; its bytes
//!   go to the next picture that is decoded. So do the bytes of a field
//!   picture's second field. Reference pictures leave when the next reference
//!   picture is decoded, B pictures at once, the last reference picture at the
//!   end. A frame lasts its display fields (`repeat_first_field`), each half a
//!   frame period, truncated to the clock. In MPEG-TS a frame keeps its PES
//!   PTS. A raw elementary stream is timed in 1/1200000 s: the first frame
//!   takes the decode time of the picture whose decoding outputs it (each
//!   picture decoding when the ones before it have lasted), each later frame
//!   the time the frame before it ends, and the frame output at the end has
//!   no time.
//! * **H.264 and HEVC.** Each access unit is one picture, and the picture
//!   output model of `triergon_framing::picture_output` (H.264 Annex C.4,
//!   H.265 Annex C.5.2) decides which pictures leave, in order count order:
//!   H.264 pictures once more wait than the reorder depth, HEVC pictures by
//!   `sps_max_num_reorder_pics`, latency and buffer size. Pictures before a
//!   stream recovers, H.264 pictures that would leave after a later one and
//!   HEVC pictures discarded at an IRAP picture (a CRA picture after an end of
//!   sequence, or `no_output_of_prior_pics_flag`) lose their captions; HEVC
//!   pictures that are not decoded (before the first IRAP picture, RASL
//!   pictures of a new sequence) pass theirs to the next picture decoded. A
//!   frame keeps its packet's PTS and lasts the packet's duration, the VUI's
//!   frame period, or the duration the reference estimates from the first
//!   packets' times (`rate.rs`). The rules and FFmpeg's departures from the
//!   specifications are described in `nal.rs`.
//!
//! Frames without caption bytes are left out.

mod captions;
mod mpeg2;
mod nal;
mod queue;
mod rate;

use super::video::nal::{Codec, Framing};
use mpeg2::Mpeg2Decode;
use nal::NalDecode;
use queue::FrameQueue;
use triergon_core::{Budget, Bytes, Error, Result, TimeBase, WorkBudget};

/// The time base of a raw MPEG video elementary stream, as FFmpeg's demuxer sets it.
const RAW_MPEG2_TIME_BASE: (u32, u32) = (1, 1_200_000);

/// One output frame's caption bytes and times, in the extractor's time base.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptionFrame<'a> {
    /// Presentation time in ticks; `None` when the frame has none.
    pub pts: Option<i64>,
    /// Duration in ticks; `None` when unknown.
    pub duration: Option<i64>,
    /// The frame's `cc_data` constructs, three bytes each, in decode order.
    pub data: &'a [u8],
}

/// The borrowed form of [`VideoInput`] accepted by the extractor.
pub type VideoPacket<'a> = VideoInput<&'a [u8]>;

impl<B: AsRef<[u8]>> VideoInput<B> {
    /// Borrows the input bytes and keeps their clock fields as supplied.
    #[must_use]
    pub fn as_packet(&self) -> VideoPacket<'_> {
        VideoInput {
            data: self.data.as_ref(),
            pts: self.pts,
            dts: self.dts,
            duration: self.duration,
        }
    }
}

impl VideoInput<Bytes> {
    /// Checks an owned packet's pool and byte limit before admission.
    /// Returns `Error::ForeignPool` or `Error::Limit` while the caller still
    /// owns the input.
    pub fn check_storage(&self, pool: &Budget, max_bytes: usize) -> Result<()> {
        if !self.data.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        crate::bound_bytes(self.data.len(), max_bytes)
    }
}

/// Whether the extractor applied an input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputProgress {
    /// The extractor applied the input.
    Accepted,
    /// The work budget cannot cover the input. Retry it with more work.
    Yield,
}

/// The coded video an extractor reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCoding {
    /// MPEG-1/2 video timed by PES packets (MPEG-TS, MPEG-PS).
    Mpeg2Pes,
    /// A raw MPEG-1/2 video elementary stream, timed as FFmpeg's demuxer
    /// times it, in 1/1200000 s.
    Mpeg2Raw,
    /// H.264 or HEVC access units.
    Nal(Codec, Framing),
}

/// What the stream hands the extractor next, in decode order.
///
/// MPEG-2: any run of elementary stream bytes, such as one PES payload with
/// its PTS (which belongs to the first picture starting in it; `dts` and
/// `duration` are not used). H.264 and HEVC: one access unit with its
/// container times.
#[derive(Clone, Copy, Debug)]
pub struct VideoInput<B> {
    /// The packet's bytes, borrowed or owned by the caller.
    pub data: B,
    /// Presentation time in the extractor's time base, if known.
    pub pts: Option<i64>,
    /// Decode time in the extractor's time base, if known.
    pub dts: Option<i64>,
    /// The container's duration in the extractor's time base, if known.
    pub duration: Option<i64>,
}

#[expect(clippy::large_enum_variant, reason = "Decoder state stays inline.")]
#[derive(Debug)]
enum Decode {
    Mpeg2(Mpeg2Decode),
    Nal(NalDecode),
}

/// FFmpeg's caption frames of one video stream, extracted incrementally.
///
/// Push packets in decode order, pop frames as they are settled, and call
/// [`finish`](Self::finish) at the end of the stream. Memory is charged to the
/// pool: the MPEG-2 bytes of the picture being received, a few captioned
/// frames waiting for their order, and the frames not yet popped.
#[derive(Debug)]
pub struct CaptionExtractor {
    time_base: (u32, u32),
    decode: Decode,
    output: FrameQueue,
}

impl CaptionExtractor {
    /// An extractor whose packet times are in `time_base`. Raw MPEG-2
    /// uses 1/1200000 s. For other streams, returns `Error::Overflow`
    /// when the reduced time base's numerator or denominator exceeds 32 bits.
    #[inline(always)]
    pub fn new(pool: &Budget, coding: VideoCoding, time_base: TimeBase) -> Result<Self> {
        let ratio = if coding == VideoCoding::Mpeg2Raw {
            RAW_MPEG2_TIME_BASE
        } else {
            (
                u32::try_from(time_base.numerator()).map_err(|_| Error::Overflow)?,
                u32::try_from(time_base.denominator()).map_err(|_| Error::Overflow)?,
            )
        };
        Ok(Self::with_ratio(pool, coding, ratio))
    }

    fn with_ratio(pool: &Budget, coding: VideoCoding, time_base: (u32, u32)) -> Self {
        let (time_base, decode) = match coding {
            VideoCoding::Mpeg2Pes => (
                time_base,
                Decode::Mpeg2(Mpeg2Decode::new(pool, Some(time_base))),
            ),
            VideoCoding::Mpeg2Raw => (
                RAW_MPEG2_TIME_BASE,
                Decode::Mpeg2(Mpeg2Decode::new(pool, None)),
            ),
            VideoCoding::Nal(codec, framing) => (
                time_base,
                Decode::Nal(NalDecode::new(pool, codec, framing, time_base)),
            ),
        };
        Self {
            time_base,
            decode,
            output: FrameQueue::new(pool),
        }
    }

    /// The time base of the frames' times, as numerator and denominator in
    /// seconds.
    #[must_use]
    pub fn time_base(&self) -> (u32, u32) {
        self.time_base
    }

    /// Takes the parameter sets of the decoder configuration record of an
    /// H.264 or HEVC track (`avcC` or `hvcC`, ISO/IEC 14496-15, as MP4 and
    /// Matroska carry it), as a decoder takes them before the stream. Samples
    /// of such tracks often hold no parameter sets of their own, and a picture
    /// whose sets are missing is not decoded, so its captions are lost: call
    /// this before the first packet, also on the new extractor after a seek.
    /// MPEG-2 video ignores it. Charges one work unit per byte.
    ///
    /// # Errors
    ///
    /// When the pool cannot hold the parameter sets. The record remains
    /// unapplied and no work is spent.
    pub fn configure(&mut self, record: &[u8], work: &mut WorkBudget) -> Result<InputProgress> {
        let cost = record.len() as u64;
        if work.remaining() < cost {
            return Ok(InputProgress::Yield);
        }
        if let Decode::Nal(decode) = &mut self.decode {
            decode.configure(record)?;
        }
        work.take(cost);
        Ok(InputProgress::Accepted)
    }

    /// Takes the next packet in decode order. Charges one work unit per byte.
    ///
    /// # Errors
    ///
    /// When the pool cannot hold the frames. The input remains unapplied and
    /// no work is spent.
    pub fn push(
        &mut self,
        packet: VideoPacket<'_>,
        work: &mut WorkBudget,
    ) -> Result<InputProgress> {
        let cost = packet.data.len() as u64;
        if work.remaining() < cost {
            return Ok(InputProgress::Yield);
        }
        match &mut self.decode {
            Decode::Mpeg2(decode) => decode.push(packet.data, packet.pts, &mut self.output),
            Decode::Nal(decode) => decode.push(packet, &mut self.output),
        }?;
        work.take(cost);
        Ok(InputProgress::Accepted)
    }

    /// The end of the stream: settles every frame still waiting.
    ///
    /// # Errors
    ///
    /// When the pool cannot hold the frames; the extractor is then as it was
    /// before the call.
    pub fn finish(&mut self) -> Result<()> {
        match &mut self.decode {
            Decode::Mpeg2(decode) => decode.finish(&mut self.output),
            Decode::Nal(decode) => decode.finish(&mut self.output),
        }
    }

    /// The next settled frame, left for [`pop`](Self::pop) to take.
    #[must_use]
    pub fn peek(&self) -> Option<CaptionFrame<'_>> {
        self.output.front()
    }

    /// The next settled frame, in output order; it stays readable until the
    /// extractor is next used. Frames without caption bytes are not output.
    /// Taking a frame allocates nothing: the bytes of the frames taken are
    /// dropped when frames are next added.
    pub fn pop(&mut self) -> Option<CaptionFrame<'_>> {
        self.output.pop_front()
    }
}
