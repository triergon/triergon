//! Opaque configuration publication. Raw Tracks semantic construction is a
//! separate retained job; this seal accepts its charged, validated vector.
use crate::step::Required;
use crate::step::check;
use crate::{Error, Result, step::ParseStep, storage::SharedBytes, track::Track};
use std::{
    mem::size_of,
    sync::{Arc, atomic::AtomicBool},
};
use triergon_core::{Budget, BudgetVec, Bytes, Reservation, WorkBudget};
/// Admission of block additions a track does not declare; none by default.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Additions {
    /// Whether to admit a group whose largest BlockAddID, given last, is above the
    /// track's maximum. Asked only of a WebM source.
    pub undeclared: Option<fn(&Track, &crate::BlockGroupSource, u64) -> bool>,
}
impl Additions {
    pub(crate) const DECLARED: Self = Self { undeclared: None };
}

#[derive(Debug)]
struct Data {
    tracks: BudgetVec<Track>,
    pool: Budget,
    charge: Reservation,
    additions: Additions,
}
/// Opaque charged snapshot. The private Arc cannot be weakened by callers.
///
/// ```compile_fail
/// fn weaken(snapshot: &triergon_matroska::Configuration) {
///     let _ = std::sync::Arc::downgrade(snapshot);
/// }
/// ```
#[derive(Clone, Debug)]
pub struct Configuration {
    data: Arc<Data>,
    pub(crate) generation: u64,
    pub(crate) revision: u64,
    states: Option<CodecStates>,
}
impl Configuration {
    /// The reader input generation ([`Reader::generation`](crate::Reader::generation))
    /// this snapshot is bound to; the reader rebinds it when a seek or reset starts a
    /// new generation.
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// Increases each time the reader publishes a changed configuration: new Tracks,
    /// or a CodecState change, including the state a seek restores. A reset starts
    /// the count again.
    pub fn revision(&self) -> u64 {
        self.revision
    }
    /// The Segment's tracks in TrackEntry order. Every track index in this crate
    /// indexes this slice.
    pub fn tracks(&self) -> &[Track] {
        self.data.tracks.as_slice()
    }
    /// The track a packet, Cue or seek of this configuration names by index.
    #[inline(always)]
    pub(crate) fn track(&self, index: usize) -> Result<&Track> {
        self.tracks()
            .get(index)
            .required("track index outside its configuration")
    }
    /// Whether this configuration is charged to `pool`.
    pub fn belongs_to(&self, pool: &Budget) -> bool {
        self.data.pool.same_pool(pool)
    }
    /// The budget accounting for this configuration and its shared track storage.
    #[inline(always)]
    pub fn budget(&self) -> &Budget {
        &self.data.pool
    }
    // Cache rebinding changes only format bookkeeping; retained older handles
    // keep their own generation and share the same charged allocation.
    pub(crate) fn rebind(&self, generation: u64, revision: u64) -> Self {
        Self {
            data: self.data.clone(),
            generation,
            revision,
            states: self.states.clone(),
        }
    }
    pub(crate) fn initial_rebind(&self, generation: u64, revision: u64) -> Self {
        Self {
            data: self.data.clone(),
            generation,
            revision,
            states: None,
        }
    }
    pub(crate) fn has_codec_states(&self) -> bool {
        self.states.is_some()
    }
    /// The CodecState in effect for the track at index `track`; `None` while the
    /// track uses its initial CodecPrivate or when the index is out of range.
    pub fn codec_state(&self, track: usize) -> Option<&CodecState> {
        self.tracks().get(track)?;
        self.states
            .as_ref()?
            .0
            .entries
            .as_slice()
            .get(track)?
            .as_ref()
    }
    /// Initial CodecPrivate is the content-restoration result. A
    /// CodecState view carries its written bytes and explicit origin; this API
    /// does not guess a frame/private content-encoding scope for CodecState.
    pub fn initialization(&self, track: usize) -> Option<Initialization<'_>> {
        let (data, origin) = self.initialization_storage(track)?;
        Some(Initialization {
            data,
            origin,
            generation: self.generation,
            revision: self.revision,
        })
    }

    /// Share a nonempty effective record for a parser that needs owned bytes.
    /// The source pool and complete allocation remain charged to the handle.
    pub fn initialization_bytes(&self, track: usize) -> Option<Bytes> {
        let (data, _) = self.initialization_storage(track)?;
        data.as_core().filter(|bytes| !bytes.is_empty()).cloned()
    }

    fn initialization_storage(&self, track: usize) -> Option<(&SharedBytes, InitializationOrigin)> {
        let initial = self.tracks().get(track)?;
        Some(match self.codec_state(track) {
            Some(state) => (
                &state.data,
                InitializationOrigin::CodecState(state.position),
            ),
            None => (
                &initial.codec_private,
                InitializationOrigin::InitialTrackEntry,
            ),
        })
    }
    pub(crate) fn validate_additions(
        &self,
        track: &Track,
        group: &crate::packet::block_group::BlockGroupSource,
        maximum: u64,
    ) -> Result<()> {
        if maximum <= track.max_block_addition_id {
            return Ok(());
        }
        if self
            .data
            .additions
            .undeclared
            .is_some_and(|admits| admits(track, group, maximum))
        {
            return Ok(());
        }
        Err(Error::Invalid("BlockAddID exceeds track maximum"))
    }
    /// A job that parses MaxBlockAdditionID and the BlockAdditionMappings of the
    /// TrackEntry at index `track`, charged to this configuration's pool. Fails with
    /// [`Error::Invalid`] for an unknown index and [`Error::Limit`] when the
    /// TrackEntry exceeds `limits.metadata_bytes`.
    pub fn track_extensions_job(
        &self,
        track: usize,
        limits: crate::Limits,
    ) -> Result<crate::track::extensions::TrackExtensionsJob> {
        let source = self
            .tracks()
            .get(track)
            .ok_or(Error::Invalid("unknown configuration track"))?
            .source_metadata
            .clone();
        crate::track::extensions::TrackExtensionsJob::new(source, limits, &self.data.pool)
    }
}
#[derive(Debug)]
enum Seal {
    Pending(BudgetVec<Track>),
    Sealed(Configuration),
}
#[derive(Debug)]
pub(crate) struct ConfigurationJob {
    pool: Budget,
    seal: Seal,
    generation: u64,
    revision: u64,
    failed: bool,
    states: Option<CodecStates>,
    additions: Additions,
}
impl ConfigurationJob {
    /// Wrap tracks already validated and allocated in `pool` by the Tracks builder.
    pub(crate) fn from_validated_vec(
        tracks: BudgetVec<Track>,
        pool: &Budget,
        generation: u64,
        revision: u64,
    ) -> Self {
        Self {
            pool: pool.clone(),
            seal: Seal::Pending(tracks),
            generation,
            revision,
            failed: false,
            states: None,
            additions: Additions::DECLARED,
        }
    }
    /// Retains CodecState for the unchanged track prefix. Appended tracks have
    /// their initial state.
    pub(crate) fn inherit_states(mut self, previous: Option<&Configuration>) -> Self {
        self.states = previous.and_then(|configuration| configuration.states.clone());
        self
    }
    pub(crate) fn with_additions(mut self, additions: Additions) -> Self {
        self.additions = additions;
        self
    }
    pub(crate) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<Configuration>> {
        if self.failed {
            return Err(Error::Closed);
        }
        if let Err(error) = check(cancel) {
            self.failed = true;
            return Err(error);
        }
        let tracks = match &mut self.seal {
            Seal::Pending(tracks) => tracks,
            Seal::Sealed(result) => return Ok(ParseStep::Event(result.clone())),
        };
        if !work.try_charge(1) {
            return Ok(ParseStep::Yield);
        }
        let charge = match self
            .pool
            .reserve(size_of::<Data>() + 2 * size_of::<usize>())
        {
            Ok(charge) => charge,
            Err(Error::Backpressure(triergon_core::Backpressure {
                requested,
                available,
            })) => {
                return Ok(ParseStep::Backpressure {
                    requested,
                    available,
                });
            }
            Err(error) => {
                self.failed = true;
                return Err(error);
            }
        };
        let tracks = std::mem::replace(tracks, BudgetVec::new(&self.pool));
        let data = Arc::new(Data {
            tracks,
            pool: self.pool.clone(),
            charge,
            additions: self.additions,
        });
        let result = Configuration {
            data,
            generation: self.generation,
            revision: self.revision,
            states: self.states.clone(),
        };
        self.seal = Seal::Sealed(result.clone());
        Ok(ParseStep::Event(result))
    }
}

impl Configuration {
    pub(crate) fn shares_owner_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.data, &other.data)
    }
    pub(crate) fn structure_storage_bytes(&self) -> Result<usize> {
        self.data
            .tracks
            .capacity()
            .checked_mul(size_of::<Track>())
            .and_then(|bytes| bytes.checked_add(self.data.charge.bytes()))
            .ok_or(Error::Overflow)
    }
}
impl crate::storage::usage::Storage for Configuration {
    fn storage_slots(&self) -> Result<usize> {
        crate::storage::usage::slots(&[
            &crate::storage::usage::Charge(0),
            &crate::storage::usage::Tracks(self.tracks()),
            &self.states,
        ])
    }
    fn storage_owner(&self, index: usize) -> Result<Option<crate::storage::usage::Owner>> {
        if index == 0 {
            Ok(Some(crate::storage::usage::Owner::Configuration(
                self.clone(),
            )))
        } else {
            crate::storage::usage::owner(
                &[&crate::storage::usage::Tracks(self.tracks()), &self.states],
                index - 1,
            )
        }
    }
}
crate::storage::usage::storage!(ConfigurationJob, |s| [s.seal, s.states]);
impl crate::storage::usage::Storage for Seal {
    fn storage_slots(&self) -> Result<usize> {
        use crate::storage::usage::{Tracks, slots};
        match self {
            Self::Pending(tracks) => slots(&[tracks, &Tracks(tracks.as_slice())]),
            Self::Sealed(configuration) => configuration.storage_slots(),
        }
    }
    fn storage_owner(&self, index: usize) -> Result<Option<crate::storage::usage::Owner>> {
        use crate::storage::usage::{Tracks, owner};
        match self {
            Self::Pending(tracks) => owner(&[tracks, &Tracks(tracks.as_slice())], index),
            Self::Sealed(configuration) => configuration.storage_owner(index),
        }
    }
}

/// Where a track's effective initialization record comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitializationOrigin {
    /// The TrackEntry's CodecPrivate, with its content encodings removed.
    InitialTrackEntry,
    /// A BlockGroup's CodecState, at this source position when known.
    CodecState(Option<crate::packet::block_group::SourcePosition>),
}
/// A track's effective initialization record: the CodecState in effect, otherwise
/// the initial CodecPrivate.
#[derive(Clone, Copy, Debug)]
pub struct Initialization<'a> {
    /// The record bytes; empty when the track has no CodecPrivate.
    pub data: &'a [u8],
    /// Which element `data` comes from.
    pub origin: InitializationOrigin,
    /// [`Configuration::generation`] of the configuration it was read from.
    pub generation: u64,
    /// [`Configuration::revision`] of the configuration it was read from.
    pub revision: u64,
}
/// Raw written CodecState bytes. This does not infer a content-encoding scope or
/// a decoder/native packet-side-data layout from the initial CodecPrivate.
#[derive(Clone, Debug)]
pub struct CodecState {
    data: SharedBytes,
    position: Option<crate::packet::block_group::SourcePosition>,
}
impl CodecState {
    /// The CodecState payload as written.
    pub fn data(&self) -> &[u8] {
        &self.data
    }
    /// Where the CodecState element was read, when known.
    pub fn position(&self) -> Option<crate::packet::block_group::SourcePosition> {
        self.position
    }
    /// Capacity in bytes of the allocation this state keeps charged.
    pub fn retained_capacity(&self) -> usize {
        self.data.retained_capacity()
    }
}
#[derive(Debug)]
struct StateData {
    entries: BudgetVec<Option<CodecState>>,
    charge: Reservation,
}
#[derive(Clone, Debug)]
pub(crate) struct CodecStates(Arc<StateData>);
impl CodecStates {
    pub(crate) fn shares_owner_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub(crate) fn structure_bytes(&self) -> Result<usize> {
        self.0
            .entries
            .capacity()
            .checked_mul(size_of::<Option<CodecState>>())
            .and_then(|n| n.checked_add(self.0.charge.bytes()))
            .ok_or(Error::Overflow)
    }
}
#[derive(Debug)]
pub(crate) struct StateCopyJob {
    copy: crate::zlib::restore::CopyJob,
    position: Option<crate::packet::block_group::SourcePosition>,
    result: Option<CodecState>,
}
impl StateCopyJob {
    pub(crate) fn new(
        group: &crate::packet::block_group::BlockGroupSource,
        limit: usize,
        pool: &Budget,
    ) -> Result<Self> {
        let state = group.codec_state().required("missing CodecState source")?;
        Ok(Self {
            copy: crate::zlib::restore::CopyJob::new(
                SharedBytes::default(),
                state.owner()?,
                limit,
                pool,
            )?,
            position: state.position()?,
            result: None,
        })
    }
    pub(crate) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<CodecState>> {
        check(cancel)?;
        if let Some(result) = &self.result {
            return Ok(ParseStep::Event(result.clone()));
        }
        match self.copy.step(work, cancel)? {
            ParseStep::Event(data) => {
                let state = CodecState {
                    data,
                    position: self.position,
                };
                self.result = Some(state.clone());
                Ok(ParseStep::Event(state))
            }
            other => crate::step::pending(other),
        }
    }
}
#[derive(Debug)]
enum StateBuild {
    Pending(BudgetVec<Option<CodecState>>),
    Complete(Configuration),
}

#[derive(Debug)]
pub(crate) struct StateChangeJob {
    base: Configuration,
    pool: Budget,
    track: usize,
    state: Option<CodecState>,
    build: StateBuild,
    failed: bool,
}
impl StateChangeJob {
    pub(crate) fn new(
        base: Configuration,
        track: usize,
        state: Option<CodecState>,
        pool: &Budget,
    ) -> Result<Self> {
        if !base.belongs_to(pool)
            || state
                .as_ref()
                .is_some_and(|state| !state.data.belongs_to(pool))
        {
            return Err(Error::ForeignPool);
        }
        if track >= base.tracks().len() {
            return Err(Error::Internal("unknown state track"));
        }
        base.revision.checked_add(1).ok_or(Error::Overflow)?;
        Ok(Self {
            base,
            pool: pool.clone(),
            track,
            state,
            build: StateBuild::Pending(BudgetVec::new(pool)),
            failed: false,
        })
    }
    pub(crate) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<Configuration>> {
        crate::step::finish_job_step!(self, ParseStep, self.advance(work, cancel))
    }
    // Keep CodecState construction out of the frame loop.
    #[inline(never)]
    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<Configuration>> {
        loop {
            check(cancel)?;
            let entries = match &mut self.build {
                StateBuild::Pending(entries) => entries,
                StateBuild::Complete(result) => return Ok(ParseStep::Event(result.clone())),
            };
            let tracks = self.base.tracks().len();
            if entries.capacity() < tracks {
                if !work.try_charge(1) {
                    return Ok(ParseStep::Yield);
                }
                entries.try_reserve_exact(tracks)?;
            }
            let at = entries.len();
            if at != tracks {
                if !work.try_charge(1) {
                    return Ok(ParseStep::Yield);
                }
                let state = if at == self.track {
                    self.state.clone()
                } else {
                    self.base.codec_state(at).cloned()
                };
                entries.try_push(state).map_err(|error| error.error)?;
                continue;
            }
            if !work.try_charge(1) {
                return Ok(ParseStep::Yield);
            }
            let charge = self
                .pool
                .reserve(size_of::<StateData>() + 2 * size_of::<usize>())?;
            let entries = std::mem::replace(entries, BudgetVec::new(&self.pool));
            let states = CodecStates(Arc::new(StateData { entries, charge }));
            let result = Configuration {
                data: self.base.data.clone(),
                generation: self.base.generation,
                revision: self.base.revision.checked_add(1).ok_or(Error::Overflow)?,
                states: Some(states),
            };
            self.build = StateBuild::Complete(result.clone());
            return Ok(ParseStep::Event(result));
        }
    }
}
impl crate::storage::usage::Storage for CodecState {
    fn storage_slots(&self) -> Result<usize> {
        crate::storage::usage::Storage::storage_slots(&self.data)
    }
    fn storage_owner(&self, index: usize) -> Result<Option<crate::storage::usage::Owner>> {
        crate::storage::usage::Storage::storage_owner(&self.data, index)
    }
}
impl crate::storage::usage::Storage for CodecStates {
    fn storage_slots(&self) -> Result<usize> {
        self.0.entries.len().checked_add(1).ok_or(Error::Overflow)
    }
    fn storage_owner(&self, index: usize) -> Result<Option<crate::storage::usage::Owner>> {
        if index == 0 {
            return Ok(Some(crate::storage::usage::Owner::States(self.clone())));
        }
        StateEntries(self.0.entries.as_slice()).storage_owner(index - 1)
    }
}
struct StateEntries<'a>(&'a [Option<CodecState>]);
impl crate::storage::usage::Storage for StateEntries<'_> {
    fn storage_slots(&self) -> Result<usize> {
        Ok(self.0.len())
    }
    fn storage_owner(&self, index: usize) -> Result<Option<crate::storage::usage::Owner>> {
        self.0
            .get(index)
            .and_then(Option::as_ref)
            .map_or(Ok(None), |state| {
                crate::storage::usage::Storage::storage_owner(state, 0)
            })
    }
}
crate::storage::usage::storage!(StateCopyJob, |s| [s.copy, s.result]);
crate::storage::usage::storage!(StateChangeJob, |s| [s.base, s.state, s.build]);
impl crate::storage::usage::Storage for StateBuild {
    fn storage_slots(&self) -> Result<usize> {
        match self {
            Self::Pending(entries) => {
                crate::storage::usage::slots(&[entries, &StateEntries(entries.as_slice())])
            }
            Self::Complete(configuration) => configuration.storage_slots(),
        }
    }
    fn storage_owner(&self, index: usize) -> Result<Option<crate::storage::usage::Owner>> {
        match self {
            Self::Pending(entries) => {
                crate::storage::usage::owner(&[entries, &StateEntries(entries.as_slice())], index)
            }
            Self::Complete(configuration) => configuration.storage_owner(index),
        }
    }
}
