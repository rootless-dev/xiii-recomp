//! Mixer tests on rendered output: pitch by zero crossings and Goertzel
//! power, channel levels, cursor arithmetic and real-time pacing.

use std::time::{Duration, Instant};

use super::mixer::Status;
use super::*;

pub fn sine_i16(rate: u32, freq: f64, frames: usize, amplitude: f64, channels: u16) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(frames * 2 * usize::from(channels));
    for i in 0..frames {
        let v = (amplitude * 32767.0 * (2.0 * std::f64::consts::PI * freq * i as f64 / f64::from(rate)).sin()) as i16;
        for _ in 0..channels {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    bytes
}

/// Rising zero crossings per second of one channel.
pub fn crossing_rate(frames: &[[f32; 2]], channel: usize, rate: u32) -> f64 {
    let crossings = frames.windows(2).filter(|w| w[0][channel] < 0.0 && w[1][channel] >= 0.0).count();
    crossings as f64 * f64::from(rate) / frames.len() as f64
}

pub fn rms(frames: &[[f32; 2]], channel: usize) -> f64 {
    (frames.iter().map(|f| f64::from(f[channel]).powi(2)).sum::<f64>() / frames.len() as f64).sqrt()
}

/// Power of one frequency (Goertzel), normalized to the signal's power.
pub fn tone_fraction(frames: &[[f32; 2]], channel: usize, rate: u32, freq: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * freq / f64::from(rate);
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for f in frames {
        let s = f64::from(f[channel]) + coeff * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
    let n = frames.len() as f64;
    let total = rms(frames, channel).powi(2) * n;
    2.0 * power / (n * total)
}

fn render(renderer: &mut Renderer, frames: usize) -> Vec<[f32; 2]> {
    let mut out = vec![[0.0; 2]; frames];
    renderer.render_stereo(&mut out);
    out
}

#[test]
fn a_looping_tone_keeps_its_pitch_through_rate_conversion() {
    let (engine, mut renderer) = Engine::manual(48_000);
    let data = sine_i16(22_050, 441.0, 22_050, 0.5, 1);
    let voice = unsafe { engine.mixer.new_ring(PcmFormat::pcm16(22_050, 1), data.as_ptr(), data.len() as u32) }.unwrap();
    voice.play(true);
    let out = render(&mut renderer, 48_000);
    let steady = &out[2_000..];
    for channel in 0..2 {
        let rate = crossing_rate(steady, channel, 48_000);
        assert!((rate - 441.0).abs() < 2.0, "pitch {rate}");
        assert!((rms(steady, channel) - 0.5 / 2f64.sqrt()).abs() < 0.01);
        assert!(tone_fraction(steady, channel, 48_000, 441.0) > 0.99);
    }
    drop(voice);
    assert_eq!(engine.mixer.voice_count(), 0);
}

#[test]
fn frequency_changes_shift_the_pitch() {
    let (engine, mut renderer) = Engine::manual(44_100);
    let data = sine_i16(22_050, 500.0, 22_050, 0.5, 1);
    let voice = unsafe { engine.mixer.new_ring(PcmFormat::pcm16(22_050, 1), data.as_ptr(), data.len() as u32) }.unwrap();
    voice.set_frequency(44_100);
    voice.play(true);
    let out = render(&mut renderer, 44_100);
    assert!((crossing_rate(&out[2_000..], 0, 44_100) - 1_000.0).abs() < 3.0);
    // The cursor moved at the voice's frequency: one second of 44100
    // frames per second wraps the 22050-frame buffer twice.
    assert_eq!(voice.ring_position().0, 0);
}

#[test]
fn gains_set_channel_levels_and_master_applies_on_top() {
    let (engine, mut renderer) = Engine::manual(48_000);
    let data = sine_i16(48_000, 1_000.0, 48_000, 0.8, 2);
    let voice = unsafe { engine.mixer.new_ring(PcmFormat::pcm16(48_000, 2), data.as_ptr(), data.len() as u32) }.unwrap();
    voice.set_gain([1.0, 0.25]);
    voice.play(true);
    let out = render(&mut renderer, 24_000);
    let (l, r) = (rms(&out[1_000..], 0), rms(&out[1_000..], 1));
    assert!((r / l - 0.25).abs() < 0.005, "{l} {r}");
    engine.mixer.set_master_gain([0.5, 1.0]);
    let out = render(&mut renderer, 24_000);
    assert!((rms(&out, 0) / l - 0.5).abs() < 0.005);
    assert!((rms(&out, 1) / r - 1.0).abs() < 0.005);
}

#[test]
fn starts_and_stops_without_clicks() {
    let (engine, mut renderer) = Engine::manual(48_000);
    // A full-scale DC buffer is the worst case for a click.
    let data: Vec<u8> = std::iter::repeat_n(i16::MAX.to_le_bytes(), 48_000).flatten().collect();
    let voice = unsafe { engine.mixer.new_ring(PcmFormat::pcm16(48_000, 1), data.as_ptr(), data.len() as u32) }.unwrap();
    voice.play(true);
    let mut out = render(&mut renderer, 2_000);
    voice.stop();
    out.extend(render(&mut renderer, 2_000));
    let max_jump = out.windows(2).map(|w| (w[1][0] - w[0][0]).abs()).fold(0.0, f32::max);
    assert!(max_jump < 0.01, "largest step {max_jump}");
    assert!(out[1_500][0] > 0.99, "full level once the fade-in is over");
    assert_eq!(out[3_999][0], 0.0, "silent once the fade-out is over");
}

#[test]
fn ring_cursors_follow_rendered_frames() {
    let (engine, mut renderer) = Engine::manual(44_100);
    let data = vec![0u8; 4 * 1_000];
    let voice = unsafe { engine.mixer.new_ring(PcmFormat::pcm16(22_050, 2), data.as_ptr(), data.len() as u32) }.unwrap();
    assert_eq!(voice.ring_position(), (0, 0));
    voice.play(true);
    render(&mut renderer, 882);
    let (play, write) = voice.ring_position();
    assert_eq!(play, 441);
    assert!(write > play && write < play + 20, "write cursor just ahead: {write}");
    render(&mut renderer, 1_200);
    assert_eq!(voice.ring_position().0, (441 + 600) % 1_000);
    voice.stop();
    assert_eq!(voice.ring_position(), (41, 41), "stop freezes the play cursor");
    voice.set_position(900);
    voice.play(false);
    render(&mut renderer, 100);
    assert_eq!(voice.ring_position().0, 950);
    render(&mut renderer, 400);
    assert_eq!(voice.status(), Status { playing: false, looping: false }, "one-shot playback ends");
    assert_eq!(voice.ring_position(), (0, 0), "and rewinds");
    assert_eq!(voice.events(), 1);
}

#[test]
fn queued_blocks_complete_in_order_and_the_position_never_goes_back() {
    let (engine, mut renderer) = Engine::manual(22_050);
    // 50 whole periods, so that blocks join without a seam.
    let block = sine_i16(22_050, 1_050.0, 1_050, 0.5, 1);
    let voice = engine.mixer.new_queue(PcmFormat::pcm16(22_050, 1)).unwrap();
    unsafe {
        voice.queue_block(block.as_ptr(), block.len() as u32, 1, 1);
        voice.queue_block(block.as_ptr(), block.len() as u32, 2, 2);
    }
    voice.play(false);
    let mut done = Vec::new();
    let mut last = 0;
    let mut out = Vec::new();
    for _ in 0..40 {
        out.extend(render(&mut renderer, 100));
        voice.take_done(&mut done);
        let pos = voice.queue_position();
        assert!(pos >= last);
        last = pos;
    }
    assert_eq!(done, vec![1, 2]);
    assert_eq!(last, 3_150, "position stops where the data ends");
    assert!((crossing_rate(&out[100..3_000], 0, 22_050) - 1_050.0).abs() < 5.0, "seamless across blocks and loops");
    assert!(out[3_200..].iter().all(|f| f[0] == 0.0), "silence while starved");
    // More data continues from where playback starved.
    unsafe { voice.queue_block(block.as_ptr(), block.len() as u32, 3, 1) };
    render(&mut renderer, 1_100);
    voice.take_done(&mut done);
    assert_eq!(done, vec![1, 2, 3]);
    assert_eq!(voice.queue_position(), 4_200);
    unsafe { voice.queue_block(block.as_ptr(), block.len() as u32, 4, 1) };
    assert_eq!(voice.reset_queue(), vec![4]);
    assert_eq!(voice.queue_position(), 0);
}

#[test]
fn the_null_sink_paces_cursors_in_real_time() {
    let engine = Engine::null();
    let data = vec![0u8; 2 * 22_050 * 4];
    let voice = unsafe { engine.mixer.new_ring(PcmFormat::pcm16(22_050, 1), data.as_ptr(), data.len() as u32) }.unwrap();
    voice.play(true);
    let start = Instant::now();
    let first = voice.ring_position().0;
    std::thread::sleep(Duration::from_millis(400));
    let moved = voice.ring_position().0 - first;
    let expected = start.elapsed().as_secs_f64() * 22_050.0;
    assert!((moved as f64 - expected).abs() < 22_050.0 * 0.03, "moved {moved} frames, expected about {expected}");
    // Successive reads move smoothly, not in whole pieces.
    let mut distinct = std::collections::HashSet::new();
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(20) {
        distinct.insert(voice.ring_position().0);
    }
    assert!(distinct.len() > 5, "{} distinct positions in 20 ms", distinct.len());
}

#[test]
fn voices_come_and_go_while_the_mixer_runs() {
    let engine = Engine::null();
    let data = sine_i16(22_050, 300.0, 4_000, 0.1, 1);
    for round in 0..200 {
        let voice = unsafe { engine.mixer.new_ring(PcmFormat::pcm16(22_050, 1), data.as_ptr(), data.len() as u32) }.unwrap();
        voice.play(round % 2 == 0);
        if round % 7 == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert_eq!(engine.mixer.voice_count(), 0);
}
