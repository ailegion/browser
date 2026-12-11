//! Playing a media file given by URL (HTML's resource fetch algorithm
//! for a media element, "the mode is remote"): the bytes of an MP4 file
//! (ISO/IEC 14496-12), ordinary or fragmented, as they arrive from the
//! network, turned into coded frames in track buffers a decoder reads.
//!
//! Nothing here does input or output. Whoever fetches the file tells
//! the reader where each response body starts ([`FileReader::begin`]),
//! gives it the bytes ([`FileReader::push`]) and asks it what it wants
//! next ([`FileReader::want`]): to go on with the body that is arriving,
//! a body starting at another offset (a seek to a place not loaded, a
//! `moov` at the end of the file, a jump over data not played), or
//! nothing for now (enough is held, or all of it).
//!
//! One index of samples serves both kinds of file: an ordinary file
//! fills it from the sample tables of its `moov`, a fragmented one from
//! each `moof` as it is met. A sample is cut out of the arriving bytes
//! when all of it has come and goes through the coded frame processing
//! of the track buffers.

use std::collections::{BTreeMap, HashMap};

use crate::buffer::{SourceBuffer, TrackReader, intersect};
use crate::mp4::{self, Codec, Reader, Sample, Track, TrackKind, find};

/// A stretch of the file this long that is not wanted is read past; a
/// longer one is jumped over with a new request.
const NEAR: u64 = 512 * 1024;
/// How much of the end of a fragmented file is fetched to look for its
/// random access index (`mfra`).
const TAIL: u64 = 64 * 1024;
/// The largest `moov`, `moof`, `sidx` or `mfra` held to be read.
const MAX_HEAD: u64 = 1 << 30;
/// The most samples a track's tables may describe.
const MAX_SAMPLES: u64 = 50_000_000;
/// A track is read on while it is no more than this far ahead of the
/// one furthest behind (a file whose tracks are not interleaved).
const LEAD: f64 = 10.0;
const EPS: f64 = 1e-6;

/// What the reader asks of whoever fetches the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    /// The body that is arriving is the one wanted.
    Continue,
    /// A body starting at this offset of the file; one that is arriving
    /// is dropped.
    Fetch(u64),
    /// Nothing now; a body that is arriving is dropped.
    Idle,
}

/// The file cannot be played: not a format the engine reads when the
/// metadata is not known yet, corrupt after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileError(pub &'static str);

impl From<mp4::Error> for FileError {
    fn from(e: mp4::Error) -> Self {
        Self(e.0)
    }
}

/// What giving the reader bytes changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pushed {
    /// The metadata became known with this.
    pub metadata: bool,
    /// The duration changed with this.
    pub duration: bool,
    /// The reader is done with the body that is arriving as far as it
    /// can tell: ask [`FileReader::want`] before giving it more.
    pub ask: bool,
}

/// One sample of the file.
#[derive(Debug, Clone)]
struct Entry {
    offset: u64,
    size: u32,
    /// Index into the played tracks.
    track: u8,
    key: bool,
    pts: f64,
    dts: f64,
    duration: f64,
}

/// A track that is played.
#[derive(Debug)]
struct Played {
    id: u32,
    kind: TrackKind,
    /// (presentation time, file offset) of the random access points
    /// known, by time.
    keys: Vec<(f64, u64)>,
    /// The presentation time of the track's first frame, when known.
    first: Option<f64>,
    /// `first` for the track's decoder (`TrackReader::lead`).
    lead: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// The highest end time of the frames known.
    end: f64,
}

/// A `moof` that has been read.
#[derive(Debug)]
struct Fragment {
    /// The presentation times its samples span.
    start: f64,
    end: f64,
    /// Each track's next decode time before and after it, when known:
    /// what a fragment with no `tfdt` continues from.
    dts_in: Option<HashMap<u32, u64>>,
    dts_out: Option<HashMap<u32, u64>>,
}

/// How the arriving bytes are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// From a top-level box boundary, box by box.
    Boxes,
    /// Inside media data up to `end`: sample by sample.
    Data { end: u64 },
    /// The end of the file, kept whole to find `mfra` in.
    Tail,
}

/// A body to read: where it starts and how.
#[derive(Debug, Clone)]
struct Plan {
    offset: u64,
    mode: Mode,
    /// Each track's next decode time at `offset`, when known.
    dts: Option<HashMap<u32, u64>>,
    /// Samples before this offset are not wanted.
    from: u64,
}

/// Why the reader stopped reading the arriving body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// What it wants next is far ahead: `plan` says where.
    Hop,
    /// The movie was just read: where to read from is to be worked out.
    Replan,
    /// A track buffer is full: (track id, bytes of the frame waiting).
    Full(u32, usize),
    /// Nothing more of use comes after this place in the file.
    Spent,
}

/// The reader of one media file.
#[derive(Debug)]
pub struct FileReader {
    buffer: SourceBuffer,
    /// The length of the file, when a response told it.
    total: Option<u64>,
    /// The server answers range requests.
    ranges: bool,
    /// A body is arriving.
    live: bool,
    /// The file offset of the next byte to arrive.
    at: u64,
    /// The bytes kept, the first at file offset `held_at`.
    held: Vec<u8>,
    held_at: u64,
    /// Bytes before this offset are dropped as they come.
    skip_to: u64,
    mode: Mode,
    /// The body being read or to be asked for.
    plan: Plan,
    stop: Option<Stop>,
    /// The arriving body is being cut into samples (false while the
    /// movie is looked for and while the tail is fetched).
    serving: bool,
    /// Where the stretch read without leaving anything out began, and
    /// where the walk of this body began.
    run_from: u64,
    walk_from: u64,
    walk_dts: Option<HashMap<u32, u64>>,
    data_from: u64,
    /// The index of the next sample to cut out, when worked out.
    cursor: Option<usize>,
    /// The fragment just read is before what is wanted: its data is
    /// passed over.
    skip_data: bool,

    /// The movie has been read.
    movie: bool,
    failed: bool,
    fragmented: bool,
    /// Every track of the movie, played or not.
    tracks: Vec<Track>,
    played: Vec<Played>,
    slots: HashMap<u32, u8>,
    /// Every sample known, by file offset.
    index: Vec<Entry>,
    fragments: BTreeMap<u64, Fragment>,
    /// The `mdat` boxes met: start of payload to end.
    mdats: BTreeMap<u64, u64>,
    /// (time, offset of a top-level box) from `sidx` and `mfra`.
    hints: Vec<(f64, u64)>,
    /// Where the boxes after the movie start, and each track's next
    /// decode time there (after the samples of the movie's own tables).
    walk_start: u64,
    table_dts: HashMap<u32, u64>,
    /// The samples of the movie's own tables end at this time.
    table_end: f64,
    /// Media data came before the movie.
    early_data: bool,
    /// A fragment had no `tfdt`: times are known only by reading the
    /// fragments in order.
    sequential: bool,
    mfra_tried: bool,
    tail_more: bool,
    /// The last fragment of the file has been met.
    end_seen: bool,
    duration: f64,
    position: f64,
    goal: f64,
}

impl Default for FileReader {
    fn default() -> Self {
        Self::new()
    }
}

/// The header of the top-level box at the start of `data`: (header
/// size, box size, type). A box of size 0 runs to the end of the file.
fn top_box(data: &[u8], left: Option<u64>) -> Result<Option<(usize, u64, [u8; 4])>, FileError> {
    if data.len() < 8 {
        return Ok(None);
    }
    let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as u64;
    let kind = [data[4], data[5], data[6], data[7]];
    match size {
        0 => Ok(Some((8, left.unwrap_or(u64::MAX / 2).max(8), kind))),
        1 => {
            if data.len() < 16 {
                return Ok(None);
            }
            let mut a = [0u8; 8];
            a.copy_from_slice(&data[8..16]);
            let size = u64::from_be_bytes(a);
            if size < 16 {
                return Err(FileError("box size is smaller than its header"));
            }
            Ok(Some((16, size, kind)))
        }
        2..=7 => Err(FileError("box size is smaller than its header")),
        _ => Ok(Some((8, size, kind))),
    }
}

/// The box types an MP4 or QuickTime file starts with.
fn starts_a_file(kind: &[u8; 4]) -> bool {
    matches!(kind, b"ftyp" | b"styp" | b"moov" | b"moof" | b"mdat" | b"free" | b"skip" | b"wide" | b"pnot" | b"sidx" | b"uuid" | b"meta")
}

/// A full box's payload after its version and flags, and the version.
fn full_box<'a>(parent: &'a [u8], kind: &[u8; 4]) -> Result<Option<(u8, Reader<'a>)>, mp4::Error> {
    let Some(body) = find(parent, kind)? else { return Ok(None) };
    let mut r = Reader::new(body);
    let version = r.u8()?;
    r.skip(3)?;
    Ok(Some((version, r)))
}

/// The samples the sample tables of `stbl` describe (ISO/IEC 14496-12
/// §8.6 and §8.7), added to `out`; the sum of their durations comes
/// back, in the track's units.
fn table_samples(stbl: &[u8], track: &Track, slot: u8, out: &mut Vec<Entry>) -> Result<u64, mp4::Error> {
    // Sizes: `stsz`, or the compact `stz2`.
    let mut sizes: Vec<u32> = Vec::new();
    let mut fixed = 0u32;
    let count;
    if let Some((_, mut r)) = full_box(stbl, b"stsz")? {
        fixed = r.u32()?;
        count = r.u32()? as u64;
        if fixed == 0 {
            if (r.left() as u64) < count * 4 {
                return Err(mp4::Error("stsz is shorter than its sample count"));
            }
            sizes.reserve(count as usize);
            for _ in 0..count {
                sizes.push(r.u32()?);
            }
        }
    } else if let Some((_, mut r)) = full_box(stbl, b"stz2")? {
        r.skip(3)?;
        let field = r.u8()?;
        count = r.u32()? as u64;
        let bytes = match field {
            4 => count.div_ceil(2),
            8 => count,
            16 => count * 2,
            _ => return Err(mp4::Error("stz2 field size is not 4, 8 or 16")),
        };
        if (r.left() as u64) < bytes {
            return Err(mp4::Error("stz2 is shorter than its sample count"));
        }
        sizes.reserve(count as usize);
        let mut n = 0;
        while n < count {
            match field {
                4 => {
                    let b = r.u8()?;
                    sizes.push((b >> 4) as u32);
                    if n + 1 < count {
                        sizes.push((b & 0x0F) as u32);
                    }
                    n += 2;
                }
                8 => {
                    sizes.push(r.u8()? as u32);
                    n += 1;
                }
                _ => {
                    sizes.push(r.u16()? as u32);
                    n += 1;
                }
            }
        }
    } else {
        return Ok(0);
    }
    if count > MAX_SAMPLES {
        return Err(mp4::Error("the track has more samples than can be played"));
    }
    // Chunk offsets: `stco` or `co64`.
    let mut chunks: Vec<u64> = Vec::new();
    if let Some((_, mut r)) = full_box(stbl, b"stco")? {
        let n = r.u32()? as usize;
        if r.left() / 4 < n {
            return Err(mp4::Error("stco is shorter than its chunk count"));
        }
        chunks.reserve(n);
        for _ in 0..n {
            chunks.push(r.u32()? as u64);
        }
    } else if let Some((_, mut r)) = full_box(stbl, b"co64")? {
        let n = r.u32()? as usize;
        if r.left() / 8 < n {
            return Err(mp4::Error("co64 is shorter than its chunk count"));
        }
        chunks.reserve(n);
        for _ in 0..n {
            chunks.push(r.u64()?);
        }
    }
    // Samples per chunk: runs of (first chunk, samples in each).
    let mut runs: Vec<(u32, u32)> = Vec::new();
    if let Some((_, mut r)) = full_box(stbl, b"stsc")? {
        let n = r.u32()? as usize;
        if r.left() / 12 < n {
            return Err(mp4::Error("stsc is shorter than its entry count"));
        }
        for _ in 0..n {
            let first = r.u32()?;
            let per = r.u32()?;
            r.skip(4)?;
            runs.push((first, per));
        }
    }
    // Durations and composition offsets: runs of (count, value).
    let read_runs = |kind: &[u8; 4]| -> Result<Vec<(u32, u32)>, mp4::Error> {
        let mut out = Vec::new();
        if let Some((_, mut r)) = full_box(stbl, kind)? {
            let n = r.u32()? as usize;
            if r.left() / 8 < n {
                return Err(mp4::Error("a time table is shorter than its entry count"));
            }
            out.reserve(n);
            for _ in 0..n {
                out.push((r.u32()?, r.u32()?));
            }
        }
        Ok(out)
    };
    let stts = read_runs(b"stts")?;
    let ctts = read_runs(b"ctts")?;
    // Random access points: every sample when there is no `stss`.
    let mut sync: Option<Vec<u32>> = None;
    if let Some((_, mut r)) = full_box(stbl, b"stss")? {
        let n = r.u32()? as usize;
        if r.left() / 4 < n {
            return Err(mp4::Error("stss is shorter than its entry count"));
        }
        let mut list = Vec::with_capacity(n);
        for _ in 0..n {
            list.push(r.u32()?);
        }
        list.sort_unstable();
        sync = Some(list);
    }
    let scale = track.timescale as f64;
    let (mut stts_at, mut stts_left) = (0usize, stts.first().map_or(0, |r| r.0));
    let (mut ctts_at, mut ctts_left) = (0usize, ctts.first().map_or(0, |r| r.0));
    let mut sync_at = 0usize;
    let mut run = 0usize;
    let mut sample = 0u64;
    let mut dts = 0u64;
    out.reserve(count as usize);
    'chunks: for (chunk, &chunk_offset) in chunks.iter().enumerate() {
        let number = chunk as u64 + 1;
        while run + 1 < runs.len() && runs[run + 1].0 as u64 <= number {
            run += 1;
        }
        let per = match runs.get(run) {
            Some(&(first, per)) if first as u64 <= number => per,
            _ => 0,
        };
        let mut offset = chunk_offset;
        for _ in 0..per {
            if sample >= count {
                break 'chunks;
            }
            let size = if fixed != 0 { fixed } else { sizes[sample as usize] };
            while stts_left == 0 && stts_at + 1 < stts.len() {
                stts_at += 1;
                stts_left = stts[stts_at].0;
            }
            let delta = stts.get(stts_at).map_or(0, |r| r.1);
            stts_left = stts_left.saturating_sub(1);
            while ctts_left == 0 && ctts_at + 1 < ctts.len() {
                ctts_at += 1;
                ctts_left = ctts[ctts_at].0;
            }
            let shift = if ctts_left > 0 { ctts[ctts_at].1 as i32 as i64 } else { 0 };
            ctts_left = ctts_left.saturating_sub(1);
            let key = match &sync {
                None => true,
                Some(list) => {
                    while sync_at < list.len() && (list[sync_at] as u64) < sample + 1 {
                        sync_at += 1;
                    }
                    list.get(sync_at).is_some_and(|n| *n as u64 == sample + 1)
                }
            };
            out.push(Entry {
                offset,
                size,
                track: slot,
                key,
                pts: (dts as i64 + shift) as f64 / scale + track.shift,
                dts: dts as f64 / scale,
                duration: delta as f64 / scale,
            });
            offset = offset.saturating_add(size as u64);
            dts += delta as u64;
            sample += 1;
        }
    }
    Ok(dts)
}

/// A duration summed from sample times, to the microsecond: the sum of
/// seconds as floating point numbers carries noise far below it (ten
/// seconds of thirtieths came to 10.000000000000002).
fn whole_microseconds(seconds: f64) -> f64 {
    if seconds.is_finite() { (seconds * 1e6).round() / 1e6 } else { seconds }
}

/// True when every track fragment of the `moof` payload says where its
/// decode times start.
fn has_decode_times(moof: &[u8]) -> Result<bool, mp4::Error> {
    let mut r = Reader::new(moof);
    while let Some((kind, traf)) = r.child()? {
        if &kind == b"traf" && find(traf, b"tfdt")?.is_none() {
            return Ok(false);
        }
    }
    Ok(true)
}

impl FileReader {
    pub fn new() -> Self {
        Self {
            buffer: SourceBuffer::new(),
            total: None,
            ranges: true,
            live: false,
            at: 0,
            held: Vec::new(),
            held_at: 0,
            skip_to: 0,
            mode: Mode::Boxes,
            plan: Plan { offset: 0, mode: Mode::Boxes, dts: Some(HashMap::new()), from: 0 },
            stop: None,
            serving: false,
            run_from: 0,
            walk_from: 0,
            walk_dts: None,
            data_from: 0,
            cursor: None,
            skip_data: false,
            movie: false,
            failed: false,
            fragmented: false,
            tracks: Vec::new(),
            played: Vec::new(),
            slots: HashMap::new(),
            index: Vec::new(),
            fragments: BTreeMap::new(),
            mdats: BTreeMap::new(),
            hints: Vec::new(),
            walk_start: 0,
            table_dts: HashMap::new(),
            table_end: 0.0,
            early_data: false,
            sequential: false,
            mfra_tried: false,
            tail_more: false,
            end_seen: false,
            duration: f64::NAN,
            position: 0.0,
            goal: 0.0,
        }
    }

    /// Other track buffer size limits than the usual (video, audio).
    pub fn set_limits(&mut self, video: usize, audio: usize) {
        self.buffer.set_limits(video, audio);
    }

    /// A response body starts: its first byte is byte `at` of the file.
    /// `total`: the file's length, when the response told it. `ranges`:
    /// the server answered a range request with the range. False when
    /// the body starts after the place asked for: it is of no use.
    pub fn begin(&mut self, at: u64, total: Option<u64>, ranges: bool) -> bool {
        if at > self.plan.offset || self.failed {
            return false;
        }
        self.ranges = ranges;
        self.live = true;
        self.at = at;
        self.held.clear();
        self.held_at = at;
        self.skip_to = self.plan.offset;
        self.mode = self.plan.mode;
        self.run_from = self.plan.offset;
        self.walk_from = self.plan.offset;
        self.walk_dts = self.plan.dts.clone();
        self.data_from = self.plan.from;
        self.cursor = None;
        self.stop = None;
        self.skip_data = false;
        self.serving = self.movie && self.mode != Mode::Tail;
        self.buffer.new_run();
        if total.is_some() && self.total.is_none() {
            self.total = total;
            if self.movie && !self.fragmented {
                self.clip();
            }
        }
        true
    }

    /// More of the body that is arriving.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Pushed, FileError> {
        if !self.live || self.failed {
            return Ok(Pushed::default());
        }
        self.held.extend_from_slice(bytes);
        self.at += bytes.len() as u64;
        let before = (self.movie, self.duration);
        self.run()?;
        Ok(self.pushed(before))
    }

    /// The body that was arriving ended: the end of the file.
    pub fn finish(&mut self) -> Result<Pushed, FileError> {
        if !self.live || self.failed {
            return Ok(Pushed::default());
        }
        self.live = false;
        let before = (self.movie, self.duration);
        if self.total.is_none() {
            self.total = Some(self.at);
        }
        let out = self.ended();
        self.held.clear();
        self.held_at = self.at;
        if let Err(e) = out {
            self.failed = true;
            return Err(e);
        }
        let mut pushed = self.pushed(before);
        pushed.ask = true;
        Ok(pushed)
    }

    /// The body that was arriving is gone (dropped, or the connection
    /// failed).
    pub fn lost(&mut self) {
        self.live = false;
        self.held.clear();
        self.held_at = self.at;
        if self.mode == Mode::Tail {
            self.mode = Mode::Boxes;
        }
    }

    fn pushed(&self, before: (bool, f64)) -> Pushed {
        // The decoders hear where each track starts: its first random
        // access point (what is presented before it cannot be decoded).
        for track in &self.played {
            let lead = track.keys.first().map(|k| k.0).or(track.first).unwrap_or(0.0);
            track.lead.store(lead.to_bits(), std::sync::atomic::Ordering::Relaxed);
        }
        Pushed { metadata: !before.0 && self.movie, duration: self.movie && before.1.to_bits() != self.duration.to_bits(), ask: self.stop.is_some() }
    }

    fn run(&mut self) -> Result<(), FileError> {
        let out = self.pump();
        if out.is_err() {
            self.failed = true;
            self.live = false;
            self.held.clear();
        }
        out
    }

    /// The tracks that are played: (kind, codec, width, height). Empty
    /// until the metadata is known.
    pub fn tracks(&self) -> Vec<(TrackKind, Codec, u32, u32)> {
        self.buffer.tracks()
    }

    /// True once the metadata is known.
    pub fn has_metadata(&self) -> bool {
        self.movie
    }

    /// Seconds; `NaN` until the metadata is known, `+Infinity` while a
    /// fragmented file does not tell and its end has not been met.
    pub fn duration(&self) -> f64 {
        self.duration
    }

    /// A decoder's view of each played track.
    pub fn readers(&self) -> Vec<TrackReader> {
        self.buffer
            .readers()
            .into_iter()
            .map(|reader| match self.played.iter().find(|t| t.kind == reader.kind) {
                Some(track) => reader.with_lead(track.lead.clone()),
                None => reader,
            })
            .collect()
    }

    /// The bytes of frames held.
    pub fn size(&self) -> usize {
        self.buffer.size()
    }

    /// True when the server answers range requests (what `seekable`
    /// does not depend on, but a seek's cost does).
    pub fn ranges(&self) -> bool {
        self.ranges
    }

    /// One played track's buffered ranges: from zero when its first
    /// frame is held, to the duration when its last is.
    fn ranges_of(&mut self, slot: usize) -> Vec<(f64, f64)> {
        let track = &self.played[slot];
        let (first, end) = (track.first, track.end);
        let mut ranges = self.buffer.track_ranges(track.kind);
        if let (Some(range), Some(first)) = (ranges.first_mut(), first)
            && range.0 <= first + EPS
        {
            range.0 = 0.0;
        }
        if (!self.fragmented || self.end_seen)
            && let Some(range) = ranges.last_mut()
            && range.1 >= end - EPS
            && self.duration.is_finite()
        {
            range.1 = self.duration;
        }
        ranges
    }

    /// The element's `buffered`: where every played track has frames.
    pub fn buffered(&mut self) -> Vec<(f64, f64)> {
        if self.played.is_empty() {
            return Vec::new();
        }
        let mut out = self.ranges_of(0);
        for slot in 1..self.played.len() {
            let ranges = self.ranges_of(slot);
            out = intersect(&out, &ranges);
        }
        out
    }

    /// True when the frames up to the end of the file are held: playing
    /// on from the current position reaches the end.
    pub fn complete(&mut self) -> bool {
        if !self.movie || (self.fragmented && !self.end_seen) {
            return false;
        }
        (0..self.played.len()).all(|slot| {
            let end = self.played[slot].end;
            self.buffer.track_ranges(self.played[slot].kind).last().is_some_and(|r| r.1 >= end - EPS)
        })
    }

    /// The file offset to read from for the track `slot` to have the
    /// frame shown at `time`: its last random access point at or before.
    fn offset_for(&self, slot: usize, time: f64) -> Option<u64> {
        let keys = &self.played[slot].keys;
        let at = keys.partition_point(|k| k.0 <= time + EPS);
        keys.get(at.saturating_sub(1)).map(|k| k.1)
    }

    /// What to read for playing at `position`, and whether the place is
    /// known (false: it is a place to look on from). `None`: nothing.
    fn locate(&mut self, position: f64) -> Option<(Plan, bool)> {
        let ends = !self.fragmented || self.end_seen;
        let mut goals: Vec<(usize, f64)> = Vec::new();
        for slot in 0..self.played.len() {
            let ranges = self.ranges_of(slot);
            let goal = ranges.iter().find(|r| r.0 <= position + EPS && position < r.1).map_or(position, |r| r.1);
            if ends && goal >= self.played[slot].end - EPS {
                continue;
            }
            goals.push((slot, goal));
        }
        let &(mut slot, mut goal) = goals.iter().min_by(|a, b| a.1.total_cmp(&b.1))?;
        self.goal = goal;
        if !self.fragmented {
            // A track the arriving body is feeding is read on while it
            // is not far ahead of the one furthest behind.
            if self.live && self.serving {
                for &(other, other_goal) in &goals {
                    if other_goal - goal <= LEAD
                        && let Some(offset) = self.offset_for(other, other_goal)
                        && offset >= self.run_from
                        && offset <= self.at.saturating_add(NEAR)
                    {
                        (slot, goal) = (other, other_goal);
                        break;
                    }
                }
            }
            let offset = self.offset_for(slot, goal)?;
            return Some((Plan { offset, mode: Mode::Data { end: u64::MAX }, dts: None, from: 0 }, true));
        }
        let sample = self.offset_for(slot, goal).filter(|_| self.played[slot].keys.first().is_some_and(|k| k.0 <= goal + EPS));
        // The samples of the movie's own tables, then the fragments.
        let known = if goal + EPS < self.table_end {
            Some((self.walk_start, Some(HashMap::new()), Some(self.table_dts.clone())))
        } else {
            self.fragments.iter().find(|(_, f)| f.start <= goal + EPS && goal + EPS < f.end).map(|(offset, f)| (*offset, f.dts_in.clone(), f.dts_out.clone()))
        };
        if let Some((offset, dts_in, dts_out)) = known {
            if let Some(sample) = sample
                && sample >= offset
                && let Some((&start, &end)) = self.mdats.range(..=sample).next_back()
                && sample < end
                && start >= offset
            {
                return Some((Plan { offset: sample, mode: Mode::Data { end }, dts: dts_out, from: 0 }, true));
            }
            return Some((Plan { offset, mode: Mode::Boxes, dts: dts_in, from: sample.filter(|s| *s >= offset).unwrap_or(0) }, true));
        }
        // Not a place that has been read: the nearest known place
        // before it, to look on from.
        let mut best: Option<(u64, Option<HashMap<u32, u64>>)> =
            self.fragments.iter().rfind(|(_, f)| f.start <= goal + EPS && (!self.sequential || f.dts_in.is_some())).map(|(offset, f)| (*offset, f.dts_in.clone()));
        if !self.sequential {
            let at = self.hints.partition_point(|h| h.0 <= goal + EPS);
            if let Some(&(_, offset)) = self.hints.get(at.wrapping_sub(1))
                && best.as_ref().is_none_or(|b| offset > b.0)
            {
                best = Some((offset, None));
            }
        }
        let (offset, dts) = best.unwrap_or((self.walk_start, Some(self.table_dts.clone())));
        Some((Plan { offset, mode: Mode::Boxes, dts, from: 0 }, false))
    }

    /// Make room for `size` more bytes of the track `id`. False when
    /// what fills the buffer is what is about to be played.
    fn make_room(&mut self, id: u32, size: usize) -> bool {
        self.buffer.evict(self.position, size);
        if self.buffer.fits(id, size) {
            return true;
        }
        // What the track holds beyond the stretch being played goes:
        // after a seek back, the frames of where playback was.
        let position = self.position;
        let slot = self.slots.get(&id).copied();
        let ranges = slot.map(|slot| self.ranges_of(slot as usize)).unwrap_or_default();
        let from = ranges.iter().find(|r| r.0 <= position + EPS && position < r.1).map_or(position, |r| r.1 + EPS);
        self.buffer.remove(from, f64::INFINITY);
        self.buffer.fits(id, size)
    }

    /// What the reader wants now, playback being at `position`.
    pub fn want(&mut self, position: f64) -> Result<Want, FileError> {
        self.position = position;
        if self.failed {
            return Ok(Want::Idle);
        }
        if !self.movie {
            return Ok(if self.live && self.stop.is_none() { Want::Continue } else { Want::Fetch(self.plan.offset) });
        }
        if self.mode == Mode::Tail {
            return Ok(if self.live { Want::Continue } else { Want::Fetch(self.plan.offset) });
        }
        if let Some(Stop::Full(id, size)) = self.stop
            && !self.make_room(id, size)
        {
            return Ok(Want::Idle);
        }
        let Some((plan, known)) = self.locate(position) else {
            return Ok(Want::Idle);
        };
        if self.live && self.serving {
            let from = if known { self.run_from } else { self.walk_from };
            // Behind where the run reads, or a little ahead of it with
            // the run reading on: every frame from the run's start comes,
            // in file order.
            let coming = self.stop.is_none() && !self.skip_data && plan.offset <= self.at.saturating_add(NEAR);
            if plan.offset >= from && (plan.offset < self.held_at.max(self.skip_to.min(self.at)) || coming) {
                // What is wanted is what the arriving body is bringing.
                return match self.stop {
                    None => Ok(Want::Continue),
                    Some(Stop::Hop) => Ok(Want::Fetch(self.plan.offset)),
                    Some(Stop::Spent) => Ok(Want::Idle),
                    Some(Stop::Full(..)) | Some(Stop::Replan) => {
                        self.stop = None;
                        self.run()?;
                        Ok(self.after_run())
                    }
                };
            }
        }
        if self.live && plan.offset >= self.held_at && plan.offset <= self.at.saturating_add(NEAR) && plan.mode != Mode::Tail {
            // It comes soon in the arriving body: read on to it.
            self.skip_to = plan.offset;
            self.mode = plan.mode;
            self.run_from = plan.offset;
            self.walk_from = plan.offset;
            self.walk_dts = plan.dts.clone();
            self.data_from = plan.from;
            self.cursor = None;
            self.stop = None;
            self.skip_data = false;
            self.serving = true;
            self.buffer.new_run();
            self.plan = plan;
            self.run()?;
            return Ok(self.after_run());
        }
        // A place not read before in a fragmented file with no index
        // seen: its random access index, when it has one, is at the end.
        if !known && self.fragmented && self.hints.is_empty() && !self.sequential && !self.mfra_tried && self.ranges && let Some(total) = self.total {
            self.mfra_tried = true;
            self.plan = Plan { offset: total.saturating_sub(TAIL), mode: Mode::Tail, dts: None, from: 0 };
            self.mode = Mode::Tail;
            self.live = false;
            return Ok(Want::Fetch(self.plan.offset));
        }
        self.plan = plan;
        Ok(Want::Fetch(self.plan.offset))
    }

    fn after_run(&self) -> Want {
        match self.stop {
            None => Want::Continue,
            Some(Stop::Hop) => Want::Fetch(self.plan.offset),
            Some(Stop::Replan) | Some(Stop::Full(..)) | Some(Stop::Spent) => Want::Idle,
        }
    }

    /// Read what is held as far as it goes.
    fn pump(&mut self) -> Result<(), FileError> {
        loop {
            if self.stop.is_some() {
                return Ok(());
            }
            if self.held_at < self.skip_to {
                let drop = (self.skip_to - self.held_at).min(self.held.len() as u64) as usize;
                self.held.drain(..drop);
                self.held_at += drop as u64;
                if self.held_at < self.skip_to {
                    if self.total.is_some_and(|total| self.skip_to >= total) {
                        // Nothing after it in the file.
                        self.at_end()?;
                        self.stop = Some(Stop::Spent);
                    } else if self.ranges && self.skip_to - self.held_at > NEAR {
                        self.plan = Plan { offset: self.skip_to, mode: self.mode, dts: self.walk_dts.clone(), from: self.data_from };
                        self.stop = Some(Stop::Hop);
                    }
                    return Ok(());
                }
            }
            match self.mode {
                Mode::Tail => return Ok(()),
                Mode::Boxes => {
                    let left = self.total.map(|total| total.saturating_sub(self.held_at));
                    let start = self.held_at;
                    let found = match top_box(&self.held, left) {
                        Ok(found) => found,
                        // Bytes that are no box, after boxes of the file
                        // read on the way here: the file's boxes end
                        // there, and what trails them is not the file's.
                        Err(_) if self.movie && start > self.walk_from => {
                            self.total = Some(start);
                            self.at_end()?;
                            self.stop = Some(Stop::Spent);
                            return Ok(());
                        }
                        Err(e) => return Err(e),
                    };
                    let Some((head, size, kind)) = found else { return Ok(()) };
                    let end = start.saturating_add(size);
                    if start == 0 && !starts_a_file(&kind) {
                        return Err(FileError("not an MP4 file"));
                    }
                    let wanted = match &kind {
                        b"moov" => !self.movie,
                        b"moof" | b"sidx" | b"mfra" => self.movie && self.fragmented,
                        _ => false,
                    };
                    if wanted {
                        if size > MAX_HEAD {
                            return Err(FileError("a box of the file is too large to read"));
                        }
                        if (self.held.len() as u64) < size {
                            return Ok(());
                        }
                        let payload = self.held[head..size as usize].to_vec();
                        match &kind {
                            b"moov" => self.read_movie(&payload, end)?,
                            b"moof" => self.read_fragment(start, &payload)?,
                            b"sidx" => self.read_sidx(&payload, end)?,
                            _ => self.read_mfra(&payload)?,
                        }
                        self.skip_to = end;
                    } else if &kind == b"mdat" {
                        self.mdats.insert(start + head as u64, end);
                        if !self.movie {
                            self.early_data = true;
                            self.skip_to = end;
                        } else if self.skip_data {
                            self.skip_to = end;
                            self.run_from = end;
                        } else {
                            self.held.drain(..head);
                            self.held_at += head as u64;
                            self.skip_to = self.held_at.max(self.data_from.min(end));
                            self.data_from = 0;
                            self.cursor = None;
                            self.mode = Mode::Data { end };
                        }
                    } else {
                        self.skip_to = end;
                    }
                }
                Mode::Data { end } => {
                    let at = match self.cursor {
                        Some(at) => at,
                        None => self.index.partition_point(|e| e.offset < self.held_at),
                    };
                    self.cursor = Some(at);
                    let limit = self.total.unwrap_or(u64::MAX).min(end);
                    let Some(entry) = self.index.get(at).filter(|e| e.offset < end) else {
                        if end == u64::MAX {
                            // An ordinary file: nothing more after here.
                            self.stop = Some(Stop::Spent);
                            return Ok(());
                        }
                        self.skip_to = end;
                        self.mode = Mode::Boxes;
                        continue;
                    };
                    if entry.offset < self.held_at || entry.offset.saturating_add(entry.size as u64) > limit {
                        // Its bytes are not all there to be had.
                        self.cursor = Some(at + 1);
                        continue;
                    }
                    if entry.offset > self.held_at {
                        self.skip_to = entry.offset;
                        continue;
                    }
                    let size = entry.size as usize;
                    if self.held.len() < size {
                        return Ok(());
                    }
                    let id = self.played[entry.track as usize].id;
                    if !self.buffer.fits(id, size) {
                        self.buffer.evict(self.position, size);
                        if !self.buffer.fits(id, size) {
                            self.stop = Some(Stop::Full(id, size));
                            return Ok(());
                        }
                    }
                    let sample = Sample { track: id, pts: entry.pts, dts: entry.dts, duration: entry.duration, keyframe: entry.key, data: self.held[..size].to_vec() };
                    self.buffer.add_sample(sample).map_err(|e| FileError(e.0))?;
                    self.held.drain(..size);
                    self.held_at += size as u64;
                    self.cursor = Some(at + 1);
                }
            }
        }
    }

    /// The walk met the end of the file.
    fn at_end(&mut self) -> Result<(), FileError> {
        if !self.movie {
            return Err(FileError("the file has no movie"));
        }
        if self.fragmented && self.mode != Mode::Tail {
            self.end_seen = true;
        }
        self.clip();
        Ok(())
    }

    /// The arriving body ended.
    fn ended(&mut self) -> Result<(), FileError> {
        if self.mode == Mode::Tail {
            self.mode = Mode::Boxes;
            // An index that cannot be read is an index not had.
            let _ = self.read_tail();
            return Ok(());
        }
        // A body dropped by the reader before its end says nothing of
        // what the rest of the file holds.
        match self.stop {
            Some(Stop::Hop) | Some(Stop::Full(..)) if self.movie => Ok(()),
            _ => self.at_end(),
        }
    }

    /// Samples whose bytes are past the end of the file are not there:
    /// the tracks end where the file does. Then the duration is what
    /// the samples known give.
    fn clip(&mut self) {
        if let Some(total) = self.total {
            let before = self.index.len();
            self.index.retain(|e| e.offset.saturating_add(e.size as u64) <= total);
            if self.index.len() != before {
                self.cursor = None;
                self.restat();
            }
        }
        if !self.fragmented || self.end_seen {
            let end = whole_microseconds(self.played.iter().map(|t| t.end).fold(0.0, f64::max));
            if end > 0.0 || !self.duration.is_finite() {
                self.duration = end;
            }
        }
    }

    /// Each played track's random access points, first time and end,
    /// from the index.
    fn restat(&mut self) {
        for track in &mut self.played {
            track.keys.clear();
            track.end = 0.0;
        }
        let mut firsts: Vec<Option<f64>> = vec![None; self.played.len()];
        for entry in &self.index {
            let slot = entry.track as usize;
            let track = &mut self.played[slot];
            if entry.key {
                track.keys.push((entry.pts, entry.offset));
            }
            track.end = track.end.max(entry.pts + entry.duration);
            if entry.pts >= -EPS {
                firsts[slot] = Some(firsts[slot].map_or(entry.pts, |f: f64| f.min(entry.pts)));
            }
        }
        for (track, first) in self.played.iter_mut().zip(firsts) {
            track.keys.sort_by(|a, b| a.0.total_cmp(&b.0));
            if !self.fragmented {
                track.first = first;
            }
        }
    }

    /// The movie: its tracks and, for the samples its own tables
    /// describe, the index.
    fn read_movie(&mut self, moov: &[u8], end: u64) -> Result<(), FileError> {
        let movie = mp4::parse_movie(moov)?;
        self.fragmented = movie.fragmented;
        let mut tracks = movie.tracks;
        let mut entries: Vec<Entry> = Vec::new();
        let mut played: Vec<Played> = Vec::new();
        let mut table_dts = HashMap::new();
        for track in tracks.iter_mut().filter(|t| !t.ignored) {
            let slot = played.len() as u8;
            let before = entries.len();
            let stbl = movie.tables.iter().find(|t| t.0 == track.id).map(|t| t.1);
            let units = match stbl {
                Some(stbl) => table_samples(stbl, track, slot, &mut entries)?,
                None => 0,
            };
            if entries.len() == before && !movie.fragmented {
                // A track with no sample is not played.
                track.ignored = true;
                continue;
            }
            table_dts.insert(track.id, units);
            let kind = if track.codec == Codec::Aac { TrackKind::Audio } else { TrackKind::Video };
            played.push(Played { id: track.id, kind, keys: Vec::new(), first: None, lead: Default::default(), end: 0.0 });
        }
        if played.is_empty() {
            return Err(FileError("the file has no track with samples the engine plays"));
        }
        entries.sort_by_key(|e| e.offset);
        self.slots = played.iter().enumerate().map(|(slot, t)| (t.id, slot as u8)).collect();
        self.buffer.init_tracks(&tracks);
        self.tracks = tracks;
        self.played = played;
        self.index = entries;
        self.movie = true;
        self.restat();
        self.table_end = if self.index.is_empty() { 0.0 } else { self.played.iter().map(|t| t.end).fold(0.0, f64::max) };
        if self.fragmented {
            // The fragments' times follow the movie's own samples.
            for track in &mut self.played {
                if track.end > 0.0 {
                    track.first = track.keys.first().map(|k| k.0.max(0.0));
                }
            }
            self.walk_start = if self.early_data { 0 } else { end };
            self.table_dts = table_dts;
            self.duration = movie.duration.map_or(f64::INFINITY, |d| d.max(self.table_end));
            if self.early_data {
                self.stop = Some(Stop::Replan);
            } else {
                self.walk_dts = Some(self.table_dts.clone());
                self.walk_from = end;
                self.run_from = end;
                self.serving = true;
            }
        } else {
            self.duration = 0.0;
            self.clip();
            if self.played.iter().all(|t| t.keys.is_empty()) {
                return Err(FileError("the file has no sample to start playing from"));
            }
            self.stop = Some(Stop::Replan);
        }
        Ok(())
    }

    /// A `moof` at file offset `start`: its samples join the index.
    fn read_fragment(&mut self, start: u64, moof: &[u8]) -> Result<(), FileError> {
        if let Some(fragment) = self.fragments.get(&start) {
            self.skip_data = fragment.end <= self.goal - EPS;
            self.walk_dts = fragment.dts_out.clone();
            self.cursor = None;
            return Ok(());
        }
        if !has_decode_times(moof)? && self.walk_dts.is_none() {
            // Its times follow from the fragments before it, which were
            // jumped over: this file is read in order.
            self.sequential = true;
            self.stop = Some(Stop::Replan);
            self.serving = false;
            return Ok(());
        }
        let dts_in = self.walk_dts.take();
        let mut next = dts_in.clone().unwrap_or_default();
        let pending = mp4::parse_moof(moof, &self.tracks, &mut next, Some(start))?;
        let first_of_file = self.walk_from == self.walk_start && self.fragments.range(..start).next().is_none();
        let (mut low, mut high) = (f64::INFINITY, f64::NEG_INFINITY);
        let mut entries = Vec::with_capacity(pending.len());
        for p in pending {
            let Some(&slot) = self.slots.get(&p.track) else { continue };
            let track = &mut self.played[slot as usize];
            let offset = start.saturating_add(p.offset);
            if p.keyframe {
                let at = track.keys.partition_point(|k| k.0 <= p.pts);
                track.keys.insert(at, (p.pts, offset));
            }
            track.end = track.end.max(p.pts + p.duration);
            if first_of_file && p.pts >= -EPS && self.table_end == 0.0 {
                track.first = Some(track.first.map_or(p.pts, |f| f.min(p.pts)));
            }
            low = low.min(p.pts);
            high = high.max(p.pts + p.duration);
            entries.push(Entry { offset, size: p.size, track: slot, key: p.keyframe, pts: p.pts, dts: p.dts, duration: p.duration });
        }
        entries.sort_by_key(|e| e.offset);
        if let Some(first) = entries.first() {
            let at = self.index.partition_point(|e| e.offset < first.offset);
            self.index.splice(at..at, entries);
        }
        self.cursor = None;
        // The times of the next fragment are known when this one's were.
        let dts_out = dts_in.is_some().then(|| next.clone());
        self.walk_dts = dts_out.clone();
        self.fragments.insert(start, Fragment { start: low, end: high, dts_in, dts_out });
        self.skip_data = high <= self.goal - EPS;
        let reached = whole_microseconds(high);
        if reached > self.duration && self.duration.is_finite() {
            self.duration = reached;
        }
        Ok(())
    }

    /// A segment index (ISO/IEC 14496-12 §8.16.3): where its
    /// subsegments start, in time and in the file.
    fn read_sidx(&mut self, sidx: &[u8], end: u64) -> Result<(), FileError> {
        let mut r = Reader::new(sidx);
        let version = r.u8()?;
        r.skip(3)?;
        r.skip(4)?;
        let timescale = r.u32()?;
        if timescale == 0 {
            return Ok(());
        }
        let (mut time, first) = if version == 0 { (r.u32()? as u64, r.u32()? as u64) } else { (r.u64()?, r.u64()?) };
        r.skip(2)?;
        let count = r.u16()?;
        let mut offset = end.saturating_add(first);
        for _ in 0..count {
            let size = (r.u32()? & 0x7FFF_FFFF) as u64;
            let duration = r.u32()? as u64;
            r.skip(4)?;
            self.hints.push((time as f64 / timescale as f64, offset));
            offset = offset.saturating_add(size);
            time += duration;
        }
        self.hints.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        self.hints.dedup();
        if !self.duration.is_finite() && !self.end_seen {
            self.duration = time as f64 / timescale as f64;
        }
        Ok(())
    }

    /// The movie fragment random access box (§8.8.9): the time and
    /// place of fragments that start with a random access point.
    fn read_mfra(&mut self, mfra: &[u8]) -> Result<(), FileError> {
        let mut r = Reader::new(mfra);
        while let Some((kind, tfra)) = r.child()? {
            if &kind != b"tfra" {
                continue;
            }
            let mut f = Reader::new(tfra);
            let version = f.u8()?;
            f.skip(3)?;
            let id = f.u32()?;
            let lengths = f.u32()?;
            let count = f.u32()?;
            let Some(track) = self.tracks.iter().find(|t| t.id == id && !t.ignored) else { continue };
            let tail = (((lengths >> 4) & 3) + 1 + ((lengths >> 2) & 3) + 1 + (lengths & 3) + 1) as usize;
            let each = if version == 1 { 16 } else { 8 } + tail;
            if f.left() / each < count as usize {
                return Err(FileError("tfra is shorter than its entry count"));
            }
            for _ in 0..count {
                let (time, offset) = if version == 1 { (f.u64()?, f.u64()?) } else { (f.u32()? as u64, f.u32()? as u64) };
                f.skip(tail)?;
                self.hints.push((time as f64 / track.timescale as f64 + track.shift, offset));
            }
        }
        self.hints.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        self.hints.dedup();
        Ok(())
    }

    /// The end of the file was fetched: `mfro`, its last box, says how
    /// long the `mfra` it closes is.
    fn read_tail(&mut self) -> Result<(), FileError> {
        let len = self.held.len();
        if len < 16 || &self.held[len - 12..len - 8] != b"mfro" {
            return Ok(());
        }
        let size = u32::from_be_bytes([self.held[len - 4], self.held[len - 3], self.held[len - 2], self.held[len - 1]]) as usize;
        if size > len {
            // Longer than what was fetched: once more, all of it.
            if !self.tail_more && (size as u64) <= MAX_HEAD && let Some(total) = self.total {
                self.tail_more = true;
                self.plan = Plan { offset: total.saturating_sub(size as u64), mode: Mode::Tail, dts: None, from: 0 };
                self.mode = Mode::Tail;
            }
            return Ok(());
        }
        let held = self.held[len - size..].to_vec();
        if let Some((head, size, kind)) = top_box(&held, None)?
            && &kind == b"mfra"
            && size as usize <= held.len()
        {
            self.read_mfra(&held[head..size as usize])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::testing::{PlainTrack, boxed, init_segment, media_segment, plain_file, plain_frame};

    /// A server of one file: gives the reader what it asks for, `step`
    /// bytes at a time, and notes each request's offset.
    struct Feed {
        file: Vec<u8>,
        ranges: bool,
        step: usize,
        /// The offset of each request made.
        requests: Vec<u64>,
        /// The body arriving: the next byte to give.
        body: Option<usize>,
        /// Bytes given in all.
        given: usize,
    }

    impl Feed {
        fn new(file: Vec<u8>, ranges: bool, step: usize) -> Self {
            Self { file, ranges, step, requests: Vec::new(), body: None, given: 0 }
        }

        /// Serve the reader until it is idle at `position`. The error
        /// of the reader, when it gives one.
        fn serve(&mut self, reader: &mut FileReader, position: f64) -> Result<(), FileError> {
            for _ in 0..1_000_000 {
                match reader.want(position)? {
                    Want::Idle => {
                        if self.body.take().is_some() {
                            reader.lost();
                        }
                        return Ok(());
                    }
                    Want::Fetch(offset) => {
                        if self.body.take().is_some() {
                            reader.lost();
                        }
                        self.requests.push(offset);
                        let start = if self.ranges { offset as usize } else { 0 };
                        assert!(start <= self.file.len(), "request past the end: {offset}");
                        assert!(reader.begin(start as u64, Some(self.file.len() as u64), self.ranges));
                        self.body = Some(start);
                    }
                    Want::Continue => {}
                }
                // Bytes until the reader asks to be asked.
                loop {
                    let at = self.body.expect("a body");
                    if at >= self.file.len() {
                        self.body = None;
                        reader.finish()?;
                        break;
                    }
                    let end = (at + self.step).min(self.file.len());
                    self.given += end - at;
                    self.body = Some(end);
                    if reader.push(&self.file[at..end])?.ask {
                        break;
                    }
                }
            }
            panic!("the reader never came to rest");
        }
    }

    fn close(a: &[(f64, f64)], b: &[(f64, f64)]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x.0 - y.0).abs() < 1e-6 && (x.1 - y.1).abs() < 1e-6)
    }

    /// Ten seconds: video of 25 frames a second with a keyframe each
    /// second and reordered frames, audio of 50 frames a second.
    fn movie() -> Vec<PlainTrack> {
        let mut video = Vec::new();
        for n in 0..250 {
            // I P B per three frames: the P is shown after the B.
            let shift = match n % 25 {
                0 => 0,
                k if k % 2 == 1 && k < 24 => 40,
                k if k % 2 == 0 => -40,
                _ => 0,
            };
            video.push((40, shift, n % 25 == 0, 100 + (n % 7) as u32));
        }
        let audio = (0..500).map(|n| (20, 0, true, 10 + (n % 3) as u32)).collect();
        vec![PlainTrack { id: 1, video: true, timescale: 1000, frames: video }, PlainTrack { id: 2, video: false, timescale: 1000, frames: audio }]
    }

    fn frames_of(reader: &FileReader, kind: TrackKind) -> Vec<crate::buffer::Frame> {
        let track = reader.readers().into_iter().find(|r| r.kind == kind).expect("track");
        let mut out = Vec::new();
        let mut after = f64::NEG_INFINITY;
        while let Some(frame) = track.next(after) {
            after = frame.dts;
            out.push(frame);
        }
        out
    }

    #[test]
    fn an_ordinary_file_plays_from_its_tables() {
        for moov_first in [true, false] {
            for ranges in [true, false] {
                let file = plain_file(&movie(), 5, moov_first);
                let mut feed = Feed::new(file, ranges, 777);
                let mut reader = FileReader::new();
                assert!(reader.duration().is_nan() && !reader.has_metadata());
                feed.serve(&mut reader, 0.0).expect("serve");
                assert!(reader.has_metadata());
                assert_eq!(reader.tracks(), [(TrackKind::Video, Codec::H264, 640, 360), (TrackKind::Audio, Codec::Aac, 0, 0)]);
                assert!((reader.duration() - 10.0).abs() < 1e-9, "{}", reader.duration());
                assert!(close(&reader.buffered(), &[(0.0, 10.0)]), "{moov_first} {ranges}: {:?}", reader.buffered());
                assert!(reader.complete());
                // Every frame, with the bytes the file has for it.
                let video = frames_of(&reader, TrackKind::Video);
                assert_eq!(video.len(), 250);
                for (n, frame) in video.iter().enumerate() {
                    assert_eq!(&frame.data[..], &plain_frame(1, n, 100 + (n % 7) as u32)[..]);
                    assert_eq!(frame.keyframe, n % 25 == 0);
                    assert!((frame.dts - n as f64 * 0.04).abs() < 1e-9);
                }
                let audio = frames_of(&reader, TrackKind::Audio);
                assert_eq!(audio.len(), 500);
                assert_eq!(&audio[499].data[..], &plain_frame(2, 499, 10 + (499 % 3) as u32)[..]);
                // A `moov` at the end is fetched by range when the
                // server gives ranges, else the file is read twice.
                match (moov_first, ranges) {
                    (true, _) => assert_eq!(feed.requests, [0]),
                    // The `moov` after this small `mdat` is read
                    // through to; then the samples from the start.
                    (false, _) => assert_eq!(feed.requests, [0, 36]),
                }
            }
        }
    }

    #[test]
    fn a_movie_at_the_end_is_fetched_by_range() {
        let mut tracks = movie();
        for frame in &mut tracks[0].frames {
            frame.3 = 20_000;
        }
        let file = plain_file(&tracks, 5, false);
        let moov_at = file.windows(4).rposition(|w| w == b"moov").expect("moov") as u64 - 4;
        let mut reader = FileReader::new();
        let mut feed = Feed::new(file.clone(), true, 1500);
        feed.serve(&mut reader, 0.0).expect("serve");
        // The start, the `moov` behind the `mdat`, the samples.
        assert_eq!(feed.requests, [0, moov_at, 36]);
        assert!(close(&reader.buffered(), &[(0.0, 10.0)]));
        // The `mdat` was not read on the way to the `moov`.
        assert!(feed.given < file.len() + 100_000, "{}", feed.given);
        // A server with no ranges: the file is read through to the
        // `moov`, then again for the samples.
        let mut reader = FileReader::new();
        let mut feed = Feed::new(file.clone(), false, 1500);
        feed.serve(&mut reader, 0.0).expect("serve");
        assert_eq!(feed.requests, [0, 36]);
        assert!(close(&reader.buffered(), &[(0.0, 10.0)]));
        assert_eq!(frames_of(&reader, TrackKind::Video).len(), 250);
    }

    /// The element asks what is wanted whenever it likes (its timer, an
    /// event), not only when the reader asked to be asked: one request
    /// still brings the whole of a small file.
    #[test]
    fn asking_between_arrivals_changes_nothing() {
        for (ranges, split) in [(true, false), (false, false), (true, true), (false, true)] {
            for step in [64, 500, 777, 4096, 8192, 100_000] {
                let file = if split { fragmented(10, 10) } else { plain_file(&movie(), 5, true) };
                let mut reader = FileReader::new();
                assert_eq!(reader.want(0.0).expect("want"), Want::Fetch(0));
                assert!(reader.begin(0, Some(file.len() as u64), ranges));
                for part in file.chunks(step) {
                    reader.push(part).expect("push");
                    let want = reader.want(0.0).expect("want");
                    assert!(matches!(want, Want::Continue | Want::Idle), "{ranges} {split} {step}: {want:?}");
                    if want == Want::Idle {
                        break;
                    }
                }
                if reader.want(0.0).expect("want") != Want::Idle {
                    reader.finish().expect("finish");
                }
                assert_eq!(reader.want(0.0).expect("want"), Want::Idle, "{ranges} {split} {step}");
                assert!(close(&reader.buffered(), &[(0.0, 10.0)]), "{ranges} {split} {step}: {:?}", reader.buffered());
            }
        }
    }

    /// A track whose first picture is presented a little after zero (its
    /// frames are reordered and no edit list makes up for it): the file
    /// is buffered from zero, and its decoder is told where it starts.
    #[test]
    fn a_track_that_starts_late_plays_from_zero() {
        let mut tracks = movie();
        for frame in &mut tracks[0].frames {
            frame.1 += 80;
        }
        let mut reader = FileReader::new();
        let mut feed = Feed::new(plain_file(&tracks, 5, true), true, 4096);
        feed.serve(&mut reader, 0.0).expect("serve");
        // (The file is as long as its longest track.)
        assert!((reader.duration() - 10.08).abs() < 1e-9);
        assert!(close(&reader.buffered(), &[(0.0, 10.08)]), "{:?}", reader.buffered());
        let readers = reader.readers();
        let video = readers.iter().find(|r| r.kind == TrackKind::Video).expect("video");
        let audio = readers.iter().find(|r| r.kind == TrackKind::Audio).expect("audio");
        assert!((video.lead() - 0.08).abs() < 1e-9 && audio.lead() == 0.0, "{} {}", video.lead(), audio.lead());
        assert!(video.keyframe_for(0.0).is_none());
        assert_eq!(video.keyframe_for(video.lead()).map(|f| f.dts), Some(0.0));
    }

    #[test]
    fn a_seek_fetches_from_the_keyframe_before() {
        let mut tracks = movie();
        // Frames large enough that places in the file are far apart.
        for frame in &mut tracks[0].frames {
            frame.3 = 40_000;
        }
        let file = plain_file(&tracks, 5, true);
        let mut reader = FileReader::new();
        reader.set_limits(usize::MAX, usize::MAX);
        let mut feed = Feed::new(file.clone(), true, 4096);
        // The start only: stop the first body after the metadata.
        assert_eq!(reader.want(0.0), Ok(Want::Fetch(0)));
        assert!(reader.begin(0, Some(file.len() as u64), true));
        let mut at = 0;
        while !reader.has_metadata() {
            reader.push(&file[at..at + 1000]).expect("push");
            at += 1000;
        }
        reader.lost();
        assert!(reader.buffered().is_empty());
        // Play at 7.3 s: the keyframe at 7 s is where reading starts.
        feed.serve(&mut reader, 7.3).expect("serve");
        let key = 175;
        let video = frames_of(&reader, TrackKind::Video);
        assert!((video[0].pts - 7.0).abs() < 1e-9 && video[0].keyframe);
        assert_eq!(&video[0].data[..], &plain_frame(1, key, 40_000)[..]);
        assert!(close(&reader.buffered(), &[(7.0, 10.0)]), "{:?}", reader.buffered());
        assert_eq!(feed.requests.len(), 1);
        assert!(feed.requests[0] > 6_000_000, "{:?}", feed.requests);
        assert!(reader.complete());
        // Back to the start: another request, and both stretches held.
        feed.serve(&mut reader, 0.0).expect("serve");
        assert_eq!(feed.requests.len(), 2);
        assert!(close(&reader.buffered(), &[(0.0, 10.0)]), "{:?}", reader.buffered());
        assert_eq!(frames_of(&reader, TrackKind::Video).len(), 250);
    }

    #[test]
    fn a_full_buffer_waits_for_playback() {
        let mut tracks = movie();
        for frame in &mut tracks[0].frames {
            frame.3 = 1000;
        }
        // Audio frames as long as the video's, so the chunks of the two
        // tracks cover the same times.
        tracks[1].frames = (0..250).map(|_| (40, 0, true, 10)).collect();
        let file = plain_file(&tracks, 5, true);
        let mut reader = FileReader::new();
        // Room for three seconds of video.
        reader.set_limits(75_000, usize::MAX);
        let mut feed = Feed::new(file, true, 3000);
        feed.serve(&mut reader, 0.0).expect("serve");
        assert!(close(&reader.buffered(), &[(0.0, 3.0)]), "{:?}", reader.buffered());
        assert!(!reader.complete());
        // Playback moves on: what is behind goes, more comes.
        feed.serve(&mut reader, 2.5).expect("serve");
        let buffered = reader.buffered();
        assert!(buffered.len() == 1 && buffered[0].0 <= 2.0 + 1e-6 && buffered[0].1 >= 4.9, "{buffered:?}");
        // A seek back to what went: what is ahead goes instead.
        feed.serve(&mut reader, 0.2).expect("serve");
        let buffered = reader.buffered();
        assert!(buffered[0].0 == 0.0 && buffered[0].1 >= 2.9, "{buffered:?}");
        // To the end.
        for step in 0..20 {
            feed.serve(&mut reader, step as f64 * 0.5).expect("serve");
        }
        assert!(reader.complete());
        assert!((reader.buffered().last().expect("range").1 - 10.0).abs() < 1e-6);
    }

    #[test]
    fn tracks_that_are_not_interleaved() {
        let mut tracks = movie();
        for frame in &mut tracks[0].frames {
            frame.3 = 20_000;
        }
        // One chunk a track: all the video, then all the audio.
        let file = plain_file(&tracks, 1000, true);
        let mut reader = FileReader::new();
        let mut feed = Feed::new(file, true, 5000);
        feed.serve(&mut reader, 0.0).expect("serve");
        assert!(close(&reader.buffered(), &[(0.0, 10.0)]), "{:?}", reader.buffered());
        assert!(reader.complete());
    }

    #[test]
    fn what_is_not_mp4_is_refused_at_once() {
        // A WebM file starts with an EBML header.
        let mut reader = FileReader::new();
        assert_eq!(reader.want(0.0), Ok(Want::Fetch(0)));
        assert!(reader.begin(0, Some(4000), true));
        let webm = [0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81, 0x01, 0x42, 0xF7, 0x81];
        assert_eq!(reader.push(&webm), Err(FileError("not an MP4 file")));
        assert_eq!(reader.want(0.0), Ok(Want::Idle));
        // An MP4 file with no movie.
        let mut reader = FileReader::new();
        let file = [boxed(b"ftyp", b"isom\0\0\0\0"), boxed(b"free", &[0; 20])].concat();
        let mut feed = Feed::new(file, true, 16);
        assert_eq!(feed.serve(&mut reader, 0.0), Err(FileError("the file has no movie")));
        // A movie whose only track has a codec with no decoder.
        let mut file = plain_file(&movie()[..1], 5, true);
        let at = file.windows(4).position(|w| w == b"avc1").expect("avc1");
        file[at..at + 4].copy_from_slice(b"hev1");
        let mut reader = FileReader::new();
        let mut feed = Feed::new(file, true, 500);
        assert!(feed.serve(&mut reader, 0.0).is_err());
        assert!(!reader.has_metadata());
    }

    #[test]
    fn a_track_with_no_decoder_is_left_out() {
        // Video the engine cannot decode beside audio it can: the audio
        // plays (as an `<audio>` given a video file would).
        let mut file = plain_file(&movie(), 5, true);
        let at = file.windows(4).position(|w| w == b"avc1").expect("avc1");
        file[at..at + 4].copy_from_slice(b"hev1");
        let mut reader = FileReader::new();
        let mut feed = Feed::new(file, true, 900);
        feed.serve(&mut reader, 0.0).expect("serve");
        assert_eq!(reader.tracks(), [(TrackKind::Audio, Codec::Aac, 0, 0)]);
        assert!(close(&reader.buffered(), &[(0.0, 10.0)]));
    }

    #[test]
    fn a_file_cut_short_ends_where_it_does() {
        let file = plain_file(&movie(), 5, true);
        let cut = file.len() - 4000;
        let mut reader = FileReader::new();
        let mut feed = Feed::new(file[..cut].to_vec(), true, 1000);
        feed.serve(&mut reader, 0.0).expect("serve");
        let duration = reader.duration();
        assert!(duration > 5.0 && duration < 10.0, "{duration}");
        assert!(reader.complete());
        assert!((reader.buffered()[0].1 - duration).abs() < 1e-6);
    }

    /// A fragmented file: one-second fragments of video (25 frames) and
    /// audio (50 frames), `seconds` of them.
    fn fragmented(seconds: u64, video_size: usize) -> Vec<u8> {
        let mut file = init_segment(&[(1, true, 1000), (2, false, 1000)], 0);
        for second in 0..seconds {
            let frames: Vec<(u32, i32, bool)> = (0..25).map(|n| (40, 0, n == 0)).collect();
            let mut video = media_segment(1, second * 1000, &frames);
            // Pad the `mdat` so fragments are far apart: a `free` box.
            video.extend_from_slice(&boxed(b"free", &vec![0u8; video_size]));
            file.extend_from_slice(&video);
            let frames: Vec<(u32, i32, bool)> = (0..50).map(|_| (20, 0, true)).collect();
            file.extend_from_slice(&media_segment(2, second * 1000, &frames));
        }
        file
    }

    #[test]
    fn a_fragmented_file_plays_through() {
        for ranges in [true, false] {
            let file = fragmented(6, 10);
            let mut reader = FileReader::new();
            let mut feed = Feed::new(file, ranges, 333);
            feed.serve(&mut reader, 0.0).expect("serve");
            assert!(close(&reader.buffered(), &[(0.0, 6.0)]), "{:?}", reader.buffered());
            assert!((reader.duration() - 6.0).abs() < 1e-9);
            assert!(reader.complete());
            assert_eq!(feed.requests, [0]);
            assert_eq!(frames_of(&reader, TrackKind::Video).len(), 150);
            assert_eq!(frames_of(&reader, TrackKind::Audio).len(), 300);
        }
    }

    #[test]
    fn a_fragmented_file_seeks_by_looking_on() {
        // No index in the file: a seek ahead reads the fragment headers
        // on the way and jumps over their data.
        let file = fragmented(8, 700_000);
        let len = file.len();
        let mut reader = FileReader::new();
        let mut feed = Feed::new(file.clone(), true, 4096);
        assert_eq!(reader.want(0.0), Ok(Want::Fetch(0)));
        assert!(reader.begin(0, Some(len as u64), true));
        let mut at = 0;
        while !reader.has_metadata() {
            reader.push(&file[at..at + 100]).expect("push");
            at += 100;
        }
        reader.lost();
        assert_eq!(reader.duration(), f64::INFINITY);
        feed.serve(&mut reader, 5.5).expect("serve");
        assert!(close(&reader.buffered(), &[(5.0, 8.0)]), "{:?}", reader.buffered());
        assert!((reader.duration() - 8.0).abs() < 1e-9);
        // Far less than the file was read on the way.
        assert!(feed.given < len / 2, "{} of {len}", feed.given);
        // The first request is for the end of the file (`mfra`, which
        // this file does not have).
        assert_eq!(feed.requests[0], len as u64 - TAIL);
        // Back: the fragments passed are known, the first request is
        // for the keyframe wanted; one more for each of the three
        // padding boxes jumped on the way to what is already held.
        let before = feed.requests.len();
        feed.serve(&mut reader, 2.2).expect("serve");
        assert_eq!(feed.requests.len(), before + 4);
        let video_two = file.windows(4).enumerate().filter(|(_, w)| *w == b"moof").nth(4).expect("moof").0 as u64 - 4;
        assert!(feed.requests[before] > video_two && feed.requests[before] < video_two + 1000, "{:?}", &feed.requests[before..]);
        // Video from its keyframe at 2 s, audio from where playback is.
        assert!(close(&reader.buffer.track_ranges(TrackKind::Video), &[(2.0, 8.0)]));
        assert!(close(&reader.buffered(), &[(2.2, 8.0)]), "{:?}", reader.buffered());
    }

    /// Fragments that do not say when they start (no `tfdt`): each
    /// follows the one before, so a seek ahead reads the fragment
    /// headers in order from a place whose time is known.
    #[test]
    fn fragments_without_a_start_time_follow_each_other() {
        use crate::mp4::testing::media_segment_untimed;
        let build = |pad: usize| {
            let mut file = init_segment(&[(1, true, 1000)], 0);
            for _ in 0..8 {
                let frames: Vec<(u32, i32, bool)> = (0..25).map(|n| (40, 0, n == 0)).collect();
                file.extend_from_slice(&media_segment_untimed(1, &frames));
                file.extend_from_slice(&boxed(b"free", &vec![0u8; pad]));
            }
            file
        };
        for ranges in [true, false] {
            let mut reader = FileReader::new();
            let mut feed = Feed::new(build(10), ranges, 333);
            feed.serve(&mut reader, 0.0).expect("serve");
            assert!(close(&reader.buffered(), &[(0.0, 8.0)]), "{:?}", reader.buffered());
            assert!((reader.duration() - 8.0).abs() < 1e-9 && reader.complete());
            let frames = frames_of(&reader, TrackKind::Video);
            assert_eq!(frames.len(), 200);
            assert!(frames.iter().enumerate().all(|(n, f)| (f.dts - n as f64 * 0.04).abs() < 1e-9));
        }
        // A seek ahead in a large file: the times are still right.
        let file = build(700_000);
        let len = file.len();
        let mut reader = FileReader::new();
        reader.set_limits(usize::MAX, usize::MAX);
        let mut feed = Feed::new(file.clone(), true, 4096);
        assert_eq!(reader.want(0.0), Ok(Want::Fetch(0)));
        assert!(reader.begin(0, Some(len as u64), true));
        let mut at = 0;
        while !reader.has_metadata() {
            reader.push(&file[at..at + 100]).expect("push");
            at += 100;
        }
        reader.lost();
        feed.serve(&mut reader, 6.2).expect("serve");
        let buffered = reader.buffered();
        let range = buffered.iter().find(|r| r.0 <= 6.2 && 6.2 < r.1).unwrap_or_else(|| panic!("{buffered:?}"));
        assert!((range.1 - 8.0).abs() < 1e-6, "{buffered:?}");
        let video = reader.readers().into_iter().find(|r| r.kind == TrackKind::Video).expect("video");
        assert_eq!(video.keyframe_for(6.2).map(|f| f.pts), Some(6.0));
        // Back to the start: what was passed over is read.
        feed.serve(&mut reader, 0.0).expect("serve");
        assert!(reader.buffered().iter().any(|r| r.0 == 0.0 && r.1 > 0.5), "{:?}", reader.buffered());
        assert_eq!(video.keyframe_for(0.0).map(|f| f.pts), Some(0.0));
    }

    /// A file whose movie box describes its first frames in sample
    /// tables and whose later frames come in fragments.
    #[test]
    fn tables_first_and_fragments_after() {
        let frames = |seconds: usize| (0..seconds * 25).map(|n| (40, 0, n % 25 == 0, 50)).collect::<Vec<_>>();
        let mut file = plain_file(&[PlainTrack { id: 1, video: true, timescale: 1000, frames: frames(2) }], 5, false);
        // The movie box is the last: an `mvex` is added to it.
        let moov = file.windows(4).rposition(|w| w == b"moov").expect("moov") - 4;
        let mut trex = vec![0u8, 0, 0, 0, 0, 0, 0, 1];
        trex.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        file.extend_from_slice(&boxed(b"mvex", &boxed(b"trex", &trex)));
        let size = (file.len() - moov) as u32;
        file[moov..moov + 4].copy_from_slice(&size.to_be_bytes());
        for second in 2..5u64 {
            let frames: Vec<(u32, i32, bool)> = (0..25).map(|n| (40, 0, n == 0)).collect();
            file.extend_from_slice(&media_segment(1, second * 1000, &frames));
        }
        for ranges in [true, false] {
            let mut reader = FileReader::new();
            let mut feed = Feed::new(file.clone(), ranges, 500);
            feed.serve(&mut reader, 0.0).expect("serve");
            assert!(close(&reader.buffered(), &[(0.0, 5.0)]), "{ranges}: {:?}", reader.buffered());
            assert!((reader.duration() - 5.0).abs() < 1e-9, "{}", reader.duration());
            assert!(reader.complete());
            let all = frames_of(&reader, TrackKind::Video);
            assert_eq!(all.len(), 125);
            assert!(all.iter().enumerate().all(|(n, f)| (f.dts - n as f64 * 0.04).abs() < 1e-9));
            assert_eq!(&all[0].data[..], &plain_frame(1, 0, 50)[..]);
            assert_eq!(&all[124].data[..], &[24u8; 4][..]);
        }
    }

    #[test]
    fn a_segment_index_is_used_for_a_seek() {
        // `sidx` before the fragments: six one-second subsegments.
        let body = fragmented(6, 300_000);
        let init_len = init_segment(&[(1, true, 1000), (2, false, 1000)], 0).len();
        let each = (body.len() - init_len) / 6;
        let mut sidx = vec![0u8; 4];
        sidx.extend_from_slice(&1u32.to_be_bytes());
        sidx.extend_from_slice(&1000u32.to_be_bytes());
        sidx.extend_from_slice(&[0u8; 8]);
        sidx.extend_from_slice(&[0, 0, 0, 6]);
        for _ in 0..6 {
            sidx.extend_from_slice(&(each as u32).to_be_bytes());
            sidx.extend_from_slice(&1000u32.to_be_bytes());
            sidx.extend_from_slice(&0x9000_0000u32.to_be_bytes());
        }
        let sidx = boxed(b"sidx", &sidx);
        let mut file = body[..init_len].to_vec();
        file.extend_from_slice(&sidx);
        file.extend_from_slice(&body[init_len..]);
        let mut reader = FileReader::new();
        let mut feed = Feed::new(file.clone(), true, 2048);
        assert_eq!(reader.want(0.0), Ok(Want::Fetch(0)));
        assert!(reader.begin(0, Some(file.len() as u64), true));
        // Up to the first fragment's header.
        reader.push(&file[..init_len + sidx.len() + 200]).expect("push");
        reader.lost();
        assert!((reader.duration() - 6.0).abs() < 1e-9);
        feed.serve(&mut reader, 4.4).expect("serve");
        assert_eq!(feed.requests, [(init_len + sidx.len() + 4 * each) as u64]);
        assert!(close(&reader.buffered(), &[(4.0, 6.0)]), "{:?}", reader.buffered());
    }

    #[test]
    fn the_random_access_index_at_the_end_is_used() {
        let mut file = fragmented(6, 300_000);
        let init_len = init_segment(&[(1, true, 1000), (2, false, 1000)], 0).len();
        let each = (file.len() - init_len) / 6;
        // `tfra` of the video track: a fragment a second.
        let mut tfra = vec![0u8; 4];
        tfra.extend_from_slice(&1u32.to_be_bytes());
        tfra.extend_from_slice(&0u32.to_be_bytes());
        tfra.extend_from_slice(&6u32.to_be_bytes());
        for n in 0..6u32 {
            tfra.extend_from_slice(&(n * 1000).to_be_bytes());
            tfra.extend_from_slice(&((init_len + n as usize * each) as u32).to_be_bytes());
            tfra.extend_from_slice(&[1, 1, 1]);
        }
        let tfra = boxed(b"tfra", &tfra);
        let mfra_len = 8 + tfra.len() + 16;
        let mut mfro = vec![0u8; 4];
        mfro.extend_from_slice(&(mfra_len as u32).to_be_bytes());
        let mfra = boxed(b"mfra", &[tfra, boxed(b"mfro", &mfro)].concat());
        assert_eq!(mfra.len(), mfra_len);
        file.extend_from_slice(&mfra);
        let mut reader = FileReader::new();
        let mut feed = Feed::new(file.clone(), true, 2048);
        assert_eq!(reader.want(0.0), Ok(Want::Fetch(0)));
        assert!(reader.begin(0, Some(file.len() as u64), true));
        reader.push(&file[..init_len + 100]).expect("push");
        reader.lost();
        feed.serve(&mut reader, 3.9).expect("serve");
        assert_eq!(feed.requests, [file.len() as u64 - TAIL, (init_len + 3 * each) as u64]);
        let buffered = reader.buffered();
        assert!((buffered[0].0 - 3.0).abs() < 1e-6 && (buffered[0].1 - 6.0).abs() < 1e-6, "{buffered:?}");
    }
}
