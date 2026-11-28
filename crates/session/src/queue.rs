//! Bounded access-unit queue. A full queue refuses the access unit and the
//! feeder keeps it (backpressure).
use crate::Discard;
use std::collections::VecDeque;
use triergon_core::container::PacketInfo;
use triergon_core::{Rounding, TimeBase};

pub(crate) fn packet_pts(packet: &impl PacketInfo) -> Result<Option<i64>, FeedError> {
    packet
        .pts()
        .map(|pts| {
            packet
                .time_base()
                .rescale(pts, TimeBase::NANOSECONDS, Rounding::Floor)
        })
        .transpose()
        .map_err(|_| FeedError::Invalid)
}

/// Capacity of one lane's pending input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueLimits {
    /// Access units queued at most. Zero refuses every access unit.
    pub units: usize,
    /// Bytes of access units queued at most. Each unit must fit this bound.
    pub bytes: usize,
    /// A single access unit larger than this is refused as invalid.
    pub unit_bytes: usize,
}

impl QueueLimits {
    /// About two seconds of high-rate video access units.
    pub const VIDEO: Self = Self {
        units: 120,
        bytes: 32 << 20,
        unit_bytes: 16 << 20,
    };
    /// About two seconds of audio frames at any selected codec rate.
    pub const AUDIO: Self = Self {
        units: 256,
        bytes: 4 << 20,
        unit_bytes: 1 << 20,
    };
}

/// Why a lane refused an access unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedError {
    /// The queue is full; retry the same access unit after output progresses.
    Backpressure,
    /// The lane has ended, the access unit cannot fit an empty queue, the unit
    /// is empty, or its timestamp does not fit the session clock.
    Invalid,
    /// No session accepts input (nothing loaded or the lane has no codec).
    Idle,
}

impl std::fmt::Display for FeedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Backpressure => "decode queue is full",
            Self::Invalid => "access unit cannot be queued",
            Self::Idle => "decode session is idle",
        })
    }
}

impl std::error::Error for FeedError {}

#[derive(Debug)]
pub(crate) struct Unit {
    pub(crate) data: Vec<u8>,
    pub(crate) pts: Option<i64>,
    pub(crate) discard: Discard,
}

#[derive(Debug)]
pub(crate) struct UnitQueue {
    limits: QueueLimits,
    units: VecDeque<Unit>,
    available: usize,
}

impl UnitQueue {
    pub(crate) fn new(limits: QueueLimits) -> Self {
        Self {
            limits,
            units: VecDeque::new(),
            available: limits.bytes,
        }
    }
    pub(crate) fn push(&mut self, data: &[u8], pts: Option<i64>) -> Result<(), FeedError> {
        self.push_discarding(data, pts, Discard::default())
    }
    pub(crate) fn push_discarding(
        &mut self,
        data: &[u8],
        pts: Option<i64>,
        discard: Discard,
    ) -> Result<(), FeedError> {
        if data.is_empty() || data.len() > self.limits.unit_bytes {
            return Err(FeedError::Invalid);
        }
        if self.units.len() < self.limits.units
            && let Some(available) = self.available.checked_sub(data.len())
        {
            self.available = available;
            self.units.push_back(Unit {
                data: data.to_vec(),
                pts,
                discard,
            });
            return Ok(());
        }
        Err(
            if self.limits.units == 0 || data.len() > self.limits.bytes {
                FeedError::Invalid
            } else {
                FeedError::Backpressure
            },
        )
    }
    pub(crate) fn pop(&mut self) -> Option<Unit> {
        let unit = self.units.pop_front()?;
        self.available += unit.data.len();
        Some(unit)
    }
    /// The front unit, if there is one and `due` accepts its timestamp.
    pub(crate) fn pop_if(&mut self, due: impl FnOnce(Option<i64>) -> bool) -> Option<Unit> {
        if !due(self.units.front()?.pts) {
            return None;
        }
        self.pop()
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.units.is_empty()
    }
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.units.len()
    }
    pub(crate) fn clear(&mut self) {
        self.units.clear();
        self.available = self.limits.bytes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_queue_refuses_without_dropping_and_recovers() {
        let mut queue = UnitQueue::new(QueueLimits {
            units: 2,
            bytes: 10,
            unit_bytes: 8,
        });
        assert_eq!(queue.push(&[], None), Err(FeedError::Invalid));
        assert_eq!(queue.push(&[0; 9], None), Err(FeedError::Invalid));
        queue.push(&[1; 4], Some(1)).unwrap();
        queue.push(&[2; 4], Some(2)).unwrap();
        assert_eq!(queue.push(&[3], Some(3)), Err(FeedError::Backpressure));
        assert_eq!(queue.pop().unwrap().pts, Some(1));
        assert_eq!(
            queue.push(&[3; 7], Some(3)),
            Err(FeedError::Backpressure),
            "byte bound"
        );
        queue.push(&[3; 6], Some(3)).unwrap();
        assert_eq!(queue.len(), 2);
        queue.clear();
        assert!(queue.is_empty());
        queue.push(&[4; 8], None).unwrap();
    }

    #[test]
    fn units_that_cannot_fit_an_empty_queue_are_invalid() {
        for (units, bytes) in [(0, 2), (1, 1), (1, 0)] {
            let mut queue = UnitQueue::new(QueueLimits {
                units,
                bytes,
                unit_bytes: 2,
            });
            assert_eq!(queue.push(&[1, 2], None), Err(FeedError::Invalid));
            assert!(queue.is_empty());
        }
    }
}
