//! Borrowed packet side data from Matroska/WebM block additions, as FFmpeg's
//! Matroska demuxer exports it. RFC 9559 defines the wire fields and the mapping
//! registry; the policy is documented on
//! [`compat::block_additions`](crate::compat::block_additions).
use crate::configuration::Additions;
use crate::hdr10_plus::{Hdr10Plus, MAX_BODY, T35_HEADER};
use crate::packet::{batch::TypedPacket, block_group::BlockGroupSource};
use crate::step::check;
use crate::track::{Track, extensions::TrackExtensions};
use crate::{BlockingSource, Error, ReaderOptions, Result};

use std::{io::Cursor, mem::discriminant, sync::atomic::AtomicBool};
use triergon_core::{OwnedInputBytes, Step, WorkBudget};

const IMPLICIT_WEBM_VP9: Additions = Additions {
    undeclared: Some(accepts_implicit_addition),
};

/// Allow the implicit ITU-T T.35 addition for a VP9 track in a WebM source.
#[must_use]
pub const fn reader_options(options: ReaderOptions) -> ReaderOptions {
    options.with_additions(IMPLICIT_WEBM_VP9)
}

/// Configure immutable input to admit WebM VP9's implicit ITU-T T.35 addition.
/// Pass the source to [`BlockingReader::open`](crate::BlockingReader::open) to use
/// the input's pool.
pub fn owned_source(source: OwnedInputBytes) -> BlockingSource<Cursor<OwnedInputBytes>> {
    BlockingSource::owned(source).with_additions(IMPLICIT_WEBM_VP9)
}

/// WebM VP9 uses the single undeclared BlockAddID 4 for ITU-T T.35.
fn accepts_implicit_addition(track: &Track, group: &BlockGroupSource, maximum: u64) -> bool {
    maximum == 4
        && group.additions().len() == 1
        && !track.block_additions_declared
        && track.codec.as_ref() == "V_VP9"
}

/// The container family named by the source DocType, which decides whether a
/// BlockAddID without a BlockAdditionMapping is exported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockAdditionContainer {
    /// DocType `matroska`: only BlockAddID 1 is exported without a mapping.
    Matroska,
    /// DocType `webm`: an unmapped BlockAddID is exported as its own type.
    WebM,
}

/// One packet side-data entry projected from a block addition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketSideData<'a> {
    /// A mapped or default addition, exported with its 64-bit type as a prefix.
    Opaque {
        /// The mapping's nonzero BlockAddIDType, otherwise the BlockAddID itself.
        id: u64,
        /// The BlockAdditional bytes, borrowed from the packet.
        payload: &'a [u8],
    },
    /// LCEVC enhancement data from an ITU-T T.35 addition, without its header.
    Lcevc(&'a [u8]),
}

impl<'a> PacketSideData<'a> {
    /// The optional inline prefix and the original, borrowed packet-side bytes.
    pub fn wire_parts(self) -> (Option<[u8; 8]>, &'a [u8]) {
        match self {
            Self::Opaque { id, payload } => (Some(id.to_be_bytes()), payload),
            Self::Lcevc(payload) => (None, payload),
        }
    }
}

fn t35(data: &[u8]) -> Result<Option<PacketSideData<'_>>> {
    match data {
        // Records shorter than six bytes are ignored.
        [0xb4, _, 0x50, 0x00, payload @ ..] if payload.len() >= 2 => {
            Ok(Some(PacketSideData::Lcevc(payload)))
        }
        // HDR10+ is the packet's `hdr10_plus` event, not one of these entries.
        [0xb5, 0, 0x3c, 0, 1, 4, ..] => Ok(None),
        [0xb5, 0, 0x90, 0, 1, _, ..] => Err(Error::Unsupported(
            "Matroska ITU-T T.35 dynamic HDR needs a metadata decoder",
        )),
        _ => Ok(None),
    }
}

fn mapped_id(
    raw_id: u64,
    extensions: &TrackExtensions,
    container: BlockAdditionContainer,
) -> Option<u64> {
    let mapping = extensions
        .mappings()
        .find(|entry| entry.value() == Some(raw_id));
    if raw_id != 1 && container == BlockAdditionContainer::Matroska && mapping.is_none() {
        return None;
    }
    Some(mapping.map_or(raw_id, |entry| match entry.kind() {
        0 => raw_id,
        kind => kind,
    }))
}

fn mapping_work(group: &BlockGroupSource, extensions: &TrackExtensions) -> Result<u64> {
    let per_addition = (extensions.mappings().len() as u64)
        .checked_add(8)
        .ok_or(Error::Overflow)?;
    (group.additions().len() as u64)
        .checked_mul(per_addition)
        .ok_or(Error::Overflow)
}

impl TypedPacket {
    fn addition_group(&self, extensions: &TrackExtensions) -> Result<Option<&BlockGroupSource>> {
        let Some(group) = self
            .group
            .as_ref()
            .filter(|group| group.max_addition_id() != 0)
        else {
            return Ok(None);
        };
        let track = self
            .configuration
            .tracks()
            .get(self.packet.track)
            .ok_or(Error::Invalid("missing packet addition track"))?;
        if !std::ptr::eq(track.source_metadata.as_ref(), extensions.raw_track_entry()) {
            return Err(Error::Invalid("packet additions TrackEntry mismatch"));
        }
        Ok(Some(group))
    }
}

/// Decode the HDR10+ (ITU-T T.35 Application 4) event from the packet's block
/// additions: an addition mapped to type 4, or on WebM an implicit addition 4.
/// The same event applies to every lace. Each recognized record validates, and
/// the last recognized event is returned.
pub fn hdr10_plus<'a>(
    packet: &'a TypedPacket,
    extensions: &TrackExtensions,
    container: BlockAdditionContainer,
    work: &mut WorkBudget,
    cancel: &AtomicBool,
) -> Result<Step<Option<Hdr10Plus<'a>>>> {
    check(cancel)?;
    let Some(group) = packet.addition_group(extensions)? else {
        return Ok(Step::Ready(None));
    };
    let mut required = mapping_work(group, extensions)?;
    for addition in group.additions() {
        check(cancel)?;
        let raw = addition.data();
        if raw.starts_with(&T35_HEADER) {
            let cost = raw.len().min(T35_HEADER.len() + MAX_BODY) as u64 * 8;
            required = required.checked_add(cost).ok_or(Error::Overflow)?;
        }
    }
    if !work.try_charge(required) {
        return Ok(Step::Yield);
    }
    let mut output = None;
    for addition in group.additions() {
        check(cancel)?;
        let raw = addition.data();
        if raw.starts_with(&T35_HEADER)
            && mapped_id(addition.id(), extensions, container) == Some(4)
        {
            Hdr10Plus::cost(raw)?;
            output = Some(Hdr10Plus::decode(raw, cancel)?);
        }
    }
    Ok(Step::Ready(output))
}

/// Project opaque and LCEVC packet side data using the extensions parsed from
/// this packet's TrackEntry. Parse those once with the configuration's
/// track_extensions_job and reuse the result across packets and laces.
///
/// The caller selects the container from the source DocType. Every lace gets
/// the same projection. A later nonempty value of a projected side-data
/// kind replaces that kind in place. The original group remains available.
///
/// The returned array is in encounter order, with unused slots at the end.
/// A work yield leaves the operation retryable. An HDR10+ T.35 addition is not
/// an entry: [`hdr10_plus`] decodes it, and the packet's other additions are still
/// projected. Any other dynamic HDR T.35 addition is refused with `Unsupported`.
pub fn packet_side_data<'a>(
    packet: &'a TypedPacket,
    extensions: &TrackExtensions,
    container: BlockAdditionContainer,
    work: &mut WorkBudget,
    cancel: &AtomicBool,
) -> Result<Step<[Option<PacketSideData<'a>>; 2]>> {
    check(cancel)?;
    let mut result = [None, None];
    let Some(group) = packet.addition_group(extensions)? else {
        return Ok(Step::Ready(result));
    };
    if !work.try_charge(mapping_work(group, extensions)?) {
        return Ok(Step::Yield);
    }
    for addition in group.additions() {
        check(cancel)?;
        let payload = addition.data();
        if payload.is_empty() {
            continue;
        }
        let Some(id) = mapped_id(addition.id(), extensions, container) else {
            continue;
        };
        let value = if id == 4 {
            let Some(value) = t35(payload)? else {
                continue;
            };
            value
        } else {
            PacketSideData::Opaque { id, payload }
        };
        let slot = result
            .iter_mut()
            .find(|slot| slot.is_none_or(|entry| discriminant(&entry) == discriminant(&value)))
            .ok_or(Error::Internal("packet addition projection capacity"))?;
        *slot = Some(value);
    }
    Ok(Step::Ready(result))
}
