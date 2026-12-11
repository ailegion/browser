//! A `SourceBuffer`'s state (Media Source Extensions §3.5): the segment
//! parser loop, the initialization segment received algorithm, the
//! coded frame processing algorithm, coded frame removal and eviction,
//! and the buffered ranges of its track buffers.
//!
//! Times are seconds. The script side owns `updating`, the events and
//! the `MediaSource`'s `readyState` and duration; it asks here for what
//! the bytes mean.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::mp4::{self, Codec, Event, Sample, Track, TrackKind};

/// What a decoder needs to know of a track: from the initialization
/// segment that was in force when a frame was appended.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackConfig {
    pub kind: TrackKind,
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub channels: u32,
    pub sample_rate: u32,
    /// The `avcC` payload or the AudioSpecificConfig.
    pub config: Vec<u8>,
}

impl TrackConfig {
    fn of(track: &Track) -> Arc<Self> {
        Arc::new(Self { kind: track.kind, codec: track.codec, width: track.width, height: track.height, channels: track.channels, sample_rate: track.sample_rate, config: track.config.clone() })
    }
}

/// A track buffer's frames, in decode order: the script's thread
/// appends and removes, a decoder's thread reads.
type SharedFrames = Arc<Mutex<Vec<Frame>>>;

fn locked(frames: &SharedFrames) -> MutexGuard<'_, Vec<Frame>> {
    frames.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A decoder's view of one track buffer.
#[derive(Debug, Clone)]
pub struct TrackReader {
    pub kind: TrackKind,
    frames: SharedFrames,
    /// The presentation time of the first random access point of a
    /// file's track (the bits of an `f64`; zero when not known or not a
    /// file): before it, that frame stands in.
    lead: Arc<std::sync::atomic::AtomicU64>,
}

impl TrackReader {
    /// The reader, its lead shared with who knows the track's start.
    pub(crate) fn with_lead(mut self, lead: Arc<std::sync::atomic::AtomicU64>) -> Self {
        self.lead = lead;
        self
    }

    /// Where the track starts when that is after zero: a file's track
    /// whose first frame is presented a little late (its frames are
    /// reordered, or its sound was cut to start there) still plays from
    /// zero, the first picture standing in and the sound silent until
    /// then.
    pub fn lead(&self) -> f64 {
        f64::from_bits(self.lead.load(std::sync::atomic::Ordering::Relaxed)).max(0.0)
    }

    /// The frame to decode after the one with decode time `after`.
    pub fn next(&self, after: f64) -> Option<Frame> {
        let frames = locked(&self.frames);
        let at = frames.partition_point(|f| f.dts <= after);
        frames.get(at).cloned()
    }

    /// The random access point to start decoding from to show `time`:
    /// the last keyframe presented at or before it.
    pub fn keyframe_for(&self, time: f64) -> Option<Frame> {
        let frames = locked(&self.frames);
        frames.iter().filter(|f| f.keyframe && f.pts <= time + 1e-6).max_by(|a, b| a.pts.total_cmp(&b.pts)).cloned()
    }
}

/// `SourceBuffer.mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Segments,
    Sequence,
}

/// A coded frame in a track buffer.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub pts: f64,
    pub dts: f64,
    pub duration: f64,
    pub keyframe: bool,
    pub data: Arc<[u8]>,
    pub config: Arc<TrackConfig>,
}

/// One track's buffer and the per-track state of §3.5.
#[derive(Debug)]
struct TrackBuffer {
    info: Track,
    config: Arc<TrackConfig>,
    /// In decode order.
    frames: SharedFrames,
    last_decode: Option<f64>,
    last_duration: Option<f64>,
    highest_end: Option<f64>,
    need_random_access: bool,
    bytes: usize,
    /// The longest frame the track has held: what joins two frames
    /// into one buffered range.
    longest: f64,
    ranges: Option<Vec<(f64, f64)>>,
}

impl TrackBuffer {
    fn new(info: Track) -> Self {
        let config = TrackConfig::of(&info);
        Self { info, config, frames: SharedFrames::default(), last_decode: None, last_duration: None, highest_end: None, need_random_access: true, bytes: 0, longest: 0.0, ranges: None }
    }

    /// Remove the frames `gone` picks and, after each, the frames that
    /// decode from it: everything up to the next random access point.
    fn remove_where(&mut self, gone: impl Fn(&Frame) -> bool) {
        let mut dropping = false;
        let mut bytes = self.bytes;
        locked(&self.frames).retain(|f| {
            let drop = if gone(f) {
                dropping = true;
                true
            } else if dropping && !f.keyframe {
                true
            } else {
                dropping = false;
                false
            };
            if drop {
                bytes -= f.data.len();
            }
            !drop
        });
        if bytes != self.bytes {
            self.bytes = bytes;
            self.ranges = None;
        }
    }

    fn insert(&mut self, frame: Frame) {
        self.bytes += frame.data.len();
        self.longest = self.longest.max(frame.duration);
        let mut frames = locked(&self.frames);
        let at = frames.partition_point(|f| f.dts <= frame.dts);
        frames.insert(at, frame);
        drop(frames);
        self.ranges = None;
    }

    /// The track buffer ranges: the presentation intervals of its
    /// frames, joined where the gap between two is no longer than twice
    /// the longest frame.
    fn ranges(&mut self) -> &[(f64, f64)] {
        if self.ranges.is_none() {
            let mut spans: Vec<(f64, f64)> = locked(&self.frames).iter().map(|f| (f.pts, f.pts + f.duration)).collect();
            spans.sort_by(|a, b| a.0.total_cmp(&b.0));
            let fudge = self.longest * 2.0;
            let mut out: Vec<(f64, f64)> = Vec::new();
            for (start, end) in spans {
                match out.last_mut() {
                    Some(last) if start - last.1 <= fudge => last.1 = last.1.max(end),
                    _ => out.push((start, end)),
                }
            }
            self.ranges = Some(out);
        }
        self.ranges.as_deref().unwrap_or(&[])
    }
}

/// What an initialization segment told: for the media element.
#[derive(Debug, Clone, PartialEq)]
pub struct InitInfo {
    /// True for the first one this buffer received.
    pub first: bool,
    pub duration: Option<f64>,
    /// (kind, width, height) of each track.
    pub tracks: Vec<(TrackKind, u32, u32)>,
}

/// What an append did.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Appended {
    /// The initialization segments it completed, in order.
    pub inits: Vec<InitInfo>,
    /// The highest end time of the frames it added, when it added any:
    /// the duration grows to it.
    pub highest_end: Option<f64>,
}

/// The append could not be taken: the append error algorithm runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendError(pub &'static str);

/// Chrome's limits on a `SourceBuffer`'s size, per track kind.
const VIDEO_LIMIT: usize = 150 * 1024 * 1024;
const AUDIO_LIMIT: usize = 12 * 1024 * 1024;

/// The state of one `SourceBuffer`.
#[derive(Debug)]
pub struct SourceBuffer {
    parser: mp4::Parser,
    tracks: Vec<TrackBuffer>,
    pub mode: Mode,
    pub timestamp_offset: f64,
    pub window_start: f64,
    /// `+Infinity` when unset.
    pub window_end: f64,
    group_start: Option<f64>,
    group_end: f64,
    got_init: bool,
    /// The most bytes a video and an audio track buffer hold.
    limits: (usize, usize),
}

impl Default for SourceBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl SourceBuffer {
    pub fn new() -> Self {
        Self {
            parser: mp4::Parser::new(),
            tracks: Vec::new(),
            mode: Mode::Segments,
            timestamp_offset: 0.0,
            window_start: 0.0,
            window_end: f64::INFINITY,
            group_start: None,
            group_end: 0.0,
            got_init: false,
            limits: (VIDEO_LIMIT, AUDIO_LIMIT),
        }
    }

    /// Other size limits than Chrome's (video, audio), for tests of what
    /// happens at them.
    pub fn set_limits(&mut self, video: usize, audio: usize) {
        self.limits = (video, audio);
    }

    /// Playing a file: the tracks of its movie that are played, in
    /// place of an initialization segment appended.
    pub(crate) fn init_tracks(&mut self, tracks: &[Track]) {
        self.tracks = tracks.iter().filter(|t| !t.ignored).cloned().map(TrackBuffer::new).collect();
        self.got_init = true;
    }

    /// Playing a file: the frames that come next do not follow the last
    /// ones given (the file is read from another place).
    pub(crate) fn new_run(&mut self) {
        for track in &mut self.tracks {
            track.last_decode = None;
            track.last_duration = None;
            track.highest_end = None;
            track.need_random_access = true;
        }
    }

    /// Playing a file: one frame of it through coded frame processing.
    /// A frame the track buffer already holds is left as it is, so a
    /// stretch of the file read twice changes nothing a decoder is
    /// reading. True when the buffer holds the frame afterwards.
    pub(crate) fn add_sample(&mut self, sample: Sample) -> Result<bool, AppendError> {
        let Some(track) = self.tracks.iter_mut().find(|t| t.info.id == sample.track) else {
            return Err(AppendError("frame of a track the buffer does not have"));
        };
        let held = {
            let frames = locked(&track.frames);
            let at = frames.partition_point(|f| f.dts < sample.dts);
            frames.get(at).is_some_and(|f| f.dts == sample.dts && f.pts == sample.pts)
        };
        if held {
            // A frame held has everything it decodes from held too.
            let end = sample.pts + sample.duration;
            track.need_random_access = false;
            track.last_decode = Some(sample.dts);
            track.last_duration = Some(sample.duration);
            track.highest_end = Some(track.highest_end.map_or(end, |h| h.max(end)));
            return Ok(true);
        }
        self.process(sample)
    }

    /// True when the track `id` can take `incoming` more bytes.
    pub(crate) fn fits(&self, id: u32, incoming: usize) -> bool {
        self.tracks.iter().find(|t| t.info.id == id).is_none_or(|t| t.bytes + incoming <= self.limit(t.info.kind))
    }

    fn limit(&self, kind: TrackKind) -> usize {
        match kind {
            TrackKind::Video => self.limits.0,
            TrackKind::Audio => self.limits.1,
        }
    }

    /// The buffered ranges of the track of `kind` alone.
    pub fn track_ranges(&mut self, kind: TrackKind) -> Vec<(f64, f64)> {
        self.tracks.iter_mut().find(|t| t.info.kind == kind).map(|t| t.ranges().to_vec()).unwrap_or_default()
    }

    /// True while the parser is inside a segment (`mode` and
    /// `timestampOffset` cannot change then).
    pub fn parsing_media_segment(&self) -> bool {
        self.parser.mid_segment()
    }

    /// The reset parser state algorithm (`abort()`, `changeType()`).
    pub fn reset_parser(&mut self) {
        self.parser.reset();
        for track in &mut self.tracks {
            track.last_decode = None;
            track.last_duration = None;
            track.highest_end = None;
            track.need_random_access = true;
        }
        if self.mode == Mode::Sequence {
            self.group_start = Some(self.group_end);
        }
    }

    /// Setting `timestampOffset` in sequence mode starts a group there.
    pub fn set_timestamp_offset(&mut self, value: f64) {
        self.timestamp_offset = value;
        if self.mode == Mode::Sequence {
            self.group_start = Some(value);
        }
    }

    /// Setting `mode`: to sequence, the next group starts where the
    /// last ended.
    pub fn set_mode(&mut self, mode: Mode) {
        if mode == Mode::Sequence {
            self.group_start = Some(self.group_end);
        }
        self.mode = mode;
    }

    /// The buffer append algorithm's parsing: the segment parser loop
    /// over `bytes`.
    pub fn append(&mut self, bytes: &[u8]) -> Result<Appended, AppendError> {
        let events = self.parser.push(bytes).map_err(|e| AppendError(e.0))?;
        let mut out = Appended::default();
        for event in events {
            match event {
                Event::Init(init) => out.inits.push(self.init_received(init)?),
                Event::Samples(samples) => {
                    if !self.got_init {
                        return Err(AppendError("media segment before an initialization segment"));
                    }
                    for sample in samples {
                        self.process(sample)?;
                    }
                    let end = self.tracks.iter().filter_map(|t| t.highest_end).fold(None, |m: Option<f64>, e| Some(m.map_or(e, |m| m.max(e))));
                    if let Some(end) = end {
                        out.highest_end = Some(out.highest_end.map_or(end, |m: f64| m.max(end)));
                    }
                }
            }
        }
        Ok(out)
    }

    /// The initialization segment received algorithm (§3.5.7).
    fn init_received(&mut self, init: mp4::InitSegment) -> Result<InitInfo, AppendError> {
        let first = !self.got_init;
        if first {
            self.tracks = init.tracks.iter().cloned().map(TrackBuffer::new).collect();
            self.got_init = true;
        } else {
            let same = init.tracks.len() == self.tracks.len()
                && init.tracks.iter().all(|t| self.tracks.iter().filter(|b| b.info.kind == t.kind && b.info.codec == t.codec).count() == init.tracks.iter().filter(|o| o.kind == t.kind && o.codec == t.codec).count());
            if !same {
                return Err(AppendError("initialization segment changes the tracks"));
            }
            // A track keeps its buffer under the id the new segment
            // gives it: by id when the ids match, else by kind.
            let ids_match = init.tracks.iter().all(|t| self.tracks.iter().any(|b| b.info.id == t.id && b.info.kind == t.kind));
            for track in &init.tracks {
                let slot = if ids_match {
                    self.tracks.iter_mut().find(|b| b.info.id == track.id)
                } else {
                    self.tracks.iter_mut().find(|b| b.info.kind == track.kind)
                };
                if let Some(slot) = slot {
                    slot.info = track.clone();
                    slot.config = TrackConfig::of(track);
                }
            }
            for track in &mut self.tracks {
                track.need_random_access = true;
            }
        }
        Ok(InitInfo { first, duration: init.duration, tracks: init.tracks.iter().map(|t| (t.kind, t.width, t.height)).collect() })
    }

    /// The coded frame processing algorithm (§3.5.8), for one frame.
    /// True when the frame went into its track buffer.
    fn process(&mut self, sample: Sample) -> Result<bool, AppendError> {
        let Some(index) = self.tracks.iter().position(|t| t.info.id == sample.track) else {
            return Err(AppendError("frame of a track the buffer does not have"));
        };
        let duration = sample.duration;
        let (pts, dts) = loop {
            let (mut pts, mut dts) = (sample.pts, sample.dts);
            if self.mode == Mode::Sequence
                && let Some(start) = self.group_start.take()
            {
                self.timestamp_offset = start - pts;
                self.group_end = start;
                for track in &mut self.tracks {
                    track.need_random_access = true;
                }
            }
            if self.timestamp_offset != 0.0 {
                pts += self.timestamp_offset;
                dts += self.timestamp_offset;
            }
            let track = &self.tracks[index];
            let discontinuity = match (track.last_decode, track.last_duration) {
                (Some(last), Some(last_duration)) => dts < last || dts - last > 2.0 * last_duration,
                _ => false,
            };
            if !discontinuity {
                break (pts, dts);
            }
            match self.mode {
                Mode::Segments => self.group_end = pts,
                Mode::Sequence => self.group_start = Some(self.group_end),
            }
            for track in &mut self.tracks {
                track.last_decode = None;
                track.last_duration = None;
                track.highest_end = None;
                track.need_random_access = true;
            }
        };
        let end = pts + duration;
        let (window_start, window_end) = (self.window_start, self.window_end);
        let track = &mut self.tracks[index];
        if pts < window_start || end > window_end {
            track.need_random_access = true;
            return Ok(false);
        }
        if track.need_random_access {
            if !sample.keyframe {
                return Ok(false);
            }
            track.need_random_access = false;
        }
        // Frames this one overlaps go, with what decodes from them.
        match track.highest_end {
            None => {
                // The frame the new one starts inside, when it is video
                // (an audio frame overlapped this way would be spliced).
                if track.info.kind == TrackKind::Video {
                    track.remove_where(|f| f.pts < pts && pts < f.pts + f.duration);
                }
                track.remove_where(|f| f.pts >= pts && f.pts < end);
            }
            Some(highest) if highest <= pts => track.remove_where(|f| f.pts >= highest && f.pts < end),
            Some(_) => {}
        }
        let config = track.config.clone();
        track.insert(Frame { pts, dts, duration, keyframe: sample.keyframe, data: sample.data.into(), config });
        track.last_decode = Some(dts);
        track.last_duration = Some(duration);
        track.highest_end = Some(track.highest_end.map_or(end, |h| h.max(end)));
        self.group_end = self.group_end.max(end);
        Ok(true)
    }

    /// The coded frame removal algorithm (§3.5.9) over `[start, end)`.
    pub fn remove(&mut self, start: f64, end: f64) {
        for track in &mut self.tracks {
            // The removal ends at the first random access point at or
            // after `end`, so no frame is left without what it decodes
            // from.
            let remove_end = locked(&track.frames).iter().filter(|f| f.keyframe && f.pts >= end).map(|f| f.pts).fold(f64::INFINITY, f64::min);
            track.remove_where(|f| f.pts >= start && f.pts < remove_end);
        }
    }

    /// The coded frame eviction algorithm (§3.5.13) before an append of
    /// `incoming` bytes while the element is at `current_time`: the
    /// oldest groups of pictures before the one being played go first.
    /// True when the buffer is still full after it (the append throws
    /// `QuotaExceededError`).
    pub fn evict(&mut self, current_time: f64, incoming: usize) -> bool {
        let mut full = false;
        let limits = self.limits;
        for track in &mut self.tracks {
            let limit = match track.info.kind {
                TrackKind::Video => limits.0,
                TrackKind::Audio => limits.1,
            };
            while track.bytes + incoming > limit {
                // The start of the group being played: nothing at or
                // after it is evicted.
                let keys: Vec<f64> = locked(&track.frames).iter().filter(|f| f.keyframe).map(|f| f.pts).collect();
                let playing = keys.iter().copied().filter(|pts| *pts <= current_time).fold(f64::NEG_INFINITY, f64::max);
                let Some(oldest) = keys.iter().copied().filter(|pts| *pts < playing).min_by(f64::total_cmp) else { break };
                let next = keys.iter().copied().filter(|pts| *pts > oldest).fold(f64::INFINITY, f64::min);
                let before = track.bytes;
                track.remove_where(|f| f.pts >= oldest && f.pts < next);
                if track.bytes == before {
                    break;
                }
            }
            full |= track.bytes + incoming > limit;
        }
        full
    }

    /// `SourceBuffer.buffered`: the intersection of the track buffers'
    /// ranges; with the `MediaSource` ended, each track's last range
    /// runs to the highest end time of them all.
    pub fn buffered(&mut self, ended: bool) -> Vec<(f64, f64)> {
        let highest = self.tracks.iter_mut().filter_map(|t| t.ranges().last().map(|r| r.1)).fold(0.0, f64::max);
        let mut out = vec![(0.0, highest)];
        for track in &mut self.tracks {
            let mut ranges = track.ranges().to_vec();
            if ended && let Some(last) = ranges.last_mut() {
                last.1 = highest;
            }
            out = intersect(&out, &ranges);
        }
        out.retain(|r| r.1 > r.0);
        if self.tracks.is_empty() { Vec::new() } else { out }
    }

    /// The highest presentation end time over the track buffers.
    pub fn highest_end(&mut self) -> f64 {
        self.tracks.iter_mut().filter_map(|t| t.ranges().last().map(|r| r.1)).fold(0.0, f64::max)
    }

    /// The tracks: (kind, codec, width, height) of each.
    pub fn tracks(&self) -> Vec<(TrackKind, Codec, u32, u32)> {
        self.tracks.iter().map(|t| (t.info.kind, t.info.codec, t.info.width, t.info.height)).collect()
    }

    /// How many frames the track of `kind` holds.
    pub fn frame_count(&self, kind: TrackKind) -> usize {
        self.tracks.iter().find(|t| t.info.kind == kind).map_or(0, |t| locked(&t.frames).len())
    }

    /// A decoder's view of each track buffer. The views stay valid as
    /// frames are appended and removed.
    pub fn readers(&self) -> Vec<TrackReader> {
        self.tracks.iter().map(|t| TrackReader { kind: t.info.kind, frames: t.frames.clone(), lead: Arc::default() }).collect()
    }

    /// The bytes the track buffers hold.
    pub fn size(&self) -> usize {
        self.tracks.iter().map(|t| t.bytes).sum()
    }
}

/// The intersection of two lists of ranges, each in order.
pub fn intersect(a: &[(f64, f64)], b: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let start = a[i].0.max(b[j].0);
        let end = a[i].1.min(b[j].1);
        if start < end {
            out.push((start, end));
        }
        if a[i].1 < b[j].1 { i += 1 } else { j += 1 }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::testing::{init_segment, media_segment};

    /// A group of pictures of `n` 40 ms frames at `start` ms.
    fn gop(start: u64, n: usize) -> Vec<u8> {
        let frames: Vec<(u32, i32, bool)> = (0..n).map(|i| (40, 0, i == 0)).collect();
        media_segment(1, start, &frames)
    }

    fn video() -> SourceBuffer {
        let mut b = SourceBuffer::new();
        let out = b.append(&init_segment(&[(1, true, 1000)], 10)).expect("init");
        assert_eq!(out.inits, [InitInfo { first: true, duration: Some(10.0), tracks: vec![(TrackKind::Video, 640, 360)] }]);
        b
    }

    fn close(a: &[(f64, f64)], b: &[(f64, f64)]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x.0 - y.0).abs() < 1e-9 && (x.1 - y.1).abs() < 1e-9)
    }

    #[test]
    fn appends_make_ranges() {
        let mut b = video();
        assert!(b.buffered(false).is_empty());
        let out = b.append(&gop(0, 25)).expect("first");
        assert_eq!(out.highest_end, Some(1.0));
        assert!(close(&b.buffered(false), &[(0.0, 1.0)]));
        // The next second joins; a segment five seconds on does not.
        b.append(&gop(1000, 25)).expect("second");
        b.append(&gop(5000, 25)).expect("far");
        assert!(close(&b.buffered(false), &[(0.0, 2.0), (5.0, 6.0)]));
        assert_eq!(b.frame_count(TrackKind::Video), 75);
        assert_eq!(b.size(), 300);
        // The same second again replaces it, frame for frame.
        b.append(&gop(1000, 25)).expect("again");
        assert_eq!(b.frame_count(TrackKind::Video), 75);
        assert!(close(&b.buffered(false), &[(0.0, 2.0), (5.0, 6.0)]));
        // A decoder's view: the keyframe to start from, then each next.
        let reader = b.readers().remove(0);
        let key = reader.keyframe_for(1.5).expect("keyframe");
        assert!((key.pts - 1.0).abs() < 1e-9 && key.keyframe);
        let next = reader.next(key.dts).expect("next");
        assert!((next.pts - 1.04).abs() < 1e-9 && !next.keyframe);
        assert!(reader.next(5.96).is_none());
    }

    #[test]
    fn a_group_needs_its_keyframe() {
        let mut b = video();
        // Frames with no random access point before them are dropped.
        b.append(&media_segment(1, 0, &[(40, 0, false), (40, 0, false), (40, 0, true), (40, 0, false)])).expect("append");
        assert!(close(&b.buffered(false), &[(0.08, 0.16)]));
    }

    #[test]
    fn window_and_offset() {
        let mut b = video();
        b.window_start = 0.5;
        b.window_end = 1.5;
        b.append(&gop(0, 25)).expect("first");
        // Everything of the first group before the window went, and
        // with its keyframe gone the rest could not start.
        assert!(b.buffered(false).is_empty());
        b.append(&gop(1000, 25)).expect("second");
        assert!(close(&b.buffered(false), &[(1.0, 1.48)]));
        let mut b = video();
        b.set_timestamp_offset(10.0);
        b.append(&gop(0, 25)).expect("offset");
        assert!(close(&b.buffered(false), &[(10.0, 11.0)]));
    }

    #[test]
    fn sequence_mode_lays_groups_end_to_end() {
        let mut b = video();
        b.set_mode(Mode::Sequence);
        b.append(&gop(7000, 25)).expect("first");
        assert!(close(&b.buffered(false), &[(0.0, 1.0)]));
        assert!((b.timestamp_offset + 7.0).abs() < 1e-9);
        // A jump in the stream's own times is a new group, placed after.
        b.append(&gop(90000, 25)).expect("second");
        assert!(close(&b.buffered(false), &[(0.0, 2.0)]));
    }

    #[test]
    fn remove_stops_at_a_keyframe() {
        let mut b = video();
        for start in [0, 1000, 2000] {
            b.append(&gop(start, 25)).expect("append");
        }
        // Removing from the middle of the second group takes the rest
        // of it and nothing of the third; the frame at 1.48 s, which
        // starts before the removal, stays.
        b.remove(1.5, 1.8);
        assert!(close(&b.buffered(false), &[(0.0, 1.52), (2.0, 3.0)]));
        b.remove(0.0, f64::INFINITY);
        assert!(b.buffered(false).is_empty());
        assert_eq!(b.size(), 0);
    }

    #[test]
    fn two_tracks_intersect_and_ended_extends() {
        let mut b = SourceBuffer::new();
        b.append(&init_segment(&[(1, true, 1000), (2, false, 1000)], 0)).expect("init");
        b.append(&gop(0, 25)).expect("video");
        let audio: Vec<(u32, i32, bool)> = (0..40).map(|_| (20, 0, true)).collect();
        b.append(&media_segment(2, 0, &audio)).expect("audio");
        assert!(close(&b.buffered(false), &[(0.0, 0.8)]));
        assert!(close(&b.buffered(true), &[(0.0, 1.0)]));
        assert!((b.highest_end() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn a_second_init_must_keep_the_tracks() {
        let mut b = video();
        let again = b.append(&init_segment(&[(1, true, 1000)], 10)).expect("same");
        assert!(!again.inits[0].first);
        assert!(b.append(&init_segment(&[(1, false, 1000)], 10)).is_err());
        let mut b = SourceBuffer::new();
        assert!(b.append(&gop(0, 1)).is_err());
    }

    #[test]
    fn abort_drops_a_partial_segment() {
        let mut b = video();
        let segment = gop(0, 25);
        b.append(&segment[..30]).expect("part");
        assert!(b.parsing_media_segment());
        b.reset_parser();
        assert!(!b.parsing_media_segment());
        b.append(&segment).expect("whole");
        assert!(close(&b.buffered(false), &[(0.0, 1.0)]));
    }
}
