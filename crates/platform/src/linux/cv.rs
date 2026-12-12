//! Buffers de vídeo compartibles entre hilos y pools para Linux.
//!
//! Replica la interfaz segura de `cv.rs` (macOS) sobre memoria alineada en RAM
//! con conteo de referencias (`Arc`), soportando BGRA32, NV12 (video/full range)
//! y máscaras de 1 canal (R8).

use parking_lot::Mutex;
use std::sync::Arc;

/// Formatos compatibles con los códigos FourCC de CoreVideo para mantener una
/// representación uniforme en todo el motor.
pub const PIXEL_FORMAT_BGRA: u32 = u32::from_be_bytes(*b"BGRA");
pub const PIXEL_FORMAT_NV12_VIDEO: u32 = u32::from_be_bytes(*b"420v");
pub const PIXEL_FORMAT_NV12_FULL: u32 = u32::from_be_bytes(*b"420f");
pub const PIXEL_FORMAT_R8: u32 = u32::from_be_bytes(*b"L008");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

#[derive(Debug)]
struct PlaneStorage {
    data: Vec<u8>,
    stride: usize,
    width: usize,
    height: usize,
}

#[derive(Debug)]
struct BufferInner {
    width: usize,
    height: usize,
    pixel_format: u32,
    matrix: ColorMatrix,
    is_p3: bool,
    planes: Vec<PlaneStorage>,
}

/// Buffer de píxeles inmutable con conteo de referencias, compartible entre hilos.
#[derive(Clone, Debug)]
pub struct PixelBuffer(Arc<BufferInner>);

impl PartialEq for PixelBuffer {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PixelBuffer {}

impl PixelBuffer {
    pub fn width(&self) -> usize {
        self.0.width
    }

    pub fn height(&self) -> usize {
        self.0.height
    }

    pub fn pixel_format(&self) -> u32 {
        self.0.pixel_format
    }

    pub fn is_planar(&self) -> bool {
        self.0.planes.len() > 1
    }

    pub fn plane_count(&self) -> usize {
        self.0.planes.len()
    }

    pub fn is_bt601(&self) -> bool {
        self.0.matrix == ColorMatrix::Bt601
    }

    pub fn is_p3(&self) -> bool {
        self.0.is_p3
    }

    pub fn color_matrix(&self) -> ColorMatrix {
        self.0.matrix
    }

    pub fn lock_read(&self) -> Option<ReadLock<'_>> {
        Some(ReadLock { inner: &self.0 })
    }

    /// Crea un buffer BGRA directamente desde píxeles BGRA contiguos (ancho * alto * 4).
    pub fn from_bgra(width: usize, height: usize, data: Vec<u8>) -> Option<Self> {
        let stride = width.checked_mul(4)?;
        let expected = stride.checked_mul(height)?;
        if width == 0 || height == 0 || data.len() < expected {
            return None;
        }
        Some(Self(Arc::new(BufferInner {
            width,
            height,
            pixel_format: PIXEL_FORMAT_BGRA,
            matrix: ColorMatrix::Bt709,
            is_p3: false,
            planes: vec![PlaneStorage { data, stride, width, height }],
        })))
    }
}

/// Plano de un buffer bloqueado: `data` cubre `stride * height` bytes.
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

impl Plane<'_> {
    pub fn row(&self, y: usize, len: usize) -> &[u8] {
        let start = y.saturating_mul(self.stride).min(self.data.len());
        let end = start.saturating_add(len.min(self.stride)).min(self.data.len());
        &self.data[start..end]
    }
}

/// Plano de un buffer bloqueado para escritura.
pub struct PlaneMut<'a> {
    pub data: &'a mut [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

pub struct ReadLock<'a> {
    inner: &'a BufferInner,
}

impl ReadLock<'_> {
    pub fn plane(&self, index: usize) -> Option<Plane<'_>> {
        let p = self.inner.planes.get(index)?;
        Some(Plane { data: &p.data, stride: p.stride, width: p.width, height: p.height })
    }
}

/// Buffer único (sin copias compartidas) apto para escritura desde CPU.
#[derive(Debug)]
pub struct PixelBufferMut(BufferInner);

impl PixelBufferMut {
    pub fn width(&self) -> usize {
        self.0.width
    }

    pub fn height(&self) -> usize {
        self.0.height
    }

    pub fn lock(&mut self) -> Option<WriteLock<'_>> {
        Some(WriteLock { inner: &mut self.0 })
    }

    pub fn into_shared(self) -> PixelBuffer {
        PixelBuffer(Arc::new(self.0))
    }
}

pub struct WriteLock<'a> {
    inner: &'a mut BufferInner,
}

impl WriteLock<'_> {
    pub fn plane_mut(&mut self, index: usize) -> Option<PlaneMut<'_>> {
        let p = self.inner.planes.get_mut(index)?;
        Some(PlaneMut { data: &mut p.data, stride: p.stride, width: p.width, height: p.height })
    }
}

/// Pool de buffers de vídeo reutilizables.
pub struct BufferPool {
    pub width: u32,
    pub height: u32,
    pixel_format: u32,
    matrix: ColorMatrix,
    spare: Mutex<Vec<BufferInner>>,
}

fn align_up(v: usize, align: usize) -> usize {
    (v + align - 1) & !(align - 1)
}

fn allocate_planes(width: usize, height: usize, pixel_format: u32) -> Option<Vec<PlaneStorage>> {
    match pixel_format {
        PIXEL_FORMAT_BGRA => {
            let stride = align_up(width.checked_mul(4)?, 64);
            let len = stride.checked_mul(height)?;
            Some(vec![PlaneStorage { data: vec![0u8; len], stride, width, height }])
        }
        PIXEL_FORMAT_R8 => {
            let stride = align_up(width, 64);
            let len = stride.checked_mul(height)?;
            Some(vec![PlaneStorage { data: vec![0u8; len], stride, width, height }])
        }
        PIXEL_FORMAT_NV12_VIDEO | PIXEL_FORMAT_NV12_FULL => {
            let y_stride = align_up(width, 64);
            let y_len = y_stride.checked_mul(height)?;
            let uv_w = width.div_ceil(2);
            let uv_h = height.div_ceil(2);
            let uv_stride = align_up(uv_w.checked_mul(2)?, 64);
            let uv_len = uv_stride.checked_mul(uv_h)?;
            Some(vec![
                PlaneStorage { data: vec![16u8; y_len], stride: y_stride, width, height },
                PlaneStorage { data: vec![128u8; uv_len], stride: uv_stride, width: uv_w, height: uv_h },
            ])
        }
        _ => {
            // Formato desconocido: reservar como BGRA seguro.
            let stride = align_up(width.checked_mul(4)?, 64);
            let len = stride.checked_mul(height)?;
            Some(vec![PlaneStorage { data: vec![0u8; len], stride, width, height }])
        }
    }
}

impl BufferPool {
    pub fn new(width: u32, height: u32, pixel_format: u32, matrix: ColorMatrix) -> Option<Self> {
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return None;
        }
        Some(Self { width, height, pixel_format, matrix, spare: Mutex::new(Vec::new()) })
    }

    pub fn release_unused(&self) {
        self.spare.lock().clear();
    }

    pub fn next(&self) -> Option<PixelBuffer> {
        self.next_mut().map(PixelBufferMut::into_shared)
    }

    pub fn next_mut(&self) -> Option<PixelBufferMut> {
        if let Some(buf) = self.spare.lock().pop() {
            return Some(PixelBufferMut(buf));
        }
        let planes = allocate_planes(self.width as usize, self.height as usize, self.pixel_format)?;
        Some(PixelBufferMut(BufferInner {
            width: self.width as usize,
            height: self.height as usize,
            pixel_format: self.pixel_format,
            matrix: self.matrix,
            is_p3: false,
            planes,
        }))
    }
}
