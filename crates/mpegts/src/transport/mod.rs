//! Transport packets, their framing and continuity.
pub(crate) mod carrier;
pub(crate) mod continuity;
pub(crate) mod framer;
pub(crate) mod packet;
pub mod pid;

pub(crate) use carrier::{CarrierHeader, OPCR_WITHOUT_PCR, SYNC, SYNC_BYTE};
pub use carrier::{
    RejectedTransport, TransportInspection, TransportInspector, TransportObservation,
};
pub use continuity::{Continuity, ContinuityOutcome};
pub use framer::{FrameState, FrameStep, NullCarrierRun, SliceTransportFramer, TransportFramer};
pub use packet::{Adaptation, PacketFormat, Pcr, PcrPolicy, TransportPacket, parse_transport};
pub(crate) use packet::{PCR_ENCODING, SCRAMBLED_PAYLOAD, TRANSPORT_ERROR_INDICATOR};
