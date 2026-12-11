//! Audio output: the default device, opened at its own format, playing
//! what the player queues.
//!
//! The device's stream lives on a thread of its own (a stream is not
//! sent between threads on every platform). Its callback takes samples
//! from the shared queue and counts the frames it played: that count is
//! the clock a player with sound runs by.

use std::collections::VecDeque;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// What the player and the device's callback share.
#[derive(Debug, Default)]
pub struct AudioState {
    /// Interleaved samples at the device's rate and channel count.
    pub samples: VecDeque<f32>,
    /// Frames the device has taken since the queue was last reset.
    pub played: u64,
    /// The device takes samples only while this is set.
    pub playing: bool,
    pub volume: f32,
    /// There is no sound at the position (the track ended or has a
    /// hole): silence played while the queue is empty counts as played,
    /// so the clock goes on.
    pub free_run: bool,
}

pub type SharedAudio = Arc<Mutex<AudioState>>;

pub fn locked(shared: &SharedAudio) -> MutexGuard<'_, AudioState> {
    shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// An open output device. Dropping it closes the device.
#[derive(Debug)]
pub struct Output {
    /// Frames per second the device plays.
    pub rate: u32,
    pub channels: usize,
    stop: mpsc::Sender<()>,
}

impl Drop for Output {
    fn drop(&mut self) {
        let _ = self.stop.send(());
    }
}

fn fill<T: cpal::SizedSample + cpal::FromSample<f32>>(out: &mut [T], shared: &SharedAudio, channels: usize) {
    let mut state = locked(shared);
    let mut taken = 0;
    if state.playing {
        taken = out.len().min(state.samples.len());
        taken -= taken % channels.max(1);
        let volume = state.volume;
        for slot in &mut out[..taken] {
            *slot = T::from_sample(state.samples.pop_front().unwrap_or(0.0) * volume);
        }
        state.played += (taken / channels.max(1)) as u64;
        if state.free_run {
            state.played += ((out.len() - taken) / channels.max(1)) as u64;
        }
    }
    for slot in &mut out[taken..] {
        *slot = T::EQUILIBRIUM;
    }
}

/// Open the default output device. `None` when there is none or it
/// cannot be opened (the player then runs silent, by the wall clock).
pub fn open(shared: SharedAudio) -> Option<Output> {
    let (ready_tx, ready_rx) = mpsc::channel::<Option<(u32, usize)>>();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let spawned = std::thread::Builder::new().name("audio-output".into()).spawn(move || {
        let made = (|| {
            let device = cpal::default_host().default_output_device()?;
            let supported = device.default_output_config().ok()?;
            let format = supported.sample_format();
            let config = supported.config();
            let channels = config.channels as usize;
            let rate = config.sample_rate;
            if channels == 0 || rate == 0 {
                return None;
            }
            let failed = |error| tracing::warn!("audio output: {error}");
            // Whatever sample type the device takes, it is filled from
            // the same queue.
            macro_rules! stream_of {
                ($sample:ty) => {{
                    let shared = shared.clone();
                    device.build_output_stream(config, move |out: &mut [$sample], _: &cpal::OutputCallbackInfo| fill(out, &shared, channels), failed, None)
                }};
            }
            let stream = match format {
                cpal::SampleFormat::F32 => stream_of!(f32),
                cpal::SampleFormat::F64 => stream_of!(f64),
                cpal::SampleFormat::I8 => stream_of!(i8),
                cpal::SampleFormat::I16 => stream_of!(i16),
                cpal::SampleFormat::I24 => stream_of!(cpal::I24),
                cpal::SampleFormat::I32 => stream_of!(i32),
                cpal::SampleFormat::I64 => stream_of!(i64),
                cpal::SampleFormat::U8 => stream_of!(u8),
                cpal::SampleFormat::U16 => stream_of!(u16),
                cpal::SampleFormat::U24 => stream_of!(cpal::U24),
                cpal::SampleFormat::U32 => stream_of!(u32),
                cpal::SampleFormat::U64 => stream_of!(u64),
                // Not PCM (a DSD device): nothing here can be played on it.
                other => {
                    tracing::warn!("audio output: the device takes {other:?} only");
                    return None;
                }
            };
            let stream = match stream {
                Ok(stream) => stream,
                Err(error) => {
                    tracing::warn!("audio output: {error}");
                    return None;
                }
            };
            if let Err(error) = stream.play() {
                tracing::warn!("audio output: {error}");
                return None;
            }
            tracing::info!("audio output open: {rate} Hz, {channels} channels, {format:?}");
            Some((stream, rate, channels))
        })();
        match made {
            Some((stream, rate, channels)) => {
                let _ = ready_tx.send(Some((rate, channels)));
                // Held until the player lets go of the output.
                let _ = stop_rx.recv();
                drop(stream);
            }
            None => {
                let _ = ready_tx.send(None);
            }
        }
    });
    spawned.ok()?;
    let (rate, channels) = ready_rx.recv().ok()??;
    Some(Output { rate, channels, stop: stop_tx })
}
