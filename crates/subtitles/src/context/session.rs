//! Work is one real record transfer or one publication, not a byte countdown.
//! Opaque source backing is already charged, validated and owned by core Bytes.
use super::{Attachment, Context, Header, Limits, Metadata, Record, Recovery, Status};
use crate::{bound_bytes, cancelled};
use std::sync::atomic::AtomicBool;
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, Refused, Result, SourceId, SourceLocation, WorkBudget,
};

/// Collects one track's header, attachments and metadata into a [`Context`].
///
/// Offered bytes must belong to the builder's pool (`Error::ForeignPool`
/// otherwise) and positions must name the header's source
/// (`Error::SourceMismatch`). A refused offer is handed back with its error.
#[derive(Debug)]
pub struct Builder {
    pool: Budget,
    limits: Limits,
    phase: Phase,
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "one context is assembled inline without an uncharged allocation"
)]
enum Phase {
    Empty,
    Collecting(Records),
    Ended,
}

#[derive(Debug)]
struct Records {
    context: Context,
    pending: Option<(Record, usize)>,
    stage: Stage,
}

#[derive(Debug, PartialEq, Eq)]
enum Stage {
    Open,
    Finishing,
    Ready,
}

#[expect(
    clippy::result_large_err,
    reason = "A refused offer goes back to the caller inline, without an allocation."
)]
impl Builder {
    /// An empty builder whose records are charged to `pool`.
    pub fn new(pool: &Budget, limits: Limits) -> Self {
        Self {
            pool: pool.clone(),
            limits,
            phase: Phase::Empty,
        }
    }

    /// The bytes of `header`'s fields, if it can start a context now.
    fn header_size(&self, header: &Header) -> Result<usize> {
        if !matches!(self.phase, Phase::Empty | Phase::Ended) {
            return Err(Error::Invalid("subtitle context header is busy"));
        }
        if header.identity.track_number == 0 || header.identity.track_uid == 0 {
            return Err(Error::Invalid("zero Matroska subtitle track identity"));
        }
        location(header.position, header.identity.source)?;
        let label = self.limits.max_label_bytes;
        let total = field_bytes(
            &self.pool,
            &[
                (Some(&header.codec_id), label),
                (header.codec_private.as_ref(), self.limits.max_config_bytes),
                (header.name.as_ref(), label),
                (header.language.as_ref(), label),
                (header.language_bcp47.as_ref(), label),
                (header.charset_hint.as_ref(), label),
            ],
        )?;
        bound_bytes(total, self.limits.max_visible_bytes)?;
        Ok(total)
    }

    fn accepting_record(phase: &mut Phase) -> Result<&mut Records> {
        match phase {
            Phase::Collecting(records)
                if records.stage == Stage::Open && records.pending.is_none() =>
            {
                Ok(records)
            }
            Phase::Empty => Err(Error::Invalid("subtitle context needs a header")),
            _ => Err(Error::Invalid("subtitle context is not accepting a record")),
        }
    }

    /// Starts a context with `header`. `Error::Invalid` while a header or an
    /// untaken context is held or for a zero track number or UID;
    /// `Error::Limit` for a field past its limit.
    pub fn provide_header(&mut self, header: Header) -> std::result::Result<(), Refused<Header>> {
        match self.header_size(&header) {
            Ok(size) => {
                self.phase = Phase::Collecting(Records {
                    context: Context {
                        header,
                        attachments: BudgetVec::new(&self.pool),
                        metadata: BudgetVec::new(&self.pool),
                        visible_bytes: size,
                    },
                    pending: None,
                    stage: Stage::Open,
                });
                Ok(())
            }
            Err(error) => Err(Refused {
                error,
                value: header,
            }),
        }
    }

    /// Takes an attachment; the next poll commits it. `Error::Invalid`
    /// without a header, after `finish`, while a record is pending or for a
    /// zero UID; `Error::Policy` past `max_attachments` and `Error::Limit`
    /// past a byte limit.
    pub fn provide_attachment(
        &mut self,
        attachment: Attachment,
    ) -> std::result::Result<(), Refused<Attachment>> {
        let accepted = Self::accepting_record(&mut self.phase).and_then(|records| {
            let total = records.total_with_attachment(&self.pool, self.limits, &attachment)?;
            Ok((records, total))
        });
        match accepted {
            Ok((records, total)) => {
                records.pending = Some((Record::Attachment(attachment), total));
                Ok(())
            }
            Err(error) => Err(Refused {
                error,
                value: attachment,
            }),
        }
    }

    /// Takes a metadata record; the next poll commits it. `Error::Invalid`
    /// without a header, after `finish` or while a record is pending;
    /// `Error::Policy` past `max_metadata` and `Error::Limit` past a byte
    /// limit.
    pub fn provide_metadata(
        &mut self,
        metadata: Metadata,
    ) -> std::result::Result<(), Refused<Metadata>> {
        let accepted = Self::accepting_record(&mut self.phase).and_then(|records| {
            let total = records.total_with_metadata(&self.pool, self.limits, &metadata)?;
            Ok((records, total))
        });
        match accepted {
            Ok((records, total)) => {
                records.pending = Some((Record::Metadata(metadata), total));
                Ok(())
            }
            Err(error) => Err(Refused {
                error,
                value: metadata,
            }),
        }
    }

    /// Ends the records; the next polls publish the context. A gap in the
    /// source is not an end. `Error::Invalid` without a header and once the
    /// context is published.
    pub fn finish(&mut self) -> Result<()> {
        match &mut self.phase {
            Phase::Collecting(records) if records.stage != Stage::Ready => {
                records.stage = Stage::Finishing;
                Ok(())
            }
            Phase::Collecting(_) => Err(Error::Invalid("subtitle context is already published")),
            Phase::Empty | Phase::Ended => Err(Error::Invalid("subtitle context has no header")),
        }
    }

    /// Commits the pending record, then, once finished, publishes the
    /// context; one work unit each. `Error::Cancelled` when `cancel` is set;
    /// a record the pool cannot store returns the pool's error and stays
    /// pending.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Status> {
        cancelled(cancel)?;
        let records = match &mut self.phase {
            Phase::Empty => return Ok(Status::NeedInput),
            Phase::Ended => return Ok(Status::End),
            Phase::Collecting(records) => records,
        };
        if records.stage == Stage::Ready {
            return Ok(Status::Ready);
        }
        if !records.commit(work)? {
            return Ok(Status::Yield);
        }
        if records.stage == Stage::Open {
            return Ok(Status::NeedInput);
        }
        cancelled(cancel)?;
        if !work.try_charge(1) {
            return Ok(Status::Yield);
        }
        records.stage = Stage::Ready;
        Ok(Status::Ready)
    }

    /// The published context, once; later polls report [`Status::End`].
    pub fn take_output(&mut self) -> Option<Context> {
        match std::mem::replace(&mut self.phase, Phase::Ended) {
            Phase::Collecting(Records {
                context,
                stage: Stage::Ready,
                ..
            }) => Some(context),
            phase => {
                self.phase = phase;
                None
            }
        }
    }

    /// Hands back every owner the builder holds, committed or pending.
    pub fn recover(self) -> Recovery {
        let mut recovery = Recovery {
            header: None,
            attachments: BudgetVec::new(&self.pool),
            metadata: BudgetVec::new(&self.pool),
            pending: None,
            output: None,
        };
        match self.phase {
            Phase::Collecting(Records {
                context,
                stage: Stage::Ready,
                ..
            }) => {
                recovery.output = Some(context);
            }
            Phase::Collecting(records) => {
                recovery.header = Some(records.context.header);
                recovery.attachments = records.context.attachments;
                recovery.metadata = records.context.metadata;
                recovery.pending = records.pending.map(|(record, _)| record);
            }
            Phase::Empty | Phase::Ended => {}
        }
        recovery
    }
}

impl Records {
    /// The context's visible bytes with `attachment` added.
    fn total_with_attachment(
        &self,
        pool: &Budget,
        limits: Limits,
        attachment: &Attachment,
    ) -> Result<usize> {
        if self.context.attachments.len() >= limits.max_attachments {
            return Err(Error::Policy("subtitle context attachment count"));
        }
        if attachment.uid == 0 {
            return Err(Error::Invalid("zero Matroska attachment UID"));
        }
        location(attachment.position, self.context.header.identity.source)?;
        let label = limits.max_label_bytes;
        let bytes = field_bytes(
            pool,
            &[
                (Some(&attachment.name), label),
                (Some(&attachment.media_type), label),
                (attachment.description.as_ref(), label),
                (Some(&attachment.data), limits.max_attachment_bytes),
            ],
        )?;
        self.total_after(bytes, limits.max_visible_bytes)
    }

    /// The context's visible bytes with `metadata` added.
    fn total_with_metadata(
        &self,
        pool: &Budget,
        limits: Limits,
        metadata: &Metadata,
    ) -> Result<usize> {
        if self.context.metadata.len() >= limits.max_metadata {
            return Err(Error::Policy("subtitle context metadata count"));
        }
        location(metadata.position, self.context.header.identity.source)?;
        let label = limits.max_label_bytes;
        let bytes = field_bytes(
            pool,
            &[(Some(&metadata.key), label), (Some(&metadata.value), label)],
        )?;
        self.total_after(bytes, limits.max_visible_bytes)
    }

    fn total_after(&self, bytes: usize, maximum: usize) -> Result<usize> {
        let total = self
            .context
            .visible_bytes
            .checked_add(bytes)
            .ok_or(Error::Overflow)?;
        bound_bytes(total, maximum)?;
        Ok(total)
    }

    /// Commits the pending record, if any, for one unit; `false` when `work`
    /// has run out. A record the pool cannot store stays pending, unpaid.
    fn commit(&mut self, work: &mut WorkBudget) -> Result<bool> {
        let Some((record, total)) = self.pending.take() else {
            return Ok(true);
        };
        if work.remaining() == 0 {
            self.pending = Some((record, total));
            return Ok(false);
        }
        let pushed = match record {
            Record::Attachment(value) => self
                .context
                .attachments
                .try_push(value)
                .map_err(|failure| (Record::Attachment(failure.value), failure.error)),
            Record::Metadata(value) => self
                .context
                .metadata
                .try_push(value)
                .map_err(|failure| (Record::Metadata(failure.value), failure.error)),
        };
        if let Err((record, error)) = pushed {
            self.pending = Some((record, total));
            return Err(error);
        }
        work.take(1);
        self.context.visible_bytes = total;
        Ok(true)
    }
}

fn field_bytes(pool: &Budget, fields: &[(Option<&Bytes>, usize)]) -> Result<usize> {
    fields
        .iter()
        .copied()
        .try_fold(0usize, |sum, (field, maximum)| {
            let Some(bytes) = field else {
                return Ok(sum);
            };
            if !bytes.belongs_to(pool) {
                return Err(Error::ForeignPool);
            }
            bound_bytes(bytes.len(), maximum)?;
            sum.checked_add(bytes.len()).ok_or(Error::Overflow)
        })
}

fn location(position: Option<SourceLocation>, source: SourceId) -> Result<()> {
    if position.is_some_and(|position| position.source != source) {
        Err(Error::SourceMismatch)
    } else {
        Ok(())
    }
}
