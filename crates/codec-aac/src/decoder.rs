//! raw_data_block() decoding: element parsing, channel mapping, per-channel state and
//! output assembly.

use crate::cce::{Channel, CouplingPoint};
use crate::compat::ffmpeg::{
    Policy, extensions::Policy as ExtensionPolicy, layout::Policy as RawLayout,
};
use crate::error::{DecodeError, Feature, Result};
use crate::filterbank::Filterbank;
use crate::ics::{
    ChannelData, CoreCfg, IcsInfo, MAX_SFB, ObjectType, WindowShape, apply_intensity, apply_ms,
    apply_tns, correlate_noise, parse_ics, parse_ics_info,
};
use crate::pce::{Pce, parse_pce};
use crate::tables::SAMPLE_RATES;
use crate::{Concealment, ltp, pred, sbr};
use triergon_bitstream::CachedBitReader;
use triergon_codec::{AudioFrame, Budget, ChannelLayout, Charged, Reservation, Speaker};

pub(crate) trait Framing {
    /// Targets reserved for a coupling element when it is created.
    const COUPLING_TARGETS: usize;
    /// Charges room in `out` for the `blocks` of an access unit.
    fn reserve(core: &mut Core, out: &mut AudioFrame, blocks: usize) -> Result<()>;
    /// Acts on a program configuration element coded in a block.
    fn program(core: &mut Core, program: Pce, out: &mut AudioFrame, blocks: usize) -> Result<()>;
    /// Acts on the `extension` type of a fill element with `bits` of payload after it.
    fn fill(core: &mut Core, br: &CachedBitReader<'_>, extension: u32, bits: usize) -> Result<()>;
    /// The element a coded SCE, CPE or LFE with `tag` decodes into.
    fn locate(
        core: &mut Core,
        id: ElementId,
        tag: u8,
        walk: &mut Walk,
        out: &mut AudioFrame,
        blocks: usize,
    ) -> Result<Located>;
    /// Checks a block that has reached its END element and byte alignment.
    fn close(core: &Core, br: &CachedBitReader<'_>, walk: &Walk) -> Result<()>;
    /// Transforms the block's channels and delivers them to `frame`.
    fn finish(core: &mut Core, frame: &mut AudioFrame) -> Result<()>;
}

/// The audible elements a block has coded so far: by kind, and in all.
#[derive(Default)]
pub(crate) struct Walk {
    occurrences: [usize; 4],
    audible: usize,
}

/// Where a coded SCE, CPE or LFE decodes to.
pub(crate) struct Located {
    element: usize,
    /// The channel of a pair that a single channel element fills in its place.
    half: Option<usize>,
}

enum AdtsBlock {}
enum RawBlock {}

impl Framing for AdtsBlock {
    const COUPLING_TARGETS: usize = 0;

    /// Grows `out` only when it is too small: an earlier block's planes stay in it.
    fn reserve(core: &mut Core, out: &mut AudioFrame, blocks: usize) -> Result<()> {
        let (channels, len) = (core.layout.channels(), blocks * core.frame_len());
        if out.planes.len() < channels || out.planes[..channels].iter().any(|p| p.capacity() < len)
        {
            out.try_resize(channels, len, &mut core.output_charge)?;
            out.clear();
        }
        Ok(())
    }

    /// A new program of channel configuration zero replaces the layout.
    fn program(core: &mut Core, program: Pce, out: &mut AudioFrame, blocks: usize) -> Result<()> {
        if core.configuration().channel_config == 0 && core.pce.as_ref() != Some(&program) {
            let (slots, plane_order) = pce_slots(&program, true);
            core.switch_layout(slots, plane_order, out, blocks)?;
            core.pce = Some(program);
        }
        Ok(())
    }

    /// An encoder signature in plain fill data sets the priming discard when asked for.
    fn fill(core: &mut Core, br: &CachedBitReader<'_>, extension: u32, bits: usize) -> Result<()> {
        if extension == 0
            && bits >= 13 + 7 * 8
            && core.priming_policy == crate::compat::ffmpeg::priming::Policy::EncoderSignature
            && has_libfaac_signature(br, bits)
        {
            core.skip_samples = 1024;
        }
        Ok(())
    }

    fn locate(
        core: &mut Core,
        id: ElementId,
        tag: u8,
        walk: &mut Walk,
        out: &mut AudioFrame,
        blocks: usize,
    ) -> Result<Located> {
        core.locate_adts(id, tag, walk, out, blocks)
    }

    fn close(_core: &Core, _br: &CachedBitReader<'_>, _walk: &Walk) -> Result<()> {
        Ok(())
    }

    fn finish(core: &mut Core, frame: &mut AudioFrame) -> Result<()> {
        core.finish_adts();
        core.emit_planes(frame)
    }
}

impl Framing for RawBlock {
    const COUPLING_TARGETS: usize = 8;

    /// Charges the caller's capacity before signal history advances.
    fn reserve(core: &mut Core, out: &mut AudioFrame, blocks: usize) -> Result<()> {
        let (channels, len) = (core.layout.channels(), blocks * core.frame_len());
        Ok(out.try_resize(channels, len, &mut core.output_charge)?)
    }

    /// The out-of-band program stays in effect.
    fn program(_: &mut Core, _: Pce, _: &mut AudioFrame, _: usize) -> Result<()> {
        Ok(())
    }

    fn fill(_: &mut Core, _: &CachedBitReader<'_>, extension: u32, _: usize) -> Result<()> {
        if matches!(extension, EXT_SBR_DATA | EXT_SBR_DATA_CRC) {
            return Err(DecodeError::Unsupported(Feature::RawSbr));
        }
        Ok(())
    }

    fn locate(
        core: &mut Core,
        id: ElementId,
        tag: u8,
        walk: &mut Walk,
        _out: &mut AudioFrame,
        _blocks: usize,
    ) -> Result<Located> {
        core.locate_raw(id, tag, walk)
    }

    /// A raw access unit is one block that codes every element of its layout.
    fn close(core: &Core, br: &CachedBitReader<'_>, walk: &Walk) -> Result<()> {
        if br.overrun() || br.left() != 0 {
            return Err(DecodeError::Invalid("AAC access unit extent"));
        }
        if walk.audible != core.slots.len() {
            return Err(DecodeError::Invalid("incomplete raw AAC channel layout"));
        }
        Ok(())
    }

    fn finish(core: &mut Core, frame: &mut AudioFrame) -> Result<()> {
        core.finish_raw(frame);
        Ok(())
    }
}

/// The syntactic elements of a raw data block, by their 3-bit `id_syn_ele` (ISO/IEC
/// 14496-3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ElementId {
    Sce = 0,
    Cpe = 1,
    Cce = 2,
    Lfe = 3,
    Dse = 4,
    Pce = 5,
    Fil = 6,
    End = 7,
}

impl ElementId {
    /// The element the low three bits of `bits` name.
    #[inline(always)]
    fn from_bits(bits: u32) -> ElementId {
        match bits & 7 {
            0 => ElementId::Sce,
            1 => ElementId::Cpe,
            2 => ElementId::Cce,
            3 => ElementId::Lfe,
            4 => ElementId::Dse,
            5 => ElementId::Pce,
            6 => ElementId::Fil,
            _ => ElementId::End,
        }
    }
}

/// Which scale-factor bands carry mid/side stereo.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MsMask {
    None,
    PerBand,
    All,
}

impl MsMask {
    fn read(br: &mut CachedBitReader<'_>, info: &IcsInfo, mask: &mut [bool]) -> Result<Self> {
        let mode = match br.read(2) {
            0 => return Ok(Self::None),
            1 => Self::PerBand,
            2 => Self::All,
            _ => return Err(DecodeError::Invalid("ms_mask_present 3")),
        };
        for group in mask.chunks_exact_mut(MAX_SFB).take(info.num_window_groups) {
            let bands = &mut group[..info.max_sfb];
            match mode {
                Self::PerBand => bands.fill_with(|| br.bit()),
                Self::All => bands.fill(true),
                Self::None => {}
            }
        }
        Ok(mode)
    }
}

const EXT_SBR_DATA: u32 = 13;
const EXT_SBR_DATA_CRC: u32 = 14;
/// Samples per channel of one raw data block with SBR.
const SBR_FRAME_LEN: usize = 2048;
const PNS_INITIAL_STATE: u32 = 0x1f2e3d4c;

#[derive(Clone, Copy)]
pub(crate) enum FixedLayout {
    Adts(Policy),
    Raw(RawLayout),
}

/// Signal history of the prediction tool selected by this channel's profile.
#[derive(Debug)]
enum Prediction {
    None,
    Main(pred::PredState),
    Ltp(ltp::LtpState),
}

/// Persistent per-channel state.
#[derive(Debug)]
pub(crate) struct ChannelState {
    overlap: [f32; 1024],
    prev_shape: WindowShape,
    prediction: Prediction,
}

impl ChannelState {
    #[cfg(test)]
    fn assert_same_state(&self, fresh: &Self) {
        assert_state_fields!(self, fresh; [overlap, prev_shape], []);
        match (&self.prediction, &fresh.prediction) {
            (Prediction::None, Prediction::None) => {}
            (Prediction::Main(state), Prediction::Main(fresh)) => state.assert_same_state(fresh),
            (Prediction::Ltp(state), Prediction::Ltp(fresh)) => state.assert_same_state(fresh),
            _ => panic!("renewal changed the channel prediction kind"),
        }
    }

    fn new(budget: &Budget, aot: ObjectType) -> Result<ChannelState> {
        Ok(ChannelState {
            overlap: [0.0; 1024],
            prev_shape: WindowShape::Sine,
            prediction: match aot {
                ObjectType::Lc => Prediction::None,
                ObjectType::Main => Prediction::Main(pred::PredState::new(budget)?),
                ObjectType::Ltp => Prediction::Ltp(ltp::LtpState::new(budget)?),
            },
        })
    }

    fn reset(&mut self) {
        self.overlap.fill(0.0);
        self.prev_shape = WindowShape::Sine;
        match &mut self.prediction {
            Prediction::None => {}
            Prediction::Main(predictor) => predictor.reset(),
            Prediction::Ltp(predictor) => predictor.reset(),
        }
    }
}

/// SBR state for an element of `kind` at core sampling-frequency index `frequency_index`.
fn new_sbr(
    budget: &Budget,
    frequency_index: usize,
    kind: ElementId,
    policy: ExtensionPolicy,
) -> Result<Charged<Box<sbr::Sbr>>> {
    let mut s = sbr::Sbr::new(
        SAMPLE_RATES[frequency_index],
        kind == ElementId::Cpe,
        budget,
    )?;
    s.set_policy(policy);
    Ok(Charged::boxed(budget, s)?)
}

/// One output slot: syntactic element + speakers of its channel(s).
#[derive(Clone, Debug)]
struct Slot {
    kind: ElementId,
    tag: u8,
    speakers: [Option<Speaker>; 2],
    /// Output plane of each channel. A single-channel slot has no second plane.
    planes: [Option<u8>; 2],
}

/// Order of the output planes after resolving the speakers of a program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlaneOrder {
    Native,
    Program,
}

/// Channels that have been decoded in the current block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum DecodedChannels {
    None = 0,
    First = 1,
    Second = 2,
    Both = 3,
}

impl DecodedChannels {
    fn includes(self, channel: usize) -> bool {
        self as u8 & (1 << channel) != 0
    }

    fn with(self, channel: usize) -> Self {
        match (self, channel) {
            (Self::Both, _) | (Self::First, 1) | (Self::Second, 0) => Self::Both,
            (_, 0) => Self::First,
            _ => Self::Second,
        }
    }
}

/// Element instance state (channels + SBR).
#[derive(Debug)]
pub(crate) struct ElementState {
    kind: ElementId,
    tag: u8,
    ch: [ChannelState; 2],
    pub(crate) sbr: Option<Charged<Box<sbr::Sbr>>>,
    /// Time output of the core for this frame (per channel, 1024 samples), and after SBR/PS
    /// up to 2048.
    out: [[f32; 2048]; 2],
    /// An SCE can fill one channel of an element with a CPE slot.
    decoded: DecodedChannels,
    /// Spectral data of the current frame (filterbank deferred to the END element).
    cd: [Charged<Box<ChannelData>>; 2],
    /// element_instance_tag as coded in the bitstream this block (CCE targets refer to it).
    bs_tag: u8,
}

impl ElementState {
    #[cfg(test)]
    fn assert_same_state(&self, fresh: &Self) {
        assert_state_fields!(self, fresh; [kind, tag, out, decoded, bs_tag], []);
        for (channel, fresh) in self.ch.iter().zip(&fresh.ch) {
            channel.assert_same_state(fresh);
        }
        for (data, fresh) in self.cd.iter().zip(&fresh.cd) {
            assert_eq!(***data, ***fresh);
            assert_eq!(data.charged_bytes(), fresh.charged_bytes());
        }
        match (&self.sbr, &fresh.sbr) {
            (Some(sbr), Some(fresh)) => {
                sbr.assert_same_state(fresh);
                assert_eq!(sbr.charged_bytes(), fresh.charged_bytes());
            }
            (None, None) => {}
            _ => panic!("renewal changed whether the element supports SBR"),
        }
    }

    fn new(budget: &Budget, aot: ObjectType, kind: ElementId, tag: u8) -> Result<ElementState> {
        Ok(ElementState {
            kind,
            tag,
            ch: [
                ChannelState::new(budget, aot)?,
                ChannelState::new(budget, aot)?,
            ],
            sbr: None,
            out: [[0.0; 2048]; 2],
            decoded: DecodedChannels::None,
            cd: [
                Charged::boxed(budget, ChannelData::new())?,
                Charged::boxed(budget, ChannelData::new())?,
            ],
            bs_tag: tag,
        })
    }

    /// Return to the state of `new` in place: a layout switch reuses the element of an
    /// identity both layouts have without charging it again.
    fn renew(&mut self) {
        for channel in &mut self.ch {
            channel.reset();
        }
        if let Some(sbr) = &mut self.sbr {
            sbr.renew();
        }
        self.out = [[0.0; 2048]; 2];
        self.decoded = DecodedChannels::None;
        for cd in &mut self.cd {
            ***cd = ChannelData::new();
        }
        self.bs_tag = self.tag;
    }
}

/// The implicit extensions that determine the core's output format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtensionMode {
    Core,
    Sbr,
    SbrWithParametricStereo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Configuration {
    aot: ObjectType,
    frequency_index: u8,
    channel_config: u8,
}

impl Configuration {
    const INITIAL: Self = Self {
        aot: ObjectType::Lc,
        frequency_index: 4,
        channel_config: 0,
    };

    fn frequency_index(self) -> usize {
        usize::from(self.frequency_index)
    }
}

#[derive(Debug)]
pub(crate) struct Core {
    configuration: Option<Configuration>,
    slots: Vec<Slot>,
    layout: ChannelLayout,
    pub(crate) elements: Vec<Charged<Box<ElementState>>>,
    pub(crate) fb: Filterbank,
    pub(crate) random: u32,
    extension: ExtensionMode,
    pce: Option<Pce>,
    /// Keep PCE element order for layouts without distinct speaker positions.
    plane_order: PlaneOrder,
    /// Coupling channel state (one per CCE tag)
    pub(crate) cce: Vec<Charged<Box<crate::cce::CceState>>>,
    /// The modulations of every SBR QMF bank.
    qmf: sbr::Modulation,
    /// Pool of the element, SBR and coupling-channel state the stream creates.
    pub(crate) budget: Budget,
    /// Charge of the output frame the last access unit sized.
    output_charge: Reservation,
    /// Leading output samples per channel still to discard.
    skip_samples: usize,
    extension_policy: ExtensionPolicy,
    priming_policy: crate::compat::ffmpeg::priming::Policy,
    policy: Policy,
    decode_info: Concealment,
    /// Whether no frame has been output since the last (re)configuration.
    first_frame: bool,
}

impl Core {
    fn configuration(&self) -> Configuration {
        self.configuration.unwrap_or(Configuration::INITIAL)
    }

    pub(crate) fn is_configured(&self) -> bool {
        self.configuration.is_some()
    }

    pub(crate) fn spectral_config(&self) -> CoreCfg {
        let config = self.configuration();
        CoreCfg {
            aot: config.aot,
            frequency_index: config.frequency_index(),
        }
    }

    fn sbr_active(&self) -> bool {
        self.extension != ExtensionMode::Core
    }

    fn ps_active(&self) -> bool {
        self.extension == ExtensionMode::SbrWithParametricStereo
    }

    pub(crate) fn new(budget: &Budget) -> Core {
        Core {
            configuration: None,
            slots: Vec::new(),
            layout: ChannelLayout::default(),
            elements: Vec::new(),
            fb: Filterbank::new(),
            random: PNS_INITIAL_STATE,
            extension: ExtensionMode::Core,
            pce: None,
            plane_order: PlaneOrder::Native,
            cce: Vec::new(),
            qmf: sbr::Modulation::new(),
            budget: budget.clone(),
            output_charge: Reservation::empty(budget),
            skip_samples: 0,
            extension_policy: ExtensionPolicy::default(),
            priming_policy: crate::compat::ffmpeg::priming::Policy::default(),
            policy: Policy::Specification,
            decode_info: Concealment::default(),
            first_frame: true,
        }
    }

    pub(crate) fn reset_history(&mut self) {
        self.decode_info = Concealment::default();
        self.random = PNS_INITIAL_STATE;
        for e in &mut self.elements {
            for c in &mut e.ch {
                c.reset();
            }
            if let Some(s) = &mut e.sbr {
                s.reset();
            }
        }
        for c in &mut self.cce {
            c.reset();
        }
    }

    pub(crate) fn output_rate(&self) -> u32 {
        let r = SAMPLE_RATES[self.configuration().frequency_index()];
        if self.sbr_active() { r * 2 } else { r }
    }

    pub(crate) fn frame_len(&self) -> usize {
        if self.sbr_active() {
            SBR_FRAME_LEN
        } else {
            1024
        }
    }

    /// Select the audio object type, indexed rate and channel configuration.
    pub(crate) fn configure(
        &mut self,
        aot: ObjectType,
        frequency_index: u8,
        channel_config: u8,
        layout: FixedLayout,
    ) -> Result<()> {
        if frequency_index > 12 {
            return Err(DecodeError::Unsupported(Feature::SampleRateIndex(
                frequency_index,
            )));
        }
        let proposed = Configuration {
            aot,
            frequency_index,
            channel_config,
        };
        if self.configuration == Some(proposed) {
            return Ok(());
        }
        // The new configuration starts from nothing. Until its element state is charged
        // the decoder is unconfigured, so a refusal here is retried by the next header.
        self.elements.clear();
        self.cce.clear();
        self.configuration = None;
        let slots = if channel_config == 0 {
            Vec::new()
        } else {
            fixed_config_slots(channel_config, layout)
        };
        let elements = self.build_elements(aot, &slots, false, &[])?;
        self.extension = ExtensionMode::Core;
        self.first_frame = true;
        self.elements = elements;
        self.configuration = Some(proposed);
        self.plane_order = PlaneOrder::Native;
        self.slots = slots;
        if channel_config != 0 {
            self.pce = None;
        }
        self.rebuild_layout()
    }

    /// Set up the out-of-band program of a raw AAC-LC stream.
    pub(crate) fn with_program(
        budget: &Budget,
        frequency_index: u8,
        program: &Pce,
    ) -> Result<Self> {
        if frequency_index > 12 {
            return Err(DecodeError::Unsupported(Feature::SampleRateIndex(
                frequency_index,
            )));
        }
        if ObjectType::from_code(program.profile + 1) != Ok(ObjectType::Lc)
            || program.frequency_index != frequency_index
        {
            return Err(DecodeError::Invalid("raw AAC program profile or rate"));
        }
        let channels = program
            .front
            .iter()
            .chain(program.side.iter())
            .chain(program.back.iter())
            .map(|element| 1 + usize::from(element.is_cpe))
            .sum::<usize>()
            + program.lfe.len();
        if channels == 0 {
            return Err(DecodeError::Invalid("empty raw AAC program"));
        }
        if channels > 8 {
            return Err(DecodeError::Unsupported(Feature::TooManyChannels));
        }
        let (slots, plane_order) = pce_slots(program, false);
        if plane_order == PlaneOrder::Program {
            return Err(DecodeError::Unsupported(Feature::RawProgramLayout));
        }
        for (index, slot) in slots.iter().enumerate() {
            if slots[..index]
                .iter()
                .any(|prior| prior.kind == slot.kind && prior.tag == slot.tag)
            {
                return Err(DecodeError::Invalid("duplicate raw AAC program element"));
            }
        }
        let mut core = Self::new(budget);
        core.slots = slots;
        core.rebuild_layout()?;
        if core.layout.mask() == 0 {
            return Err(DecodeError::Unsupported(Feature::RawProgramLayout));
        }
        core.elements = core.build_elements(ObjectType::Lc, &core.slots, false, &[])?;
        core.configuration = Some(Configuration {
            frequency_index,
            ..Configuration::INITIAL
        });
        Ok(core)
    }

    /// The state of every element `slots` declare (once per element identity, a kind and
    /// a tag) that `existing` lacks, with SBR when `sbr`, built before a configuration
    /// applies so that a refused charge applies nothing.
    fn build_elements(
        &self,
        aot: ObjectType,
        slots: &[Slot],
        sbr: bool,
        existing: &[Charged<Box<ElementState>>],
    ) -> Result<Vec<Charged<Box<ElementState>>>> {
        let mut elements: Vec<Charged<Box<ElementState>>> = Vec::with_capacity(slots.len());
        for s in slots {
            let has = |e: &Charged<Box<ElementState>>| e.kind == s.kind && e.tag == s.tag;
            if elements.iter().any(has) || existing.iter().any(has) {
                continue;
            }
            let mut e = ElementState::new(&self.budget, aot, s.kind, s.tag)?;
            if sbr {
                e.sbr = Some(new_sbr(
                    &self.budget,
                    self.configuration().frequency_index(),
                    s.kind,
                    self.extension_policy,
                )?);
            }
            elements.push(Charged::boxed(&self.budget, e)?);
        }
        Ok(elements)
    }

    /// Room in `out` for the access unit's remaining `blocks` raw data blocks as
    /// `emit_planes` will fill them in a layout of `channels` planes at `frame_len`, made
    /// before an in-band reconfiguration applies.
    fn make_room(
        &mut self,
        out: &mut AudioFrame,
        channels: usize,
        frame_len: usize,
        blocks: usize,
    ) -> Result<()> {
        // A change of plane count restarts the collection, as in `emit_planes`.
        let base = if out.planes.len() == channels {
            out.planes.first().map_or(0, Vec::len)
        } else {
            0
        };
        let len = base + blocks * frame_len;
        if out.planes.len() >= channels
            && out.planes[..channels].iter().all(|p| p.capacity() >= len)
        {
            return Ok(());
        }
        out.try_resize(channels, len, &mut self.output_charge)?;
        for p in &mut out.planes {
            p.truncate(base);
        }
        Ok(())
    }

    fn rebuild_layout(&mut self) -> Result<()> {
        let ps_active = self.ps_active();
        self.layout = Self::layout_of(&mut self.slots, ps_active, self.plane_order)?;
        Ok(())
    }

    /// Assigns output planes to `slots` in layout order.
    fn layout_of(
        slots: &mut [Slot],
        ps_active: bool,
        plane_order: PlaneOrder,
    ) -> Result<ChannelLayout> {
        // Expand slots to planes; PS doubles the single mono slot.
        struct Plane {
            speaker: Speaker,
            slot: usize,
            channel: usize,
        }
        let mut entries = Vec::new();
        for (i, s) in slots.iter().enumerate() {
            let mut sp = s.speakers;
            if ps_active && s.kind == ElementId::Sce && slots.len() == 1 {
                sp = [Some(Speaker::FrontLeft), Some(Speaker::FrontRight)];
            }
            for (c, x) in sp.iter().enumerate() {
                if let Some(x) = x {
                    entries.push(Plane {
                        speaker: *x,
                        slot: i,
                        channel: c,
                    });
                }
            }
        }
        if plane_order == PlaneOrder::Native {
            entries.sort_by_key(|plane| plane.speaker);
        }
        // A PCE yields one slot per listed element: at most CAPACITY planes.
        let layout = ChannelLayout::new(entries.iter().map(|plane| plane.speaker))
            .ok_or(DecodeError::Policy("more than 93 output channels"))?;
        for slot in slots.iter_mut() {
            slot.planes = [None; 2];
        }
        for (plane, Plane { slot, channel, .. }) in entries.into_iter().enumerate() {
            slots[slot].planes[channel] = Some(plane as u8);
        }
        Ok(layout)
    }

    /// Apply an in-band layout of `slots`: its elements and the room it needs in `out` are
    /// charged first, so a refusal leaves the configuration as it was.
    fn switch_layout(
        &mut self,
        mut slots: Vec<Slot>,
        plane_order: PlaneOrder,
        out: &mut AudioFrame,
        blocks: usize,
    ) -> Result<()> {
        let layout = Self::layout_of(&mut slots, self.ps_active(), plane_order)?;
        self.make_room(out, layout.channels(), self.frame_len(), blocks)?;
        // Both layouts together hold at most 48 identities (16 tags of each kind), so the
        // switch never holds more element state than that.
        let added = self.build_elements(
            self.configuration().aot,
            &slots,
            self.sbr_active(),
            &self.elements,
        )?;
        // The elements both layouts have, renewed, and the new ones, in the order of their
        // first slot.
        let first_slot = |e: &Charged<Box<ElementState>>| {
            slots
                .iter()
                .position(|s| s.kind == e.kind && s.tag == e.tag)
        };
        self.elements.retain_mut(|e| {
            let kept = first_slot(e).is_some();
            if kept {
                e.renew();
            }
            kept
        });
        self.elements.extend(added);
        self.elements.sort_by_key(first_slot);
        self.cce.clear();
        self.slots = slots;
        self.plane_order = plane_order;
        self.layout = layout;
        Ok(())
    }

    fn element_index(&self, kind: ElementId, tag: u8, occurrence: usize) -> Option<usize> {
        let slot = if self.configuration().channel_config != 0 {
            // Fixed layouts map consecutive elements of each kind by occurrence.
            let mut n = 0;
            let mut found = None;
            for (i, s) in self.slots.iter().enumerate() {
                if s.kind == kind {
                    if n == occurrence {
                        found = Some(i);
                        break;
                    }
                    n += 1;
                }
            }
            found
        } else {
            self.slots
                .iter()
                .position(|s| s.kind == kind && s.tag == tag)
        };
        // Every slot's element exists once its configuration applies.
        let s = &self.slots[slot?];
        self.elements
            .iter()
            .position(|e| e.kind == s.kind && e.tag == s.tag)
    }

    pub(crate) fn set_policy(&mut self, policy: Policy) {
        self.policy = policy;
    }

    /// Selects the priming policy and forgets a discard still pending under the old one.
    pub(crate) fn set_priming_policy(&mut self, policy: crate::compat::ffmpeg::priming::Policy) {
        self.priming_policy = policy;
        self.skip_samples = 0;
    }

    pub(crate) fn set_extension_policy(&mut self, policy: ExtensionPolicy) {
        self.extension_policy = policy;
        for element in &mut self.elements {
            if let Some(sbr) = &mut element.sbr {
                sbr.set_policy(policy);
            }
        }
    }

    pub(crate) fn decode_info(&self) -> Concealment {
        self.decode_info
    }

    /// Decodes one ADTS frame, header included, into `out`.
    pub(crate) fn decode_adts(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<()> {
        out.clear();
        self.transact(out, |core, out| core.adts_frame(au, out))
    }

    /// Decodes the single raw data block of a container sample into `out`, whose reserved
    /// planes it overwrites.
    pub(crate) fn decode_raw(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<()> {
        out.samples_per_channel = 0;
        let coupling_elements = self.cce.len();
        let result = self.transact(out, |core, out| {
            if au.len() > crate::RawLcDecoder::MAX_ACCESS_UNIT_BYTES {
                return Err(DecodeError::Policy("raw AAC access unit"));
            }
            core.decode_blocks::<RawBlock>(au, 1, false, out)
        });
        if result.is_err() {
            self.cce.truncate(coupling_elements);
        }
        result
    }

    /// Runs `decode`; a refusal empties `out` and restores the delay and noise state.
    fn transact(
        &mut self,
        out: &mut AudioFrame,
        decode: impl FnOnce(&mut Self, &mut AudioFrame) -> Result<()>,
    ) -> Result<()> {
        let (random, skip_samples) = (self.random, self.skip_samples);
        let result = decode(self, out);
        if result.is_err() {
            self.decode_info = Concealment::default();
            self.random = random;
            self.skip_samples = skip_samples;
            out.clear();
        }
        result
    }

    fn adts_frame(&mut self, au: &[u8], out: &mut AudioFrame) -> Result<()> {
        self.decode_info = Concealment::default();
        let h = crate::AdtsHeader::parse(au)?;
        if au.len() < h.frame_length {
            return Err(DecodeError::Truncated);
        }
        self.configure(
            ObjectType::from_code(h.profile + 1)?,
            h.frequency_index,
            h.channel_config,
            FixedLayout::Adts(self.policy),
        )?;
        if !h.protection_absent {
            self.decode_info.insert(Concealment::CHECKSUM_UNVERIFIED);
        }
        self.decode_blocks::<AdtsBlock>(
            &au[h.header_len()..h.frame_length],
            h.raw_data_blocks,
            !h.protection_absent && h.raw_data_blocks > 1,
            out,
        )
    }

    fn decode_blocks<F: Framing>(
        &mut self,
        payload: &[u8],
        blocks: u8,
        per_block_crc: bool,
        out: &mut AudioFrame,
    ) -> Result<()> {
        let mut br = CachedBitReader::new(payload);
        F::reserve(self, out, usize::from(blocks))?;
        for block in 0..blocks {
            let start = br.position();
            self.decode_block::<F>(
                &mut br,
                start,
                out,
                usize::from(blocks - block),
                per_block_crc,
            )?;
        }
        if self.skip_samples > 0 {
            let samples = out.planes.first().map_or(0, Vec::len);
            let skip = self.skip_samples.min(samples);
            for plane in &mut out.planes {
                plane.drain(..skip);
            }
            self.skip_samples -= skip;
        }
        self.first_frame = false;
        out.sample_rate = self.output_rate();
        out.layout = self.layout;
        out.samples_per_channel = out.planes.first().map_or(0, Vec::len);
        Ok(())
    }

    /// The element an ADTS block's SCE, CPE or LFE decodes into: the one its channel
    /// configuration or program lists for it, or in reference mode a recovered layout.
    fn locate_adts(
        &mut self,
        id: ElementId,
        tag: u8,
        walk: &mut Walk,
        out: &mut AudioFrame,
        blocks: usize,
    ) -> Result<Located> {
        let occurrence = walk.occurrences[id as usize];
        walk.occurrences[id as usize] += 1;
        let mut found = self.element_index(id, tag, occurrence);
        if found.is_none() && self.policy == Policy::Reference {
            match (self.configuration().channel_config, id) {
                // Two SCEs fill the front-left and front-right outputs of the CPE slot.
                (2, ElementId::Sce) if occurrence < 2 => {
                    if let Some(element) = self.element_index(ElementId::Cpe, 0, 0) {
                        return Ok(Located {
                            element,
                            half: Some(occurrence),
                        });
                    }
                }
                // A CPE switches configuration 1 to stereo.
                (1, ElementId::Cpe) if occurrence == 0 => {
                    self.switch_layout(
                        fixed_config_slots(2, FixedLayout::Adts(self.policy)),
                        self.plane_order,
                        out,
                        blocks,
                    )?;
                    self.configuration = Some(Configuration {
                        channel_config: 2,
                        ..self.configuration()
                    });
                    found = self.element_index(id, tag, occurrence);
                }
                _ => {}
            }
        }
        found
            .map(|element| Located {
                element,
                half: None,
            })
            .ok_or(DecodeError::Invalid("element not in channel configuration"))
    }

    /// The element a raw access unit's SCE, CPE or LFE decodes into: the next of a fixed
    /// configuration in wire order, or the program's undecoded one of that kind and tag.
    fn locate_raw(&self, id: ElementId, tag: u8, walk: &mut Walk) -> Result<Located> {
        let index = walk.audible;
        walk.audible += 1;
        let found = if self.configuration().channel_config != 0 {
            self.elements
                .get(index)
                .filter(|element| element.kind == id)
                .map(|_| index)
        } else {
            self.elements.iter().position(|element| {
                element.kind == id && element.tag == tag && element.decoded == DecodedChannels::None
            })
        };
        found
            .map(|element| Located {
                element,
                half: None,
            })
            .ok_or(DecodeError::Invalid("element not in channel configuration"))
    }

    /// Decode one raw_data_block() of the `blocks` (this one included) the access unit has
    /// left; `out` gets room for an in-band reconfiguration before it applies.
    fn decode_block<F: Framing>(
        &mut self,
        br: &mut CachedBitReader<'_>,
        block_start: usize,
        out: &mut AudioFrame,
        blocks: usize,
        has_crc: bool,
    ) -> Result<()> {
        for e in &mut self.elements {
            e.decoded = DecodedChannels::None;
        }
        for c in &mut self.cce {
            c.point = None;
        }
        let cfg = self.spectral_config();
        let mut walk = Walk::default();
        let mut last_elem: Option<usize> = None;
        loop {
            if br.left() < 3 {
                return Err(DecodeError::Invalid("missing END element"));
            }
            let id = ElementId::from_bits(br.read(3));
            match id {
                ElementId::Sce | ElementId::Lfe | ElementId::Cpe => {
                    let tag = br.read(4) as u8;
                    let Located { element, half } =
                        F::locate(self, id, tag, &mut walk, out, blocks)?;
                    self.elements[element].bs_tag = tag;
                    last_elem = Some(element);
                    if let Some(half) = half {
                        self.decode_sce(br, &cfg, element, half)?;
                        continue;
                    }
                    if id == ElementId::Cpe {
                        self.decode_cpe(br, &cfg, element)?;
                    } else {
                        self.decode_sce(br, &cfg, element, 0)?;
                    }
                }
                ElementId::Cce => {
                    self.parse_coupling::<F>(br, &cfg)?;
                    last_elem = None;
                }
                ElementId::Dse => {
                    skip_dse(br, block_start);
                    last_elem = None;
                }
                ElementId::Pce => {
                    let program = parse_pce(br, block_start)?;
                    F::program(self, program, out, blocks)?;
                    last_elem = None;
                }
                ElementId::Fil => {
                    self.decode_fil::<F>(br, last_elem, out, blocks)?;
                }
                ElementId::End => break,
            }
            if br.overrun() {
                return Err(DecodeError::Invalid("raw_data_block overrun"));
            }
        }
        // byte_alignment after END
        let rel = br.position() - block_start;
        br.skip((8 - (rel & 7)) & 7);
        F::close(self, br, &walk)?;
        if self.slots.is_empty() {
            return Err(DecodeError::Invalid(
                "no channel configuration (missing PCE)",
            ));
        }
        if has_crc {
            if br.left() < 16 {
                return Err(DecodeError::Truncated);
            }
            br.skip(16);
        }
        F::finish(self, out)
    }

    /// fill_element(): an SBR payload for `last_elem`, the element it follows, or an
    /// encoder signature.
    fn decode_fil<F: Framing>(
        &mut self,
        br: &mut CachedBitReader<'_>,
        last_elem: Option<usize>,
        out: &mut AudioFrame,
        blocks: usize,
    ) -> Result<()> {
        let mut count = br.read(4) as usize;
        if count == 15 {
            count += br.read(8) as usize;
            count -= 1;
        }
        if count == 0 {
            return Ok(());
        }
        let end = br.position() + count * 8;
        if br.left() < (count * 8) as isize {
            return Err(DecodeError::Invalid("fill element overrun"));
        }
        let ext = br.read(4);
        let bits = count * 8 - 4;
        F::fill(self, br, ext, bits)?;
        if let (EXT_SBR_DATA | EXT_SBR_DATA_CRC, Some(ei)) = (ext, last_elem) {
            let saved_end = br.end();
            br.set_end(end);
            let crc = ext == EXT_SBR_DATA_CRC;
            let r = self.decode_sbr_ext(br, ei, crc, bits, out, blocks);
            br.set_end(saved_end);
            r?;
        }
        let pos = br.position();
        if pos < end {
            br.skip(end - pos);
        } else if pos > end {
            return Err(DecodeError::Invalid("extension payload overrun"));
        }
        Ok(())
    }

    fn decode_sce(
        &mut self,
        br: &mut CachedBitReader<'_>,
        cfg: &CoreCfg,
        ei: usize,
        chan: usize,
    ) -> Result<()> {
        let e: &mut ElementState = &mut self.elements[ei];
        parse_ics(br, cfg, false, &mut e.cd[chan], &mut self.random)?;
        if let Prediction::Main(p) = &mut e.ch[chan].prediction {
            p.apply(&mut e.cd[chan], cfg);
        }
        e.decoded = e.decoded.with(chan);
        Ok(())
    }

    fn decode_cpe(&mut self, br: &mut CachedBitReader<'_>, cfg: &CoreCfg, ei: usize) -> Result<()> {
        let e: &mut ElementState = &mut self.elements[ei];
        let common = br.bit();
        let mut ms_mask = [false; 8 * MAX_SFB];
        let ms_mode = if common {
            let mut info = e.cd[0].info;
            parse_ics_info(br, cfg, true, &mut info)?;
            e.cd[0].info = info;
            let mode = MsMask::read(br, &info, &mut ms_mask)?;
            let mut info1 = info;
            // the right channel's LTP data is the second set
            info1.ltp[0] = info.ltp[1];
            e.cd[1].info = info1;
            mode
        } else {
            MsMask::None
        };
        let (a, b) = e.cd.split_at_mut(1);
        parse_ics(br, cfg, common, &mut a[0], &mut self.random)?;
        parse_ics(br, cfg, common, &mut b[0], &mut self.random)?;
        if ms_mode != MsMask::None {
            correlate_noise(&a[0], &mut b[0], &ms_mask);
            apply_ms(&mut a[0], &mut b[0], &ms_mask);
        }
        if let Prediction::Main(p) = &mut e.ch[0].prediction {
            p.apply(&mut a[0], cfg);
        }
        if let Prediction::Main(p) = &mut e.ch[1].prediction {
            p.apply(&mut b[0], cfg);
        }
        let inverted = (ms_mode == MsMask::PerBand).then_some(&ms_mask[..]);
        apply_intensity(&a[0], &mut b[0], inverted);
        e.decoded = DecodedChannels::Both;
        Ok(())
    }

    fn decode_sbr_ext(
        &mut self,
        br: &mut CachedBitReader<'_>,
        ei: usize,
        crc: bool,
        bits: usize,
        out: &mut AudioFrame,
        blocks: usize,
    ) -> Result<()> {
        let frequency_index = self.configuration().frequency_index();
        let is_cpe = self.elements[ei].kind == ElementId::Cpe;
        // Implicit SBR in the first frame of a mono stream enables stereo output.
        let to_stereo = self.first_frame && !self.ps_active() && !is_cpe && self.slots.len() == 1;
        let channels = if to_stereo { 2 } else { self.layout.channels() };
        if !self.sbr_active() {
            if SAMPLE_RATES[frequency_index] > 48000 {
                self.decode_info.insert(Concealment::EXTENSION_SKIPPED);
                return Ok(());
            }
            // Every element runs SBR from now on; its state and the longer output are
            // charged before SBR starts.
            self.make_room(out, channels, SBR_FRAME_LEN, blocks)?;
            let mut sbr = Vec::with_capacity(self.elements.len());
            for e in &self.elements {
                sbr.push(match e.sbr {
                    None => Some(new_sbr(
                        &self.budget,
                        frequency_index,
                        e.kind,
                        self.extension_policy,
                    )?),
                    Some(_) => None,
                });
            }
            for (e, s) in self.elements.iter_mut().zip(sbr) {
                if s.is_some() {
                    e.sbr = s;
                }
            }
            self.extension = ExtensionMode::Sbr;
        } else if to_stereo {
            self.make_room(out, channels, self.frame_len(), blocks)?;
        }
        let e: &mut ElementState = &mut self.elements[ei];
        // Every element has its SBR state once SBR runs.
        let sbr = match e.sbr {
            Some(ref mut sbr) => sbr,
            None => e.sbr.insert(new_sbr(
                &self.budget,
                frequency_index,
                e.kind,
                self.extension_policy,
            )?),
        };
        if crc {
            self.decode_info.insert(Concealment::CHECKSUM_UNVERIFIED);
        }
        let start = br.position();
        match sbr.parse(br, crc, bits) {
            Ok(info) => self.decode_info.insert(info),
            // The fill element bounds the damaged extension, so the core still decodes.
            Err(DecodeError::Invalid(_)) => {
                self.decode_info.insert(Concealment::EXTENSION_SKIPPED);
                br.seek(start + bits);
            }
            Err(error) => return Err(error),
        }
        if to_stereo {
            self.extension = ExtensionMode::SbrWithParametricStereo;
            self.rebuild_layout()?;
        }
        Ok(())
    }

    fn finish_raw(&mut self, frame: &mut AudioFrame) {
        let cfg = self.spectral_config();
        self.process_coupling();
        for (element, slot) in self.elements.iter_mut().zip(&self.slots) {
            let element: &mut ElementState = element;
            // A fixed slot identifies its output planes in coded order.
            for (channel, &plane) in slot.planes.iter().enumerate() {
                let Some(plane) = plane else { continue };
                process_channel(
                    &mut self.fb,
                    &cfg,
                    &mut element.cd[channel],
                    &mut element.ch[channel],
                    &mut frame.planes[usize::from(plane)],
                    &self.cce,
                    Channel {
                        kind: element.kind,
                        tag: element.bs_tag,
                        index: channel,
                    },
                );
            }
        }
    }

    fn finish_adts(&mut self) {
        let cfg = self.spectral_config();
        self.process_coupling();
        for entry in &mut self.elements {
            let e: &mut ElementState = entry;
            if e.decoded == DecodedChannels::None {
                continue;
            }
            let kind = if e.decoded == DecodedChannels::First && e.kind == ElementId::Cpe {
                ElementId::Sce
            } else {
                e.kind
            };
            for (channel, out) in e.out.iter_mut().enumerate() {
                if e.decoded.includes(channel) {
                    process_channel(
                        &mut self.fb,
                        &cfg,
                        &mut e.cd[channel],
                        &mut e.ch[channel],
                        out,
                        &self.cce,
                        Channel {
                            kind,
                            tag: e.bs_tag,
                            index: channel,
                        },
                    );
                } else if e.kind == ElementId::Cpe {
                    out[..1024].fill(0.0);
                }
            }
        }
        let (sbr_active, ps_active) = (self.sbr_active(), self.ps_active());
        for entry in &mut self.elements {
            let e: &mut ElementState = entry;
            if e.decoded == DecodedChannels::None {
                self.decode_info.insert(Concealment::DATA_MISSING);
                for out in &mut e.out {
                    out.fill(0.0);
                }
                continue;
            }
            // Every element has its SBR state once SBR runs.
            if let (true, Some(s)) = (sbr_active, e.sbr.as_mut()) {
                let ps = ps_active && e.kind == ElementId::Sce;
                let (o0, o1) = e.out.split_at_mut(1);
                self.decode_info
                    .insert(s.process(&mut o0[0], &mut o1[0], ps, &mut self.qmf));
            }
        }
    }

    /// Append this block's output (frame_len samples per plane) in layout order; planes
    /// without a decoded element stay silent.
    fn emit_planes(&mut self, out: &mut AudioFrame) -> Result<()> {
        let flen = self.frame_len();
        let channels = self.layout.channels();
        if out.planes.len() != channels {
            out.clear(); // a mid-frame layout change restarts collection
        }
        let base = out.planes.first().map_or(0, Vec::len);
        out.try_resize(channels, base + flen, &mut self.output_charge)?;
        for slot in &self.slots {
            let Some(e) = self
                .elements
                .iter()
                .find(|e| e.kind == slot.kind && e.tag == slot.tag)
            else {
                continue;
            };
            for (plane, source) in slot.planes.into_iter().zip(&e.out) {
                if let Some(plane) = plane {
                    out.planes[usize::from(plane)][base..].copy_from_slice(&source[..flen]);
                }
            }
        }
        Ok(())
    }
}

/// Per-channel processing after spectral decoding and stereo tools:
/// prediction / LTP / coupling / TNS / filterbank.
fn process_channel(
    fb: &mut Filterbank,
    cfg: &CoreCfg,
    cd: &mut ChannelData,
    st: &mut ChannelState,
    out: &mut [f32],
    cce: &[Charged<Box<crate::cce::CceState>>],
    channel: Channel,
) {
    if let Prediction::Ltp(l) = &mut st.prediction {
        l.apply(fb, cd, st.prev_shape, cfg);
    }
    crate::cce::apply_spectral(cce, channel, cd, CouplingPoint::BeforeTns);
    apply_tns(cd, cfg);
    crate::cce::apply_spectral(cce, channel, cd, CouplingPoint::AfterTns);
    let info = cd.info;
    fb.synth(
        &cd.coef,
        info.window_sequence,
        info.window_shape,
        st.prev_shape,
        &mut st.overlap,
        out,
    );
    if let Prediction::Ltp(l) = &mut st.prediction {
        l.update(out, &st.overlap);
    }
    crate::cce::apply_time(cce, channel, &mut out[..1024]);
    st.prev_shape = info.window_shape;
}

/// Assign speakers to the fixed elements of the ISO/IEC 14496-3 channel configurations.
fn fixed_config_slots(cfg: u8, layout: FixedLayout) -> Vec<Slot> {
    use Speaker::{
        BackCenter, BackLeft, BackRight, FrontCenter, FrontLeft, FrontLeftOfCenter, FrontRight,
        FrontRightOfCenter, LowFrequency, SideLeft, SideRight, TopFrontLeft, TopFrontRight,
    };
    let mono = sce_slot(0, FrontCenter);
    let stereo = cpe_slot(0, FrontLeft, FrontRight);
    let lfe = Slot {
        kind: ElementId::Lfe,
        tag: 0,
        speakers: [Some(LowFrequency), None],
        planes: [None; 2],
    };
    let surround_pair = || match layout {
        FixedLayout::Raw(RawLayout::ConventionalSurround) => cpe_slot(0, BackLeft, BackRight),
        _ => cpe_slot(0, SideLeft, SideRight),
    };
    let mut v = match cfg {
        1 => vec![mono],
        2 => vec![stereo],
        3 => vec![mono, stereo],
        4 => vec![mono, stereo, sce_slot(0, BackCenter)],
        5 => vec![mono, stereo, surround_pair()],
        6 => vec![mono, stereo, surround_pair(), lfe],
        7 if matches!(
            layout,
            FixedLayout::Raw(RawLayout::Specification) | FixedLayout::Adts(Policy::Specification)
        ) =>
        {
            vec![
                mono,
                cpe_slot(0, FrontLeftOfCenter, FrontRightOfCenter),
                stereo,
                cpe_slot(0, SideLeft, SideRight),
                lfe,
            ]
        }
        11 => vec![mono, stereo, surround_pair(), sce_slot(0, BackCenter), lfe],
        14 => vec![
            mono,
            stereo,
            surround_pair(),
            lfe,
            cpe_slot(0, TopFrontLeft, TopFrontRight),
        ],
        // Configuration 12, and 7 in the conventional layout.
        _ => vec![
            mono,
            stereo,
            cpe_slot(0, SideLeft, SideRight),
            cpe_slot(0, BackLeft, BackRight),
            lfe,
        ],
    };
    // distinct tags per kind (by order) so element states are separate
    let mut cnt = [0u8; 4];
    for s in &mut v {
        s.tag = cnt[s.kind as usize];
        cnt[s.kind as usize] += 1;
    }
    v
}

/// A pair can be coded by one channel-pair element or two adjacent singles.
enum SpeakerGroup {
    Pair(u8),
    TwoSingles(u8, u8),
    Single(u8),
}

impl SpeakerGroup {
    fn slots(self, slots: &mut Vec<Slot>, pair: (Speaker, Speaker), single: Speaker) {
        match self {
            Self::Pair(tag) => slots.push(cpe_slot(tag, pair.0, pair.1)),
            Self::TwoSingles(left, right) => {
                slots.push(sce_slot(left, pair.0));
                slots.push(sce_slot(right, pair.1));
            }
            Self::Single(tag) => slots.push(sce_slot(tag, single)),
        }
    }
}

fn speaker_groups(
    elements: impl Iterator<Item = crate::pce::PceElement>,
) -> impl Iterator<Item = SpeakerGroup> {
    let mut elements = elements.peekable();
    std::iter::from_fn(move || {
        let first = elements.next()?;
        Some(if first.is_cpe {
            SpeakerGroup::Pair(first.tag)
        } else if let Some(second) = elements.next_if(|element| !element.is_cpe) {
            SpeakerGroup::TwoSingles(first.tag, second.tag)
        } else {
            SpeakerGroup::Single(first.tag)
        })
    })
}

fn sce_slot(tag: u8, speaker: Speaker) -> Slot {
    Slot {
        kind: ElementId::Sce,
        tag,
        speakers: [Some(speaker), None],
        planes: [None; 2],
    }
}

fn cpe_slot(tag: u8, left: Speaker, right: Speaker) -> Slot {
    Slot {
        kind: ElementId::Cpe,
        tag,
        speakers: [Some(left), Some(right)],
        planes: [None; 2],
    }
}

fn front_slots(front: &[crate::pce::PceElement], slots: &mut Vec<Slot>) -> bool {
    use Speaker::{FrontCenter, FrontLeft, FrontLeftOfCenter, FrontRight, FrontRightOfCenter};
    let front = front
        .iter()
        .copied()
        .filter(|e| e.height == crate::pce::Height::Normal);
    let channels: usize = front.clone().map(|e| 1 + usize::from(e.is_cpe)).sum();
    let mut front = front.peekable();
    let mut unordered = false;
    if !channels.is_multiple_of(2) {
        if let Some(center) = front.next_if(|e| !e.is_cpe) {
            slots.push(sce_slot(center.tag, FrontCenter));
        } else {
            unordered = true;
        }
    }

    // A front-of-center pair precedes the normal front pair when both are coded.
    let pairs = speaker_groups(front.clone())
        .filter(|g| !matches!(g, SpeakerGroup::Single(_)))
        .count();
    unordered |= pairs > 2;
    for group in speaker_groups(front.clone()) {
        if let SpeakerGroup::Single(tag) = group {
            unordered = true;
            slots.push(sce_slot(tag, FrontCenter));
        }
    }
    for (index, group) in speaker_groups(front)
        .filter(|group| !matches!(group, SpeakerGroup::Single(_)))
        .enumerate()
    {
        let pair = if index == 0 && pairs >= 2 {
            (FrontLeftOfCenter, FrontRightOfCenter)
        } else {
            (FrontLeft, FrontRight)
        };
        group.slots(slots, pair, FrontCenter);
    }
    unordered
}

fn side_slots(side: &[crate::pce::PceElement], slots: &mut Vec<Slot>) -> bool {
    use Speaker::{SideLeft, SideRight};
    let mut unordered = false;
    for group in speaker_groups(
        side.iter()
            .copied()
            .filter(|e| e.height == crate::pce::Height::Normal),
    ) {
        unordered |= matches!(group, SpeakerGroup::Single(_));
        group.slots(slots, (SideLeft, SideRight), SideLeft);
    }
    unordered
}

fn back_slots(back: &[crate::pce::PceElement], slots: &mut Vec<Slot>, has_side: bool, adts: bool) {
    use Speaker::{BackCenter, BackLeft, BackRight, SideLeft, SideRight};
    let back = back
        .iter()
        .copied()
        .filter(|e| e.height == crate::pce::Height::Normal);
    let can_be_side = |group: &SpeakerGroup| match group {
        SpeakerGroup::Pair(_) => true,
        SpeakerGroup::TwoSingles(..) => !adts,
        SpeakerGroup::Single(_) => false,
    };
    let mut side = !has_side
        && speaker_groups(back.clone())
            .filter(can_be_side)
            .nth(1)
            .is_some();
    for group in speaker_groups(back) {
        let pair = if side && can_be_side(&group) {
            side = false;
            (SideLeft, SideRight)
        } else {
            (BackLeft, BackRight)
        };
        group.slots(slots, pair, BackCenter);
    }
}

fn height_slots(p: &Pce, slots: &mut Vec<Slot>) {
    use Speaker::{
        BottomFrontCenter, BottomFrontLeft, BottomFrontRight, TopBackCenter, TopBackLeft,
        TopBackRight, TopCenter, TopFrontCenter, TopFrontLeft, TopFrontRight, TopSideLeft,
        TopSideRight,
    };
    for (layer, left, right, center) in [
        (&p.front, TopFrontLeft, TopFrontRight, TopFrontCenter),
        (&p.side, TopSideLeft, TopSideRight, TopCenter),
        (&p.back, TopBackLeft, TopBackRight, TopBackCenter),
    ] {
        for e in layer.iter().filter(|e| e.height == crate::pce::Height::Top) {
            slots.push(if e.is_cpe {
                cpe_slot(e.tag, left, right)
            } else {
                sce_slot(e.tag, center)
            });
        }
    }
    for e in p
        .front
        .iter()
        .chain(p.side.iter())
        .chain(p.back.iter())
        .filter(|e| e.height == crate::pce::Height::Bottom)
    {
        slots.push(if e.is_cpe {
            cpe_slot(e.tag, BottomFrontLeft, BottomFrontRight)
        } else {
            sce_slot(e.tag, BottomFrontCenter)
        });
    }
}

/// Speaker assignment for a PCE. Returns the slots and whether an ambiguous layout
/// keeps PCE order instead of native speaker order.
fn pce_slots(p: &Pce, adts: bool) -> (Vec<Slot>, PlaneOrder) {
    let mut slots = Vec::new();
    let unordered_front = front_slots(&p.front, &mut slots);
    let unordered_side = side_slots(&p.side, &mut slots);
    let unordered = unordered_front || unordered_side;
    back_slots(
        &p.back,
        &mut slots,
        p.side
            .iter()
            .any(|e| e.height == crate::pce::Height::Normal),
        adts,
    );
    for (index, &tag) in p.lfe.iter().enumerate() {
        slots.push(Slot {
            kind: ElementId::Lfe,
            tag,
            speakers: [
                Some(if index == 0 {
                    Speaker::LowFrequency
                } else {
                    Speaker::LowFrequency2
                }),
                None,
            ],
            planes: [None; 2],
        });
    }
    height_slots(p, &mut slots);
    if unordered {
        let ordered = p
            .front
            .iter()
            .chain(p.side.iter())
            .chain(p.back.iter())
            .filter_map(|element| {
                let kind = if element.is_cpe {
                    ElementId::Cpe
                } else {
                    ElementId::Sce
                };
                slots
                    .iter()
                    .find(|s| s.kind == kind && s.tag == element.tag)
            });
        slots = ordered
            .chain(slots.iter().filter(|s| s.kind == ElementId::Lfe))
            .cloned()
            .collect();
    }
    let order = if unordered {
        PlaneOrder::Program
    } else {
        PlaneOrder::Native
    };
    (slots, order)
}

/// data_stream_element(), skipped.
fn skip_dse(br: &mut CachedBitReader<'_>, block_start: usize) {
    br.skip(4);
    let align = br.bit();
    let mut count = br.read(8) as usize;
    if count == 255 {
        count += br.read(8) as usize;
    }
    if align {
        let rel = br.position() - block_start;
        br.skip((8 - (rel & 7)) & 7);
    }
    br.skip(count * 8);
}

/// Whether the fill payload signals 1024 samples of encoder priming.
fn has_libfaac_signature(br: &CachedBitReader<'_>, bits: usize) -> bool {
    let mut r = *br;
    r.skip(13);
    let mut left = bits - 13;
    let mut txt = [0u8; 255];
    let mut n = 0;
    while left >= 8 && n < 255 {
        txt[n] = r.read(8) as u8;
        n += 1;
        left -= 8;
    }
    is_libfaac_signature(&txt[..n])
}

fn is_libfaac_signature(t: &[u8]) -> bool {
    let Some(rest) = t.strip_prefix(b"libfaac") else {
        return false;
    };
    let mut i = 0;
    let skip_ws = |i: &mut usize| {
        while *i < rest.len() && matches!(rest[*i], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
            *i += 1;
        }
    };
    let int = |i: &mut usize| -> bool {
        if *i < rest.len() && (rest[*i] == b'+' || rest[*i] == b'-') {
            *i += 1;
        }
        let s = *i;
        while *i < rest.len() && rest[*i].is_ascii_digit() {
            *i += 1;
        }
        *i > s
    };
    skip_ws(&mut i);
    if !int(&mut i) {
        return false;
    }
    if i >= rest.len() || rest[i] != b'.' {
        return false;
    }
    i += 1;
    skip_ws(&mut i);
    int(&mut i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cce::CceState;

    #[test]
    fn adts_program_keeps_the_back_pair_and_its_plane_order() {
        use crate::pce::{List, PceElement};
        let pair = PceElement {
            is_cpe: true,
            ..PceElement::default()
        };
        let mut elements = [PceElement::default(), pair].into_iter();
        let pce = Pce {
            front: List::read(2, || elements.next().unwrap()),
            back: List::read(1, || PceElement { tag: 1, ..pair }),
            lfe: List::read(1, || 0),
            ..Pce::default()
        };
        let (mut slots, plane_order) = pce_slots(&pce, true);
        let layout = Core::layout_of(&mut slots, false, plane_order).unwrap();
        let planes: Vec<_> = slots.iter().map(|slot| slot.planes).collect();
        assert_eq!(
            layout.speakers(),
            [
                Speaker::FrontLeft,
                Speaker::FrontRight,
                Speaker::FrontCenter,
                Speaker::LowFrequency,
                Speaker::BackLeft,
                Speaker::BackRight,
            ]
        );
        assert_eq!(
            planes,
            [
                [Some(2), None],
                [Some(0), Some(1)],
                [Some(4), Some(5)],
                [Some(3), None]
            ]
        );
    }

    /// The bytes `make` leaves charged to a fresh pool while its result lives.
    fn charge_of<T>(make: impl FnOnce(&Budget) -> Result<T>) -> usize {
        let budget = Budget::new(1 << 30).unwrap();
        let idle = budget.used();
        let value = make(&budget).unwrap();
        let used = budget.used() - idle;
        drop(value);
        used
    }

    #[test]
    fn a_renewed_element_is_a_new_one() {
        let budget = Budget::new(1 << 30).unwrap();
        for aot in [ObjectType::Lc, ObjectType::Main, ObjectType::Ltp] {
            for kind in [ElementId::Sce, ElementId::Cpe] {
                let fresh = || {
                    let mut e = ElementState::new(&budget, aot, kind, 3).unwrap();
                    e.sbr = Some(new_sbr(&budget, 4, kind, ExtensionPolicy::default()).unwrap());
                    e
                };
                let mut e = fresh();
                e.ch[0].overlap.fill(1.0);
                e.ch[1].prev_shape = WindowShape::KaiserBessel;
                e.out[1][7] = 2.0;
                (e.decoded, e.bs_tag) = (DecodedChannels::Both, 9);
                e.cd[0].global_gain = 120;
                e.renew();
                e.assert_same_state(&fresh());
            }
        }
    }

    #[test]
    fn the_default_limit_holds_a_switch_between_the_largest_layouts() {
        // An element is a kind and a 4-bit tag, so a PCE can list 45 CPEs but has at most
        // 16 distinct ones, and two layouts together hold at most 48 elements (16 SCEs, 16
        // CPEs, 16 LFEs): a switch reuses what both have. Each element here is the largest
        // one: it carries SBR (with PS's synthesis where it applies) in the kind and profile
        // with the largest state.
        let element = [ObjectType::Main, ObjectType::Ltp]
            .into_iter()
            .flat_map(|aot| [ElementId::Sce, ElementId::Cpe].map(|kind| (aot, kind)))
            .map(|(aot, kind)| {
                charge_of(|b| {
                    let mut e = Charged::boxed(b, ElementState::new(b, aot, kind, 0)?)?;
                    e.sbr = Some(Charged::boxed(
                        b,
                        sbr::Sbr::new(48_000, kind == ElementId::Cpe, b)?,
                    )?);
                    Ok(e)
                })
            })
            .max()
            .unwrap();
        let cce = charge_of(|b| Ok(Charged::boxed(b, CceState::new(b, 0)?)?));
        // Four raw data blocks of 2048 samples (SBR) in each plane.
        let output = charge_of(|b| {
            let (mut frame, mut charge) = (AudioFrame::default(), Reservation::empty(b));
            frame.try_resize(ChannelLayout::CAPACITY, 4 * 2048, &mut charge)?;
            Ok((frame, charge))
        });
        let limit = crate::Limits::default().live_storage_bytes;
        let pool = Budget::new(limit).unwrap().used();
        let worst = pool + 48 * element + 16 * cce + output;
        assert!(worst <= limit, "{worst} > {limit}");
    }
}
