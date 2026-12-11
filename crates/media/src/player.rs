//! Playing what source buffers hold: a worker thread decodes video and
//! audio ahead of the playback position, the audio device plays the
//! sound, and whoever draws asks for the picture of the moment.
//!
//! The clock: with sound playing at normal speed, the position is how
//! much sound the device has taken, so the picture follows the sound.
//! Without sound (no audio track, no device, or a playback rate that is
//! not 1) it is the wall clock.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rust_h264::decoder::OrderedDecoder;
use rust_h264::nal::{parse_avcc, parse_avcc_config};
use rusty_aac::AacDecoder;

use crate::audio::{self, SharedAudio};
use crate::buffer::{Frame, TrackConfig, TrackReader};
use crate::mp4::TrackKind;

/// A decoded picture, ready to draw: straight RGBA, 8 bits a channel.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
    /// When it is shown, in seconds.
    pub pts: f64,
}

/// Decoded pictures kept ahead of the position.
const VIDEO_AHEAD: usize = 6;
/// Seconds of sound kept queued at the device.
const AUDIO_AHEAD: f64 = 0.4;

#[derive(Debug)]
struct State {
    readers: Vec<TrackReader>,
    playing: bool,
    rate: f64,
    /// The wall clock: the position at `since`, or the position held.
    base: f64,
    since: Option<Instant>,
    /// A position the worker has to start decoding at.
    seek: Option<f64>,
    /// Counts seeks, so what was decoded for an older one is dropped.
    epoch: u64,
    video: VecDeque<Arc<VideoFrame>>,
    shown: Option<Arc<VideoFrame>>,
    /// `shown` changed since it was last taken.
    changed: bool,
    /// A seek's picture has not been shown yet.
    awaiting: bool,
    /// The worker found no frame to decode where it is: no picture is
    /// coming until more is buffered (`Player::poke`) or a seek.
    starved: bool,
    /// The stream is complete: what a decoder holds back is let out.
    ended: bool,
    quit: bool,
    /// The media time of the first sample queued since the last seek.
    audio_start: f64,
    /// The open device's rate and channel count.
    device: Option<(u32, usize)>,
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    audio: SharedAudio,
}

fn locked(shared: &Shared) -> MutexGuard<'_, State> {
    shared.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// True when the device's progress is the clock.
fn by_sound(state: &State) -> bool {
    state.device.is_some() && state.rate == 1.0
}

fn time(state: &State, audio: &SharedAudio) -> f64 {
    if let (true, Some((rate, _))) = (by_sound(state), state.device) {
        return state.audio_start + audio::locked(audio).played as f64 / rate as f64;
    }
    match state.since {
        Some(since) => state.base + since.elapsed().as_secs_f64() * state.rate.max(0.0),
        None => state.base,
    }
}

fn seek_locked(state: &mut State, audio: &SharedAudio, position: f64) {
    state.base = position;
    state.since = state.playing.then(Instant::now);
    state.seek = Some(position);
    state.epoch += 1;
    state.video.clear();
    state.awaiting = true;
    state.starved = false;
    state.audio_start = position;
    let mut a = audio::locked(audio);
    a.samples.clear();
    a.played = 0;
    a.free_run = false;
}

/// A player of the track buffers it was given.
#[derive(Debug)]
pub struct Player {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl Default for Player {
    fn default() -> Self {
        Self::new()
    }
}

impl Player {
    /// A paused player at position zero with no tracks.
    pub fn new() -> Self {
        let audio = SharedAudio::default();
        audio::locked(&audio).volume = 1.0;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                readers: Vec::new(),
                playing: false,
                rate: 1.0,
                base: 0.0,
                since: None,
                seek: Some(0.0),
                epoch: 0,
                video: VecDeque::new(),
                shown: None,
                changed: false,
                awaiting: true,
                starved: false,
                ended: false,
                quit: false,
                audio_start: 0.0,
                device: None,
            }),
            wake: Condvar::new(),
            audio,
        });
        let for_worker = shared.clone();
        let worker = std::thread::Builder::new().name("media-decode".into()).spawn(move || run(&for_worker)).ok();
        Self { shared, worker }
    }

    /// The track buffers to play from (they change as source buffers
    /// become active or are removed).
    pub fn set_readers(&self, readers: Vec<TrackReader>) {
        let mut state = locked(&self.shared);
        let position = time(&state, &self.shared.audio);
        state.readers = readers;
        seek_locked(&mut state, &self.shared.audio, position);
        self.shared.wake.notify_all();
    }

    /// Start the clock at `position`.
    pub fn play(&self, position: f64) {
        let mut state = locked(&self.shared);
        if (time(&state, &self.shared.audio) - position).abs() > 0.05 {
            seek_locked(&mut state, &self.shared.audio, position);
        }
        state.base = time(&state, &self.shared.audio);
        state.since = Some(Instant::now());
        state.playing = true;
        audio::locked(&self.shared.audio).playing = by_sound(&state);
        self.shared.wake.notify_all();
    }

    /// Hold the clock; the position it stopped at.
    pub fn pause(&self) -> f64 {
        let mut state = locked(&self.shared);
        let position = time(&state, &self.shared.audio);
        state.playing = false;
        state.base = position;
        state.since = None;
        audio::locked(&self.shared.audio).playing = false;
        position
    }

    /// Move to `position`: decoding restarts there, and its picture is
    /// shown even while paused.
    pub fn seek(&self, position: f64) {
        let mut state = locked(&self.shared);
        seek_locked(&mut state, &self.shared.audio, position);
        self.shared.wake.notify_all();
    }

    /// The playback position, in seconds.
    pub fn time(&self) -> f64 {
        time(&locked(&self.shared), &self.shared.audio)
    }

    /// The playback rate. Sound plays at rate 1 only.
    pub fn set_rate(&self, rate: f64) {
        let mut state = locked(&self.shared);
        let position = time(&state, &self.shared.audio);
        state.rate = rate;
        seek_locked(&mut state, &self.shared.audio, position);
        audio::locked(&self.shared.audio).playing = state.playing && by_sound(&state);
        self.shared.wake.notify_all();
    }

    /// The volume, 0 to 1 (0 for muted).
    pub fn set_volume(&self, volume: f32) {
        audio::locked(&self.shared.audio).volume = volume.clamp(0.0, 1.0);
    }

    /// More was buffered: the worker looks again for frames to decode.
    pub fn poke(&self) {
        locked(&self.shared).starved = false;
        self.shared.wake.notify_all();
    }

    /// The stream is complete (`endOfStream()`), or is not any more.
    pub fn set_ended(&self, ended: bool) {
        let mut state = locked(&self.shared);
        state.ended = ended;
        // What the decoder holds back comes out now.
        state.starved = false;
        drop(state);
        self.shared.wake.notify_all();
    }

    /// The picture to show now, when it is not the one taken last.
    pub fn take_frame(&self) -> Option<Arc<VideoFrame>> {
        let mut state = locked(&self.shared);
        // Before the track's first picture is due, it stands in.
        let lead = state.readers.iter().find(|r| r.kind == TrackKind::Video).map_or(0.0, TrackReader::lead);
        let now = time(&state, &self.shared.audio).max(lead);
        let mut popped = false;
        while state.video.front().is_some_and(|f| f.pts <= now + 0.001) {
            state.shown = state.video.pop_front();
            state.changed = true;
            popped = true;
        }
        if popped {
            self.shared.wake.notify_all();
        }
        if !state.changed {
            return None;
        }
        state.changed = false;
        state.awaiting = false;
        state.shown.clone()
    }

    /// Whether pictures are coming: someone should keep asking.
    pub fn wants_frames(&self) -> bool {
        let state = locked(&self.shared);
        // A picture is waited for only while one can come: with nothing
        // buffered at the position there is nothing to ask for.
        state.readers.iter().any(|r| r.kind == TrackKind::Video) && (state.playing || state.changed || !state.video.is_empty() && state.awaiting || state.awaiting && !state.starved)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        locked(&self.shared).quit = true;
        audio::locked(&self.shared.audio).playing = false;
        self.shared.wake.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

// ----- the worker -----

struct VideoDecode {
    decoder: OrderedDecoder<(f64, f64)>,
    config: Arc<TrackConfig>,
    length_size: usize,
}

struct AudioDecode {
    decoder: AacDecoder,
    config: Arc<TrackConfig>,
    /// The linear resampler's place between two blocks: the position
    /// of the next output sample in the coming block (-1 is `previous`).
    position: f64,
    previous: [f32; 2],
}

/// One track's place in its buffer.
#[derive(Default)]
struct Cursor {
    /// The decode time of the frame fed last.
    at: Option<f64>,
    /// After a decoder was lost: frames are passed over up to the next
    /// random access point.
    need_key: bool,
    /// The last frame fed did not decode (said once per run of them).
    failing: bool,
    /// Seconds of silence queued since the seek, before the track's
    /// first frame.
    silence: f64,
}

fn run(shared: &Arc<Shared>) {
    let mut video: Option<VideoDecode> = None;
    let mut audio: Option<AudioDecode> = None;
    let (mut video_at, mut audio_at) = (Cursor::default(), Cursor::default());
    let mut target = 0.0;
    let mut epoch = 0;
    let mut output: Option<audio::Output> = None;
    let mut output_failed = false;
    let mut flushed = false;
    loop {
        let (video_reader, audio_reader, need_video, need_audio, position, ended);
        {
            let mut state = locked(shared);
            if state.quit {
                break;
            }
            if let Some(to) = state.seek.take() {
                target = to;
                epoch = state.epoch;
                video = None;
                audio = None;
                video_at = Cursor::default();
                audio_at = Cursor::default();
                flushed = false;
            }
            video_reader = state.readers.iter().find(|r| r.kind == TrackKind::Video).cloned();
            audio_reader = state.readers.iter().find(|r| r.kind == TrackKind::Audio).cloned();
            need_video = video_reader.is_some() && state.video.len() < VIDEO_AHEAD;
            need_audio = match state.device {
                Some((rate, channels)) if audio_reader.is_some() && state.rate == 1.0 => {
                    (audio::locked(&shared.audio).samples.len() as f64) < rate as f64 * channels as f64 * AUDIO_AHEAD
                }
                _ => false,
            };
            position = time(&state, &shared.audio);
            ended = state.ended;
        }
        // The device is opened when there is sound to play.
        if audio_reader.is_some() && output.is_none() && !output_failed {
            match audio::open(shared.audio.clone()) {
                Some(opened) => {
                    let mut state = locked(shared);
                    let position = time(&state, &shared.audio);
                    state.device = Some((opened.rate, opened.channels));
                    seek_locked(&mut state, &shared.audio, position);
                    audio::locked(&shared.audio).playing = state.playing && by_sound(&state);
                    output = Some(opened);
                    continue;
                }
                None => output_failed = true,
            }
        }
        let mut progressed = false;
        if need_audio && let Some(reader) = &audio_reader {
            progressed |= step_audio(shared, reader, &mut audio, &mut audio_at, target, epoch);
        }
        if need_video && let Some(reader) = &video_reader {
            let stepped = step_video(shared, reader, &mut video, &mut video_at, &mut target, epoch, position);
            {
                let mut state = locked(shared);
                if state.epoch == epoch && state.seek.is_none() {
                    state.starved = !stepped;
                }
            }
            if stepped {
                flushed = false;
            } else if ended && !flushed {
                // Nothing more is coming: the pictures the decoder holds
                // back for reordering are let out.
                if let Some(v) = video.as_mut() {
                    let rest = catch_unwind(AssertUnwindSafe(|| v.decoder.flush_with_meta())).unwrap_or_default();
                    push_pictures(shared, rest, target, epoch);
                }
                video = None;
                video_at.need_key = true;
                flushed = true;
            }
            progressed |= stepped;
        }
        if !progressed {
            let state = locked(shared);
            if state.quit {
                break;
            }
            if state.seek.is_none() {
                drop(shared.wake.wait_timeout(state, Duration::from_millis(8)));
            }
        }
    }
    drop(output);
}

/// The next frame to feed a decoder: from the random access point for
/// `target` after a seek, else the one after the last.
fn next_frame(reader: &TrackReader, cursor: &Cursor, target: f64) -> Option<Frame> {
    match cursor.at {
        // (Before the track's first frame, that frame.)
        None => reader.keyframe_for(target.max(reader.lead())),
        Some(at) => reader.next(at),
    }
}

/// Feed the video decoder one frame. False when there was none.
fn step_video(shared: &Arc<Shared>, reader: &TrackReader, video: &mut Option<VideoDecode>, cursor: &mut Cursor, target: &mut f64, epoch: u64, position: f64) -> bool {
    let Some(frame) = next_frame(reader, cursor, *target) else { return false };
    if let Some(at) = cursor.at {
        // What follows is not what came before (frames were removed, or
        // the range ended): start again where the position is.
        if frame.dts - at > 1.0 && !frame.keyframe {
            *cursor = Cursor::default();
            *video = None;
            *target = position;
            return true;
        }
    }
    cursor.at = Some(frame.dts);
    if cursor.need_key {
        if !frame.keyframe {
            return true;
        }
        cursor.need_key = false;
    }
    let mut out = Vec::new();
    let result = catch_unwind(AssertUnwindSafe(|| {
        if video.as_ref().is_none_or(|v| !Arc::ptr_eq(&v.config, &frame.config)) {
            // A new configuration (the first, or a switch of quality):
            // its parameter sets go in before its frames.
            let Ok(parsed) = parse_avcc_config(&frame.config.config) else { return false };
            let mut decoder = match video.take() {
                Some(mut old) => {
                    out.extend(old.decoder.flush_with_meta());
                    old.decoder
                }
                None => OrderedDecoder::with_max_depth(16),
            };
            for nal in parsed.sps_nals.iter().chain(parsed.pps_nals.iter()) {
                let _ = decoder.decode_nal_with_meta(nal, (0.0, 0.0));
            }
            tracing::info!("video decoder: H.264, {} by {}", frame.config.width, frame.config.height);
            *video = Some(VideoDecode { decoder, config: frame.config.clone(), length_size: parsed.length_size });
        }
        let Some(v) = video.as_mut() else { return false };
        for nal in parse_avcc(&frame.data, v.length_size) {
            if let Ok(done) = v.decoder.decode_nal_with_meta(&nal, (frame.pts, frame.duration)) {
                out.extend(done);
            }
        }
        true
    }));
    if !matches!(result, Ok(true)) {
        // The decoder gave up on this stream: go on from the next
        // random access point.
        if !std::mem::replace(&mut cursor.failing, true) {
            tracing::warn!("video decoder: frames from {:.3} s on do not decode", frame.pts);
        }
        *video = None;
        cursor.need_key = true;
        return true;
    }
    cursor.failing = false;
    push_pictures(shared, out, *target, epoch);
    true
}

/// Queue decoded pictures, in display order; the ones wholly before
/// `target` (decoded only to reach it) are dropped.
fn push_pictures(shared: &Arc<Shared>, pictures: Vec<(rust_h264::decoder::Frame, (f64, f64))>, target: f64, epoch: u64) {
    for (picture, (pts, duration)) in pictures {
        if pts + duration <= target + 1e-6 {
            continue;
        }
        let Some(frame) = to_rgba(&picture, pts) else { continue };
        let mut state = locked(shared);
        if state.epoch == epoch {
            state.video.push_back(Arc::new(frame));
        }
    }
}

/// A decoded picture as RGBA: BT.709 for high definition sizes, BT.601
/// below, limited range; 4:2:0 and 4:2:2, 8 bits and more.
fn to_rgba(picture: &rust_h264::decoder::Frame, pts: f64) -> Option<VideoFrame> {
    let (w, h) = (picture.width as usize, picture.height as usize);
    let wide = picture.bit_depth > 8;
    let unit = if wide { 2 } else { 1 };
    let shift = (picture.bit_depth as u32).saturating_sub(8);
    if w == 0 || h == 0 || picture.y.len() < w * h * unit {
        return None;
    }
    let cw = w.div_ceil(2).min(picture.u.len() / unit);
    if cw == 0 {
        return None;
    }
    let chroma_rows = picture.u.len() / unit / cw;
    // 4:2:2 has a chroma row for every row; 4:2:0 for every other.
    let halved = chroma_rows < h;
    if picture.v.len() < picture.u.len() || chroma_rows == 0 {
        return None;
    }
    let sample = |plane: &[u8], index: usize| -> i32 {
        if wide { ((u16::from_le_bytes([plane[index * 2], plane[index * 2 + 1]])) >> shift) as i32 } else { plane[index] as i32 }
    };
    let hd = h >= 720 || w >= 1280;
    let (rv, gu, gv, bu) = if hd { (459, 55, 136, 541) } else { (409, 100, 208, 516) };
    let mut rgba = vec![255u8; w * h * 4];
    for row in 0..h {
        let chroma_row = (if halved { row / 2 } else { row }).min(chroma_rows - 1);
        let line = &mut rgba[row * w * 4..(row + 1) * w * 4];
        for col in 0..w {
            let c = 298 * (sample(&picture.y, row * w + col) - 16);
            let at = chroma_row * cw + (col / 2).min(cw - 1);
            let d = sample(&picture.u, at) - 128;
            let e = sample(&picture.v, at) - 128;
            let px = &mut line[col * 4..col * 4 + 3];
            px[0] = ((c + rv * e + 128) >> 8).clamp(0, 255) as u8;
            px[1] = ((c - gu * d - gv * e + 128) >> 8).clamp(0, 255) as u8;
            px[2] = ((c + bu * d + 128) >> 8).clamp(0, 255) as u8;
        }
    }
    Some(VideoFrame { width: w as u32, height: h as u32, rgba: Arc::new(rgba), pts })
}

/// Decode one audio frame and queue its sound at the device. False
/// when there was none.
fn step_audio(shared: &Arc<Shared>, reader: &TrackReader, audio: &mut Option<AudioDecode>, cursor: &mut Cursor, target: f64, epoch: u64) -> bool {
    let Some(frame) = next_frame(reader, cursor, target) else {
        // No sound here (the track ended, or has a hole): the clock
        // runs on through silence.
        audio::locked(&shared.audio).free_run = true;
        return false;
    };
    let first = cursor.at.is_none();
    // Where the sound queued since the seek ends.
    let from = target + cursor.silence;
    if first && frame.pts - from > 1e-3 {
        // The track starts after the position: silence up to its first
        // frame, a stretch at a time.
        let state = locked(shared);
        let Some((rate, out_channels)) = state.device else { return false };
        if state.epoch != epoch {
            return true;
        }
        let frames = ((frame.pts - from).min(0.25) * rate as f64).round().max(1.0) as usize;
        let mut queue = audio::locked(&shared.audio);
        queue.samples.extend(std::iter::repeat_n(0.0, frames * out_channels));
        queue.free_run = false;
        cursor.silence += frames as f64 / rate as f64;
        return true;
    }
    cursor.at = Some(frame.dts);
    let decoded = catch_unwind(AssertUnwindSafe(|| {
        if audio.as_ref().is_none_or(|a| !Arc::ptr_eq(&a.config, &frame.config)) {
            let decoder = AacDecoder::with_config_bytes(&frame.config.config).ok()?;
            tracing::info!("audio decoder: AAC, {} Hz, {} channels", frame.config.sample_rate, frame.config.channels);
            *audio = Some(AudioDecode { decoder, config: frame.config.clone(), position: 0.0, previous: [0.0; 2] });
        }
        audio.as_mut()?.decoder.decode(&frame.data, None).ok()
    }));
    let Ok(Some(sound)) = decoded else {
        if !std::mem::replace(&mut cursor.failing, true) {
            tracing::warn!("audio decoder: frames from {:.3} s on do not decode", frame.pts);
        }
        *audio = None;
        return true;
    };
    cursor.failing = false;
    let Some(a) = audio.as_mut() else { return true };
    let channels = sound.channels.max(1) as usize;
    let mut stereo: Vec<[f32; 2]> = sound
        .samples
        .chunks_exact(channels)
        .map(|s| if channels == 1 { [s[0], s[0]] } else { [s[0], s[1]] })
        .collect();
    if first {
        // The frame starts before the position: its start is cut off.
        let skip = ((from - frame.pts).max(0.0) * sound.sample_rate as f64) as usize;
        stereo.drain(..skip.min(stereo.len()));
    }
    let state = locked(shared);
    let Some((rate, out_channels)) = state.device else { return true };
    if state.epoch != epoch {
        return true;
    }
    // Linear interpolation to the device's rate.
    let step = sound.sample_rate as f64 / rate as f64;
    let n = stereo.len() as isize;
    let mut queue = audio::locked(&shared.audio);
    while (a.position.floor() as isize) + 1 < n {
        let i = a.position.floor() as isize;
        let t = (a.position - i as f64) as f32;
        let s0 = if i < 0 { a.previous } else { stereo[i as usize] };
        let s1 = stereo[(i + 1) as usize];
        let (left, right) = (s0[0] + (s1[0] - s0[0]) * t, s0[1] + (s1[1] - s0[1]) * t);
        match out_channels {
            1 => queue.samples.push_back((left + right) * 0.5),
            _ => {
                queue.samples.push_back(left);
                queue.samples.push_back(right);
                for _ in 2..out_channels {
                    queue.samples.push_back(0.0);
                }
            }
        }
        a.position += step;
    }
    if let Some(last) = stereo.last() {
        a.position -= n as f64;
        a.previous = *last;
    }
    queue.free_run = false;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wall clock moves a playing player with no sound; pausing
    /// holds it; a seek moves it.
    #[test]
    fn the_wall_clock_runs_a_silent_player() {
        let p = Player::new();
        assert_eq!(p.time(), 0.0);
        p.play(5.0);
        std::thread::sleep(Duration::from_millis(30));
        let t = p.time();
        assert!(t > 5.02 && t < 5.5, "{t}");
        let held = p.pause();
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(p.time(), held);
        p.set_rate(2.0);
        p.play(held);
        std::thread::sleep(Duration::from_millis(30));
        assert!(p.time() > held + 0.05);
        p.seek(1.0);
        assert!(p.time() < 1.5);
        assert!(p.take_frame().is_none());
        assert!(!p.wants_frames(), "no video track, no pictures");
    }

    /// Limited-range grey and the primaries come out as RGB.
    #[test]
    fn yuv_becomes_rgb() {
        let picture = |y: u8, u: u8, v: u8| rust_h264::decoder::Frame {
            width: 2,
            height: 2,
            y: vec![y; 4],
            u: vec![u; 1],
            v: vec![v; 1],
            pic_order_cnt: 0,
            chroma_format: rust_h264::decoder::ChromaFormat::Yuv420,
            bit_depth: 8,
        };
        let rgb = |y, u, v| to_rgba(&picture(y, u, v), 0.0).map(|f| f.rgba[..4].to_vec()).expect("frame");
        assert_eq!(rgb(16, 128, 128), [0, 0, 0, 255]);
        assert_eq!(rgb(235, 128, 128), [255, 255, 255, 255]);
        assert_eq!(rgb(126, 128, 128), [128, 128, 128, 255]);
        // BT.601 red: (81, 90, 240).
        let red = rgb(81, 90, 240);
        assert!(red[0] > 250 && red[1] < 5 && red[2] < 5, "{red:?}");
    }
}
