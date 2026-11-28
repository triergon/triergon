//! Channel mapping (RFC 7845 section 5.1.1): which decoded stream channel each output
//! channel takes, the output layout, and the header's output gain.

use crate::DecodeError;
use triergon_codec::{BudgetVec, ChannelLayout, native_order, vorbis_order};
use triergon_framing::opus::OpusHead;

/// No stream feeds this channel: it is silent.
const SILENT: u8 = 255;

/// The channel mapping of one decoder.
#[derive(Clone, Debug)]
pub(crate) struct Mapping {
    streams: usize,
    coupled: usize,
    /// Per output plane, the stream and channel it takes. Unmapped planes are silent.
    source: [Option<(u8, u8)>; ChannelLayout::CAPACITY],
    layout: ChannelLayout,
    /// Linear output gain, `None` at 0 dB.
    gain: Option<f32>,
}

impl Mapping {
    pub(crate) fn new(head: &OpusHead) -> Result<Mapping, DecodeError> {
        let channels = usize::from(head.channels);
        // The most channels an output layout holds.
        if channels > ChannelLayout::CAPACITY {
            return Err(DecodeError::Policy("more than 93 output channels"));
        }
        // Each coded channel's output plane. Families 0 and 1 use the Vorbis order (one
        // and two channels are the same in both), which FFmpeg reports in native order.
        let (layout, plane) = match head.mapping_family {
            0 | 1 => vorbis_order(channels)
                .and_then(native_order)
                .ok_or(DecodeError::Invalid(
                    "Vorbis channel mapping beyond 8 channels",
                ))?,
            255 => (
                ChannelLayout::unspecified(channels)
                    .ok_or(DecodeError::Policy("more than 93 output channels"))?,
                core::array::from_fn(|i| i as u8),
            ),
            _ => return Err(DecodeError::Unsupported("Opus channel mapping family")),
        };
        let mut source = [None; ChannelLayout::CAPACITY];
        let coupled = head.coupled_streams;
        for (coded, &index) in head.mapping().iter().enumerate() {
            source[usize::from(plane[coded])] = if index == SILENT {
                None
            } else if index / 2 < coupled {
                Some((index / 2, index % 2))
            } else {
                Some((index - coupled, 0))
            };
        }
        let gain = (head.output_gain != 0)
            .then(|| 10f64.powf(f64::from(head.output_gain) / (20.0 * 256.0)) as f32);
        Ok(Mapping {
            streams: usize::from(head.streams),
            coupled: usize::from(head.coupled_streams),
            source,
            layout,
            gain,
        })
    }

    pub(crate) fn streams(&self) -> usize {
        self.streams
    }

    pub(crate) fn channels(&self) -> usize {
        self.layout.channels()
    }

    pub(crate) fn layout(&self) -> ChannelLayout {
        self.layout
    }

    /// Channels of stream `stream`: the first streams are coupled pairs.
    pub(crate) fn stream_channels(&self, stream: usize) -> usize {
        if stream < self.coupled { 2 } else { 1 }
    }

    /// Copy the decoded channels of `stream` (`pcm[channel][..samples]`) to the planes
    /// that take them.
    pub(crate) fn distribute(
        &self,
        stream: usize,
        pcm: &[BudgetVec<f32>; 2],
        samples: usize,
        planes: &mut [Vec<f32>],
    ) {
        for (plane, source) in planes.iter_mut().zip(self.sources()) {
            if let Some((from, channel)) = source
                && from == stream
            {
                plane[..samples].copy_from_slice(&pcm[channel][..samples]);
            }
        }
    }

    /// The stream and channel within it that each output plane takes, `None` for a
    /// silent plane, in plane order.
    pub(crate) fn sources(&self) -> impl Iterator<Item = Option<(usize, usize)>> + '_ {
        self.source[..self.channels()].iter().map(|source| {
            source.map(|(stream, channel)| (usize::from(stream), usize::from(channel)))
        })
    }

    /// Apply the output gain to the planes the streams fed, and silence the others.
    pub(crate) fn finish(&self, samples: usize, planes: &mut [Vec<f32>]) {
        for (plane, source) in planes.iter_mut().zip(&self.source) {
            let plane = &mut plane[..samples];
            match (source, self.gain) {
                (None, _) => plane.fill(0.0),
                (Some(_), Some(gain)) => {
                    for v in plane {
                        *v *= gain;
                    }
                }
                (Some(_), None) => {}
            }
        }
    }
}
