//! Where mixed audio goes: the default CoreAudio device through `cpal`, or
//! a null sink that consumes it in real time without a device.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::mixer::{MAX_PIECE, Mixer, Renderer};

/// Rate of the null sink.
pub const NULL_RATE: u32 = 48_000;

/// A running output; dropping it stops the audio.
pub struct Output {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    description: String,
}

impl Output {
    pub fn description(&self) -> &str {
        &self.description
    }

    /// An output that does nothing (the caller drives the renderer).
    #[cfg(test)]
    pub fn none(description: &str) -> Output {
        Output { stop: Arc::new(AtomicBool::new(true)), thread: None, description: description.to_string() }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// Opens the default output device. The `cpal` stream is created, kept
/// and dropped on a thread of its own, since streams may not move between
/// threads.
pub fn open_device() -> Result<(Mixer, Output), String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel::<Result<(Mixer, String), String>>();
    let thread_stop = stop.clone();
    let thread = std::thread::Builder::new()
        .name("audio-output".into())
        .spawn(move || {
            let opened = (|| -> Result<(Mixer, String, cpal::Stream), String> {
                let host = cpal::default_host();
                let device = host.default_output_device().ok_or("no default output device")?;
                let config = device.default_output_config().map_err(|e| format!("output configuration: {e}"))?;
                let channels = config.channels();
                let rate = config.sample_rate();
                let (mixer, mut renderer) = Mixer::new(rate, true);
                let stream_config = cpal::StreamConfig { channels, sample_rate: rate, buffer_size: cpal::BufferSize::Default };
                let stream = device
                    .build_output_stream::<f32, _, _>(
                        stream_config,
                        move |data: &mut [f32], _| renderer.render_interleaved(data, usize::from(channels)),
                        |error| eprintln!("xiii-recomp: audio output error: {error}"),
                        None,
                    )
                    .map_err(|e| format!("opening the output stream: {e}"))?;
                stream.play().map_err(|e| format!("starting the output stream: {e}"))?;
                Ok((mixer, format!("CoreAudio default device, {rate} Hz, {channels} channels"), stream))
            })();
            match opened {
                Ok((mixer, description, stream)) => {
                    let _ = tx.send(Ok((mixer, description)));
                    while !thread_stop.load(Ordering::Acquire) {
                        std::thread::park();
                    }
                    drop(stream);
                }
                Err(error) => {
                    let _ = tx.send(Err(error));
                }
            }
        })
        .map_err(|e| format!("starting the audio thread: {e}"))?;
    match rx.recv() {
        Ok(Ok((mixer, description))) => Ok((mixer, Output { stop, thread: Some(thread), description })),
        Ok(Err(error)) => {
            let _ = thread.join();
            Err(error)
        }
        Err(_) => Err("the audio thread exited".into()),
    }
}

/// A sink without a device: a thread mixes and discards audio at the
/// device rate, so that cursors and block completions follow real time.
pub fn open_null() -> (Mixer, Output) {
    let (mixer, renderer) = Mixer::new(NULL_RATE, true);
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let thread = std::thread::Builder::new()
        .name("audio-null".into())
        .spawn(move || run_null(renderer, &thread_stop))
        .expect("starting the null audio thread");
    (mixer, Output { stop, thread: Some(thread), description: format!("null sink, {NULL_RATE} Hz") })
}

fn run_null(mut renderer: Renderer, stop: &AtomicBool) {
    let rate = f64::from(renderer.rate());
    let mut scratch = vec![[0.0f32; 2]; MAX_PIECE];
    let start = Instant::now();
    let mut done = 0u64;
    let mut level = Level::default();
    while !stop.load(Ordering::Acquire) {
        let due = (start.elapsed().as_secs_f64() * rate) as u64;
        while done < due {
            let n = ((due - done) as usize).min(MAX_PIECE);
            renderer.render_stereo(&mut scratch[..n]);
            level.add(&scratch[..n]);
            done += n as u64;
            if level.frames >= LEVEL_PERIOD * u64::from(renderer.rate()) {
                println!("xiii-recomp: audio (null sink) {:.0} s: {}", done as f64 / rate, level.summary());
                level = Level::default();
            }
        }
        std::thread::park_timeout(Duration::from_millis(5));
    }
}

/// Seconds of audio the null sink sums up per report.
const LEVEL_PERIOD: u64 = 5;

/// Loudness of the audio the null sink discards, so that a run without a
/// device still shows whether the game produces sound.
#[derive(Default)]
struct Level {
    frames: u64,
    audible: u64,
    peak: f32,
    squares: f64,
}

impl Level {
    /// Samples below this are counted as silence (about -60 dBFS).
    const SILENCE: f32 = 0.001;

    fn add(&mut self, frames: &[[f32; 2]]) {
        for frame in frames {
            let loudest = frame[0].abs().max(frame[1].abs());
            self.peak = self.peak.max(loudest);
            self.squares += f64::from(frame[0] * frame[0] + frame[1] * frame[1]) / 2.0;
            self.audible += u64::from(loudest > Self::SILENCE);
        }
        self.frames += frames.len() as u64;
    }

    fn summary(&self) -> String {
        let frames = self.frames.max(1) as f64;
        format!(
            "peak {:.3}, rms {:.4}, audible {:.0}% of the time",
            self.peak,
            (self.squares / frames).sqrt(),
            100.0 * self.audible as f64 / frames
        )
    }
}

#[cfg(test)]
mod tests {
    use super::Level;

    #[test]
    fn level_reports_peak_rms_and_audible_share() {
        let mut level = Level::default();
        level.add(&[[0.0, 0.0]; 3]);
        level.add(&[[0.5, -0.5]]);
        assert_eq!(level.summary(), "peak 0.500, rms 0.2500, audible 25% of the time");
    }
}
