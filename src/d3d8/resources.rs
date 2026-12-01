//! Textures, surfaces and vertex/index buffers.
//!
//! Every resource the guest can lock keeps its contents in guest memory
//! (`GuestBlock`) in the D3D layout, so lock pointers are guest addresses.
//! Unlocking marks the data dirty; the device uploads dirty data to the
//! GPU (in command order, through a blit) before the next draw that uses
//! it. Render targets track the opposite direction: after the GPU writes
//! them, a lock first reads the GPU copy back.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use objc2::runtime::ProtocolObject;
use objc2_metal::{MTLBlitCommandEncoder, MTLBuffer, MTLOrigin, MTLRegion, MTLSize, MTLTexture};

use super::device::Device;
use super::format::{self, FormatInfo, Storage};
use super::gpu::{self, Gpu, MtlBuffer, MtlTexture};
use super::types::*;
use crate::mem::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE};
use crate::win32::Process;

/// A zeroed block of guest memory, released on drop. Small blocks come
/// from the process heap so that thousands of small textures do not each
/// take a 64 KiB allocation-granularity region of the address space.
pub struct GuestBlock {
    pub addr: u32,
    pub size: u32,
    from_heap: bool,
    process: Arc<Process>,
}

const HEAP_BLOCK_LIMIT: u32 = 0x8000;

impl GuestBlock {
    pub fn new(process: &Arc<Process>, size: u32) -> Option<GuestBlock> {
        let size = size.max(1);
        if size < HEAP_BLOCK_LIMIT {
            let mut heaps = process.heaps.lock().unwrap();
            let addr = heaps.get_mut(process.process_heap)?.alloc(&process.mem, size, crate::win32::heap::HEAP_ZERO_MEMORY)?;
            return Some(GuestBlock { addr, size, from_heap: true, process: process.clone() });
        }
        let addr = process.mem.alloc(0, size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).ok()?;
        Some(GuestBlock { addr, size, from_heap: false, process: process.clone() })
    }

    pub fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.process.mem.host_ptr(self.addr), self.size as usize) }
    }

    #[allow(clippy::mut_from_ref)]
    pub fn bytes_mut(&self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.process.mem.host_ptr(self.addr), self.size as usize) }
    }
}

impl Drop for GuestBlock {
    fn drop(&mut self) {
        if self.from_heap {
            let mut heaps = self.process.heaps.lock().unwrap();
            if let Some(heap) = heaps.get_mut(self.process.process_heap) {
                heap.free(&self.process.mem, self.addr);
            }
        } else {
            let _ = self.process.mem.free(self.addr, 0, MEM_RELEASE);
        }
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageKind {
    Texture,
    Cube,
    /// A stand-alone surface: back buffer, depth buffer, render target or
    /// image surface.
    Surface,
}

#[derive(Default)]
struct Sub {
    dirty: bool,
    gpu_newer: bool,
    locked: bool,
    lock_flags: u32,
}

pub struct ImageInner {
    pub texture: Option<MtlTexture>,
    shadow: Option<GuestBlock>,
    subs: Vec<Sub>,
}

/// A texture, cube texture or surface with all its levels.
pub struct Image {
    pub id: u64,
    pub kind: ImageKind,
    pub format: u32,
    pub info: FormatInfo,
    pub width: u32,
    pub height: u32,
    pub levels: u32,
    pub usage: u32,
    pub pool: u32,
    pub gpu: Arc<Gpu>,
    pub process: Arc<Process>,
    owner: Weak<Device>,
    inner: Mutex<ImageInner>,
}

// Metal textures may be used from any thread; all mutable state is
// behind the mutex.
unsafe impl Send for Image {}
unsafe impl Sync for Image {}

/// Starts a render target of a format without alpha as opaque black. Draws
/// into such a target never write alpha and clears set it to one, so the
/// stored alpha stays one and the texture samples opaque, as Direct3D
/// reads the missing channel.
fn fill_opaque_black(texture: &MtlTexture, width: u32, height: u32, levels: u32, faces: u32) {
    let pixels = vec![0xff00_0000u32; width as usize * height as usize];
    for face in 0..faces {
        for level in 0..levels {
            let (w, h) = ((width >> level).max(1) as usize, (height >> level).max(1) as usize);
            let region = MTLRegion { origin: MTLOrigin { x: 0, y: 0, z: 0 }, size: MTLSize { width: w, height: h, depth: 1 } };
            let bytes = std::ptr::NonNull::new(pixels.as_ptr() as *mut std::ffi::c_void).expect("pixel buffer");
            // SAFETY: `pixels` holds at least `w * h` 4-byte texels and the
            // texture is in shared storage.
            unsafe { texture.replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(region, level as usize, face as usize, bytes, w * 4, w * h * 4) };
        }
    }
}

/// Number of mip levels of a full chain.
pub fn full_chain(width: u32, height: u32) -> u32 {
    32 - width.max(height).max(1).leading_zeros()
}

impl Image {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        owner: &Weak<Device>,
        gpu: &Arc<Gpu>,
        process: &Arc<Process>,
        kind: ImageKind,
        width: u32,
        height: u32,
        levels: u32,
        usage: u32,
        format: u32,
        pool: u32,
    ) -> Result<Arc<Image>, HResult> {
        let info = FormatInfo::of(format).ok_or(D3DERR_INVALIDCALL)?;
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err(D3DERR_INVALIDCALL);
        }
        if kind == ImageKind::Cube && width != height {
            return Err(D3DERR_INVALIDCALL);
        }
        let max = full_chain(width, height);
        let levels = if levels == 0 { max } else { levels.min(max) };
        let levels = if info.is_depth() || usage & USAGE_RENDERTARGET != 0 && kind == ImageKind::Surface { 1 } else { levels };
        let faces = if kind == ImageKind::Cube { 6 } else { 1 };
        let texture = if pool == POOL_SYSTEMMEM || pool == POOL_SCRATCH {
            None
        } else {
            let mtl_format = match info.storage {
                Storage::Bgra8 => gpu::COLOR_FORMAT,
                Storage::Signed => objc2_metal::MTLPixelFormat::RGBA8Snorm,
                Storage::Depth => gpu::DEPTH_FORMAT,
                Storage::Block => match format {
                    fmt::DXT1 => objc2_metal::MTLPixelFormat::BC1_RGBA,
                    fmt::DXT2 | fmt::DXT3 => objc2_metal::MTLPixelFormat::BC2_RGBA,
                    _ => objc2_metal::MTLPixelFormat::BC3_RGBA,
                },
            };
            let rt = usage & USAGE_RENDERTARGET != 0;
            let texture = gpu.new_texture(mtl_format, width, height, levels, kind == ImageKind::Cube, rt).ok_or(D3DERR_OUTOFVIDEOMEMORY)?;
            if rt && matches!(format, fmt::X8R8G8B8 | fmt::R5G6B5 | fmt::X1R5G5B5) {
                fill_opaque_black(&texture, width, height, levels, if kind == ImageKind::Cube { 6 } else { 1 });
            }
            Some(texture)
        };
        let subs = (0..faces * levels).map(|_| Sub::default()).collect();
        Ok(Arc::new(Image {
            id: next_id(),
            kind,
            format,
            info,
            width,
            height,
            levels,
            usage,
            pool,
            gpu: gpu.clone(),
            process: process.clone(),
            owner: owner.clone(),
            inner: Mutex::new(ImageInner { texture, shadow: None, subs }),
        }))
    }

    pub fn faces(&self) -> u32 {
        if self.kind == ImageKind::Cube { 6 } else { 1 }
    }

    pub fn level_size(&self, level: u32) -> (u32, u32) {
        ((self.width >> level).max(1), (self.height >> level).max(1))
    }

    fn sub_index(&self, face: u32, level: u32) -> usize {
        (face * self.levels + level) as usize
    }

    fn pitch(&self, level: u32) -> u32 {
        self.info.pitch(self.level_size(level).0)
    }

    fn level_bytes(&self, level: u32) -> u32 {
        let (w, h) = self.level_size(level);
        self.info.level_size(w, h)
    }

    /// Offset of a subresource in the shadow copy.
    fn shadow_offset(&self, face: u32, level: u32) -> u32 {
        let per_face: u32 = (0..self.levels).map(|l| self.level_bytes(l)).sum();
        face * per_face + (0..level).map(|l| self.level_bytes(l)).sum::<u32>()
    }

    fn shadow_size(&self) -> u32 {
        self.shadow_offset(self.faces(), 0)
    }

    pub fn texture(&self) -> Option<MtlTexture> {
        self.inner.lock().unwrap().texture.clone()
    }

    /// Locks a subresource and returns the guest pointer and row pitch.
    pub fn lock(&self, face: u32, level: u32, rect: Option<Rect>, flags: u32) -> Result<(u32, u32), HResult> {
        if face >= self.faces() || level >= self.levels {
            return Err(D3DERR_INVALIDCALL);
        }
        if self.info.is_depth() {
            return Err(D3DERR_INVALIDCALL);
        }
        let sub = self.sub_index(face, level);
        let needs_sync = self.inner.lock().unwrap().subs[sub].gpu_newer && flags & LOCK_DISCARD == 0;
        if needs_sync && let Some(device) = self.owner.upgrade() {
            device.finish();
        }
        let mut inner = self.inner.lock().unwrap();
        if inner.subs[sub].locked {
            return Err(D3DERR_INVALIDCALL);
        }
        if inner.shadow.is_none() {
            inner.shadow = Some(GuestBlock::new(&self.process, self.shadow_size()).ok_or(E_OUTOFMEMORY)?);
        }
        if inner.subs[sub].gpu_newer {
            if flags & LOCK_DISCARD == 0 {
                self.read_back(&mut inner, face, level);
            }
            inner.subs[sub].gpu_newer = false;
        }
        let pitch = self.pitch(level);
        let mut offset = self.shadow_offset(face, level);
        if let Some(r) = rect {
            let (w, h) = self.level_size(level);
            if r.left < 0 || r.top < 0 || r.right as u32 > w || r.bottom as u32 > h || r.left >= r.right || r.top >= r.bottom {
                return Err(D3DERR_INVALIDCALL);
            }
            offset += self.info.offset(pitch, r.left as u32, r.top as u32);
        }
        let s = &mut inner.subs[sub];
        s.locked = true;
        s.lock_flags = flags;
        Ok((inner.shadow.as_ref().unwrap().addr + offset, pitch))
    }

    pub fn unlock(&self, face: u32, level: u32) -> Result<(), HResult> {
        if face >= self.faces() || level >= self.levels {
            return Err(D3DERR_INVALIDCALL);
        }
        let mut inner = self.inner.lock().unwrap();
        let s = &mut inner.subs[self.sub_index(face, level)];
        if !s.locked {
            return Err(D3DERR_INVALIDCALL);
        }
        s.locked = false;
        if s.lock_flags & LOCK_READONLY == 0 {
            s.dirty = true;
        }
        Ok(())
    }

    /// Marks every level the GPU wrote as newer than the shadow copy.
    pub fn mark_rendered(&self, face: u32, level: u32) {
        let mut inner = self.inner.lock().unwrap();
        let i = self.sub_index(face, level);
        inner.subs[i].gpu_newer = true;
    }

    pub fn needs_upload(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.texture.is_some() && inner.subs.iter().any(|s| s.dirty)
    }

    /// Encodes copies of every dirty subresource from the shadow copy to
    /// the texture.
    pub fn encode_upload(&self, blit: &ProtocolObject<dyn MTLBlitCommandEncoder>) {
        let mut inner = self.inner.lock().unwrap();
        let Some(texture) = inner.texture.clone() else { return };
        let Some(shadow) = inner.shadow.as_ref() else { return };
        let data = shadow.bytes();
        let mut staging = Vec::new();
        let mut uploads = Vec::new();
        for face in 0..self.faces() {
            for level in 0..self.levels {
                let i = self.sub_index(face, level);
                if !inner.subs[i].dirty {
                    continue;
                }
                let (w, h) = self.level_size(level);
                let off = self.shadow_offset(face, level) as usize;
                let pitch = self.pitch(level) as usize;
                let rows = self.info.rows(h) as usize;
                let src = &data[off..off + pitch * rows];
                let start = staging.len();
                let gpu_pitch = if self.info.is_block() {
                    staging.extend_from_slice(src);
                    pitch
                } else {
                    let mut converted = Vec::new();
                    format::to_gpu_rows(&self.info, src, pitch, w as usize, rows, &mut converted);
                    staging.extend_from_slice(&converted);
                    w as usize * 4
                };
                uploads.push((face, level, w, h, start, gpu_pitch, staging.len() - start));
                let pad = staging.len().next_multiple_of(16) - staging.len();
                staging.extend(std::iter::repeat_n(0, pad));
            }
        }
        for s in inner.subs.iter_mut() {
            s.dirty = false;
        }
        drop(inner);
        let Some(buffer) = self.gpu.new_buffer_with(&staging) else { return };
        for (face, level, w, h, start, pitch, len) in uploads {
            unsafe {
                blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    &buffer,
                    start,
                    pitch,
                    len,
                    MTLSize { width: w as usize, height: h as usize, depth: 1 },
                    &texture,
                    face as usize,
                    level as usize,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                );
            }
        }
    }

    /// Copies a GPU-written subresource into the shadow copy. The GPU must
    /// be idle.
    fn read_back(&self, inner: &mut ImageInner, face: u32, level: u32) {
        let Some(texture) = inner.texture.clone() else { return };
        let Some(shadow) = inner.shadow.as_ref() else { return };
        if self.info.storage != Storage::Bgra8 {
            return;
        }
        let (w, h) = self.level_size(level);
        let region = MTLRegion { origin: MTLOrigin { x: 0, y: 0, z: 0 }, size: MTLSize { width: w as usize, height: h as usize, depth: 1 } };
        let off = self.shadow_offset(face, level) as usize;
        let pitch = self.pitch(level) as usize;
        let dst = &mut shadow.bytes_mut()[off..off + pitch * h as usize];
        // The GPU stores B, G, R, A bytes: the locked layout of A8R8G8B8 and
        // X8R8G8B8 itself, copied straight into the shadow (the engine reads
        // the whole back buffer back every frame when ReduceMouseLag is on).
        if matches!(self.format, fmt::A8R8G8B8 | fmt::X8R8G8B8) && pitch == w as usize * 4 {
            // SAFETY: `dst` holds `pitch * h` bytes.
            unsafe {
                texture.getBytes_bytesPerRow_bytesPerImage_fromRegion_mipmapLevel_slice(
                    std::ptr::NonNull::new(dst.as_mut_ptr().cast()).unwrap(),
                    pitch,
                    pitch * h as usize,
                    region,
                    level as usize,
                    face as usize,
                );
            }
            return;
        }
        let mut rows = vec![0u8; (w * h * 4) as usize];
        // SAFETY: `rows` holds `w * h` 4-byte texels.
        unsafe {
            texture.getBytes_bytesPerRow_bytesPerImage_fromRegion_mipmapLevel_slice(
                std::ptr::NonNull::new(rows.as_mut_ptr().cast()).unwrap(),
                (w * 4) as usize,
                (w * h * 4) as usize,
                region,
                level as usize,
                face as usize,
            );
        }
        format::from_gpu_rows(&self.info, &rows, w as usize, h as usize, dst, pitch);
    }

    /// Reads a subresource as 0xAARRGGBB pixels (the GPU must be idle when
    /// it was rendered to).
    pub fn read_pixels(&self, face: u32, level: u32) -> Vec<u32> {
        let mut inner = self.inner.lock().unwrap();
        let (w, h) = self.level_size(level);
        let sub = self.sub_index(face, level);
        if inner.shadow.is_none() {
            match GuestBlock::new(&self.process, self.shadow_size()) {
                Some(block) => inner.shadow = Some(block),
                None => return Vec::new(),
            }
        }
        if inner.subs[sub].gpu_newer {
            self.read_back(&mut inner, face, level);
            inner.subs[sub].gpu_newer = false;
        }
        let shadow = inner.shadow.as_ref().unwrap().bytes();
        let off = self.shadow_offset(face, level) as usize;
        let pitch = self.pitch(level) as usize;
        let bpp = (self.info.bits / 8) as usize;
        let mut out = Vec::with_capacity((w * h) as usize);
        for y in 0..h as usize {
            for x in 0..w as usize {
                let p = off + y * pitch + x * bpp;
                out.push(format::decode_pixel(self.format, &shadow[p..p + bpp]));
            }
        }
        out
    }

    /// Copies `rect` of a subresource into another image's subresource at
    /// `(dx, dy)` through the shadow copies. Formats must match.
    #[allow(clippy::too_many_arguments)]
    pub fn copy_rect_to(&self, face: u32, level: u32, rect: Rect, dst: &Image, dface: u32, dlevel: u32, dx: u32, dy: u32) -> Result<(), HResult> {
        if self.format != dst.format && !(is_xrgb_pair(self.format, dst.format)) {
            return Err(D3DERR_INVALIDCALL);
        }
        let (sw, sh) = self.level_size(level);
        let (dw, dh) = dst.level_size(dlevel);
        if rect.left < 0 || rect.top < 0 || rect.right as u32 > sw || rect.bottom as u32 > sh || rect.width() <= 0 || rect.height() <= 0 {
            return Err(D3DERR_INVALIDCALL);
        }
        if dx + rect.width() as u32 > dw || dy + rect.height() as u32 > dh {
            return Err(D3DERR_INVALIDCALL);
        }
        let (src_ptr, src_pitch) = self.lock(face, level, Some(rect), LOCK_READONLY)?;
        let dst_rect = Rect::new(dx as i32, dy as i32, dx as i32 + rect.width(), dy as i32 + rect.height());
        let locked = dst.lock(dface, dlevel, Some(dst_rect), 0);
        let result = match locked {
            Ok((dst_ptr, dst_pitch)) => {
                let rows = self.info.rows(rect.height() as u32).min(if self.info.is_block() { u32::MAX } else { rect.height() as u32 });
                let row_bytes = if self.info.is_block() { self.info.pitch(rect.width() as u32) } else { rect.width() as u32 * self.info.bits / 8 };
                let mem = &self.process.mem;
                for r in 0..rows {
                    let bytes = mem.read_bytes(src_ptr + r * src_pitch, row_bytes).map_err(|_| D3DERR_INVALIDCALL)?;
                    mem.write_bytes(dst_ptr + r * dst_pitch, &bytes).map_err(|_| D3DERR_INVALIDCALL)?;
                }
                dst.unlock(dface, dlevel)
            }
            Err(e) => Err(e),
        };
        self.unlock(face, level)?;
        result
    }
}

fn is_xrgb_pair(a: u32, b: u32) -> bool {
    matches!((a, b), (fmt::X8R8G8B8, fmt::A8R8G8B8) | (fmt::A8R8G8B8, fmt::X8R8G8B8))
}

/// A view of one level of one face of an image.
#[derive(Clone)]
pub struct SurfaceRef {
    pub image: Arc<Image>,
    pub face: u32,
    pub level: u32,
}

impl SurfaceRef {
    pub fn whole(image: Arc<Image>) -> Self {
        SurfaceRef { image, face: 0, level: 0 }
    }

    pub fn size(&self) -> (u32, u32) {
        self.image.level_size(self.level)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferKind {
    Vertex,
    Index,
}

struct BufferInner {
    gpu: Option<MtlBuffer>,
    dirty: bool,
    locks: u32,
}

/// A vertex or index buffer.
pub struct Buffer {
    pub id: u64,
    pub kind: BufferKind,
    pub length: u32,
    pub usage: u32,
    /// FVF of a vertex buffer, `D3DFMT_INDEX16/32` of an index buffer.
    pub format: u32,
    pub pool: u32,
    shadow: GuestBlock,
    gpu_ctx: Arc<Gpu>,
    inner: Mutex<BufferInner>,
}

unsafe impl Send for Buffer {}
unsafe impl Sync for Buffer {}

impl Buffer {
    pub fn new(gpu: &Arc<Gpu>, process: &Arc<Process>, kind: BufferKind, length: u32, usage: u32, format: u32, pool: u32) -> Result<Arc<Buffer>, HResult> {
        if length == 0 || (kind == BufferKind::Index && format != fmt::INDEX16 && format != fmt::INDEX32) {
            return Err(D3DERR_INVALIDCALL);
        }
        let shadow = GuestBlock::new(process, length).ok_or(E_OUTOFMEMORY)?;
        Ok(Arc::new(Buffer {
            id: next_id(),
            kind,
            length,
            usage,
            format,
            pool,
            shadow,
            gpu_ctx: gpu.clone(),
            inner: Mutex::new(BufferInner { gpu: None, dirty: true, locks: 0 }),
        }))
    }

    pub fn is_dynamic(&self) -> bool {
        self.usage & USAGE_DYNAMIC != 0
    }

    pub fn index_size(&self) -> u32 {
        if self.format == fmt::INDEX32 { 4 } else { 2 }
    }

    /// Locks `size` bytes at `offset` (0 and 0 lock everything) and returns
    /// the guest pointer. The contents stay valid across locks: a
    /// discarding lock returns the same memory, which is safe because draws
    /// take their own copy of dynamic data.
    pub fn lock(&self, offset: u32, size: u32, flags: u32) -> Result<u32, HResult> {
        let size = if size == 0 { self.length.saturating_sub(offset) } else { size };
        if offset > self.length || offset + size > self.length {
            return Err(D3DERR_INVALIDCALL);
        }
        let mut inner = self.inner.lock().unwrap();
        inner.locks += 1;
        if flags & LOCK_READONLY == 0 {
            inner.dirty = true;
        }
        Ok(self.shadow.addr + offset)
    }

    pub fn unlock(&self) -> Result<(), HResult> {
        let mut inner = self.inner.lock().unwrap();
        if inner.locks == 0 {
            return Err(D3DERR_INVALIDCALL);
        }
        inner.locks -= 1;
        Ok(())
    }

    pub fn bytes(&self) -> &[u8] {
        self.shadow.bytes()
    }

    /// The GPU copy of a static buffer, refreshed when the guest changed it.
    pub fn gpu_buffer(&self) -> Option<MtlBuffer> {
        let mut inner = self.inner.lock().unwrap();
        if inner.dirty || inner.gpu.is_none() {
            inner.gpu = self.gpu_ctx.new_buffer_with(self.shadow.bytes());
            inner.dirty = false;
        }
        inner.gpu.clone()
    }
}

/// Writes `data` into a shared Metal buffer at `offset`.
pub fn write_buffer(buffer: &ProtocolObject<dyn MTLBuffer>, offset: usize, data: &[u8]) {
    unsafe {
        let dst = buffer.contents().as_ptr().cast::<u8>().add(offset);
        std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
    }
}
