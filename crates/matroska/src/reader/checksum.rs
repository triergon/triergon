use super::*;
use crate::ids::{CHAPTERS, CRC32};
use crate::storage::usage::Owner;
use triergon_bitstream::crc::Crc32Ieee;

const CRC_ID: u8 = CRC32 as u8;
const CHECKSUM_CHUNK_BYTES: usize = 4096;
const COPY_KINDS: usize = 4;

fn copy_kind(id: u64) -> u8 {
    match id {
        INFO => 1,
        TRACKS => 2,
        CHAPTERS => 4,
        CUES => 8,
        _ => 0,
    }
}

#[derive(Debug)]
struct MetadataCopy {
    header: ElementHeader,
    source: SharedBytes,
}

#[derive(Debug)]
pub(super) struct MetadataChecksum {
    copy: MetadataCopy,
    at: usize,
    expected: Option<u32>,
    crc: Crc32Ieee,
}

impl MetadataChecksum {
    pub(super) fn new(header: ElementHeader, source: SharedBytes) -> Self {
        let field = ebml::header(&source)
            .ok()
            .filter(|head| head.size == Some(4));
        let at = field.map_or(0, |head| head.len + 4);
        let expected = field.and_then(|head| {
            let bytes = source.get(head.len..at)?.try_into().ok()?;
            Some(u32::from_le_bytes(bytes))
        });
        Self {
            copy: MetadataCopy { header, source },
            at,
            expected,
            crc: Crc32Ieee::default(),
        }
    }

    pub(super) fn source(&self) -> &SharedBytes {
        &self.copy.source
    }

    fn step(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Option<bool>> {
        let Some(expected) = self.expected else {
            return Ok(Some(false));
        };
        let source = &self.copy.source;
        while self.at < source.len() {
            crate::step::check(cancel)?;
            let left = (source.len() - self.at).min(CHECKSUM_CHUNK_BYTES);
            let count = work.take(left as u64) as usize;
            if count == 0 {
                return Ok(None);
            }
            let end = self.at + count;
            self.crc.update(&source[self.at..end]);
            self.at = end;
        }
        Ok(Some(self.crc.finish() == expected))
    }
}

#[derive(Clone, Copy, Debug, Default)]
enum Publication {
    #[default]
    Ordinary,
    Verified,
    /// A copy of `bytes` whose checksum failed, for want of a better one.
    Fallback {
        bytes: usize,
    },
}

#[derive(Debug, Default)]
pub(super) struct Copies {
    pending: Option<BudgetVec<MetadataCopy>>,
    available: ebml::Occurrences<u8>,
    verified: ebml::Occurrences<u8>,
    publication: Publication,
}

impl Copies {
    fn pending(&self) -> &[MetadataCopy] {
        self.pending.as_ref().map_or(&[], BudgetVec::as_slice)
    }

    pub(super) fn has_fallback(&self, id: u64) -> bool {
        self.pending().iter().any(|copy| copy.header.id == id)
    }

    pub(super) fn needs_checksum(&self, id: u64, raw: &[u8]) -> bool {
        matches!(self.publication, Publication::Ordinary)
            && copy_kind(id) != 0
            && raw.first() == Some(&CRC_ID)
    }

    // A complete SeekHead enumerates every level-one element (RFC 9559 §6.3).
    // A second SeekHead or any uncertain match requires normal selection.
    pub(super) fn uniquely_indexed(&self, header: ElementHeader, targets: &[(u64, u64)]) -> bool {
        // As many as there are kinds of level-one element. A longer list repeats a
        // kind and is left to the normal selection.
        const MAX_INSPECTED_TARGETS: usize = 8;
        if targets.len() > MAX_INSPECTED_TARGETS || self.has_fallback(header.id) {
            return false;
        }
        let mut found = false;
        for &(id, offset) in targets {
            if id == SEEK_HEAD {
                return false;
            }
            if id == header.id {
                if found || offset != header.start {
                    return false;
                }
                found = true;
            }
        }
        found
    }

    fn defer(&mut self, copy: &MetadataCopy, pool: &Budget) -> Result<bool> {
        let kind = copy_kind(copy.header.id);
        if self.available.contains_any(kind) || self.has_fallback(copy.header.id) {
            return Ok(false);
        }
        let pending = self.pending.get_or_insert_with(|| BudgetVec::new(pool));
        pending.try_reserve_exact(COPY_KINDS - pending.len())?;
        pending
            .try_push(MetadataCopy {
                header: copy.header,
                source: copy.source.clone(),
            })
            .map_err(|error| error.error)?;
        Ok(true)
    }

    fn forget(&mut self, id: u64) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        if let Some(at) = pending
            .as_slice()
            .iter()
            .position(|copy| copy.header.id == id)
        {
            pending.as_mut_slice()[at..].rotate_left(1);
            pending.pop();
            if pending.is_empty() {
                self.pending = None;
            }
        }
    }

    /// A fallback was already charged and cached when its body was read.
    pub(super) fn fallback_credit(&self) -> usize {
        match self.publication {
            Publication::Fallback { bytes } => bytes,
            Publication::Ordinary | Publication::Verified => 0,
        }
    }

    pub(super) fn complete(&mut self, id: u64) {
        let kind = copy_kind(id);
        self.available.insert(kind);
        if matches!(self.publication, Publication::Verified) {
            self.verified.insert(kind);
        }
        self.forget(id);
        self.cancel_publication();
    }

    pub(super) fn cancel_publication(&mut self) {
        self.publication = Publication::Ordinary;
    }
}

impl Storage for Copies {
    fn storage_slots(&self) -> Result<usize> {
        Ok(self
            .pending
            .as_ref()
            .map_or(0, |items| usize::from(items.capacity() != 0) + items.len()))
    }

    fn storage_owner(&self, index: usize) -> Result<Option<Owner>> {
        if index == 0 {
            self.pending.storage_owner(0)
        } else {
            self.pending()
                .get(index - 1)
                .map_or(Ok(None), |copy| copy.source.storage_owner(0))
        }
    }
}

impl Stream {
    // Only protected metadata enters the checksum job.
    #[inline(never)]
    pub(super) fn step_metadata_checksum<D: PacketProjection>(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Step<D::Event, Backpressure>>> {
        let State::VerifyMetadata(job) = &mut self.state else {
            return Err(Error::Internal("checksum step outside a metadata checksum"));
        };
        let Some(valid) = job.step(work, cancel)? else {
            return Ok(Some(Step::Yield));
        };
        let header = job.copy.header;
        let is_recurring = header.id != CUES;
        if valid && !(is_recurring && self.copies.verified.contains_any(copy_kind(header.id))) {
            let source = job.copy.source.clone();
            self.copies.publication = Publication::Verified;
            self.start_leaf_projected::<D>(header, source)?;
            return Ok(None);
        }
        let size = job.copy.source.len();
        let deferred = !valid && self.copies.defer(&job.copy, &self.pool)?;
        self.account_metadata(header, size)?;
        self.state = State::Envelope;
        if deferred {
            return Ok(Some(Step::Yield));
        }
        Ok(Some(Step::Ready(D::envelope(ElementEvent::Skipped(
            header,
        ))?)))
    }

    /// Publish deferred metadata at the boundary where its contents are needed.
    /// The cue index can wait until a seek or the end of the Segment.
    #[inline(never)]
    pub(super) fn step_fallbacks<D: PacketProjection>(
        &mut self,
        include_cues: bool,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Step<D::Event, Backpressure>>> {
        if matches!(self.copies.publication, Publication::Fallback { .. }) {
            return self.step_metadata::<D>(work, cancel).map(Some);
        }
        let Some(copy) = self
            .copies
            .pending()
            .iter()
            .find(|copy| include_cues || copy.header.id != CUES)
        else {
            return Ok(None);
        };
        let (header, source) = (copy.header, copy.source.clone());
        self.copies.publication = Publication::Fallback {
            bytes: source.len(),
        };
        self.start_leaf_projected::<D>(header, source)?;
        self.step_metadata::<D>(work, cancel).map(Some)
    }
}
