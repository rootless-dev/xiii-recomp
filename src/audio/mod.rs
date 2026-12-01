//! Host audio: a float software mixer feeding the CoreAudio output.
//!
//! The game's sound code (DirectSound and `waveOut`, implemented in
//! `win32::dsound` and `win32::waveout`) drives [`Voice`]s of a [`Mixer`].
//! Voices read PCM straight from guest memory, are converted to the device
//! rate by a windowed-sinc resampler, scaled by per-channel gains and
//! summed. The [`Engine`] owns the mixer and its output: the default
//! device, or a null sink that consumes audio in real time when there is no
//! device (or when `XIII_AUDIO=null` asks for silence), so that play
//! cursors and block completions keep following the clock either way.

pub mod format;
pub mod mixer;
pub mod output;
pub mod resample;

#[cfg(test)]
pub mod tests;

pub use format::{PcmFormat, SampleKind};
#[cfg(test)]
pub use mixer::Renderer;
pub use mixer::{Mixer, Voice};

/// A mixer and the output consuming it.
pub struct Engine {
    pub mixer: Mixer,
    output: output::Output,
}

impl Engine {
    /// The default output device, or the null sink when it cannot be
    /// opened or `XIII_AUDIO=null` is set. Test builds always use the null
    /// sink.
    pub fn open_default() -> Engine {
        if cfg!(test) || std::env::var("XIII_AUDIO").is_ok_and(|v| v.eq_ignore_ascii_case("null")) {
            return Engine::null();
        }
        match output::open_device() {
            Ok((mixer, output)) => Engine { mixer, output },
            Err(error) => {
                eprintln!("xiii-recomp: audio output unavailable ({error}); using a null sink");
                Engine::null()
            }
        }
    }

    /// The null sink at 48 kHz.
    pub fn null() -> Engine {
        let (mixer, output) = output::open_null();
        Engine { mixer, output }
    }

    /// A mixer without an output: the caller renders by hand, and cursors
    /// move by whole rendered pieces.
    #[cfg(test)]
    pub fn manual(rate: u32) -> (Engine, Renderer) {
        let (mixer, renderer) = Mixer::new(rate, false);
        (Engine { mixer, output: output::Output::none("manual") }, renderer)
    }

    /// What the audio goes to, for diagnostics.
    pub fn description(&self) -> &str {
        self.output.description()
    }
}
