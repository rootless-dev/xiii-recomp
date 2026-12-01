//! The software mixer: voices reading PCM from memory, converted to the
//! device rate and summed in float.
//!
//! # Concurrency
//!
//! Every voice lives in a slot with its own mutex. The audio thread only
//! ever `try_lock`s a slot: when a guest thread holds it (for the few
//! microseconds a control call takes), the voice is skipped for that piece
//! instead of blocking the audio thread. Control calls lock the slot
//! normally and so wait at most for the mixing of one voice. Dropping a
//! [`Voice`] takes the slot lock, so once the drop returns the audio thread
//! no longer reads the voice's memory. Nothing is allocated or freed on
//! the audio thread: voice state is boxed when the voice is created and
//! queues reserve their capacity on the controlling thread.
//!
//! # Cursors
//!
//! Positions are absolute source frames since the voice's last reposition
//! (`f64`, fractional). After each piece the audio thread publishes the
//! position before and after the piece with the time it was mixed; between
//! pieces, readers interpolate across the piece by wall-clock time, the
//! way a sound card's play cursor moves through the block it is playing.
//! The write cursor is the next frame the mixer has not read yet.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::thread::Thread;
use std::time::Instant;

use super::format::PcmFormat;
use super::resample::{self, Kernel, Resampler};

/// Most voices that can exist at once. HXAudio keeps a stopped buffer per
/// sample it has played for reuse, so a level can hold many idle voices;
/// idle slots cost the audio thread one atomic load each.
pub const MAX_VOICES: usize = 2048;
/// Largest number of device frames mixed in one piece.
pub const MAX_PIECE: usize = 1024;
/// Length of fades on start, stop and gain changes.
const RAMP_SECONDS: f32 = 0.004;

/// Where a voice's samples come from.
enum Source {
    /// A buffer read as a ring (looping) or once.
    Ring { ptr: *const u8, frames: u64 },
    /// Blocks played one after another (`waveOutWrite`).
    Queue(Queue),
}

struct Block {
    ptr: *const u8,
    frames: u64,
    id: u64,
    /// Further repetitions of this block after the current one.
    loops_left: u32,
}

#[derive(Default)]
struct Queue {
    blocks: VecDeque<Block>,
    /// Absolute frame at which the front block starts.
    front_start: u64,
    /// Ids of blocks that finished playing, oldest first.
    done: VecDeque<u64>,
}

impl Queue {
    fn end(&self) -> u64 {
        self.front_start + self.blocks.iter().map(|b| b.frames * (u64::from(b.loops_left) + 1)).sum::<u64>()
    }
}

/// A read position with its interpolation history.
#[derive(Clone)]
struct Cursor {
    rs: Resampler,
    pos: f64,
    /// Ring frame that absolute frame 0 maps to.
    base: u64,
    /// Absolute frame where a one-shot ring ends.
    end: Option<u64>,
}

impl Cursor {
    fn new() -> Self {
        Cursor { rs: Resampler::default(), pos: 0.0, base: 0, end: None }
    }

    fn rebase(&mut self, base: u64) {
        self.rs.reset();
        self.pos = 0.0;
        self.base = base;
        self.end = None;
    }
}

struct VoiceState {
    format: PcmFormat,
    source: Source,
    playing: bool,
    looping: bool,
    /// Source frames per second.
    freq: u32,
    gain_target: [f32; 2],
    gain_now: [f32; 2],
    main: Cursor,
    /// A copy of the cursor that fades out after a stop or a jump.
    tail: Cursor,
    tail_left: u32,
    tail_gain: [f32; 2],
    snap_start: f64,
    snap_end: f64,
    snap_time: u64,
    snap_dur: u64,
    /// Counts playback events (natural end, finished blocks).
    events: u64,
    /// Largest position reported for queues, which must not go back.
    reported: u64,
}

// The raw pointers refer to memory that the voice's owner keeps alive
// until the voice is dropped (see `Voice::new_ring` and `queue_block`).
unsafe impl Send for VoiceState {}

impl VoiceState {
    fn ring_frames(&self) -> Option<u64> {
        match self.source {
            Source::Ring { frames, .. } => Some(frames),
            Source::Queue(_) => None,
        }
    }

    /// Absolute end of a one-shot ring that plays on from `pos` to the end
    /// of the buffer.
    fn ring_end_from(&self, pos: f64) -> Option<u64> {
        let frames = self.ring_frames()?;
        let at = pos.floor() as u64;
        Some(at + (frames - (self.main.base + at) % frames))
    }
}

fn read_frame(format: &PcmFormat, source: &Source, cursor: &Cursor, index: u64) -> [f32; 2] {
    match source {
        Source::Ring { ptr, frames } => {
            if cursor.end.is_some_and(|end| index >= end) {
                return [0.0; 2];
            }
            let frame = (cursor.base + index) % frames;
            unsafe { format.read_frame(ptr.add((frame * u64::from(format.block_align())) as usize)) }
        }
        Source::Queue(q) => {
            let Some(mut offset) = index.checked_sub(q.front_start) else { return [0.0; 2] };
            for block in &q.blocks {
                let span = block.frames * (u64::from(block.loops_left) + 1);
                if offset < span {
                    let frame = offset % block.frames;
                    return unsafe { format.read_frame(block.ptr.add((frame * u64::from(format.block_align())) as usize)) };
                }
                offset -= span;
            }
            [0.0; 2]
        }
    }
}

struct Slot {
    used: AtomicBool,
    state: Mutex<Option<Box<VoiceState>>>,
}

struct Shared {
    rate: u32,
    epoch: Instant,
    interpolate: bool,
    ramp_step: f32,
    slots: Box<[Slot]>,
    master: [AtomicU32; 2],
    rendered: AtomicU64,
    listeners: Mutex<Vec<Thread>>,
}

impl Shared {
    fn now_ns(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }
}

/// The mixer as seen by code that creates and controls voices.
#[derive(Clone)]
pub struct Mixer {
    shared: Arc<Shared>,
}

/// The mixer as seen by the audio output: produces samples.
pub struct Renderer {
    shared: Arc<Shared>,
    scratch: Box<[[f32; 2]]>,
}

impl Mixer {
    /// A mixer producing `rate` frames per second. `interpolate` selects
    /// whether cursors move with wall-clock time between pieces (real
    /// outputs) or only by whole pieces (outputs driven by hand).
    pub fn new(rate: u32, interpolate: bool) -> (Mixer, Renderer) {
        resample::prepare();
        let slots = (0..MAX_VOICES).map(|_| Slot { used: AtomicBool::new(false), state: Mutex::new(None) }).collect();
        let shared = Arc::new(Shared {
            rate,
            epoch: Instant::now(),
            interpolate,
            ramp_step: 1.0 / (rate as f32 * RAMP_SECONDS).max(1.0),
            slots,
            master: [AtomicU32::new(1f32.to_bits()), AtomicU32::new(1f32.to_bits())],
            rendered: AtomicU64::new(0),
            listeners: Mutex::new(Vec::new()),
        });
        let renderer = Renderer { shared: shared.clone(), scratch: vec![[0.0; 2]; MAX_PIECE].into_boxed_slice() };
        (Mixer { shared }, renderer)
    }

    pub fn rate(&self) -> u32 {
        self.shared.rate
    }

    /// Device frames mixed so far.
    pub fn rendered_frames(&self) -> u64 {
        self.shared.rendered.load(Ordering::Acquire)
    }

    /// Linear gains applied to the whole mix.
    pub fn set_master_gain(&self, gain: [f32; 2]) {
        for (cell, g) in self.shared.master.iter().zip(gain) {
            cell.store(g.to_bits(), Ordering::Relaxed);
        }
    }

    /// Wakes `thread` (with `unpark`) after every mixed piece.
    pub fn add_listener(&self, thread: Thread) {
        self.shared.listeners.lock().unwrap().push(thread);
    }

    fn new_voice(&self, state: VoiceState) -> Option<Voice> {
        let state = Box::new(state);
        for (index, slot) in self.shared.slots.iter().enumerate() {
            if slot.used.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                *slot.state.lock().unwrap() = Some(state);
                return Some(Voice { shared: self.shared.clone(), index });
            }
        }
        None
    }

    fn base_state(&self, format: PcmFormat, source: Source) -> VoiceState {
        VoiceState {
            format,
            source,
            playing: false,
            looping: false,
            freq: format.rate,
            gain_target: [1.0; 2],
            gain_now: [0.0; 2],
            main: Cursor::new(),
            tail: Cursor::new(),
            tail_left: 0,
            tail_gain: [0.0; 2],
            snap_start: 0.0,
            snap_end: 0.0,
            snap_time: 0,
            snap_dur: 1,
            events: 0,
            reported: 0,
        }
    }

    /// A voice reading `bytes` bytes at `ptr` as a buffer of `format`
    /// frames. `None` when every voice slot is taken.
    ///
    /// # Safety
    /// The memory must stay readable until the voice is dropped.
    pub unsafe fn new_ring(&self, format: PcmFormat, ptr: *const u8, bytes: u32) -> Option<Voice> {
        let frames = u64::from(bytes / format.block_align()).max(1);
        self.new_voice(self.base_state(format, Source::Ring { ptr, frames }))
    }

    /// A voice playing queued blocks (see [`Voice::queue_block`]).
    pub fn new_queue(&self, format: PcmFormat) -> Option<Voice> {
        let queue = Queue { done: VecDeque::with_capacity(64), ..Default::default() };
        self.new_voice(self.base_state(format, Source::Queue(queue)))
    }

    /// Voices currently allocated.
    pub fn voice_count(&self) -> usize {
        self.shared.slots.iter().filter(|s| s.used.load(Ordering::Acquire)).count()
    }
}

/// Playback state of a voice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub playing: bool,
    pub looping: bool,
}

/// One voice. Dropping it removes it from the mix.
pub struct Voice {
    shared: Arc<Shared>,
    index: usize,
}

impl Drop for Voice {
    fn drop(&mut self) {
        let slot = &self.shared.slots[self.index];
        let state = slot.state.lock().unwrap().take();
        slot.used.store(false, Ordering::Release);
        drop(state);
    }
}

impl Voice {
    fn with<R>(&self, f: impl FnOnce(&mut VoiceState, &Shared) -> R) -> R {
        let mut guard = self.shared.slots[self.index].state.lock().unwrap();
        let state = guard.as_mut().expect("live voice has state");
        f(state, &self.shared)
    }

    /// Starts playing (or changes the looping mode of a playing voice).
    pub fn play(&self, looping: bool) {
        self.with(|s, shared| {
            if !s.playing {
                s.playing = true;
                s.gain_now = [0.0; 2];
                s.snap_start = s.main.pos;
                s.snap_end = s.main.pos;
                s.snap_time = shared.now_ns();
                s.snap_dur = 1;
            }
            s.looping = looping;
            if s.ring_frames().is_some() {
                s.main.end = if looping { None } else { s.ring_end_from(s.main.pos) };
            }
        })
    }

    /// Stops at the current play position; the audio fades out briefly.
    pub fn stop(&self) {
        self.with(|s, shared| {
            if !s.playing {
                return;
            }
            let pos = current_pos(s, shared);
            start_tail(s, shared);
            s.playing = false;
            if let Some(frames) = s.ring_frames() {
                let frame = (s.main.base + pos.floor() as u64) % frames;
                s.main.rebase(frame);
            }
            s.snap_start = s.main.pos;
            s.snap_end = s.main.pos;
        })
    }

    /// Moves the play position of a ring voice to `frame`.
    pub fn set_position(&self, frame: u64) {
        self.with(|s, shared| {
            let Some(frames) = s.ring_frames() else { return };
            if s.playing {
                start_tail(s, shared);
                s.gain_now = [0.0; 2];
            }
            s.main.rebase(frame.min(frames - 1));
            if s.playing && !s.looping {
                s.main.end = s.ring_end_from(0.0);
            }
            s.snap_start = 0.0;
            s.snap_end = 0.0;
            s.snap_time = shared.now_ns();
            s.snap_dur = 1;
        })
    }

    /// Play and write positions of a ring voice, in frames of the buffer.
    pub fn ring_position(&self) -> (u64, u64) {
        self.with(|s, shared| {
            let Some(frames) = s.ring_frames() else { return (0, 0) };
            if !s.playing {
                let frame = (s.main.base + s.main.pos.floor() as u64) % frames;
                return (frame, frame);
            }
            let play = current_pos(s, shared).floor() as u64;
            let write = s.main.rs.pushed().max(play);
            ((s.main.base + play) % frames, (s.main.base + write) % frames)
        })
    }

    pub fn status(&self) -> Status {
        self.with(|s, _| Status { playing: s.playing, looping: s.looping })
    }

    /// Linear per-channel gains; changes are ramped.
    pub fn set_gain(&self, gain: [f32; 2]) {
        self.with(|s, _| s.gain_target = gain)
    }

    /// Playback rate in source frames per second.
    pub fn set_frequency(&self, freq: u32) {
        self.with(|s, _| s.freq = freq.max(1))
    }

    /// Playback events so far (natural ends, finished blocks).
    pub fn events(&self) -> u64 {
        self.with(|s, _| s.events)
    }

    /// Appends a block of `bytes` bytes at `ptr` to a queue voice, played
    /// `repeats` times.
    ///
    /// # Safety
    /// The memory must stay readable until the block is reported done or
    /// removed by `reset_queue`.
    pub unsafe fn queue_block(&self, ptr: *const u8, bytes: u32, id: u64, repeats: u32) {
        self.with(|s, _| {
            let frames = u64::from(bytes / s.format.block_align());
            let Source::Queue(q) = &mut s.source else { return };
            let old_end = q.end();
            let block = Block { ptr, frames, id, loops_left: repeats.max(1) - 1 };
            if frames == 0 {
                q.done.reserve(1);
                q.done.push_back(id);
                return;
            }
            q.blocks.push_back(block);
            q.done.reserve(q.blocks.len());
            // Frames past the old end were read as silence; read them again.
            s.main.rs.rewind_to(old_end);
        })
    }

    /// Lets the block playing now finish its current repetition and go on
    /// with the next block (`waveOutBreakLoop`).
    pub fn break_loop(&self) {
        self.with(|s, _| {
            if let Source::Queue(q) = &mut s.source
                && let Some(front) = q.blocks.front_mut()
            {
                front.loops_left = 0;
                s.main.rs.rewind_to(q.front_start + front.frames);
            }
        })
    }

    /// Moves the ids of finished blocks into `out`.
    pub fn take_done(&self, out: &mut Vec<u64>) {
        self.with(|s, _| {
            if let Source::Queue(q) = &mut s.source {
                out.extend(q.done.drain(..));
            }
        })
    }

    /// Blocks queued and not yet finished.
    pub fn queued_blocks(&self) -> usize {
        self.with(|s, _| match &s.source {
            Source::Queue(q) => q.blocks.len(),
            Source::Ring { .. } => 0,
        })
    }

    /// Removes every queued block, returning their ids (finished ones
    /// first), and moves the position back to 0. The voice keeps its
    /// playing state.
    pub fn reset_queue(&self) -> Vec<u64> {
        self.with(|s, shared| {
            if s.playing {
                start_tail(s, shared);
                s.gain_now = [0.0; 2];
            }
            let Source::Queue(q) = &mut s.source else { return Vec::new() };
            let mut ids: Vec<u64> = q.done.drain(..).collect();
            ids.extend(q.blocks.drain(..).map(|b| b.id));
            q.front_start = 0;
            s.main.rebase(0);
            s.snap_start = 0.0;
            s.snap_end = 0.0;
            s.snap_time = shared.now_ns();
            s.reported = 0;
            ids
        })
    }

    /// Frames of a queue voice played since the last reset; never
    /// decreases between resets.
    pub fn queue_position(&self) -> u64 {
        self.with(|s, shared| {
            let Source::Queue(q) = &s.source else { return 0 };
            let end = q.end();
            let pos = if s.playing { current_pos(s, shared) } else { s.main.pos };
            let pos = (pos.floor() as u64).min(end.max(s.reported));
            s.reported = s.reported.max(pos);
            s.reported
        })
    }
}

/// Play position now, interpolated within the last mixed piece.
fn current_pos(s: &VoiceState, shared: &Shared) -> f64 {
    if !shared.interpolate {
        return s.snap_end;
    }
    let elapsed = shared.now_ns().saturating_sub(s.snap_time) as f64;
    let t = (elapsed / s.snap_dur.max(1) as f64).clamp(0.0, 1.0);
    s.snap_start + (s.snap_end - s.snap_start) * t
}

/// Lets the current sound fade out from a copy of the cursor.
fn start_tail(s: &mut VoiceState, shared: &Shared) {
    s.tail = s.main.clone();
    s.tail_left = (1.0 / shared.ramp_step) as u32;
    s.tail_gain = s.gain_now;
}

#[inline]
fn approach(now: f32, target: f32, step: f32) -> f32 {
    if now < target { (now + step).min(target) } else { (now - step).max(target) }
}

impl Renderer {
    pub fn rate(&self) -> u32 {
        self.shared.rate
    }

    /// Fills `out` with stereo frames.
    pub fn render_stereo(&mut self, out: &mut [[f32; 2]]) {
        for chunk in out.chunks_mut(MAX_PIECE) {
            self.piece(chunk.len());
            chunk.copy_from_slice(&self.scratch[..chunk.len()]);
        }
    }

    /// Fills an interleaved device buffer of `channels` channels.
    pub fn render_interleaved(&mut self, out: &mut [f32], channels: usize) {
        let channels = channels.max(1);
        for chunk in out.chunks_mut(MAX_PIECE * channels) {
            let frames = chunk.len() / channels;
            self.piece(frames);
            for (frame, mixed) in chunk.chunks_mut(channels).zip(self.scratch.iter()) {
                match frame.len() {
                    1 => frame[0] = 0.5 * (mixed[0] + mixed[1]),
                    _ => {
                        frame[0] = mixed[0];
                        frame[1] = mixed[1];
                        for extra in &mut frame[2..] {
                            *extra = 0.0;
                        }
                    }
                }
            }
        }
    }

    /// Mixes `frames` frames into the scratch buffer.
    fn piece(&mut self, frames: usize) {
        let shared = &*self.shared;
        let out = &mut self.scratch[..frames];
        out.fill([0.0; 2]);
        let now = shared.now_ns();
        let dur = (frames as u64 * 1_000_000_000) / u64::from(shared.rate);
        for slot in shared.slots.iter() {
            if !slot.used.load(Ordering::Acquire) {
                continue;
            }
            let Some(mut guard) = lock_for_render(&slot.state) else { continue };
            if let Some(state) = guard.as_mut() {
                mix_voice(state, shared, out, now, dur);
            }
        }
        let master = [f32::from_bits(shared.master[0].load(Ordering::Relaxed)), f32::from_bits(shared.master[1].load(Ordering::Relaxed))];
        for frame in out.iter_mut() {
            frame[0] = (frame[0] * master[0]).clamp(-1.0, 1.0);
            frame[1] = (frame[1] * master[1]).clamp(-1.0, 1.0);
        }
        shared.rendered.fetch_add(frames as u64, Ordering::AcqRel);
        if let Ok(listeners) = shared.listeners.try_lock() {
            for thread in listeners.iter() {
                thread.unpark();
            }
        }
    }
}

/// Longest the audio thread waits for a voice held by a control call.
const RENDER_LOCK_SPIN: std::time::Duration = std::time::Duration::from_micros(50);

/// Takes a voice lock without blocking: control calls hold it for well
/// under a microsecond, so a short spin rides out a guest thread that
/// polls a cursor in a tight loop. A voice still busy after the spin is
/// skipped for this piece.
fn lock_for_render<T>(mutex: &Mutex<T>) -> Option<std::sync::MutexGuard<'_, T>> {
    let mut started: Option<Instant> = None;
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => {
                let start = *started.get_or_insert_with(Instant::now);
                if start.elapsed() > RENDER_LOCK_SPIN {
                    return None;
                }
                std::hint::spin_loop();
            }
        }
    }
}

fn mix_voice(s: &mut VoiceState, shared: &Shared, out: &mut [[f32; 2]], now: u64, dur: u64) {
    let rate = f64::from(shared.rate);
    let step = f64::from(s.freq) / rate;
    let kernel = Kernel::for_step(step);
    let ramp = shared.ramp_step;

    if s.tail_left > 0 {
        let n = (s.tail_left as usize).min(out.len());
        let mut gain = s.tail_gain;
        for frame in out[..n].iter_mut() {
            let needed = Resampler::needed(s.tail.pos, kernel);
            while s.tail.rs.pushed() < needed {
                let v = read_frame(&s.format, &s.source, &s.tail, s.tail.rs.pushed());
                s.tail.rs.push(v);
            }
            gain[0] = approach(gain[0], 0.0, ramp);
            gain[1] = approach(gain[1], 0.0, ramp);
            let v = s.tail.rs.sample(s.tail.pos, kernel);
            frame[0] += v[0] * gain[0];
            frame[1] += v[1] * gain[1];
            s.tail.pos += step;
        }
        s.tail_gain = gain;
        s.tail_left -= n as u32;
    }

    if !s.playing {
        return;
    }
    s.snap_start = s.main.pos;
    let mut ended = false;
    for frame in out.iter_mut() {
        match &mut s.source {
            Source::Ring { .. } => {
                if s.main.end.is_some_and(|end| s.main.pos >= end as f64) {
                    ended = true;
                    break;
                }
            }
            Source::Queue(q) => {
                while let Some(front) = q.blocks.front_mut() {
                    if s.main.pos < (q.front_start + front.frames) as f64 {
                        break;
                    }
                    q.front_start += front.frames;
                    if front.loops_left > 0 {
                        front.loops_left -= 1;
                    } else {
                        let id = front.id;
                        q.blocks.pop_front();
                        // Capacity was reserved by `queue_block`.
                        q.done.push_back(id);
                        s.events += 1;
                    }
                }
                if q.blocks.is_empty() {
                    // Starved: the position waits at the end of the data.
                    s.main.pos = s.main.pos.min(q.front_start as f64);
                    break;
                }
            }
        }
        let needed = Resampler::needed(s.main.pos, kernel);
        while s.main.rs.pushed() < needed {
            let v = read_frame(&s.format, &s.source, &s.main, s.main.rs.pushed());
            s.main.rs.push(v);
        }
        s.gain_now[0] = approach(s.gain_now[0], s.gain_target[0], ramp);
        s.gain_now[1] = approach(s.gain_now[1], s.gain_target[1], ramp);
        let v = s.main.rs.sample(s.main.pos, kernel);
        frame[0] += v[0] * s.gain_now[0];
        frame[1] += v[1] * s.gain_now[1];
        s.main.pos += step;
    }
    if ended {
        // A one-shot buffer stops at its end and rewinds to the start.
        s.playing = false;
        s.main.rebase(0);
        s.events += 1;
        s.snap_start = 0.0;
        s.snap_end = 0.0;
        return;
    }
    s.snap_end = s.main.pos;
    s.snap_time = now;
    s.snap_dur = dur.max(1);
}
