//! Bounded access-unit queue. A full queue refuses the access unit and the
//! feeder keeps it (backpressure).
use crate::Discard;
use std::collections::VecDeque;
use triergon_core::container::PacketInfo;
use triergon_core::{Backpressure, Error, Result, Rounding, TimeBase};

pub(crate) fn packet_pts(packet: &impl PacketInfo) -> Result<Option<i64>> {
    packet
        .pts()
        .map(|pts| {
            packet
                .time_base()
                .rescale(pts, TimeBase::NANOSECONDS, Rounding::Floor)
        })
        .transpose()
}

/// Capacity of one lane's pending input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueLimits {
    /// Access units queued at most. Zero refuses input with a policy error.
    pub units: usize,
    /// Bytes of access units queued at most. Each unit must fit this bound.
    pub bytes: usize,
    /// A byte limit for a single access unit.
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

#[derive(Debug)]
struct Unit {
    len: usize,
    pts: Option<i64>,
    discard: Discard,
}

#[derive(Debug)]
pub(crate) struct UnitQueue {
    limits: QueueLimits,
    units: VecDeque<Unit>,
    bytes: VecDeque<u8>,
}

impl UnitQueue {
    pub(crate) fn new(limits: QueueLimits) -> Self {
        Self {
            limits,
            units: VecDeque::new(),
            bytes: VecDeque::new(),
        }
    }
    pub(crate) fn push(&mut self, data: &[u8], pts: Option<i64>) -> Result<()> {
        self.push_discarding(data, pts, Discard::default())
    }
    pub(crate) fn push_discarding(
        &mut self,
        data: &[u8],
        pts: Option<i64>,
        discard: Discard,
    ) -> Result<()> {
        let requested = data.len();
        let maximum = self.limits.unit_bytes.min(self.limits.bytes);
        if requested == 0 {
            return Err(Error::Invalid("empty access unit"));
        }
        if requested > maximum {
            return Err(Error::Limit { requested, maximum });
        }
        if self.limits.units == 0 {
            return Err(Error::Policy("decode queue unit count"));
        }
        let available = if self.units.len() == self.limits.units {
            0
        } else {
            self.limits.bytes - self.bytes.len()
        };
        if requested > available {
            return Err(Backpressure {
                requested,
                available,
            }
            .into());
        }
        self.units.try_reserve(1).map_err(|_| Error::Allocation)?;
        let needed = self.bytes.len() + requested;
        if needed > self.bytes.capacity() {
            let capacity = needed.max(
                self.bytes
                    .capacity()
                    .saturating_mul(2)
                    .min(self.limits.bytes),
            );
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(|_| Error::Allocation)?;
        }
        self.units.push_back(Unit {
            len: requested,
            pts,
            discard,
        });
        self.bytes.extend(data.iter().copied());
        Ok(())
    }
    /// Decode the front unit if `due` accepts its timestamp.
    pub(crate) fn pop_if<T>(
        &mut self,
        due: impl FnOnce(Option<i64>) -> bool,
        decode: impl FnOnce(&[u8], Option<i64>, Discard) -> T,
    ) -> Option<T> {
        let &Unit { len, pts, discard } = self.units.front()?;
        if !due(pts) {
            return None;
        }
        let first = self.bytes.as_slices().0;
        let data = if first.len() >= len {
            &first[..len]
        } else {
            &self.bytes.make_contiguous()[..len]
        };
        let decoded = decode(data, pts, discard);
        self.units.pop_front();
        if self.units.is_empty() {
            self.bytes = VecDeque::new();
        } else {
            drop(self.bytes.drain(..len));
            let capacity = self.bytes.capacity();
            // Shrinking at half capacity left peak heap 1,936 bytes higher on AAC.
            if capacity - self.bytes.len() >= (capacity / 32).max(512) {
                self.bytes.shrink_to_fit();
            }
        }
        Some(decoded)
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
        self.bytes = VecDeque::new();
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
        assert_eq!(
            queue.push(&[], None),
            Err(Error::Invalid("empty access unit"))
        );
        assert_eq!(
            queue.push(&[0; 9], None),
            Err(Error::Limit {
                requested: 9,
                maximum: 8
            })
        );
        queue.push(&[1; 4], Some(1)).unwrap();
        queue.push(&[2; 4], Some(2)).unwrap();
        assert_eq!(
            queue.push(&[3], Some(3)),
            Err(Backpressure {
                requested: 1,
                available: 0
            }
            .into())
        );
        assert_eq!(queue.pop_if(|_| true, |_, pts, _| pts), Some(Some(1)));
        assert_eq!(
            queue.push(&[3; 7], Some(3)),
            Err(Backpressure {
                requested: 7,
                available: 6
            }
            .into()),
            "byte bound"
        );
        queue.push(&[3; 6], Some(3)).unwrap();
        assert_eq!(queue.len(), 2);
        queue.clear();
        assert!(queue.is_empty());
        queue.push(&[4; 8], None).unwrap();
    }

    #[test]
    fn permanent_queue_bounds_report_their_units() {
        for (units, bytes) in [(0, 2), (1, 1), (1, 0)] {
            let mut queue = UnitQueue::new(QueueLimits {
                units,
                bytes,
                unit_bytes: 2,
            });
            let expected = if units == 0 {
                Error::Policy("decode queue unit count")
            } else {
                Error::Limit {
                    requested: 2,
                    maximum: bytes,
                }
            };
            assert_eq!(queue.push(&[1, 2], None), Err(expected));
            assert!(queue.is_empty());
        }
    }

    #[test]
    fn wrapped_payload_keeps_its_bytes_and_timestamp() {
        let mut queue = UnitQueue::new(QueueLimits {
            units: 3,
            bytes: 8,
            unit_bytes: 8,
        });
        queue.push(&[1; 5], Some(1)).unwrap();
        queue.push(&[2; 3], Some(2)).unwrap();
        queue.pop_if(|_| true, |_, _, _| ()).unwrap();
        queue.push(&[3; 4], Some(3)).unwrap();
        for (value, size) in [(2, 3), (3, 4)] {
            queue
                .pop_if(
                    |_| true,
                    |data, pts, _| {
                        assert_eq!(data, &vec![value; size]);
                        assert_eq!(pts, Some(i64::from(value)));
                    },
                )
                .unwrap();
        }
    }
}
