//! Media containers and the Media Source buffer model.
//!
//! - [`mp4`]: the ISO BMFF byte stream format of Media Source Extensions
//!   (an initialization segment, then media segments of `moof` + `mdat`).
//! - [`buffer`]: a `SourceBuffer`'s state: the segment parser loop, the
//!   coded frame processing algorithm, the track buffers and their
//!   buffered ranges (Media Source Extensions §3.5).
//! - [`types`]: which MIME types with which codecs the engine takes.
#![forbid(unsafe_code)]

pub mod buffer;
pub mod mp4;
pub mod types;
