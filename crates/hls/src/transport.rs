//! Source requests and event publication for the two TS188 feed modes.
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::source::{Source, SourceOwner, SourceReply};
use triergon_core::{Error, InputRequest, Result, WorkBudget};
use triergon_playback::pes_feed::{Feed, FeedSignal, FeedStep, ProgressiveFeed, SegmentFeed};

#[derive(Clone, Copy, Debug)]
pub(super) enum TransportStep {
    Event,
    NeedInput,
    Yield,
    End,
}

#[derive(Debug)]
pub(super) struct Transport<S: Source, const PROGRESSIVE: bool> {
    pub(super) engine: Feed<PROGRESSIVE>,
    source: SourceOwner<S>,
    pub(super) request: Option<InputRequest>,
    pub(super) pending: Option<FeedStep>,
    events: u64,
    maximum_bytes: usize,
    pub(super) maximum_events: u64,
}

impl<S: Source> Transport<S, true> {
    pub(super) fn progressive(engine: ProgressiveFeed, source: SourceOwner<S>) -> Self {
        Self {
            engine,
            source,
            request: None,
            pending: None,
            events: 0,
            maximum_bytes: 0,
            maximum_events: 0,
        }
    }
}

impl<S: Source> Transport<S, false> {
    pub(super) fn segment(
        source: SourceOwner<S>,
        engine: SegmentFeed,
        maximum_bytes: usize,
    ) -> Self {
        Self {
            engine,
            source,
            request: None,
            pending: None,
            events: 0,
            maximum_bytes,
            maximum_events: 10_000_000,
        }
    }
}

impl<S: Source, const PROGRESSIVE: bool> Transport<S, PROGRESSIVE> {
    pub(super) fn provide(&mut self, reply: &SourceReply) -> Result<bool> {
        let request = self
            .request
            .as_ref()
            .ok_or(Error::Invalid("unsolicited completion"))?;
        if let SourceReply::Data(window) = reply
            && window.bytes().len() > request.maximum
        {
            let maximum = if !PROGRESSIVE {
                Some(request.maximum)
            } else {
                oversize_progressive_reply(self.engine.input(), request, window)
            };
            if let Some(maximum) = maximum {
                return Err(Error::Limit {
                    requested: window.bytes().len(),
                    maximum,
                });
            }
        }
        let accepted = self.engine.provide(reply)?;
        if accepted {
            self.request = None;
        }
        Ok(accepted)
    }

    // Inlining this source loop into the progressive reader costs 0.4–0.5% on progressive TS188 workloads.
    #[inline(never)]
    pub(super) fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        maximum_payload_bytes: usize,
    ) -> Result<TransportStep> {
        while work.remaining() != 0 {
            if !PROGRESSIVE && cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if self.pending.is_some() {
                work.try_charge(1);
                self.count_events(1)?;
                return Ok(TransportStep::Event);
            }
            let before = work.remaining();
            if let Some(request) = &self.request {
                let reply = self.source.poll(request, work, cancel)?;
                if !PROGRESSIVE {
                    validate_reply(&reply, self.maximum_bytes)?;
                }
                let accepted = self.provide(&reply)?;
                if (!PROGRESSIVE || !accepted) && work.remaining() == 0 {
                    return Ok(TransportStep::Yield);
                }
                if !accepted {
                    return Ok(TransportStep::NeedInput);
                }
                if !PROGRESSIVE && work.remaining() == before {
                    return Ok(TransportStep::Yield);
                }
                continue;
            }
            let signal = self.engine.poll(work, cancel, &mut self.pending);
            let skipped = self.engine.take_suppressed_events();
            self.count_events(skipped)?;
            match signal? {
                FeedSignal::Event => {
                    let bytes = self
                        .pending
                        .as_ref()
                        .and_then(FeedStep::payload_bytes)
                        .unwrap_or(0);
                    if bytes > maximum_payload_bytes {
                        return Err(Error::Limit {
                            requested: bytes,
                            maximum: maximum_payload_bytes,
                        });
                    }
                    if work.try_charge(1) {
                        self.count_events(1)?;
                        return Ok(TransportStep::Event);
                    }
                    return Ok(TransportStep::Yield);
                }
                FeedSignal::NeedInput(mut request) => {
                    if PROGRESSIVE {
                        request = carrier_aligned_request(request);
                    } else {
                        limit_request(&mut request, self.maximum_bytes)?;
                    }
                    self.request = Some(request);
                    if work.remaining() == 0 {
                        return Ok(TransportStep::NeedInput);
                    }
                }
                FeedSignal::Yield if work.remaining() < before => {}
                FeedSignal::Yield => return Ok(TransportStep::Yield),
                FeedSignal::End => return Ok(TransportStep::End),
            }
        }
        Ok(TransportStep::Yield)
    }

    #[inline]
    fn count_events(&mut self, count: u64) -> Result<()> {
        if !PROGRESSIVE {
            self.events = self.events.checked_add(count).ok_or(Error::Overflow)?;
            if self.events > self.maximum_events {
                return Err(Error::Limit {
                    requested: usize::try_from(self.maximum_events + 1)
                        .map_err(|_| Error::Overflow)?,
                    maximum: usize::try_from(self.maximum_events).map_err(|_| Error::Overflow)?,
                });
            }
        }
        Ok(())
    }
}

impl<S: Source, const PROGRESSIVE: bool> Drop for Transport<S, PROGRESSIVE> {
    fn drop(&mut self) {
        if PROGRESSIVE {
            // Quiesce the transport before dropping its retained windows.
            self.source.abort();
        }
    }
}

// The cursor's hard limit takes precedence over token mismatches. The narrower
// aligned bound applies to a reply for the current request and pool only.
fn oversize_progressive_reply(
    input: &triergon_core::InputCursor,
    request: &InputRequest,
    window: &triergon_core::InputWindow,
) -> Option<usize> {
    let maximum = input.request().maximum;
    if window.bytes().len() > maximum {
        Some(maximum)
    } else if window.source == request.source
        && window.token == request.token
        && window.offset == request.offset
        && window.bytes().belongs_to(input.budget())
    {
        Some(request.maximum)
    } else {
        None
    }
}

// Prefer an end on the TS188 grid without changing cursor identity or its
// hard window limit. Arbitrarily short replies still use the normal carry path.
#[inline]
pub(super) fn carrier_aligned_request(mut request: InputRequest) -> InputRequest {
    let stride = triergon_mpegts::PacketFormat::Ts188.bytes();
    // Both remainders are below one carrier, including on 32-bit targets.
    let residual = ((request.offset % stride as u64) as usize + request.maximum % stride) % stride;
    if request.maximum > residual {
        request.maximum -= residual;
    }
    request
}

fn limit_request(request: &mut InputRequest, maximum: usize) -> Result<()> {
    check_extent(request.offset, 0, maximum)?;
    // At the bound, one byte distinguishes definitive EOF from excess input.
    request.maximum = request
        .maximum
        .min((maximum - request.offset as usize).max(1));
    Ok(())
}

pub(super) fn validate_reply(reply: &SourceReply, maximum: usize) -> Result<()> {
    if let SourceReply::Data(window) = reply {
        check_extent(window.offset, window.bytes().len(), maximum)?;
    }
    Ok(())
}

pub(super) fn check_extent(offset: u64, count: usize, maximum: usize) -> Result<()> {
    let end = offset.checked_add(count as u64).ok_or(Error::Overflow)?;
    if end > maximum as u64 {
        return Err(Error::Limit {
            requested: usize::try_from(end).unwrap_or(usize::MAX),
            maximum,
        });
    }
    Ok(())
}
