//! Work is one real record transfer or one publication, not a byte countdown.
//! Opaque source backing is already charged, validated and owned by core Bytes.
use super::{Attachment, Context, Header, Limits, Metadata, Recovery, Status};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, Result, SourceId, SourceLocation, WorkBudget,
};

/// Collects one track's header, attachments and metadata into a [`Context`].
///
/// Offered bytes must belong to the builder's pool (`Error::ForeignPool`
/// otherwise) and positions must name the header's source
/// (`Error::SourceMismatch`). A rejected offer stays in the caller's option.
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

#[derive(Debug)]
enum Record {
    Attachment(Attachment),
    Metadata(Metadata),
}

impl Builder {
    /// An empty builder whose records are charged to `pool`.
    pub fn new(pool: &Budget, limits: Limits) -> Self {
        Self {
            pool: pool.clone(),
            limits,
            phase: Phase::Empty,
        }
    }

    fn field(pool: &Budget, bytes: &Bytes, maximum: usize) -> Result<usize> {
        if !bytes.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        limit(bytes.len(), maximum)?;
        Ok(bytes.len())
    }
    fn optional(pool: &Budget, bytes: Option<&Bytes>, maximum: usize) -> Result<usize> {
        bytes.map_or(Ok(0), |bytes| Self::field(pool, bytes, maximum))
    }
    fn header_size(&self, header: &Header) -> Result<usize> {
        if header.identity.track_number == 0 || header.identity.track_uid == 0 {
            return Err(Error::Invalid("zero Matroska subtitle track identity"));
        }
        location(header.position, header.identity.source)?;
        let mut total = Self::field(&self.pool, &header.codec_id, self.limits.max_label_bytes)?;
        add(
            &mut total,
            Self::optional(
                &self.pool,
                header.codec_private.as_ref(),
                self.limits.max_config_bytes,
            )?,
        )?;
        for field in [
            &header.name,
            &header.language,
            &header.language_bcp47,
            &header.charset_hint,
        ] {
            add(
                &mut total,
                Self::optional(&self.pool, field.as_ref(), self.limits.max_label_bytes)?,
            )?;
        }
        limit(total, self.limits.max_visible_bytes)?;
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

    /// Takes the header out of `offered`, starting a context. `Error::Invalid`
    /// while a header or an untaken context is held, for an empty offer or a
    /// zero track number or UID; `Error::Limit` for a field past its limit.
    pub fn provide_header(&mut self, offered: &mut Option<Header>) -> Result<()> {
        if !matches!(self.phase, Phase::Empty | Phase::Ended) {
            return Err(Error::Invalid("subtitle context header is busy"));
        }
        let size = self.header_size(
            offered
                .as_ref()
                .ok_or(Error::Invalid("empty subtitle context header offer"))?,
        )?;
        if let Some(header) = offered.take() {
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
        }
        Ok(())
    }
    /// Takes an attachment out of `offered`; the next poll commits it.
    /// `Error::Invalid` without a header, after `finish`, while a record is
    /// pending, for an empty offer or a zero UID; `Error::Limit` past
    /// `max_attachments` or a byte limit.
    pub fn provide_attachment(&mut self, offered: &mut Option<Attachment>) -> Result<()> {
        let records = Self::accepting_record(&mut self.phase)?;
        let context = &records.context;
        let attachment = offered
            .as_ref()
            .ok_or(Error::Invalid("empty subtitle attachment offer"))?;
        limit(
            context
                .attachments
                .len()
                .checked_add(1)
                .ok_or(Error::Overflow)?,
            self.limits.max_attachments,
        )?;
        if attachment.uid == 0 {
            return Err(Error::Invalid("zero Matroska attachment UID"));
        }
        location(attachment.position, context.header.identity.source)?;
        let mut total = Self::field(&self.pool, &attachment.name, self.limits.max_label_bytes)?;
        add(
            &mut total,
            Self::field(
                &self.pool,
                &attachment.media_type,
                self.limits.max_label_bytes,
            )?,
        )?;
        add(
            &mut total,
            Self::optional(
                &self.pool,
                attachment.description.as_ref(),
                self.limits.max_label_bytes,
            )?,
        )?;
        add(
            &mut total,
            Self::field(
                &self.pool,
                &attachment.data,
                self.limits.max_attachment_bytes,
            )?,
        )?;
        let total = records.total_after(total, self.limits.max_visible_bytes)?;
        records.pending = offered
            .take()
            .map(|value| (Record::Attachment(value), total));
        Ok(())
    }
    /// Takes a metadata record out of `offered`; the next poll commits it.
    /// `Error::Invalid` without a header, after `finish`, while a record is
    /// pending or for an empty offer; `Error::Limit` past `max_metadata` or a
    /// byte limit.
    pub fn provide_metadata(&mut self, offered: &mut Option<Metadata>) -> Result<()> {
        let records = Self::accepting_record(&mut self.phase)?;
        let context = &records.context;
        let metadata = offered
            .as_ref()
            .ok_or(Error::Invalid("empty subtitle metadata offer"))?;
        limit(
            context
                .metadata
                .len()
                .checked_add(1)
                .ok_or(Error::Overflow)?,
            self.limits.max_metadata,
        )?;
        location(metadata.position, context.header.identity.source)?;
        let mut total = Self::field(&self.pool, &metadata.key, self.limits.max_label_bytes)?;
        add(
            &mut total,
            Self::field(&self.pool, &metadata.value, self.limits.max_label_bytes)?,
        )?;
        let total = records.total_after(total, self.limits.max_visible_bytes)?;
        records.pending = offered.take().map(|value| (Record::Metadata(value), total));
        Ok(())
    }
    /// Ends the records; the next polls publish the context. A gap in the
    /// source is not an end. `Error::Invalid` without a header.
    pub fn finish(&mut self) -> Result<()> {
        let Phase::Collecting(records) = &mut self.phase else {
            return Err(Error::Invalid("subtitle context has no header"));
        };
        if records.stage == Stage::Ready {
            return Err(Error::Invalid("subtitle context has no header"));
        }
        records.stage = Stage::Finishing;
        Ok(())
    }

    /// Commits the pending record, then, once finished, publishes the
    /// context; one work unit each. `Error::Cancelled` when `cancel` is set;
    /// a record the pool cannot store returns the pool's error and stays
    /// pending.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Status> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let records = match &mut self.phase {
            Phase::Empty => return Ok(Status::NeedInput),
            Phase::Ended => return Ok(Status::End),
            Phase::Collecting(records) => records,
        };
        if records.stage == Stage::Ready {
            return Ok(Status::NeedOutput);
        }
        if !records.commit(work)? {
            return Ok(Status::Yield);
        }
        if records.stage == Stage::Open {
            return Ok(Status::NeedInput);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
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
            pending_attachment: None,
            pending_metadata: None,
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
                match records.pending {
                    Some((Record::Attachment(value), _)) => {
                        recovery.pending_attachment = Some(value);
                    }
                    Some((Record::Metadata(value), _)) => recovery.pending_metadata = Some(value),
                    None => {}
                }
            }
            Phase::Empty | Phase::Ended => {}
        }
        recovery
    }
}

impl Records {
    fn total_after(&self, bytes: usize, maximum: usize) -> Result<usize> {
        let total = self
            .context
            .visible_bytes
            .checked_add(bytes)
            .ok_or(Error::Overflow)?;
        limit(total, maximum)?;
        Ok(total)
    }

    fn commit(&mut self, work: &mut WorkBudget) -> Result<bool> {
        if self.pending.is_some() && !work.try_charge(1) {
            return Ok(false);
        }
        if let Some((record, total)) = self.pending.take() {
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
            self.context.visible_bytes = total;
        }
        Ok(true)
    }
}

fn limit(requested: usize, maximum: usize) -> Result<()> {
    if requested > maximum {
        Err(Error::Limit { requested, maximum })
    } else {
        Ok(())
    }
}
fn add(total: &mut usize, bytes: usize) -> Result<()> {
    *total = total.checked_add(bytes).ok_or(Error::Overflow)?;
    Ok(())
}
fn location(position: Option<SourceLocation>, source: SourceId) -> Result<()> {
    if position.is_some_and(|position| position.source != source) {
        Err(Error::SourceMismatch)
    } else {
        Ok(())
    }
}
