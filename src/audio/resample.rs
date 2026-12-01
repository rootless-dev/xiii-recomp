//! Band-limited sample-rate conversion.
//!
//! Each voice converts its source rate to the device rate with a
//! Kaiser-windowed sinc interpolator of eight zero crossings per side. The
//! kernel is read from a precomputed table with linear interpolation
//! between table points. When the source is faster than the device, the
//! kernel is stretched by the rate ratio so that it also low-passes below
//! the device's Nyquist frequency.
//!
//! The interpolator keeps the most recent source frames in a small ring
//! indexed by absolute frame number; the caller pushes frames in order and
//! asks for output at a fractional absolute position.

use std::sync::OnceLock;

/// Zero crossings of the kernel on each side at unit cutoff.
pub const ZERO_CROSSINGS: usize = 8;
/// Table points per unit of the kernel argument.
const RESOLUTION: usize = 512;
const KAISER_BETA: f64 = 8.6;
/// Lowest cutoff (device rate / source rate) the kernel is stretched to;
/// sources faster than four times the device rate alias.
const MIN_CUTOFF: f32 = 0.25;
/// Frames of history kept; must exceed the widest kernel.
pub const HISTORY: usize = 128;
const _: () = assert!(HISTORY.is_power_of_two() && HISTORY > 2 * (ZERO_CROSSINGS * 4) + 2);

struct Table {
    values: Vec<f32>,
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..64 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        let len = ZERO_CROSSINGS * RESOLUTION + 2;
        let norm = bessel_i0(KAISER_BETA);
        let values = (0..len)
            .map(|i| {
                let x = i as f64 / RESOLUTION as f64;
                if x >= ZERO_CROSSINGS as f64 {
                    return 0.0;
                }
                let sinc = if x == 0.0 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
                let r = x / ZERO_CROSSINGS as f64;
                let window = bessel_i0(KAISER_BETA * (1.0 - r * r).sqrt()) / norm;
                (sinc * window) as f32
            })
            .collect();
        Table { values }
    })
}

/// Makes sure the kernel table exists, so that the audio thread never
/// builds it.
pub fn prepare() {
    let _ = table();
}

#[inline]
fn kernel_at(values: &[f32], t: f32) -> f32 {
    let x = t.abs() * RESOLUTION as f32;
    let i = x as usize;
    if i + 1 >= values.len() {
        return 0.0;
    }
    let f = x - i as f32;
    values[i] + (values[i + 1] - values[i]) * f
}

/// Kernel shape for a given source/device rate ratio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Kernel {
    /// Cutoff relative to the source Nyquist frequency.
    pub cutoff: f32,
    /// Source frames on each side of the output position.
    pub half: usize,
}

impl Kernel {
    /// `step` is source frames per device frame.
    pub fn for_step(step: f64) -> Kernel {
        let cutoff = if step > 1.0 { ((1.0 / step) as f32).max(MIN_CUTOFF) } else { 1.0 };
        let half = (ZERO_CROSSINGS as f32 / cutoff).ceil() as usize;
        Kernel { cutoff, half }
    }
}

/// Interpolation state of one voice.
#[derive(Clone)]
pub struct Resampler {
    history: [[f32; 2]; HISTORY],
    /// Absolute index of the next frame to push.
    pushed: u64,
}

impl Default for Resampler {
    fn default() -> Self {
        Resampler { history: [[0.0; 2]; HISTORY], pushed: 0 }
    }
}

impl Resampler {
    /// Forgets every frame; frame 0 is the next one pushed and frames
    /// before it read as silence.
    pub fn reset(&mut self) {
        self.history = [[0.0; 2]; HISTORY];
        self.pushed = 0;
    }

    pub fn pushed(&self) -> u64 {
        self.pushed
    }

    /// Drops frames from `index` on so that they are pushed again.
    pub fn rewind_to(&mut self, index: u64) {
        if index < self.pushed {
            self.pushed = index;
        }
    }

    /// Absolute index one past the last frame the kernel needs at `pos`.
    #[inline]
    pub fn needed(pos: f64, kernel: Kernel) -> u64 {
        pos.floor() as u64 + kernel.half as u64 + 1
    }

    #[inline]
    pub fn push(&mut self, frame: [f32; 2]) {
        self.history[(self.pushed as usize) & (HISTORY - 1)] = frame;
        self.pushed += 1;
    }

    /// Output frame at absolute source position `pos`; the frames the
    /// kernel needs must have been pushed.
    #[inline]
    pub fn sample(&self, pos: f64, kernel: Kernel) -> [f32; 2] {
        let values = &table().values;
        let base = pos.floor();
        let frac = (pos - base) as f32;
        let base = base as i64;
        let half = kernel.half as i64;
        let mut left = 0.0f32;
        let mut right = 0.0f32;
        for k in (1 - half)..=half {
            let index = base + k;
            if index < 0 {
                continue;
            }
            let w = kernel_at(values,(k as f32 - frac) * kernel.cutoff);
            let frame = self.history[(index as usize) & (HISTORY - 1)];
            left += frame[0] * w;
            right += frame[1] * w;
        }
        [left * kernel.cutoff, right * kernel.cutoff]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(input: &[f32], step: f64, out_len: usize) -> Vec<f32> {
        let kernel = Kernel::for_step(step);
        let mut r = Resampler::default();
        let mut out = Vec::new();
        let mut pos = 0.0;
        for _ in 0..out_len {
            while r.pushed() < Resampler::needed(pos, kernel) {
                let i = r.pushed() as usize;
                let v = input.get(i).copied().unwrap_or(0.0);
                r.push([v, -v]);
            }
            let [l, rr] = r.sample(pos, kernel);
            assert!((l + rr).abs() < 1e-6, "channels stay independent");
            out.push(l);
            pos += step;
        }
        out
    }

    #[test]
    fn unit_step_reproduces_the_input() {
        let input: Vec<f32> = (0..200).map(|i| ((i * 37 % 101) as f32 / 50.0) - 1.0).collect();
        let out = run(&input, 1.0, 150);
        for (a, b) in input.iter().zip(&out) {
            assert!((a - b).abs() < 1e-4, "{a} vs {b}");
        }
    }

    #[test]
    fn dc_gain_is_one_at_any_ratio() {
        let input = vec![0.5f32; 4000];
        for step in [0.459375, 0.91875, 1.0, 1.5, 2.083, 3.9] {
            let out = run(&input, step, 600);
            for v in &out[200..] {
                assert!((v - 0.5).abs() < 2e-3, "step {step}: {v}");
            }
        }
    }

    #[test]
    fn upsampled_sine_is_clean() {
        // 1 kHz at 22050 Hz converted to 48000 Hz.
        let input: Vec<f32> = (0..22050).map(|i| (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 22050.0).sin() as f32).collect();
        let step = 22050.0 / 48000.0;
        let out = run(&input, step, 20000);
        let mut max_err = 0.0f64;
        for (i, v) in out.iter().enumerate().skip(100) {
            let t = i as f64 / 48000.0;
            let expected = (2.0 * std::f64::consts::PI * 1000.0 * t).sin();
            max_err = max_err.max((f64::from(*v) - expected).abs());
        }
        assert!(max_err < 2e-3, "max error {max_err}");
    }

    #[test]
    fn downsampling_rejects_frequencies_above_the_new_nyquist() {
        // 20 kHz at 96000 Hz played at step 2 (48000 Hz output frames at
        // a 96000 Hz source) must be attenuated: 20 kHz is below the new
        // Nyquist of 24 kHz and passes, 30 kHz is above it and must not
        // alias back into the band.
        let make = |freq: f64| -> Vec<f32> {
            (0..20000).map(|i| (2.0 * std::f64::consts::PI * freq * i as f64 / 96000.0).sin() as f32).collect()
        };
        let rms = |v: &[f32]| (v.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>() / v.len() as f64).sqrt();
        let pass = run(&make(10000.0), 2.0, 8000);
        let stop = run(&make(30000.0), 2.0, 8000);
        assert!(rms(&pass[200..]) > 0.6);
        assert!(rms(&stop[200..]) < 0.02, "alias level {}", rms(&stop[200..]));
    }
}
