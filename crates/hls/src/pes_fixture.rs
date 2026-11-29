use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Bytes, Result, WorkBudget};
use triergon_mpegts::compat::pes::{
    DemuxClock, DemuxObserver, DemuxPacket, DemuxScope, DemuxTimeView, RegisteredCarriage,
    SourceContext,
};
use triergon_mpegts::transport::parse_transport;
use triergon_mpegts::{AssemblyStep, PacketFormat, ParseLimits};

const PAYLOAD_BYTES: usize = 184;
const CARRIER_BYTES: usize = 188;

pub(crate) struct PesFixture {
    pub(crate) pool: Budget,
    scope: DemuxScope,
    observer: DemuxObserver,
    clock: DemuxClock,
    ordinal: u64,
}

impl PesFixture {
    pub(crate) fn registered(
        pool: Budget,
        scope: DemuxScope,
        carriage: RegisteredCarriage,
    ) -> Self {
        let observer =
            DemuxObserver::new_registered(scope, carriage, pool.clone(), ParseLimits::default())
                .unwrap();
        Self::new(pool, scope, observer)
    }

    pub(crate) fn new(pool: Budget, scope: DemuxScope, observer: DemuxObserver) -> Self {
        Self {
            pool,
            scope,
            observer,
            clock: DemuxClock::new(scope.program).unwrap(),
            ordinal: 0,
        }
    }

    pub(crate) fn packet(
        &mut self,
        bytes: &[u8],
        pts: Option<u64>,
        dts: Option<u64>,
    ) -> (Option<DemuxPacket>, DemuxTimeView) {
        assert!(dts.is_none() || pts.is_some());
        let optional = 5 * (usize::from(pts.is_some()) + usize::from(dts.is_some()));
        let length = u16::try_from(3 + optional + bytes.len())
            .unwrap()
            .to_be_bytes();
        let mut pes = vec![
            0,
            0,
            1,
            self.scope.stream_id,
            length[0],
            length[1],
            0x80,
            match optional {
                0 => 0,
                5 => 0x80,
                _ => 0xc0,
            },
            optional as u8,
        ];
        if let Some(pts) = pts {
            pes.extend_from_slice(&timestamp(if dts.is_some() { 3 } else { 2 }, pts));
        }
        if let Some(dts) = dts {
            pes.extend_from_slice(&timestamp(1, dts));
        }
        pes.extend_from_slice(bytes);

        let cancel = AtomicBool::new(false);
        let mut work = WorkBudget::new(1 << 20);
        for (index, payload) in pes.chunks(PAYLOAD_BYTES).enumerate() {
            let [pid_high, pid_low] = self.scope.pid.to_be_bytes();
            let mut raw = [0xff; CARRIER_BYTES];
            raw[..4].copy_from_slice(&[
                0x47,
                pid_high | (u8::from(index == 0) << 6),
                pid_low,
                0x10 | (self.ordinal & 15) as u8,
            ]);
            if payload.len() < PAYLOAD_BYTES {
                raw[3] |= 0x20;
                raw[4] = (PAYLOAD_BYTES - payload.len() - 1) as u8;
                raw[5] = 0;
            }
            raw[CARRIER_BYTES - payload.len()..].copy_from_slice(payload);
            let mut carrier = parse_transport(
                Bytes::copy_from_slice(&self.pool, &raw).unwrap(),
                PacketFormat::Ts188,
                self.ordinal * CARRIER_BYTES as u64,
            )
            .unwrap();
            carrier.source_id = Some(self.scope.entity);
            self.observer
                .push(
                    carrier,
                    SourceContext {
                        source_event_ordinal: self.ordinal,
                        epochs: self.scope.epochs,
                        byte_run_epoch: None,
                    },
                )
                .unwrap();
            self.ordinal += 1;
            match self.observer.poll(&mut work, &cancel).unwrap() {
                AssemblyStep::Output(mut packet) => {
                    if pts.is_none() {
                        packet.time_header_applies = false;
                    }
                    let clock = self.project(packet.time_header(), &mut work, &cancel);
                    return (Some(packet), clock);
                }
                AssemblyStep::NeedPayload => {}
                other => panic!("unexpected PES fixture step {other:?}"),
            }
        }
        panic!("fixture PES must emit")
    }
    pub(crate) fn project(
        &mut self,
        header: Option<&triergon_mpegts::pes::PesHeader>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> DemuxTimeView {
        self.clock
            .project_header(self.scope.pid, self.scope.epochs, header, work, cancel)
            .unwrap()
            .unwrap()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Drained {
    NeedPayload,
    Finished,
}

pub(crate) fn drain<T>(
    out: &mut Vec<T>,
    steps: usize,
    mut poll: impl FnMut(&mut WorkBudget, &AtomicBool) -> Result<AssemblyStep<T>>,
) -> Result<Drained> {
    let cancel = AtomicBool::new(false);
    for _ in 0..steps {
        match poll(&mut WorkBudget::new(1), &cancel)? {
            AssemblyStep::Output(unit) => out.push(unit),
            AssemblyStep::Yield => {}
            AssemblyStep::NeedPayload => return Ok(Drained::NeedPayload),
            AssemblyStep::Finished => return Ok(Drained::Finished),
        }
    }
    panic!("reader stalled at work quantum 1");
}

fn timestamp(tag: u8, ticks: u64) -> [u8; 5] {
    [
        (tag << 4) | (((ticks >> 30) as u8) << 1) | 1,
        (ticks >> 22) as u8,
        (((ticks >> 15) as u8) << 1) | 1,
        (ticks >> 7) as u8,
        ((ticks as u8) << 1) | 1,
    ]
}
