//! Closed captions: the receiver, and caption data taken from SCC files and
//! video.
#![forbid(unsafe_code)]

mod extraction;
#[path = "../nal_streams/mod.rs"]
mod nal_streams;
mod receiver;
mod refused_packets;
mod robustness;
