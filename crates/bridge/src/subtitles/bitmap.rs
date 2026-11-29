//! Owned packet handoff to the PGS and DVD receivers. Each output keeps its
//! packet's owner, and unknown clocks stay unknown.
use super::{
    BitmapQueueAction, MAXIMUM_QUEUE_RECTANGLES, MAXIMUM_QUEUE_SIDE, queue_canvas_dimensions,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, Reservation, Result, Rounding, SourceId, Time, TimeBase,
    WorkBudget,
};
use triergon_subtitles::{compat, pgs};
/// The source, track, generation and configuration a bitmap receiver is bound to;
/// every packet it takes carries the same scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitmapScope {
    /// The player's input.
    pub source: SourceId,
    /// The source track number.
    pub track: u64,
    /// The player's input generation ([`Output::generation`](triergon_playback::Output::generation)).
    pub generation: u64,
    /// The track's configuration revision; a packet of another revision is refused.
    pub configuration: u64,
}
/// One bitmap subtitle packet for a receiver, with caller metadata.
#[derive(Debug)]
pub struct BitmapInput<M> {
    /// The scope the packet was read in.
    pub scope: BitmapScope,
    /// The packet's position in its track.
    pub sequence: u64,
    /// The packet payload.
    pub raw: Bytes,
    /// The packet's timestamps.
    pub clock: pgs::Clock,
    /// The packet's duration in ticks of `clock.timebase`, where known.
    pub duration: Option<i64>,
    /// Caller data kept with the packet.
    pub metadata: M,
}
#[derive(Debug)]
struct Data<M> {
    input: BitmapInput<M>,
    /// Keeps the owner's allocation charged to the pool while it lives.
    _charge: Reservation,
}
/// A shared, budget-charged owner of one admitted packet.
#[derive(Debug)]
pub struct BitmapOwner<M>(Arc<Data<M>>);
impl<M> Clone for BitmapOwner<M> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<M> BitmapOwner<M> {
    /// The packet.
    // Inlining a direct packet accessor raises PGS comparison counts by up to 1.08%.
    #[inline(never)]
    pub fn input(&self) -> &BitmapInput<M> {
        &self.0.input
    }
}
/// A refused packet, returned with the reason.
#[derive(Debug)]
pub struct BitmapRejection<M> {
    /// The packet as it was handed in, metadata included.
    pub input: BitmapInput<M>,
    /// Why it was refused.
    pub error: Error,
}
fn check<M>(pool: &Budget, scope: BitmapScope, input: &BitmapInput<M>) -> Result<()> {
    if input.scope.source != scope.source {
        return Err(Error::SourceMismatch);
    }
    if input.scope.generation != scope.generation {
        return Err(Error::StaleGeneration {
            expected: scope.generation,
            received: input.scope.generation,
        });
    }
    if input.scope.track != scope.track || input.scope.configuration != scope.configuration {
        return Err(Error::Invalid("bitmap source track/configuration fence"));
    }
    if !input.raw.belongs_to(pool) {
        return Err(Error::ForeignPool);
    }
    Ok(())
}

fn packet_queue_start_ns(clock: pgs::Clock) -> i64 {
    let known = |tick: &i64| *tick != i64::MIN;
    clock
        .pts
        .filter(known)
        .or_else(|| clock.dts.filter(known))
        .map_or(0, |tick| {
            clock
                .timebase
                .rescale(tick, TimeBase::NANOSECONDS, Rounding::NearestAway)
                .unwrap_or(i64::MIN)
        })
}
#[expect(
    clippy::result_large_err,
    reason = "returns exact caller metadata and packet on admission failure"
)]
fn owner<M>(
    pool: &Budget,
    scope: BitmapScope,
    input: BitmapInput<M>,
) -> std::result::Result<BitmapOwner<M>, BitmapRejection<M>> {
    if let Err(error) = check(pool, scope, &input) {
        return Err(BitmapRejection { input, error });
    }
    allocate_owner(pool, input)
}

#[expect(
    clippy::result_large_err,
    reason = "returns exact caller metadata and packet on allocation failure"
)]
fn allocate_owner<M>(
    pool: &Budget,
    input: BitmapInput<M>,
) -> std::result::Result<BitmapOwner<M>, BitmapRejection<M>> {
    // Estimate the Arc allocation as two atomic counters followed by the data,
    // including the padding required by the caller metadata's alignment.
    let layout = match std::alloc::Layout::new::<[std::sync::atomic::AtomicUsize; 2]>()
        .extend(std::alloc::Layout::new::<Data<M>>())
    {
        Ok((layout, _)) => layout.pad_to_align(),
        Err(_) => {
            return Err(BitmapRejection {
                input,
                error: Error::Overflow,
            });
        }
    };
    let charge = match pool.reserve(layout.size()) {
        Ok(x) => x,
        Err(error) => return Err(BitmapRejection { input, error }),
    };
    Ok(BitmapOwner(Arc::new(Data {
        input,
        _charge: charge,
    })))
}
/// The PGS receiver of `compat::pgs` over one track's packets, in order, one pending
/// packet at a time.
#[derive(Debug)]
pub struct PgsBridge<M> {
    pool: Budget,
    scope: BitmapScope,
    decoder: compat::pgs::Decoder,
    pending: Option<PgsPacket<M>>,
    end: PgsEnd,
    maximum_packet: usize,
}

#[derive(Debug)]
struct PgsPacket<M> {
    owner: BitmapOwner<M>,
    pushed: bool,
}

#[derive(Clone, Copy, Debug)]
enum PgsEnd {
    Open,
    Ending,
    Draining,
}
/// One decoded packet with the receiver's output for it.
#[derive(Debug)]
pub struct PgsOutput<M> {
    /// The packet, owned until the output is dropped.
    pub packet: BitmapOwner<M>,
    /// The receiver's output for it.
    pub decoded: compat::pgs::DecodedPacket,
}

/// What a packet-clock bitmap queue does for one PGS output.
pub type PgsQueueAction<'a> = BitmapQueueAction<PgsQueuePicture<'a>>;

/// A PGS picture for a packet-clock bitmap queue.
#[derive(Clone, Copy, Debug)]
pub struct PgsQueuePicture<'a> {
    /// The start on the packet clock in nanoseconds: the PTS, else the DTS, else zero.
    pub start_ns: i64,
    /// The presentation canvas in pixels, when each side lies within 160 to 8,192.
    pub canvas: Option<[u16; 2]>,
    rectangles: &'a [compat::pgs::Rect],
}

impl<'a> PgsQueuePicture<'a> {
    /// The displayable rectangles: nonempty, at most 8,192 pixels on a side, and with
    /// every pixel present.
    pub fn rectangles(self) -> impl Iterator<Item = &'a compat::pgs::Rect> {
        self.rectangles.iter().filter(|r| {
            r.width > 0
                && r.height > 0
                && u32::from(r.width) <= MAXIMUM_QUEUE_SIDE
                && u32::from(r.height) <= MAXIMUM_QUEUE_SIDE
                && r.stride >= r.width
                && r.pixels().len()
                    >= usize::from(r.stride) * (usize::from(r.height) - 1) + usize::from(r.width)
        })
    }
}

impl<M> PgsOutput<M> {
    /// Project the receiver's first event to the packet-clock bitmap
    /// queue. A zero-rectangle event clears the track. An absent event or an
    /// event whose rectangles cannot be displayed leaves the queue unchanged.
    pub fn packet_clock_action(&self) -> Option<PgsQueueAction<'_>> {
        let event = self.decoded.subtitle()?;
        let start_ns = packet_queue_start_ns(self.packet.input().clock);
        let rectangles = event.rectangles();
        if rectangles.is_empty() {
            return Some(PgsQueueAction::Clear { at_ns: start_ns });
        }
        let [width, height] = self.decoded.canvas;
        let canvas =
            queue_canvas_dimensions(u32::from(width), u32::from(height)).then_some([width, height]);
        let picture = PgsQueuePicture {
            start_ns,
            canvas,
            rectangles: &rectangles[..rectangles.len().min(MAXIMUM_QUEUE_RECTANGLES)],
        };
        picture
            .rectangles()
            .next()
            .map(|_| PgsQueueAction::Show(picture))
    }
}

/// One step of a [`PgsBridge`].
#[derive(Debug)]
pub enum PgsStep<M> {
    /// The work budget ran out, or input was pushed: step again.
    Yield,
    /// Provide the next packet, or `finish`.
    NeedPacket,
    /// One decoded packet.
    Output(PgsOutput<M>),
    /// After `finish`, the receiver drained.
    Finished,
}
impl<M> PgsBridge<M> {
    /// A receiver for packets of `scope`.
    pub fn new(
        pool: &Budget,
        scope: BitmapScope,
        limits: compat::pgs::Limits,
        config: compat::pgs::Options,
    ) -> Result<Self> {
        let decoder = compat::pgs::Decoder::new(pool, config, limits)?;
        Ok(Self {
            pool: pool.clone(),
            scope,
            decoder,
            pending: None,
            end: PgsEnd::Open,
            maximum_packet: limits.max_packet_bytes,
        })
    }
    /// Takes the next packet. Refuses it, returning it, while a packet is pending or
    /// after `finish` (`Invalid`), above the packet limit (`Limit`), outside the scope,
    /// or when its owner cannot be charged.
    #[expect(
        clippy::result_large_err,
        reason = "returns exact packet owner on refusal"
    )]
    pub fn provide(
        &mut self,
        input: BitmapInput<M>,
    ) -> std::result::Result<(), BitmapRejection<M>> {
        if self.pending.is_some() || !matches!(self.end, PgsEnd::Open) {
            return Err(BitmapRejection {
                input,
                error: Error::Invalid("bitmap packet pending or finished"),
            });
        }
        if input.raw.len() > self.maximum_packet {
            let requested = input.raw.len();
            return Err(BitmapRejection {
                input,
                error: Error::Limit {
                    requested,
                    maximum: self.maximum_packet,
                },
            });
        }
        self.pending = Some(PgsPacket {
            owner: owner(&self.pool, self.scope, input)?,
            pushed: false,
        });
        Ok(())
    }
    /// Marks the end of the track's packets.
    pub fn finish(&mut self) {
        if matches!(self.end, PgsEnd::Open) {
            self.end = PgsEnd::Ending;
        }
    }
    /// Binds the receiver to a new scope with fresh decoder state, dropping a pending
    /// packet; `false` when `work` had no work left. Fails with `Invalid` for the current
    /// scope.
    pub fn reset(
        &mut self,
        scope: BitmapScope,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if scope == self.scope {
            return Err(Error::Invalid(
                "bitmap reset needs a new source generation/configuration fence",
            ));
        }
        if !work.try_charge(1) {
            return Ok(false);
        }
        self.decoder.reset(cancel)?;
        self.pending = None;
        self.end = PgsEnd::Open;
        self.scope = scope;
        Ok(true)
    }
    /// Decodes within `work`. A malformed packet fails the decoder. Reset
    /// to a new scope before submitting more packets.
    pub fn step(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<PgsStep<M>> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if work.remaining() == 0 {
            return Ok(PgsStep::Yield);
        }
        if let Some(packet) = &mut self.pending {
            if !packet.pushed {
                work.try_charge(1);
                let input = packet.owner.input();
                self.decoder.push(input.raw.clone(), &input.clock, cancel)?;
                packet.pushed = true;
                return Ok(PgsStep::Yield);
            }
        } else {
            match self.end {
                PgsEnd::Open => return Ok(PgsStep::NeedPacket),
                PgsEnd::Ending => {
                    work.try_charge(1);
                    self.decoder.finish_input(cancel)?;
                    self.end = PgsEnd::Draining;
                }
                PgsEnd::Draining => {}
            }
        }
        match self.decoder.poll(work, cancel)? {
            compat::pgs::Status::Yield => Ok(PgsStep::Yield),
            compat::pgs::Status::End => Ok(PgsStep::Finished),
            compat::pgs::Status::NeedInput => {
                self.pending = None;
                Ok(PgsStep::NeedPacket)
            }
            compat::pgs::Status::Ready => Ok(PgsStep::Output(PgsOutput {
                packet: self
                    .pending
                    .as_ref()
                    .ok_or(Error::Internal("PGS packet owner"))?
                    .owner
                    .clone(),
                decoded: self.decoder.take_output(cancel)?,
            })),
        }
    }
}
/// The settings and bounds of a [`DvdReceiver`]'s decoder.
#[derive(Clone, Debug, Default)]
pub struct DvdBridgeConfig {
    /// The palette, canvas and forced-only choice, usually read from the track's
    /// VobSub configuration text.
    pub settings: compat::dvd::Options,
    /// The largest subpicture unit in bytes and decoded area in pixels.
    pub limits: compat::dvd::Limits,
}

/// One presented DVD subpicture, owned: its display offsets after the packet
/// clock, its rectangle, colours (4, or 256 for eight-bit pixels) and
/// `width * height` colour indices, row by row.
#[derive(Debug)]
pub struct DvdPicture {
    /// The display start after the packet clock, in milliseconds.
    pub start_ms: u32,
    /// The stop offset, else the packet's duration as FFmpeg's decode API
    /// ends a subtitle without a stop; 0 when neither is known.
    pub end_ms: u32,
    /// Whether the subpicture is forced.
    pub forced: bool,
    /// The left edge on the canvas, in pixels.
    pub x: u16,
    /// The top edge on the canvas, in pixels.
    pub y: u16,
    /// The width in pixels.
    pub width: u16,
    /// The height in pixels.
    pub height: u16,
    palette: BudgetVec<u32>,
    pixels: Bytes,
}

impl DvdPicture {
    /// Palette indexed by each pixel, with 4 or 256 packed ARGB entries.
    pub fn palette(&self) -> &[u32] {
        self.palette.as_slice()
    }

    /// Borrows `width` palette indices at row `y`, or returns `None` at or beyond `height`.
    pub fn row(&self, y: u16) -> Option<&[u8]> {
        let width = usize::from(self.width);
        (y < self.height).then(|| &self.pixels[usize::from(y) * width..][..width])
    }

    fn copy(pool: &Budget, subtitle: compat::dvd::Subtitle<'_>) -> Result<Self> {
        let b = subtitle.bitmap;
        let (width, height) = (usize::from(b.width), usize::from(b.height));
        let mut rows = BudgetVec::new(pool);
        rows.try_reserve_exact(width * height)?;
        for y in 0..height {
            rows.try_extend_from_slice(&b.pixels[y * b.stride..][..width])?;
        }
        let pixels = rows.freeze().map_err(|failure| failure.error)?;
        let mut palette = BudgetVec::new(pool);
        palette.try_extend_from_slice(b.palette)?;
        Ok(Self {
            start_ms: subtitle.start_ms,
            end_ms: subtitle.end_ms,
            forced: subtitle.forced,
            x: b.x,
            y: b.y,
            width: b.width,
            height: b.height,
            palette,
            pixels,
        })
    }
}

/// A display offset and its position on the packet's timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DvdDisplayBoundary {
    /// The offset after the packet clock, in milliseconds.
    pub milliseconds: u32,
    /// The packet's PTS plus the offset; `None` without a PTS.
    pub at: Option<Time>,
}

/// A picture placed on its packet's timeline.
#[derive(Clone, Copy, Debug)]
pub struct DvdPresentation<'a> {
    /// The decoded subpicture.
    pub picture: &'a DvdPicture,
    /// When it appears.
    pub show: DvdDisplayBoundary,
    /// `None` for a subpicture without a stop.
    pub clear: Option<DvdDisplayBoundary>,
}

/// A DVD picture ready for a packet-clock indexed subtitle queue.
#[derive(Clone, Copy, Debug)]
pub struct DvdQueuePicture<'a> {
    /// The start on the packet clock in nanoseconds: the PTS, else the DTS, else zero.
    pub start_ns: i64,
    /// The configuration's canvas, when each side lies within 160 to 8,192.
    pub canvas: Option<[u32; 2]>,
    /// The decoded subpicture.
    pub picture: &'a DvdPicture,
}

/// One decoded packet and what it presents.
#[derive(Debug)]
pub struct DvdOutput<M> {
    /// The packet, owned until the output is dropped.
    pub packet: BitmapOwner<M>,
    /// The subpicture the packet completes, if any.
    pub picture: Option<DvdPicture>,
    /// The canvas of the decoder's settings (the configuration's `size:`).
    pub canvas: Option<[u32; 2]>,
}

impl<M> DvdOutput<M> {
    /// The picture's display boundaries on the packet's PTS. Without a PTS,
    /// absolute times stay unknown and the offsets remain.
    pub fn presentation(&self) -> Result<Option<DvdPresentation<'_>>> {
        let Some(picture) = &self.picture else {
            return Ok(None);
        };
        let clock = self.packet.input().clock;
        let boundary = |milliseconds: u32| -> Result<DvdDisplayBoundary> {
            let at = clock
                .pts
                .map(|pts| {
                    Time::from_ticks(i128::from(pts), clock.timebase)?
                        .checked_add(Time::new(i128::from(milliseconds), 1_000)?)
                })
                .transpose()?;
            Ok(DvdDisplayBoundary { milliseconds, at })
        };
        Ok(Some(DvdPresentation {
            picture,
            show: boundary(picture.start_ms)?,
            clear: (picture.end_ms != 0)
                .then(|| boundary(picture.end_ms))
                .transpose()?,
        }))
    }

    /// The picture for a packet-clock bitmap queue: start at packet PTS, fall back to DTS,
    /// then zero. The queue ends a picture when its track is superseded or
    /// cleared. Use `presentation` for DVD's explicit display offsets. The
    /// canvas is the configuration's, when the queue can place pictures on it.
    pub fn packet_clock_picture(&self) -> Option<DvdQueuePicture<'_>> {
        let picture = self.picture.as_ref()?;
        Some(DvdQueuePicture {
            start_ns: packet_queue_start_ns(self.packet.input().clock),
            canvas: self.canvas.filter(|&[w, h]| queue_canvas_dimensions(w, h)),
            picture,
        })
    }
}

/// One step of a [`DvdReceiver`].
#[derive(Debug)]
pub enum DvdReceiverStep<M> {
    /// The work budget ran out: step again.
    Yield,
    /// Provide the next packet, or `finish`.
    NeedPacket,
    /// One decoded packet.
    Output(DvdOutput<M>),
    /// After `finish`, the receiver drained.
    Finished,
}

/// FFmpeg's DVD receiver ([`compat::dvd::Decoder`]) over one track's packets,
/// in order, with one pending packet. Units are reassembled across packets
/// and the colour state carries over between them within the current source,
/// track and generation.
#[derive(Debug)]
pub struct DvdReceiver<M> {
    pool: Budget,
    scope: BitmapScope,
    decoder: compat::dvd::Decoder,
    canvas: Option<[u32; 2]>,
    packet: Option<DvdPacket<M>>,
    last_sequence: Option<u64>,
    finished: bool,
}

#[derive(Debug)]
struct DvdPacket<M> {
    owner: BitmapOwner<M>,
    resume: bool,
}

impl<M> DvdReceiver<M> {
    /// A receiver for packets of `scope`.
    pub fn new(pool: &Budget, scope: BitmapScope, config: DvdBridgeConfig) -> Self {
        Self {
            pool: pool.clone(),
            scope,
            canvas: config.settings.canvas,
            decoder: compat::dvd::Decoder::new(pool, config.settings, config.limits),
            packet: None,
            last_sequence: None,
            finished: false,
        }
    }

    /// Takes the next packet. Refuses it, returning it, outside the scope, while a
    /// packet is pending or after `finish`, or when its `sequence` does not increase
    /// (`Invalid`).
    #[expect(
        clippy::result_large_err,
        reason = "returns exact source packet and metadata on admission failure"
    )]
    pub fn provide(
        &mut self,
        input: BitmapInput<M>,
    ) -> std::result::Result<(), BitmapRejection<M>> {
        if let Err(error) = check(&self.pool, self.scope, &input) {
            return Err(BitmapRejection { input, error });
        }
        if self.packet.is_some() || self.finished {
            return Err(BitmapRejection {
                input,
                error: Error::Invalid("DVD receiver packet pending or finished"),
            });
        }
        let sequence = input.sequence;
        if self.last_sequence.is_some_and(|last| sequence <= last) {
            return Err(BitmapRejection {
                input,
                error: Error::Invalid("DVD receiver packet sequence"),
            });
        }
        self.packet = Some(DvdPacket {
            owner: owner(&self.pool, self.scope, input)?,
            resume: false,
        });
        self.last_sequence = Some(sequence);
        Ok(())
    }

    /// Marks the end of the track's packets.
    pub fn finish(&mut self) {
        self.finished = true;
    }

    /// A new playback scope starts with its own decoder state and settings.
    /// Outputs already handed to the caller keep their original scope.
    pub fn reset(
        &mut self,
        scope: BitmapScope,
        config: DvdBridgeConfig,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if scope == self.scope {
            return Err(Error::Invalid(
                "DVD receiver reset needs a new bitmap scope",
            ));
        }
        if !work.try_charge(1) {
            return Ok(false);
        }
        *self = Self::new(&self.pool, scope, config);
        Ok(true)
    }

    /// Decode the pending packet. Running out of work or memory keeps it
    /// pending; any other error drops it. Cancellation ends the receiver.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<DvdReceiverStep<M>> {
        if cancel.load(Ordering::Relaxed) {
            self.decoder.abandon();
            self.packet = None;
            self.finished = true;
            return Err(Error::Cancelled);
        }
        let Some(mut packet) = self.packet.take() else {
            return Ok(if self.finished {
                DvdReceiverStep::Finished
            } else {
                DvdReceiverStep::NeedPacket
            });
        };
        let status = if packet.resume {
            self.decoder.resume(work)
        } else {
            self.decoder.decode(&packet.owner.input().raw, work)
        };
        packet.resume = matches!(status, Ok(compat::dvd::Status::Yield));
        let picture = match status {
            Ok(compat::dvd::Status::Yield) => {
                self.packet = Some(packet);
                return Ok(DvdReceiverStep::Yield);
            }
            Ok(compat::dvd::Status::Nothing) => None,
            Ok(compat::dvd::Status::Ready(subtitle)) => match DvdPicture::copy(
                &self.pool,
                match packet_milliseconds(packet.owner.input()) {
                    Some(ms) => subtitle.ending_with_packet(ms),
                    None => subtitle,
                },
            ) {
                Ok(picture) => Some(picture),
                Err(error) => {
                    self.packet = Some(packet);
                    self.decoder.rewind()?;
                    return Err(error);
                }
            },
            Err(error @ Error::Backpressure { .. }) => {
                self.packet = Some(packet);
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        Ok(DvdReceiverStep::Output(DvdOutput {
            packet: packet.owner,
            picture,
            canvas: self.canvas,
        }))
    }
}

/// A positive packet duration in milliseconds, rounded as FFmpeg rescales it.
fn packet_milliseconds<M>(input: &BitmapInput<M>) -> Option<u32> {
    let duration = input.duration.filter(|&d| d > 0)?;
    let ms = input
        .clock
        .timebase
        .rescale(duration, TimeBase::MILLISECONDS, Rounding::NearestAway)
        .ok()?;
    Some(u32::try_from(ms).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod arc_layout_regression {
    use super::*;
    use std::mem::{align_of, size_of};
    use std::sync::atomic::AtomicUsize;

    #[repr(align(4096))]
    struct AlignedMetadata(u8);

    // The allocation an `Arc` makes: two counters, then the data.
    #[repr(C)]
    struct ArcStorageWitness<T> {
        _strong: AtomicUsize,
        _weak: AtomicUsize,
        _data: T,
    }

    fn fixture(pool: &Budget, raw: Bytes) -> BitmapInput<AlignedMetadata> {
        assert!(raw.belongs_to(pool));
        BitmapInput {
            scope: BitmapScope {
                source: SourceId(6001),
                track: 3,
                generation: 7,
                configuration: 2,
            },
            sequence: 11,
            raw,
            clock: pgs::Clock {
                pts: None,
                dts: None,
                timebase: TimeBase::new(1, 90_000).unwrap(),
            },
            duration: None,
            metadata: AlignedMetadata(17),
        }
    }

    #[test]
    fn overaligned_owner_charge_tracks_arc_storage_and_retention() {
        let pool = Budget::new(1 << 20).unwrap();
        let raw = Bytes::copy_from_slice(&pool, b"source owner layout proof").unwrap();
        let input = fixture(&pool, raw.clone());
        let scope = input.scope;
        let before = pool.used();
        let Ok(value) = owner(&pool, scope, input) else {
            panic!("sufficient policy refused valid aligned metadata")
        };
        let required = size_of::<ArcStorageWitness<Data<AlignedMetadata>>>();
        let actual = pool.used() - before;
        println!(
            "ARC_LAYOUT word={} data_size={} data_alignment={} charged={} required={}",
            size_of::<usize>(),
            size_of::<Data<AlignedMetadata>>(),
            align_of::<Data<AlignedMetadata>>(),
            actual,
            required
        );
        assert_eq!(align_of::<Data<AlignedMetadata>>(), 4096);
        assert_eq!(
            actual, required,
            "Arc reservation must include padding before aligned metadata"
        );
        let retained = value.clone();
        drop(value);
        assert_eq!(pool.used(), before + required);
        assert_eq!(retained.input().metadata.0, 17);
        assert_eq!(retained.input().raw.as_ref(), raw.as_ref());
        drop(retained);
        assert_eq!(pool.used(), before);
        drop(raw);
        assert_eq!(pool.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn overaligned_owner_refuses_tight_budget_and_returns_original_input() {
        let pool = Budget::new(1 << 20).unwrap();
        let raw = Bytes::copy_from_slice(&pool, b"source owner limit proof").unwrap();
        let input = fixture(&pool, raw.clone());
        let scope = input.scope;
        let required = size_of::<ArcStorageWitness<Data<AlignedMetadata>>>();
        let held = pool.reserve(pool.available() - (required - 1)).unwrap();
        let before = pool.used();
        match owner(&pool, scope, input) {
            Ok(value) => {
                println!(
                    "ARC_LIMIT available_before={} required={} incorrectly_charged={}",
                    required - 1,
                    required,
                    pool.used() - before
                );
                drop(value);
                panic!(
                    "aligned Arc allocation must refuse when required storage exceeds available policy by one byte"
                );
            }
            Err(rejected) => {
                assert!(matches!(rejected.error, Error::Backpressure { .. }));
                assert_eq!(rejected.input.scope, scope);
                assert_eq!(rejected.input.metadata.0, 17);
                assert_eq!(rejected.input.raw.as_ref(), raw.as_ref());
                assert_eq!(pool.used(), before);
            }
        }
        drop(held);
        drop(raw);
        assert_eq!(pool.used(), Budget::control_storage_bytes());
    }
}
