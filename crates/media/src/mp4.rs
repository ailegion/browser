//! The ISO BMFF byte stream format of Media Source Extensions
//! (ISO/IEC 14496-12 boxes; the "ISO BMFF Byte Stream Format" note of
//! the W3C): an initialization segment (`ftyp`, `moov`) and media
//! segments (`moof` followed by its `mdat`), fed in pieces of any size.
//!
//! The parser keeps what it was given until a whole top-level box is
//! there, so a media segment's samples come out when its `mdat` has
//! fully arrived.

use std::collections::HashMap;

/// What a track carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
}

/// A codec the engine decodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// H.264 (`avc1`, `avc3`); the configuration is the `avcC` payload.
    H264,
    /// AAC (`mp4a`, object type 0x40 or 0x67); the configuration is the
    /// AudioSpecificConfig.
    Aac,
}

/// One track of an initialization segment.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub id: u32,
    pub kind: TrackKind,
    pub codec: Codec,
    /// Units per second of this track's times.
    pub timescale: u32,
    /// Coded size of a video track, 0 for audio.
    pub width: u32,
    pub height: u32,
    /// Channel count and sample rate of an audio track, 0 for video.
    pub channels: u32,
    pub sample_rate: u32,
    /// The decoder configuration (see [`Codec`]).
    pub config: Vec<u8>,
    default_duration: u32,
    default_size: u32,
    default_flags: u32,
    /// What the edit list adds to every presentation time, in seconds.
    pub(crate) shift: f64,
    /// A track of a file that is not played (a codec with no decoder, a
    /// second video track, a text or timecode track): its fragments are
    /// read past, its samples are not kept.
    pub(crate) ignored: bool,
}

/// An initialization segment: its tracks and the duration it declares.
#[derive(Debug, Clone, PartialEq)]
pub struct InitSegment {
    pub tracks: Vec<Track>,
    /// Seconds, when the movie or its `mehd` gives one.
    pub duration: Option<f64>,
}

/// One coded frame of a media segment, times in seconds.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub track: u32,
    pub pts: f64,
    pub dts: f64,
    pub duration: f64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// What a push of bytes completed.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Init(InitSegment),
    /// The frames of one media segment, in the order the segment has them.
    Samples(Vec<Sample>),
}

/// The stream is not one this parser reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub &'static str);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Error {}

type Result<T> = std::result::Result<T, Error>;

/// A reader over one box's payload; every read is bounds-checked.
#[derive(Clone, Copy)]
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }
    pub(crate) fn left(&self) -> usize {
        self.data.len() - self.at
    }
    pub(crate) fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.left() < n {
            return Err(Error("box is shorter than its fields"));
        }
        let out = &self.data[self.at..self.at + n];
        self.at += n;
        Ok(out)
    }
    pub(crate) fn skip(&mut self, n: usize) -> Result<()> {
        self.bytes(n).map(|_| ())
    }
    pub(crate) fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }
    pub(crate) fn u16(&mut self) -> Result<u16> {
        let b = self.bytes(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    pub(crate) fn u32(&mut self) -> Result<u32> {
        let b = self.bytes(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    pub(crate) fn u64(&mut self) -> Result<u64> {
        let b = self.bytes(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_be_bytes(a))
    }
    /// The next child box: its type and payload.
    pub(crate) fn child(&mut self) -> Result<Option<([u8; 4], &'a [u8])>> {
        if self.left() < 8 {
            return Ok(None);
        }
        let start = self.at;
        let mut size = self.u32()? as u64;
        let b = self.bytes(4)?;
        let kind = [b[0], b[1], b[2], b[3]];
        if size == 1 {
            size = self.u64()?;
        } else if size == 0 {
            size = (self.data.len() - start) as u64;
        }
        let head = (self.at - start) as u64;
        if size < head || size - head > self.left() as u64 {
            return Err(Error("child box runs past its parent"));
        }
        let payload = self.bytes((size - head) as usize)?;
        Ok(Some((kind, payload)))
    }
}

pub(crate) fn find<'a>(payload: &'a [u8], kind: &[u8; 4]) -> Result<Option<&'a [u8]>> {
    let mut r = Reader::new(payload);
    while let Some((k, body)) = r.child()? {
        if &k == kind {
            return Ok(Some(body));
        }
    }
    Ok(None)
}

pub(crate) fn need<'a>(payload: &'a [u8], kind: &[u8; 4], what: &'static str) -> Result<&'a [u8]> {
    find(payload, kind)?.ok_or(Error(what))
}

/// The size of an MPEG-4 descriptor: 7 bits a byte, up to four bytes.
fn descriptor_size(r: &mut Reader<'_>) -> Result<usize> {
    let mut size = 0usize;
    for _ in 0..4 {
        let b = r.u8()?;
        size = (size << 7) | (b & 0x7F) as usize;
        if b & 0x80 == 0 {
            break;
        }
    }
    Ok(size)
}

/// The object type and the AudioSpecificConfig of an `esds` payload.
fn parse_esds(payload: &[u8]) -> Result<(u8, Vec<u8>)> {
    let mut r = Reader::new(payload);
    r.skip(4)?;
    if r.u8()? != 0x03 {
        return Err(Error("esds has no ES descriptor"));
    }
    descriptor_size(&mut r)?;
    r.skip(2)?;
    let flags = r.u8()?;
    if flags & 0x80 != 0 {
        r.skip(2)?;
    }
    if flags & 0x40 != 0 {
        let n = r.u8()? as usize;
        r.skip(n)?;
    }
    if flags & 0x20 != 0 {
        r.skip(2)?;
    }
    if r.u8()? != 0x04 {
        return Err(Error("esds has no decoder configuration"));
    }
    descriptor_size(&mut r)?;
    let object_type = r.u8()?;
    r.skip(12)?;
    if r.left() == 0 || r.u8()? != 0x05 {
        return Err(Error("esds has no decoder specific information"));
    }
    let n = descriptor_size(&mut r)?;
    Ok((object_type, r.bytes(n)?.to_vec()))
}

fn parse_trak(trak: &[u8], movie_timescale: u32) -> Result<Track> {
    let tkhd = need(trak, b"tkhd", "trak has no tkhd")?;
    let mut r = Reader::new(tkhd);
    let version = r.u8()?;
    r.skip(3)?;
    r.skip(if version == 1 { 16 } else { 8 })?;
    let id = r.u32()?;
    // The edit list (`edts`/`elst`, ISO/IEC 14496-12 §8.6.6): empty
    // edits delay the track; the first edit with media in it says which
    // media time is shown first.
    let mut empty_units = 0u64;
    let mut media_start = 0i64;
    if let Some(edts) = find(trak, b"edts")?
        && let Some(elst) = find(edts, b"elst")?
    {
        let mut r = Reader::new(elst);
        let version = r.u8()?;
        r.skip(3)?;
        for _ in 0..r.u32()? {
            let (duration, media_time) = if version == 1 { (r.u64()?, r.u64()? as i64) } else { (r.u32()? as u64, r.u32()? as i32 as i64) };
            r.skip(4)?;
            if media_time == -1 {
                empty_units += duration;
            } else {
                media_start = media_time;
                break;
            }
        }
    }
    let mdia = need(trak, b"mdia", "trak has no mdia")?;
    let mdhd = need(mdia, b"mdhd", "mdia has no mdhd")?;
    let mut r = Reader::new(mdhd);
    let version = r.u8()?;
    r.skip(3)?;
    r.skip(if version == 1 { 16 } else { 8 })?;
    let timescale = r.u32()?;
    if timescale == 0 {
        return Err(Error("track timescale is zero"));
    }
    let hdlr = need(mdia, b"hdlr", "mdia has no hdlr")?;
    let mut r = Reader::new(hdlr);
    r.skip(8)?;
    let handler = r.bytes(4)?;
    let kind = match handler {
        b"vide" => TrackKind::Video,
        b"soun" => TrackKind::Audio,
        _ => return Err(Error("track is neither video nor audio")),
    };
    let minf = need(mdia, b"minf", "mdia has no minf")?;
    let stbl = need(minf, b"stbl", "minf has no stbl")?;
    let stsd = need(stbl, b"stsd", "stbl has no stsd")?;
    let mut r = Reader::new(stsd);
    r.skip(4)?;
    if r.u32()? == 0 {
        return Err(Error("stsd has no sample entry"));
    }
    let (entry, body) = r.child()?.ok_or(Error("stsd has no sample entry"))?;
    let mut track = Track {
        id,
        kind,
        codec: Codec::H264,
        timescale,
        width: 0,
        height: 0,
        channels: 0,
        sample_rate: 0,
        config: Vec::new(),
        default_duration: 0,
        default_size: 0,
        default_flags: 0,
        shift: (if movie_timescale == 0 { 0.0 } else { empty_units as f64 / movie_timescale as f64 }) - media_start as f64 / timescale as f64,
        ignored: false,
    };
    match &entry {
        b"avc1" | b"avc3" => {
            if kind != TrackKind::Video {
                return Err(Error("video sample entry in an audio track"));
            }
            let mut r = Reader::new(body);
            r.skip(24)?;
            track.width = r.u16()? as u32;
            track.height = r.u16()? as u32;
            r.skip(50)?;
            track.config = need(&body[78..], b"avcC", "avc1 has no avcC")?.to_vec();
        }
        b"mp4a" => {
            if kind != TrackKind::Audio {
                return Err(Error("audio sample entry in a video track"));
            }
            let mut r = Reader::new(body);
            r.skip(8)?;
            let version = r.u16()?;
            r.skip(6)?;
            track.channels = r.u16()? as u32;
            r.skip(6)?;
            track.sample_rate = r.u32()? >> 16;
            let extra = match version {
                0 => 0,
                1 => 16,
                _ => return Err(Error("sound sample entry version is not 0 or 1")),
            };
            r.skip(extra)?;
            let esds = need(&body[r.at..], b"esds", "mp4a has no esds")?;
            let (object_type, config) = parse_esds(esds)?;
            if object_type != 0x40 && object_type != 0x67 {
                return Err(Error("mp4a object type is not AAC"));
            }
            track.codec = Codec::Aac;
            track.config = config;
        }
        _ => return Err(Error("sample entry is not a codec the engine decodes")),
    }
    Ok(track)
}

/// The movie of a file, read for playing the file itself: the tracks
/// that can be played (the first video and the first audio track the
/// engine decodes), each with its sample table box, and the rest as
/// ignored tracks.
pub(crate) struct Movie<'a> {
    /// Seconds, when the movie or its `mehd` gives one.
    pub duration: Option<f64>,
    /// The file is fragmented: the samples are in `moof` boxes.
    pub fragmented: bool,
    /// Every track; the played ones are not `ignored`.
    pub tracks: Vec<Track>,
    /// The `stbl` payload of each played track, by track id.
    pub tables: Vec<(u32, &'a [u8])>,
}

/// The id of a `trak`, whatever it carries.
fn trak_id(trak: &[u8]) -> Result<u32> {
    let tkhd = need(trak, b"tkhd", "trak has no tkhd")?;
    let mut r = Reader::new(tkhd);
    let version = r.u8()?;
    r.skip(3)?;
    r.skip(if version == 1 { 16 } else { 8 })?;
    r.u32()
}

/// Read a file's `moov` payload. Unlike an initialization segment of
/// Media Source Extensions, a file may carry tracks nothing here plays;
/// it is refused only when no track of it can be played.
pub(crate) fn parse_movie(moov: &[u8]) -> Result<Movie<'_>> {
    let mvhd = need(moov, b"mvhd", "moov has no mvhd")?;
    let mut r = Reader::new(mvhd);
    let version = r.u8()?;
    r.skip(3)?;
    let (timescale, movie_duration) = if version == 1 {
        r.skip(16)?;
        (r.u32()?, r.u64()?)
    } else {
        r.skip(8)?;
        let t = r.u32()?;
        let d = r.u32()?;
        (t, if d == u32::MAX { u64::MAX } else { d as u64 })
    };
    let mut tracks: Vec<Track> = Vec::new();
    let mut tables = Vec::new();
    let mut fragmented = false;
    let mut fragment_duration = None;
    let mut defaults: HashMap<u32, (u32, u32, u32)> = HashMap::new();
    let mut r = Reader::new(moov);
    while let Some((kind, body)) = r.child()? {
        match &kind {
            b"trak" => {
                let Ok(id) = trak_id(body) else { continue };
                let played = parse_trak(body, timescale).ok().filter(|t| !tracks.iter().any(|o| !o.ignored && o.kind == t.kind));
                match played {
                    Some(track) => {
                        let stbl = find(body, b"mdia")?.map(|m| find(m, b"minf")).transpose()?.flatten().map(|m| find(m, b"stbl")).transpose()?.flatten();
                        if let Some(stbl) = stbl {
                            tables.push((track.id, stbl));
                        }
                        tracks.push(track);
                    }
                    None => tracks.push(Track {
                        id,
                        kind: TrackKind::Video,
                        codec: Codec::H264,
                        timescale: 1,
                        width: 0,
                        height: 0,
                        channels: 0,
                        sample_rate: 0,
                        config: Vec::new(),
                        default_duration: 0,
                        default_size: 0,
                        default_flags: 0,
                        shift: 0.0,
                        ignored: true,
                    }),
                }
            }
            b"mvex" => {
                fragmented = true;
                let mut m = Reader::new(body);
                while let Some((k, b)) = m.child()? {
                    let mut f = Reader::new(b);
                    match &k {
                        b"mehd" => {
                            let version = f.u8()?;
                            f.skip(3)?;
                            fragment_duration = Some(if version == 1 { f.u64()? } else { f.u32()? as u64 });
                        }
                        b"trex" => {
                            f.skip(4)?;
                            let id = f.u32()?;
                            f.skip(4)?;
                            defaults.insert(id, (f.u32()?, f.u32()?, f.u32()?));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if tracks.iter().all(|t| t.ignored) {
        return Err(Error("the file has no track the engine plays"));
    }
    for track in &mut tracks {
        if let Some(&(duration, size, flags)) = defaults.get(&track.id) {
            track.default_duration = duration;
            track.default_size = size;
            track.default_flags = flags;
        }
    }
    let units = fragment_duration.unwrap_or(movie_duration);
    let duration = (timescale != 0 && units != 0 && units != u64::MAX).then(|| units as f64 / timescale as f64);
    Ok(Movie { duration, fragmented, tracks, tables })
}

fn parse_moov(moov: &[u8]) -> Result<InitSegment> {
    let mvhd = need(moov, b"mvhd", "moov has no mvhd")?;
    let mut r = Reader::new(mvhd);
    let version = r.u8()?;
    r.skip(3)?;
    let (timescale, movie_duration) = if version == 1 {
        r.skip(16)?;
        (r.u32()?, r.u64()?)
    } else {
        r.skip(8)?;
        let t = r.u32()?;
        let d = r.u32()?;
        (t, if d == u32::MAX { u64::MAX } else { d as u64 })
    };
    let mut tracks = Vec::new();
    let mut fragment_duration = None;
    let mut defaults: HashMap<u32, (u32, u32, u32)> = HashMap::new();
    let mut r = Reader::new(moov);
    while let Some((kind, body)) = r.child()? {
        match &kind {
            b"trak" => tracks.push(parse_trak(body, timescale)?),
            b"mvex" => {
                let mut m = Reader::new(body);
                while let Some((k, b)) = m.child()? {
                    let mut f = Reader::new(b);
                    match &k {
                        b"mehd" => {
                            let version = f.u8()?;
                            f.skip(3)?;
                            fragment_duration = Some(if version == 1 { f.u64()? } else { f.u32()? as u64 });
                        }
                        b"trex" => {
                            f.skip(4)?;
                            let id = f.u32()?;
                            f.skip(4)?;
                            defaults.insert(id, (f.u32()?, f.u32()?, f.u32()?));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if tracks.is_empty() {
        return Err(Error("moov has no track"));
    }
    for track in &mut tracks {
        if let Some(&(duration, size, flags)) = defaults.get(&track.id) {
            track.default_duration = duration;
            track.default_size = size;
            track.default_flags = flags;
        }
    }
    let units = fragment_duration.unwrap_or(movie_duration);
    let duration = (timescale != 0 && units != 0 && units != u64::MAX).then(|| units as f64 / timescale as f64);
    Ok(InitSegment { tracks, duration })
}

/// A sample of a `moof`, its data still to come: where its bytes are,
/// counted from the first byte of the `moof` box.
pub(crate) struct Pending {
    pub(crate) track: u32,
    pub(crate) pts: f64,
    pub(crate) dts: f64,
    pub(crate) duration: f64,
    pub(crate) keyframe: bool,
    pub(crate) offset: u64,
    pub(crate) size: u32,
}

/// The byte stream parser of one `SourceBuffer`.
#[derive(Debug, Default)]
pub struct Parser {
    buffer: Vec<u8>,
    tracks: Vec<Track>,
    /// Where each track's next fragment starts when it has no `tfdt`.
    next_dts: HashMap<u32, u64>,
}

/// The size and type of the box at the start of `data`, when its header
/// is all there: (header size, box size, type).
pub(crate) fn box_header(data: &[u8]) -> Result<Option<(usize, u64, [u8; 4])>> {
    if data.len() < 8 {
        return Ok(None);
    }
    let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as u64;
    let kind = [data[4], data[5], data[6], data[7]];
    if size == 1 {
        if data.len() < 16 {
            return Ok(None);
        }
        let mut a = [0u8; 8];
        a.copy_from_slice(&data[8..16]);
        let size = u64::from_be_bytes(a);
        if size < 16 {
            return Err(Error("box size is smaller than its header"));
        }
        return Ok(Some((16, size, kind)));
    }
    if size == 0 {
        return Err(Error("a box that runs to the end of the file is not a segment"));
    }
    if size < 8 {
        return Err(Error("box size is smaller than its header"));
    }
    Ok(Some((8, size, kind)))
}

impl Parser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop a partly received box (`SourceBuffer.abort()`, the reset
    /// parser state algorithm). The tracks of the last initialization
    /// segment stay.
    pub fn reset(&mut self) {
        self.buffer.clear();
    }

    /// True while a box has started and not ended.
    pub fn mid_segment(&self) -> bool {
        !self.buffer.is_empty()
    }

    /// Give the parser more of the stream; what completed comes back.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Event>> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        let mut at = 0usize;
        while let Some((head, size, kind)) = box_header(&self.buffer[at..])? {
            let left = (self.buffer.len() - at) as u64;
            match &kind {
                b"moof" => {
                    if left < size {
                        break;
                    }
                    let moof_len = size as usize;
                    // The `mdat` that follows carries the samples.
                    let Some((_, mdat_size, mdat_kind)) = box_header(&self.buffer[at + moof_len..])? else { break };
                    if &mdat_kind != b"mdat" {
                        return Err(Error("moof is not followed by its mdat"));
                    }
                    if left < size + mdat_size {
                        break;
                    }
                    let total = moof_len + mdat_size as usize;
                    let segment = &self.buffer[at..at + total];
                    let pending = parse_moof(&segment[head..moof_len], &self.tracks, &mut self.next_dts, None)?;
                    let mut samples = Vec::with_capacity(pending.len());
                    for p in pending {
                        let end = p.offset.checked_add(p.size as u64).ok_or(Error("sample offset overflows"))?;
                        if p.offset < moof_len as u64 || end > total as u64 {
                            return Err(Error("sample data is outside the segment's mdat"));
                        }
                        samples.push(Sample {
                            track: p.track,
                            pts: p.pts,
                            dts: p.dts,
                            duration: p.duration,
                            keyframe: p.keyframe,
                            data: segment[p.offset as usize..end as usize].to_vec(),
                        });
                    }
                    events.push(Event::Samples(samples));
                    at += total;
                }
                b"moov" => {
                    if left < size {
                        break;
                    }
                    let init = parse_moov(&self.buffer[at + head..at + size as usize])?;
                    self.tracks = init.tracks.clone();
                    self.next_dts.clear();
                    events.push(Event::Init(init));
                    at += size as usize;
                }
                b"mdat" => {
                    if self.tracks.is_empty() {
                        return Err(Error("media data before an initialization segment"));
                    }
                    return Err(Error("mdat without a moof before it"));
                }
                _ => {
                    // `ftyp`, `styp`, `sidx`, `free`, `emsg`, `prft` and
                    // boxes this parser has no use for.
                    if left < size {
                        break;
                    }
                    at += size as usize;
                }
            }
        }
        self.buffer.drain(..at);
        Ok(events)
    }
}

/// The samples a `moof` payload describes. `moof_at`: where the `moof`
/// box is in the file being read, when a file is (a track fragment may
/// then place its data by file offset).
pub(crate) fn parse_moof(moof: &[u8], tracks: &[Track], next_dts: &mut HashMap<u32, u64>, moof_at: Option<u64>) -> Result<Vec<Pending>> {
    if tracks.is_empty() {
        return Err(Error("media segment before an initialization segment"));
    }
    let mut out = Vec::new();
    // Where a track fragment's data starts when it says nothing: the
    // `moof` for the first, the end of the one before for the others.
    let mut after_previous: u64 = 0;
    let mut r = Reader::new(moof);
    while let Some((kind, traf)) = r.child()? {
        if &kind != b"traf" {
            continue;
        }
        let tfhd = need(traf, b"tfhd", "traf has no tfhd")?;
        let mut f = Reader::new(tfhd);
        let flags = f.u32()? & 0x00FF_FFFF;
        let id = f.u32()?;
        let track = tracks.iter().find(|t| t.id == id).ok_or(Error("traf names a track the initialization segment does not have"))?;
        // A base data offset counts from the start of the file: taken
        // from where the `moof` is, when that is known.
        let mut base = if flags & 0x1 != 0 {
            let given = f.u64()?;
            Some(match moof_at {
                Some(moof_at) => given.checked_sub(moof_at).ok_or(Error("track fragment data is before its moof"))?,
                None => given,
            })
        } else {
            None
        };
        if flags & 0x2 != 0 {
            f.skip(4)?;
        }
        let default_duration = if flags & 0x8 != 0 { f.u32()? } else { track.default_duration };
        let default_size = if flags & 0x10 != 0 { f.u32()? } else { track.default_size };
        let default_flags = if flags & 0x20 != 0 { f.u32()? } else { track.default_flags };
        if base.is_none() {
            base = Some(if flags & 0x20000 != 0 { 0 } else { after_previous });
        }
        let base = base.unwrap_or(0);
        let mut dts = match find(traf, b"tfdt")? {
            Some(tfdt) => {
                let mut f = Reader::new(tfdt);
                let version = f.u8()?;
                f.skip(3)?;
                if version == 1 { f.u64()? } else { f.u32()? as u64 }
            }
            None => next_dts.get(&id).copied().unwrap_or(0),
        };
        let scale = track.timescale as f64;
        let mut data_at = base;
        let mut t = Reader::new(traf);
        while let Some((k, trun)) = t.child()? {
            if &k != b"trun" {
                continue;
            }
            let mut f = Reader::new(trun);
            let word = f.u32()?;
            let (version, flags) = ((word >> 24) as u8, word & 0x00FF_FFFF);
            let count = f.u32()?;
            if flags & 0x1 != 0 {
                let offset = f.u32()? as i32 as i64;
                data_at = (base as i64).checked_add(offset).filter(|v| *v >= 0).ok_or(Error("trun data offset is before the segment"))? as u64;
            }
            let first_flags = if flags & 0x4 != 0 { Some(f.u32()?) } else { None };
            let fields = [0x100u32, 0x200, 0x400, 0x800].iter().filter(|bit| flags & **bit != 0).count();
            if (f.left() / 4) < (count as usize).saturating_mul(fields) {
                return Err(Error("trun is shorter than its sample count"));
            }
            for index in 0..count {
                let duration = if flags & 0x100 != 0 { f.u32()? } else { default_duration };
                let size = if flags & 0x200 != 0 { f.u32()? } else { default_size };
                let sample_flags = if flags & 0x400 != 0 {
                    f.u32()?
                } else if index == 0 {
                    first_flags.unwrap_or(default_flags)
                } else {
                    default_flags
                };
                let offset = if flags & 0x800 != 0 {
                    let raw = f.u32()?;
                    if version == 0 { raw as i64 } else { raw as i32 as i64 }
                } else {
                    0
                };
                if !track.ignored {
                    out.push(Pending {
                        track: id,
                        pts: (dts as i64 + offset) as f64 / scale + track.shift,
                        dts: dts as f64 / scale,
                        duration: duration as f64 / scale,
                        // `sample_is_non_sync_sample` is bit 16.
                        keyframe: sample_flags & 0x0001_0000 == 0,
                        offset: data_at,
                        size,
                    });
                }
                data_at += size as u64;
                dts += duration as u64;
            }
        }
        next_dts.insert(id, dts);
        after_previous = data_at;
    }
    Ok(out)
}

/// Builders of small streams for tests, here and in the crates above.
pub mod testing {
    /// A box of `kind` around `body`.
    pub fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut b = ((version as u32) << 24 | flags).to_be_bytes().to_vec();
        b.extend_from_slice(body);
        boxed(kind, &b)
    }

    /// `tables`: the sample table boxes that follow `stsd` in `stbl`.
    fn trak(id: u32, video: bool, timescale: u32, edit: Option<u32>, tables: &[u8]) -> Vec<u8> {
        let mut tkhd = vec![0u8; 8];
        tkhd.extend_from_slice(&id.to_be_bytes());
        tkhd.extend_from_slice(&[0u8; 68]);
        let mut mdhd = vec![0u8; 8];
        mdhd.extend_from_slice(&timescale.to_be_bytes());
        mdhd.extend_from_slice(&[0u8; 8]);
        let mut hdlr = vec![0u8; 4];
        hdlr.extend_from_slice(if video { b"vide" } else { b"soun" });
        hdlr.extend_from_slice(&[0u8; 13]);
        let entry = if video {
            let mut e = vec![0u8; 24];
            e.extend_from_slice(&640u16.to_be_bytes());
            e.extend_from_slice(&360u16.to_be_bytes());
            e.extend_from_slice(&[0u8; 50]);
            e.extend_from_slice(&boxed(b"avcC", &[1, 0x64, 0, 0x1E, 0xFF, 0xE0, 0]));
            boxed(b"avc1", &e)
        } else {
            let mut e = vec![0u8; 16];
            e.extend_from_slice(&2u16.to_be_bytes());
            e.extend_from_slice(&[0u8; 6]);
            e.extend_from_slice(&(44100u32 << 16).to_be_bytes());
            // ES descriptor, decoder configuration (AAC), AudioSpecificConfig.
            let esds = [0u8, 0, 0, 0, 0x03, 25, 0, 1, 0, 0x04, 17, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x05, 2, 0x12, 0x10, 0x06, 1, 2];
            e.extend_from_slice(&boxed(b"esds", &esds));
            boxed(b"mp4a", &e)
        };
        let mut stsd = vec![0u8, 0, 0, 1];
        stsd.extend_from_slice(&entry);
        let mut stbl = full(b"stsd", 0, 0, &stsd);
        stbl.extend_from_slice(tables);
        let stbl = boxed(b"stbl", &stbl);
        let minf = boxed(b"minf", &stbl);
        let mut mdia = full(b"mdhd", 0, 0, &mdhd);
        mdia.extend_from_slice(&full(b"hdlr", 0, 0, &hdlr));
        mdia.extend_from_slice(&minf);
        let mut body = full(b"tkhd", 0, 3, &tkhd);
        if let Some(media_time) = edit {
            // One edit: the whole track from `media_time`, at rate 1.
            let mut elst = vec![0u8, 0, 0, 1, 0, 0, 0, 0];
            elst.extend_from_slice(&media_time.to_be_bytes());
            elst.extend_from_slice(&[0, 1, 0, 0]);
            body.extend_from_slice(&boxed(b"edts", &full(b"elst", 0, 0, &elst)));
        }
        body.extend_from_slice(&boxed(b"mdia", &mdia));
        boxed(b"trak", &body)
    }

    /// An initialization segment: `ftyp` and a `moov` of the given
    /// tracks, each (id, video?, timescale), the movie `seconds` long
    /// (0: no duration).
    pub fn init_segment(tracks: &[(u32, bool, u32)], seconds: u32) -> Vec<u8> {
        init_segment_edited(tracks, seconds, None)
    }

    /// [`init_segment`] whose tracks each carry an edit list of one
    /// edit starting at `media_time` (in the track's units).
    pub fn init_segment_edited(tracks: &[(u32, bool, u32)], seconds: u32, media_time: Option<u32>) -> Vec<u8> {
        let mut mvhd = vec![0u8; 8];
        mvhd.extend_from_slice(&1000u32.to_be_bytes());
        mvhd.extend_from_slice(&(seconds * 1000).to_be_bytes());
        mvhd.extend_from_slice(&[0u8; 80]);
        let mut moov = full(b"mvhd", 0, 0, &mvhd);
        let mut mvex = Vec::new();
        for &(id, video, timescale) in tracks {
            moov.extend_from_slice(&trak(id, video, timescale, media_time, &[]));
            let mut trex = id.to_be_bytes().to_vec();
            trex.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            mvex.extend_from_slice(&full(b"trex", 0, 0, &trex));
        }
        moov.extend_from_slice(&boxed(b"mvex", &mvex));
        let mut out = boxed(b"ftyp", b"iso5\0\0\0\0iso5dash");
        out.extend_from_slice(&boxed(b"moov", &moov));
        out
    }

    /// One track of a [`plain_file`].
    #[derive(Debug, Clone)]
    pub struct PlainTrack {
        pub id: u32,
        pub video: bool,
        pub timescale: u32,
        /// (duration, composition offset, keyframe?, size in bytes) of
        /// each frame, in decode order.
        pub frames: Vec<(u32, i32, bool, u32)>,
    }

    /// The data [`plain_file`] gives frame `n` of track `id`.
    pub fn plain_frame(id: u32, n: usize, size: u32) -> Vec<u8> {
        let mut data = vec![n as u8; size as usize];
        if let Some(first) = data.first_mut() {
            *first = id as u8;
        }
        data
    }

    /// An ordinary (not fragmented) MP4 file: `ftyp`, a `moov` whose
    /// tracks carry sample tables, and one `mdat`; the `moov` before
    /// the `mdat` or after it. Each track's frames are in chunks of
    /// `per_chunk`, the tracks' chunks taking turns.
    pub fn plain_file(tracks: &[PlainTrack], per_chunk: usize, moov_first: bool) -> Vec<u8> {
        let per_chunk = per_chunk.max(1);
        let ftyp = boxed(b"ftyp", b"isom\0\0\x02\0isomiso2mp41");
        // The chunks in file order: (track index, first frame, count).
        let rounds = tracks.iter().map(|t| t.frames.len().div_ceil(per_chunk)).max().unwrap_or(0);
        let mut chunks = Vec::new();
        for round in 0..rounds {
            for (index, track) in tracks.iter().enumerate() {
                let first = round * per_chunk;
                if first < track.frames.len() {
                    chunks.push((index, first, per_chunk.min(track.frames.len() - first)));
                }
            }
        }
        let build = |base: u64| -> (Vec<u8>, Vec<u8>) {
            let mut data = Vec::new();
            let mut offsets: Vec<Vec<u64>> = vec![Vec::new(); tracks.len()];
            for &(index, first, count) in &chunks {
                offsets[index].push(base + data.len() as u64);
                for n in first..first + count {
                    data.extend_from_slice(&plain_frame(tracks[index].id, n, tracks[index].frames[n].3));
                }
            }
            let longest = tracks.iter().map(|t| t.frames.iter().map(|f| f.0 as u64).sum::<u64>() * 1000 / t.timescale.max(1) as u64).max().unwrap_or(0);
            let mut mvhd = vec![0u8; 8];
            mvhd.extend_from_slice(&1000u32.to_be_bytes());
            mvhd.extend_from_slice(&(longest as u32).to_be_bytes());
            mvhd.extend_from_slice(&[0u8; 80]);
            let mut moov = full(b"mvhd", 0, 0, &mvhd);
            for (index, track) in tracks.iter().enumerate() {
                let count = track.frames.len() as u32;
                let mut stts = count.to_be_bytes().to_vec();
                let mut ctts = count.to_be_bytes().to_vec();
                let mut stsz = 0u32.to_be_bytes().to_vec();
                stsz.extend_from_slice(&count.to_be_bytes());
                let mut sync = Vec::new();
                for (n, &(duration, offset, key, size)) in track.frames.iter().enumerate() {
                    stts.extend_from_slice(&1u32.to_be_bytes());
                    stts.extend_from_slice(&duration.to_be_bytes());
                    ctts.extend_from_slice(&1u32.to_be_bytes());
                    ctts.extend_from_slice(&offset.to_be_bytes());
                    stsz.extend_from_slice(&size.to_be_bytes());
                    if key {
                        sync.extend_from_slice(&(n as u32 + 1).to_be_bytes());
                    }
                }
                let chunk_count = offsets[index].len() as u32;
                let last = track.frames.len() - (chunk_count as usize).saturating_sub(1) * per_chunk;
                let mut stsc = Vec::new();
                let mut runs = 0u32;
                if chunk_count > 1 || last == per_chunk {
                    stsc.extend_from_slice(&1u32.to_be_bytes());
                    stsc.extend_from_slice(&(per_chunk as u32).to_be_bytes());
                    stsc.extend_from_slice(&1u32.to_be_bytes());
                    runs += 1;
                }
                if chunk_count > 0 && last != per_chunk {
                    stsc.extend_from_slice(&chunk_count.to_be_bytes());
                    stsc.extend_from_slice(&(last as u32).to_be_bytes());
                    stsc.extend_from_slice(&1u32.to_be_bytes());
                    runs += 1;
                }
                let mut stsc_body = runs.to_be_bytes().to_vec();
                stsc_body.extend_from_slice(&stsc);
                let mut co64 = chunk_count.to_be_bytes().to_vec();
                for offset in &offsets[index] {
                    co64.extend_from_slice(&offset.to_be_bytes());
                }
                let mut tables = full(b"stts", 0, 0, &stts);
                tables.extend_from_slice(&full(b"ctts", 1, 0, &ctts));
                tables.extend_from_slice(&full(b"stsc", 0, 0, &stsc_body));
                tables.extend_from_slice(&full(b"stsz", 0, 0, &stsz));
                tables.extend_from_slice(&full(b"co64", 0, 0, &co64));
                if sync.len() / 4 != track.frames.len() {
                    let mut stss = ((sync.len() / 4) as u32).to_be_bytes().to_vec();
                    stss.extend_from_slice(&sync);
                    tables.extend_from_slice(&full(b"stss", 0, 0, &stss));
                }
                moov.extend_from_slice(&trak(track.id, track.video, track.timescale, None, &tables));
            }
            (boxed(b"moov", &moov), boxed(b"mdat", &data))
        };
        let moov_len = build(0).0.len() as u64;
        let base = ftyp.len() as u64 + 8 + if moov_first { moov_len } else { 0 };
        let (moov, mdat) = build(base);
        let mut out = ftyp;
        if moov_first {
            out.extend_from_slice(&moov);
            out.extend_from_slice(&mdat);
        } else {
            out.extend_from_slice(&mdat);
            out.extend_from_slice(&moov);
        }
        out
    }

    /// A media segment of one track: frames of (duration, composition
    /// offset, keyframe?) starting at `start`, in the track's units;
    /// frame `n`'s data is `[n as u8; 4]`.
    pub fn media_segment(track: u32, start: u64, frames: &[(u32, i32, bool)]) -> Vec<u8> {
        segment(track, Some(start), frames)
    }

    /// [`media_segment`] with no `tfdt`: its frames follow the ones of
    /// the fragment before.
    pub fn media_segment_untimed(track: u32, frames: &[(u32, i32, bool)]) -> Vec<u8> {
        segment(track, None, frames)
    }

    fn segment(track: u32, start: Option<u64>, frames: &[(u32, i32, bool)]) -> Vec<u8> {
        let tfhd = full(b"tfhd", 0, 0x20000, &track.to_be_bytes());
        let tfdt = start.map(|start| full(b"tfdt", 1, 0, &start.to_be_bytes())).unwrap_or_default();
        let trun_len = 8 + 4 + 4 + 4 + frames.len() * 16;
        let moof_len = 8 + 16 + tfhd.len() + tfdt.len() + 8 + trun_len;
        let mut trun = (frames.len() as u32).to_be_bytes().to_vec();
        trun.extend_from_slice(&((moof_len + 8) as u32).to_be_bytes());
        for &(duration, offset, key) in frames {
            trun.extend_from_slice(&duration.to_be_bytes());
            trun.extend_from_slice(&4u32.to_be_bytes());
            trun.extend_from_slice(&(if key { 0x0200_0000u32 } else { 0x0101_0000 }).to_be_bytes());
            trun.extend_from_slice(&offset.to_be_bytes());
        }
        let mut traf = tfhd;
        traf.extend_from_slice(&tfdt);
        traf.extend_from_slice(&full(b"trun", 1, 0xF01, &trun));
        let mut moof = full(b"mfhd", 0, 0, &[0, 0, 0, 1]);
        moof.extend_from_slice(&boxed(b"traf", &traf));
        let mut out = boxed(b"moof", &moof);
        debug_assert_eq!(out.len(), moof_len);
        let mut data = Vec::new();
        for n in 0..frames.len() {
            data.extend_from_slice(&[n as u8; 4]);
        }
        out.extend_from_slice(&boxed(b"mdat", &data));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn init_segment_tracks() {
        let mut p = Parser::new();
        let events = p.push(&init_segment(&[(1, true, 90000), (2, false, 44100)], 60)).expect("init");
        let [Event::Init(init)] = events.as_slice() else { panic!("{events:?}") };
        assert_eq!(init.duration, Some(60.0));
        assert_eq!(init.tracks.len(), 2);
        let v = &init.tracks[0];
        assert_eq!((v.id, v.kind, v.codec, v.timescale, v.width, v.height), (1, TrackKind::Video, Codec::H264, 90000, 640, 360));
        assert_eq!(v.config, [1, 0x64, 0, 0x1E, 0xFF, 0xE0, 0]);
        let a = &init.tracks[1];
        assert_eq!((a.id, a.kind, a.codec, a.channels, a.sample_rate), (2, TrackKind::Audio, Codec::Aac, 2, 44100));
        assert_eq!(a.config, [0x12, 0x10]);
        assert!(!p.mid_segment());
    }

    #[test]
    fn media_segment_in_pieces() {
        let mut p = Parser::new();
        p.push(&init_segment(&[(1, true, 1000)], 0)).expect("init");
        // I, P (shown third), B (shown second): decode order 0, 40, 80.
        let segment = media_segment(1, 2000, &[(40, 0, true), (40, 40, false), (40, -40, false)]);
        let mut events = Vec::new();
        for piece in segment.chunks(7) {
            assert!(events.is_empty());
            events = p.push(piece).expect("piece");
        }
        let [Event::Samples(samples)] = events.as_slice() else { panic!("{events:?}") };
        let got: Vec<_> = samples.iter().map(|s| (s.dts, s.pts, s.duration, s.keyframe, s.data.clone())).collect();
        assert_eq!(got, [(2.0, 2.0, 0.04, true, vec![0; 4]), (2.04, 2.08, 0.04, false, vec![1; 4]), (2.08, 2.04, 0.04, false, vec![2; 4])]);
        assert!(!p.mid_segment());
    }

    /// An edit list that starts the presentation one frame into the
    /// media (what an encoder writes for a stream with reordered
    /// frames) puts the first shown frame at zero.
    #[test]
    fn edit_list_shifts_presentation_times() {
        let mut p = Parser::new();
        p.push(&init_segment_edited(&[(1, true, 1000)], 0, Some(40))).expect("init");
        let events = p.push(&media_segment(1, 0, &[(40, 40, true), (40, 80, false), (40, 0, false)])).expect("segment");
        let [Event::Samples(samples)] = events.as_slice() else { panic!("{events:?}") };
        let got: Vec<_> = samples.iter().map(|s| ((s.dts * 1000.0).round(), (s.pts * 1000.0).round())).collect();
        assert_eq!(got, [(0.0, 0.0), (40.0, 80.0), (80.0, 40.0)]);
    }

    #[test]
    fn errors() {
        // A media segment with no initialization segment before it.
        let mut p = Parser::new();
        assert!(p.push(&media_segment(1, 0, &[(40, 0, true)])).is_err());
        // A codec the engine has no decoder for.
        let mut p = Parser::new();
        let mut init = init_segment(&[(1, true, 1000)], 0);
        let at = init.windows(4).position(|w| w == b"avc1").expect("avc1");
        init[at..at + 4].copy_from_slice(b"hev1");
        assert!(p.push(&init).is_err());
        // A box smaller than its own header.
        let mut p = Parser::new();
        assert!(p.push(&[0, 0, 0, 4, b'f', b'r', b'e', b'e']).is_err());
        // A track the initialization segment does not have.
        let mut p = Parser::new();
        p.push(&init_segment(&[(1, true, 1000)], 0)).expect("init");
        assert!(p.push(&media_segment(9, 0, &[(40, 0, true)])).is_err());
        // Reset drops a partial box.
        let mut p = Parser::new();
        p.push(&init_segment(&[(1, true, 1000)], 0)).expect("init");
        let segment = media_segment(1, 0, &[(40, 0, true)]);
        p.push(&segment[..20]).expect("part");
        assert!(p.mid_segment());
        p.reset();
        assert!(!p.mid_segment());
        assert_eq!(p.push(&segment).expect("whole").len(), 1);
    }
}
