// SPDX-License-Identifier: GPL-3.0-only

//! The guest's sound on the default output device.
//!
//! libwebrtc receives and decodes the Opus track (its jitter buffer, loss concealment) and hands
//! over 10 ms of samples at the device's rate; the device pulls them from a short queue. The
//! queue stays short, as the sound plays when it arrives: a few tens of milliseconds absorb the
//! delivery jitter, more is dropped, and an empty queue plays silence until it refills.
//!
//! The device is the system default, followed when it changes (cpal reroutes the stream); a
//! stream that fails, a device unplugged with none to replace it, is opened again.
//!
//! The microphone goes the other way: the default input device, mixed down to mono, resampled
//! to the track's rate and cut in 10 ms frames for libwebrtc, which encodes and sends them. The
//! track exists for the whole session; the device is open only while the guest records, the
//! track sending silence the rest of the time.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use futures::StreamExt;
use libwebrtc::audio_frame::AudioFrame;
use libwebrtc::audio_source::AudioSourceOptions;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::audio_stream::native::NativeAudioStream;
use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::prelude::{PeerConnectionFactory, RtcAudioTrack};
use log::{debug, info, warn};

/// The channels asked of libwebrtc: the server sends stereo.
const CHANNELS: usize = 2;
/// Queued sound played from once it is reached, and kept to when more arrives.
const TARGET_MS: usize = 40;
/// Queued sound over which the excess is dropped.
const HIGH_MS: usize = 150;

/// The queue's events since the process started: times it ran dry (silence played until it
/// refilled), and times it was over its high mark (the excess dropped, in milliseconds).
static UNDERRUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CATCH_UPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DROPPED_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether the guest's sound is heard: otherwise it plays on, silent, so that it is in time
/// when heard again.
static SPEAKERS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Lets the guest's sound be heard on this computer, or not; at once.
pub fn set_speakers(on: bool) {
    SPEAKERS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the microphone may open when the guest records: none until the user lets it.
static MICROPHONE: std::sync::LazyLock<tokio::sync::watch::Sender<bool>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::Sender::new(false));

/// Lets the microphone open while the guest records, or closes it; at once.
pub fn set_microphone(on: bool) {
    MICROPHONE.send_replace(on);
}

pub(crate) fn microphone_allowed() -> tokio::sync::watch::Receiver<bool> {
    MICROPHONE.subscribe()
}

/// What the playing queue went through: (times it ran dry, times it dropped its excess,
/// milliseconds dropped).
pub fn queue_events() -> (u64, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (
        UNDERRUNS.load(Relaxed),
        CATCH_UPS.load(Relaxed),
        DROPPED_MS.load(Relaxed),
    )
}

/// Plays a track until dropped.
pub struct Player {
    stop: Option<std::sync::mpsc::Sender<()>>,
    receive: tokio::task::JoinHandle<()>,
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.take();
        self.receive.abort();
    }
}

/// Plays `track` on the default output device. Must be called within a Tokio runtime.
pub fn play(track: RtcAudioTrack) -> Result<Player> {
    let queue = Arc::new(Mutex::new(Queue::default()));
    let (stop, stopped) = std::sync::mpsc::channel();
    let (opened_tx, opened) = std::sync::mpsc::channel();
    let output = queue.clone();
    std::thread::Builder::new()
        .name("audio-out".into())
        .spawn(move || run_device(output, stopped, opened_tx))
        .context("no audio thread")?;
    let rate = opened
        .recv()
        .map_err(|_| anyhow!("audio thread gone"))?
        .context("no audio output")?;
    queue.lock().unwrap().set_rate(rate);
    // libwebrtc resamples to the device rate.
    let mut stream = NativeAudioStream::new(track, rate as i32, CHANNELS as i32);
    let receive = tokio::spawn(async move {
        while let Some(frame) = stream.next().await {
            if frame.num_channels as usize != CHANNELS {
                continue;
            }
            queue.lock().unwrap().push(&frame.data);
        }
        debug!("guest sound ended");
    });
    Ok(Player {
        stop: Some(stop),
        receive,
    })
}

/// Opens the default output and keeps it playing, reopening it when it fails, until `stopped`
/// is signalled or dropped. Reports the first opening's rate on `opened`.
fn run_device(
    queue: Arc<Mutex<Queue>>,
    stopped: std::sync::mpsc::Receiver<()>,
    opened: std::sync::mpsc::Sender<Result<u32>>,
) {
    let mut opened = Some(opened);
    loop {
        let (failed_tx, failed) = std::sync::mpsc::channel();
        let stream = open(queue.clone(), failed_tx);
        match (stream, opened.take()) {
            (Ok((stream, rate)), Some(tx)) => {
                let _ = tx.send(Ok(rate));
                wait(stream, &stopped, &failed);
            }
            (Ok((stream, rate)), None) => {
                if rate != queue.lock().unwrap().rate {
                    // The track was set up for the first device's rate: playing at another
                    // would change the pitch.
                    warn!("audio output now at {rate} Hz, not the session's: sound stopped");
                    return;
                }
                wait(stream, &stopped, &failed);
            }
            (Err(e), Some(tx)) => {
                let _ = tx.send(Err(e));
                return;
            }
            (Err(e), None) => {
                debug!("audio output not reopened yet: {e:#}");
            }
        }
        // Stopped, or failed: retry after a pause unless stopped.
        match stopped.recv_timeout(Duration::from_secs(1)) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            _ => return,
        }
    }
}

/// Keeps `stream` playing until stopped or failed.
fn wait(
    stream: cpal::Stream,
    stopped: &std::sync::mpsc::Receiver<()>,
    failed: &std::sync::mpsc::Receiver<()>,
) {
    loop {
        match stopped.recv_timeout(Duration::from_millis(250)) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            _ => return,
        }
        if failed.try_recv().is_ok() {
            drop(stream);
            return;
        }
    }
}

/// The default output device, playing from `queue`, and its rate.
fn open(
    queue: Arc<Mutex<Queue>>,
    failed: std::sync::mpsc::Sender<()>,
) -> Result<(cpal::Stream, u32)> {
    let device = cpal::default_host()
        .default_output_device()
        .context("no output device")?;
    let supported = device.default_output_config()?;
    let rate = supported.sample_rate();
    let channels = usize::from(supported.channels());
    let config = supported.config();
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, config, channels, queue, failed),
        SampleFormat::I16 => build::<i16>(&device, config, channels, queue, failed),
        SampleFormat::I32 => build::<i32>(&device, config, channels, queue, failed),
        SampleFormat::U16 => build::<u16>(&device, config, channels, queue, failed),
        other => Err(anyhow!("output sample format {other} not handled")),
    }?;
    stream.play()?;
    info!(
        "audio output: {} Hz, {channels} channels, {}",
        rate,
        supported.sample_format()
    );
    Ok((stream, rate))
}

fn build<T: SizedSample + FromSample<i16> + Send + 'static>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    channels: usize,
    queue: Arc<Mutex<Queue>>,
    failed: std::sync::mpsc::Sender<()>,
) -> Result<cpal::Stream> {
    let silence = T::from_sample(0i16);
    Ok(device.build_output_stream(
        config,
        move |out: &mut [T], _| {
            let mut queue = queue.lock().unwrap();
            let heard = SPEAKERS.load(std::sync::atomic::Ordering::Relaxed);
            for frame in out.chunks_mut(channels) {
                let (left, right) = queue.pop();
                let (left, right) = if heard { (left, right) } else { (0, 0) };
                match frame {
                    [mono] => {
                        *mono = T::from_sample(((i32::from(left) + i32::from(right)) / 2) as i16)
                    }
                    [l, r, rest @ ..] => {
                        *l = T::from_sample(left);
                        *r = T::from_sample(right);
                        rest.fill(silence);
                    }
                    [] => {}
                }
            }
        },
        move |e| {
            warn!("audio output: {e}");
            let _ = failed.send(());
        },
        None,
    )?)
}

/// The rate of the microphone's track: the device's sound is resampled to it, whatever device
/// is the default when the guest records.
const MICROPHONE_RATE: u32 = 48_000;

/// The microphone's track: silent until [`MicrophoneTrack::start`] opens the device.
pub struct MicrophoneTrack {
    source: NativeAudioSource,
}

/// A track of `factory` for the microphone, without opening the device yet.
pub fn microphone_track(factory: &PeerConnectionFactory) -> (RtcAudioTrack, MicrophoneTrack) {
    // The sound goes as captured: no echo cancellation without the played sound as reference,
    // and Windows' own processing applies to the device already.
    let options = AudioSourceOptions {
        echo_cancellation: false,
        noise_suppression: false,
        auto_gain_control: false,
    };
    let source = NativeAudioSource::new(options, MICROPHONE_RATE, 1, 50);
    let track = factory.create_audio_track("microphone", source.clone());
    (track, MicrophoneTrack { source })
}

/// The microphone, captured until dropped.
pub struct Microphone {
    stop: Option<std::sync::mpsc::Sender<()>>,
    feed: tokio::task::JoinHandle<()>,
}

impl Drop for Microphone {
    fn drop(&mut self) {
        self.stop.take();
        self.feed.abort();
    }
}

impl MicrophoneTrack {
    /// Opens the default input device and sends its sound on the track until the capture is
    /// dropped. Must be called within a Tokio runtime.
    pub fn start(&self) -> Result<Microphone> {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let (opened_tx, opened) = std::sync::mpsc::channel();
        let (samples_tx, mut samples) = tokio::sync::mpsc::unbounded_channel::<Vec<i16>>();
        std::thread::Builder::new()
            .name("audio-in".into())
            .spawn(move || match open_input(samples_tx) {
                Ok((stream, rate)) => {
                    let _ = opened_tx.send(Ok(rate));
                    // Captures until stopped; the stream closes when dropped here.
                    let _ = stopped.recv();
                    drop(stream);
                }
                Err(e) => {
                    let _ = opened_tx.send(Err(e));
                }
            })
            .context("no microphone thread")?;
        let rate = opened
            .recv()
            .map_err(|_| anyhow!("microphone thread gone"))?
            .context("no microphone")?;
        let source = self.source.clone();
        let frame = MICROPHONE_RATE as usize / 100;
        let mut resampler = Resampler::new(rate, MICROPHONE_RATE);
        let feed = tokio::spawn(async move {
            let mut pending: Vec<i16> = Vec::with_capacity(frame * 4);
            while let Some(chunk) = samples.recv().await {
                resampler.push(&chunk, &mut pending);
                let whole = pending.len() / frame * frame;
                for ten_ms in pending[..whole].chunks(frame) {
                    let audio = AudioFrame {
                        data: ten_ms.to_vec().into(),
                        sample_rate: MICROPHONE_RATE,
                        num_channels: 1,
                        samples_per_channel: frame as u32,
                    };
                    if let Err(e) = source.capture_frame(&audio).await {
                        debug!("microphone frame not taken: {e:?}");
                    }
                }
                pending.drain(..whole);
            }
        });
        Ok(Microphone {
            stop: Some(stop),
            feed,
        })
    }
}

/// Linear resampling of a mono stream, chunk after chunk.
struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// Where the next output sample falls, in input samples from the start of the next chunk:
    /// -1 is the last sample of the chunk before.
    at: f64,
    last: i16,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self {
            step: f64::from(from) / f64::from(to.max(1)),
            at: 0.0,
            last: 0,
        }
    }

    /// Appends `input`, resampled, to `out`.
    fn push(&mut self, input: &[i16], out: &mut Vec<i16>) {
        if input.is_empty() {
            return;
        }
        if self.step == 1.0 {
            out.extend_from_slice(input);
            return;
        }
        // Past the chunk's end only when exactly on its last sample, which then weighs alone.
        let sample = |i: isize| {
            if i < 0 {
                self.last
            } else {
                input[(i as usize).min(input.len() - 1)]
            }
        };
        let last = (input.len() - 1) as f64;
        while self.at <= last {
            let i = self.at.floor();
            let (a, b) = (
                f64::from(sample(i as isize)),
                f64::from(sample(i as isize + 1)),
            );
            out.push((a + (b - a) * (self.at - i)).round() as i16);
            self.at += self.step;
        }
        self.at -= input.len() as f64;
        self.last = input[input.len() - 1];
    }
}

/// The default input device, sending its sound in mono on `samples`, and its rate.
fn open_input(
    samples: tokio::sync::mpsc::UnboundedSender<Vec<i16>>,
) -> Result<(cpal::Stream, u32)> {
    let device = cpal::default_host()
        .default_input_device()
        .context("no input device")?;
    let supported = device.default_input_config()?;
    let rate = supported.sample_rate();
    let channels = usize::from(supported.channels()).max(1);
    let config = supported.config();
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build_input::<f32>(&device, config, channels, samples),
        SampleFormat::I16 => build_input::<i16>(&device, config, channels, samples),
        SampleFormat::I32 => build_input::<i32>(&device, config, channels, samples),
        SampleFormat::U16 => build_input::<u16>(&device, config, channels, samples),
        other => Err(anyhow!("input sample format {other} not handled")),
    }?;
    stream.play()?;
    info!(
        "microphone: {rate} Hz, {channels} channels, {}",
        supported.sample_format()
    );
    Ok((stream, rate))
}

fn build_input<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    channels: usize,
    samples: tokio::sync::mpsc::UnboundedSender<Vec<i16>>,
) -> Result<cpal::Stream>
where
    T: SizedSample + Send + 'static,
    i16: FromSample<T>,
{
    Ok(device.build_input_stream(
        config,
        move |input: &[T], _| {
            let mono = input
                .chunks(channels)
                .map(|frame| {
                    let sum: i32 = frame.iter().map(|&s| i32::from(s.to_sample::<i16>())).sum();
                    (sum / frame.len() as i32) as i16
                })
                .collect();
            let _ = samples.send(mono);
        },
        |e| warn!("microphone: {e}"),
        None,
    )?)
}

/// Stereo samples between libwebrtc and the device.
#[derive(Default)]
struct Queue {
    samples: VecDeque<i16>,
    rate: u32,
    /// Playing; false until the queue reaches its target, again after it ran empty.
    playing: bool,
}

impl Queue {
    fn set_rate(&mut self, rate: u32) {
        self.rate = rate;
    }

    /// Queued samples (both channels) for `ms` milliseconds.
    fn samples_for(&self, ms: usize) -> usize {
        self.rate as usize * ms / 1000 * CHANNELS
    }

    fn push(&mut self, interleaved: &[i16]) {
        self.samples.extend(interleaved);
        let high = self.samples_for(HIGH_MS);
        if self.samples.len() > high {
            let excess = self.samples.len() - self.samples_for(TARGET_MS);
            let excess = excess - excess % CHANNELS;
            self.samples.drain(..excess);
            debug!("audio queue over {HIGH_MS} ms: {excess} samples dropped");
            CATCH_UPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.rate > 0 {
                let ms = (excess / CHANNELS) as u64 * 1000 / u64::from(self.rate);
                DROPPED_MS.fetch_add(ms, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// The next stereo sample, or silence while the queue fills.
    fn pop(&mut self) -> (i16, i16) {
        if !self.playing {
            if self.samples.len() < self.samples_for(TARGET_MS) {
                return (0, 0);
            }
            self.playing = true;
        }
        match (self.samples.pop_front(), self.samples.pop_front()) {
            (Some(l), Some(r)) => (l, r),
            _ => {
                self.playing = false;
                UNDERRUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                (0, 0)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue() -> Queue {
        let mut q = Queue::default();
        q.set_rate(1000); // 1 frame per ms: 40 frames to start.
        q
    }

    #[test]
    fn plays_once_the_target_is_queued_and_waits_again_after_running_dry() {
        let mut q = queue();
        q.push(&[1, 2].repeat(39));
        assert_eq!(q.pop(), (0, 0));
        q.push(&[1, 2]);
        assert_eq!(q.pop(), (1, 2));
        for _ in 0..39 {
            q.pop();
        }
        assert_eq!(q.pop(), (0, 0));
        q.push(&[3, 4]);
        // Below the target again: silence until it refills.
        assert_eq!(q.pop(), (0, 0));
    }

    #[test]
    fn an_overfull_queue_drops_its_oldest_samples_down_to_the_target() {
        let mut q = queue();
        let frames: Vec<i16> = (0..151).flat_map(|n| [n, -n]).collect();
        q.push(&frames);
        assert_eq!(q.samples.len(), 40 * CHANNELS);
        assert_eq!(q.pop(), (111, -111));
    }

    #[test]
    fn resampling_keeps_the_duration_and_the_shape() {
        // One second of a ramp at 44.1 kHz, in uneven chunks, becomes one second at 48 kHz.
        let input: Vec<i16> = (0..44_100).map(|i| (i % 1000) as i16).collect();
        let mut resampler = Resampler::new(44_100, 48_000);
        let mut out = Vec::new();
        for chunk in input.chunks(441 + 7) {
            resampler.push(chunk, &mut out);
        }
        assert!((47_990..=48_000).contains(&out.len()), "{}", out.len());
        // Output sample 480 falls on input sample 441, whose value is 441.
        assert!((i32::from(out[480]) - 441).abs() <= 1, "{}", out[480]);
        // Same rate: untouched.
        let mut same = Resampler::new(48_000, 48_000);
        let mut copy = Vec::new();
        same.push(&input[..100], &mut copy);
        assert_eq!(copy, input[..100]);
    }
}
