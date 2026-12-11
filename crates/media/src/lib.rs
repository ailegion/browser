//! Media containers and the Media Source buffer model.
//!
//! - [`mp4`]: the ISO BMFF byte stream format of Media Source Extensions
//!   (an initialization segment, then media segments of `moof` + `mdat`).
//! - [`buffer`]: a `SourceBuffer`'s state: the segment parser loop, the
//!   coded frame processing algorithm, the track buffers and their
//!   buffered ranges (Media Source Extensions §3.5).
//! - [`file`]: a media file given by URL, ordinary or fragmented MP4,
//!   read as its bytes arrive and by range for a seek.
//! - [`types`]: which MIME types with which codecs the engine takes.
//! - [`player`]: decoding what the buffers hold and the playback clock.
//! - [`audio`]: the sound device.
#![forbid(unsafe_code)]

pub mod audio;
pub mod buffer;
pub mod file;
pub mod mp4;
pub mod player;
pub mod types;
