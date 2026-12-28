//! RFC 9559 §10.3 descriptor state; every range is relative to the same owner.
use crate::step::check;
use crate::{Error, Result, ebml, step::ParseStep, storage::SharedBytes};
use std::{ops::Range, sync::atomic::AtomicBool};
use triergon_core::WorkBudget;

#[derive(Debug)]
enum Phase {
    Count,
    Sizes,
    Last,
    PrepareRanges,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Lacing {
    None = 0,
    Xiph = 1,
    Fixed = 2,
    Ebml = 3,
}

#[derive(Debug)]
pub(crate) struct LaceJob {
    source: SharedBytes,
    range: Range<usize>,
    mode: Lacing,
    phase: Phase,
    at: usize,
    count: usize,
    frame: usize,
    xiph: usize,
    // Sum of the frame sizes the descriptors give.
    described: usize,
    // Where the next frame's payload starts.
    payload_at: usize,
    previous_size: usize,
    data_start: usize,
    fixed_size: usize,
    ready: Option<Range<usize>>,
    failed: bool,
}
impl LaceJob {
    pub(crate) fn new(source: SharedBytes, range: Range<usize>, mode: u8) -> Result<Self> {
        if range.start > range.end || range.end > source.len() {
            return Err(Error::Truncated);
        }
        let mode = match mode {
            0 => Lacing::None,
            1 => Lacing::Xiph,
            2 => Lacing::Fixed,
            3 => Lacing::Ebml,
            _ => return Err(Error::Internal("lace mode")),
        };
        let at = range.start;
        Ok(Self {
            source,
            range,
            mode,
            phase: Phase::Count,
            at,
            count: 0,
            frame: 0,
            xiph: 0,
            described: 0,
            payload_at: 0,
            previous_size: 0,
            data_start: 0,
            fixed_size: 0,
            ready: None,
            failed: false,
        })
    }
    /// Reads the lace's frame sizes within `work`; its event is the frame count.
    pub(crate) fn step_descriptors(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<usize>> {
        // The generic inline failure wrapper adds up to 2.14670% media instructions.
        if self.failed {
            return Err(Error::Closed);
        }
        match self.advance(work, cancel) {
            Ok(ParseStep::Event(())) => Ok(ParseStep::Event(self.count)),
            Ok(other) => crate::step::pending(other),
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }

    /// The frame count, once the descriptors are read.
    #[cfg(test)]
    pub(crate) fn frame_count(&self) -> Option<usize> {
        matches!(self.phase, Phase::Done).then_some(self.count)
    }

    pub(crate) fn frame(&self) -> usize {
        self.frame
    }

    /// Release a staged range and advance to the next frame.
    pub(crate) fn advance_frame(&mut self) -> bool {
        self.frame += 1;
        self.ready = None;
        self.frame < self.count
    }

    pub(crate) fn frame_range(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Range<usize>>> {
        if self.failed {
            return Err(Error::Closed);
        }
        if !matches!(self.phase, Phase::Done) || self.frame >= self.count {
            return Err(Error::Internal("no frame left in the lace"));
        }
        let result = self.advance_range(work, cancel);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn advance_range(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Range<usize>>> {
        check(cancel)?;
        if let Some(range) = &self.ready {
            return Ok(Some(range.clone()));
        }
        loop {
            check(cancel)?;
            if !work.try_charge(1) {
                return Ok(None);
            }
            let size = if self.frame == self.count - 1 {
                self.range
                    .end
                    .checked_sub(self.payload_at)
                    .ok_or(Error::Overflow)?
            } else if self.mode == Lacing::Fixed {
                self.fixed_size
            } else {
                let Some(size) = self.read_size(self.data_start)? else {
                    continue;
                };
                size
            };
            let end = self.payload_at.checked_add(size).ok_or(Error::Overflow)?;
            if end > self.range.end {
                return Err(Error::Invalid("lace exceeds block"));
            }
            let range = self.payload_at..end;
            self.ready = Some(range.clone());
            self.payload_at = end;
            return Ok(Some(range));
        }
    }

    fn finish_descriptors(&mut self) {
        self.data_start = self.at;
        self.phase = Phase::PrepareRanges;
    }

    fn read_size(&mut self, end: usize) -> Result<Option<usize>> {
        let size = if self.mode == Lacing::Xiph {
            let byte = *self
                .source
                .get(self.at)
                .filter(|_| self.at < end)
                .ok_or(Error::Truncated)?;
            self.at += 1;
            self.xiph = self
                .xiph
                .checked_add(usize::from(byte))
                .ok_or(Error::Overflow)?;
            if byte == 255 {
                return Ok(None);
            }
            std::mem::take(&mut self.xiph)
        } else {
            let (value, width, _) = ebml::vint(&self.source[self.at..end], false)?;
            self.at += width;
            if self.frame == 0 {
                usize::try_from(value).map_err(|_| Error::Overflow)?
            } else {
                let delta = i128::from(value) - ((1_i128 << (7 * width - 1)) - 1);
                usize::try_from(self.previous_size as i128 + delta)
                    .map_err(|_| Error::Invalid("negative/overflow lace size"))?
            }
        };
        self.previous_size = size;
        Ok(Some(size))
    }
    fn advance(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<ParseStep<()>> {
        loop {
            check(cancel)?;
            match self.phase {
                Phase::Done => return Ok(ParseStep::Event(())),
                _ if !work.try_charge(1) => return Ok(ParseStep::Yield),
                Phase::Count => {
                    if self.mode == Lacing::None {
                        self.count = 1;
                        self.finish_descriptors();
                        continue;
                    }
                    let count = usize::from(
                        *self
                            .source
                            .get(self.at)
                            .filter(|_| self.at < self.range.end)
                            .ok_or(Error::Truncated)?,
                    ) + 1;
                    // RFC 9559 section 10.3: a lace does not hold a single frame.
                    if count < 2 {
                        return Err(Error::Invalid("lacing requires multiple frames"));
                    }
                    self.at += 1;
                    self.count = count;
                    if self.mode == Lacing::Fixed {
                        let bytes = self.range.end - self.at;
                        if !bytes.is_multiple_of(count) {
                            return Err(Error::Invalid("fixed lace remainder"));
                        }
                        self.fixed_size = bytes / count;
                        self.finish_descriptors();
                    } else {
                        self.phase = Phase::Sizes;
                    }
                }
                Phase::Sizes => {
                    if self.frame == self.count - 1 {
                        self.phase = Phase::Last;
                        continue;
                    }
                    let Some(size) = self.read_size(self.range.end)? else {
                        continue;
                    };
                    self.described = self.described.checked_add(size).ok_or(Error::Overflow)?;
                    self.frame += 1;
                }
                Phase::Last => {
                    self.range
                        .end
                        .checked_sub(self.at)
                        .and_then(|remaining| remaining.checked_sub(self.described))
                        .ok_or(Error::Invalid("lace exceeds block"))?;
                    self.finish_descriptors();
                }
                Phase::PrepareRanges => {
                    self.at = self.range.start + usize::from(self.mode != Lacing::None);
                    self.frame = 0;
                    self.xiph = 0;
                    self.payload_at = self.data_start;
                    self.previous_size = 0;
                    self.phase = Phase::Done;
                }
            }
        }
    }
}

crate::storage::usage::storage!(LaceJob, |s| [s.source]);

#[cfg(test)]
mod tests;
