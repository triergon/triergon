//! Packet delivery with a selected transport-stream PES interpretation.

pub mod startup;

pub use triergon_mpegts::compat::pes::Carriage;

use crate::engine::ts::{Delivery, TsEngine};
use crate::{Engine, ProgramOptions, Result};
use triergon_core::InputCursor;
use triergon_mpegts::{
    PacketFormat, ParseLimits,
    clock::SourceTimePolicy,
    compat::pes::{PrivateAudioCarriage, RegisteredCarriage},
    psi::DescriptorNamespace,
};

/// The most PIDs [`open`] selects.
pub const MAXIMUM_SELECTIONS: usize = 64;

/// The source events of one TS188 `program` and the demux PES of the selected
/// PIDs, cut and timed as FFmpeg's demuxer does. The input carrier order sets
/// the order of completed packets; at the logical end the rest drain by
/// ascending PID. Every selected packet shares the program's demux clock,
/// independently of the source clock view.
///
/// # Errors
///
/// `Invalid` for no selection, a PID outside 1 to 0x1ffe or a PID selected twice;
/// `Policy` for more than [`MAXIMUM_SELECTIONS`]; allocation failures.
pub fn open(
    input: InputCursor,
    options: ProgramOptions,
    selections: &[PidSelection],
) -> Result<Engine> {
    TsEngine::with_selections(input, PacketFormat::Ts188, options, selections).map(Engine::Ts)
}

/// The source events of one independent TS188 media segment with an in-band PAT
/// and PMT, and the demux PES of its tracks. The segment's single program is
/// discovered, each supported track's carriage is announced before its packets,
/// and other tracks stay source events. Make a new engine for each segment.
pub fn open_segment(
    input: InputCursor,
    limits: ParseLimits,
    policy: SourceTimePolicy,
    namespace: DescriptorNamespace,
) -> Result<Engine> {
    TsEngine::segment(input, limits, policy, namespace, Delivery::Segment).map(Engine::Ts)
}

/// An elementary stream identified by its program number and PID.
#[derive(Clone, Copy)]
// A four-byte track puts replay-avc-aac-02 13,922 instructions above its shared limit.
#[cfg_attr(target_pointer_width = "64", repr(C, align(8)))]
pub struct ProgramTrack {
    #[cfg(target_pointer_width = "64")]
    _tag: ProgramTrackTag,
    /// Program number as carried by the PAT.
    pub program: u16,
    /// Elementary stream PID.
    pub pid: u16,
    #[cfg(target_pointer_width = "64")]
    _reserved: ProgramTrackReserved,
}

#[cfg(target_pointer_width = "64")]
#[derive(Clone, Copy)]
#[repr(u8)]
enum ProgramTrackTag {
    Transport = 2,
}

#[cfg(target_pointer_width = "64")]
#[derive(Clone, Copy)]
#[repr(align(8))]
struct ProgramTrackReserved {
    _byte: u8,
}

impl ProgramTrack {
    /// Identifies the stream carried on `pid` of `program`.
    pub const fn new(program: u16, pid: u16) -> Self {
        Self {
            #[cfg(target_pointer_width = "64")]
            _tag: ProgramTrackTag::Transport,
            program,
            pid,
            #[cfg(target_pointer_width = "64")]
            _reserved: ProgramTrackReserved { _byte: 0 },
        }
    }
}

#[cfg_attr(
    target_pointer_width = "64",
    expect(
        clippy::missing_fields_in_debug,
        reason = "layout fields carry no stream identity"
    )
)]
impl std::fmt::Debug for ProgramTrack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgramTrack")
            .field("program", &self.program)
            .field("pid", &self.pid)
            .finish()
    }
}

impl PartialEq for ProgramTrack {
    fn eq(&self, other: &Self) -> bool {
        self.program == other.program && self.pid == other.pid
    }
}

impl Eq for ProgramTrack {}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<ProgramTrack>() == 16);
    assert!(align_of::<ProgramTrack>() == 8);
    assert!(std::mem::offset_of!(ProgramTrack, program) == 2);
    assert!(std::mem::offset_of!(ProgramTrack, pid) == 4);
};

/// Snapshot of a track's admitted carriage for one active source PMT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmittedCarriage {
    /// The program and PID of the admitted track.
    pub track: ProgramTrack,
    /// The PMT epoch the carriage was admitted in.
    pub configuration_epoch: u64,
    /// The resolved registered or private-audio carriage.
    pub carriage: Carriage,
}

/// One selected PID of a TS program and how its packets are read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PidSelection {
    /// Elementary stream PID.
    pub pid: u16,
    /// How its PES packets are interpreted.
    pub carriage: Carriage,
}

impl PidSelection {
    /// A PID with a registered carriage.
    pub const fn registered(pid: u16, carriage: RegisteredCarriage) -> Self {
        Self {
            pid,
            carriage: Carriage::Registered(carriage),
        }
    }

    /// A private-audio PID whose carriage must match each active program map.
    pub const fn private_audio(pid: u16, carriage: PrivateAudioCarriage) -> Self {
        Self {
            pid,
            carriage: Carriage::PrivateAudio(carriage),
        }
    }
}
