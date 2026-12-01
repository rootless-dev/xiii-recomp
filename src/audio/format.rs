//! PCM sample formats that voices read.

/// Layout of one sample of one channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleKind {
    /// Unsigned 8-bit, silence at 0x80.
    U8,
    I16,
    /// Signed 24-bit packed in three bytes.
    I24,
    I32,
    F32,
}

impl SampleKind {
    pub fn bytes(self) -> u32 {
        match self {
            SampleKind::U8 => 1,
            SampleKind::I16 => 2,
            SampleKind::I24 => 3,
            SampleKind::I32 | SampleKind::F32 => 4,
        }
    }
}

/// An interleaved PCM stream format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmFormat {
    pub rate: u32,
    pub channels: u16,
    pub kind: SampleKind,
}

/// Highest channel count a voice accepts.
pub const MAX_CHANNELS: u16 = 2;

impl PcmFormat {
    pub fn new(rate: u32, channels: u16, kind: SampleKind) -> Self {
        PcmFormat { rate, channels, kind }
    }

    #[cfg(test)]
    pub fn pcm16(rate: u32, channels: u16) -> Self {
        Self::new(rate, channels, SampleKind::I16)
    }

    /// Bytes per frame (`nBlockAlign`).
    pub fn block_align(&self) -> u32 {
        self.kind.bytes() * u32::from(self.channels)
    }

    /// Decodes the frame at `ptr` into stereo floats in [-1, 1]. Mono is
    /// duplicated on both sides.
    ///
    /// # Safety
    /// `ptr` must point at `block_align()` readable bytes.
    #[inline]
    pub unsafe fn read_frame(&self, ptr: *const u8) -> [f32; 2] {
        let step = self.kind.bytes() as usize;
        let left = unsafe { read_sample(self.kind, ptr) };
        if self.channels == 1 {
            [left, left]
        } else {
            [left, unsafe { read_sample(self.kind, ptr.add(step)) }]
        }
    }
}

/// Reads one sample. Guest code may be writing the same bytes from another
/// thread, as it does to a sound card's buffer; volatile reads keep the
/// compiler from assuming the bytes are stable.
#[inline]
unsafe fn read_sample(kind: SampleKind, ptr: *const u8) -> f32 {
    unsafe {
        match kind {
            SampleKind::U8 => (f32::from(ptr.read_volatile()) - 128.0) * (1.0 / 128.0),
            SampleKind::I16 => {
                let v = i16::from_le_bytes([ptr.read_volatile(), ptr.add(1).read_volatile()]);
                f32::from(v) * (1.0 / 32768.0)
            }
            SampleKind::I24 => {
                let b = [0, ptr.read_volatile(), ptr.add(1).read_volatile(), ptr.add(2).read_volatile()];
                (i32::from_le_bytes(b) >> 8) as f32 * (1.0 / 8_388_608.0)
            }
            SampleKind::I32 => {
                let b = [ptr.read_volatile(), ptr.add(1).read_volatile(), ptr.add(2).read_volatile(), ptr.add(3).read_volatile()];
                i32::from_le_bytes(b) as f32 * (1.0 / 2_147_483_648.0)
            }
            SampleKind::F32 => {
                let b = [ptr.read_volatile(), ptr.add(1).read_volatile(), ptr.add(2).read_volatile(), ptr.add(3).read_volatile()];
                f32::from_le_bytes(b)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_every_sample_kind() {
        let u8_frame = [0u8, 255];
        let f = PcmFormat::new(8000, 2, SampleKind::U8);
        assert_eq!(f.block_align(), 2);
        let [l, r] = unsafe { f.read_frame(u8_frame.as_ptr()) };
        assert_eq!(l, -1.0);
        assert!((r - 127.0 / 128.0).abs() < 1e-6);

        let i16_frame = (-16384i16).to_le_bytes();
        let f = PcmFormat::pcm16(22050, 1);
        assert_eq!(unsafe { f.read_frame(i16_frame.as_ptr()) }, [-0.5, -0.5]);

        let i24 = [0x00, 0x00, 0x40];
        let f = PcmFormat::new(48000, 1, SampleKind::I24);
        assert_eq!(unsafe { f.read_frame(i24.as_ptr()) }[0], 0.5);

        let i32_frame = i32::MIN.to_le_bytes();
        let f = PcmFormat::new(48000, 1, SampleKind::I32);
        assert_eq!(unsafe { f.read_frame(i32_frame.as_ptr()) }[0], -1.0);

        let mut float = Vec::new();
        float.extend_from_slice(&0.25f32.to_le_bytes());
        float.extend_from_slice(&(-0.75f32).to_le_bytes());
        let f = PcmFormat::new(48000, 2, SampleKind::F32);
        assert_eq!(f.block_align(), 8);
        assert_eq!(unsafe { f.read_frame(float.as_ptr()) }, [0.25, -0.75]);
    }
}
