//! Utilidades comunes sobre CoreFoundation / CoreVideo.

use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFMutableDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_video::{
    CVAttachmentMode, CVBuffer, CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth,
    CVPixelBufferPool, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2,
    kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_ITU_R_709_2,
    kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_601_4,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVPixelBufferHeightKey,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey,
};
use std::ptr::NonNull;

/// CVPixelBuffer con conteo de referencias, compartible entre hilos.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PixelBuffer(pub CFRetained<CVPixelBuffer>);

// SAFETY: CVPixelBuffer es thread-safe para retain/release y lectura; nunca
// mutamos el contenido de un buffer una vez publicado.
unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}

impl PixelBuffer {
    pub fn width(&self) -> usize {
        CVPixelBufferGetWidth(&self.0)
    }
    pub fn height(&self) -> usize {
        CVPixelBufferGetHeight(&self.0)
    }
}

pub type Dict = CFRetained<CFMutableDictionary<CFString, CFType>>;

pub fn dict() -> Dict {
    CFMutableDictionary::<CFString, CFType>::empty()
}

pub fn set_i32(d: &Dict, key: &CFString, value: i32) {
    d.set(key, &CFNumber::new_i32(value));
}

pub fn set_bool(d: &Dict, key: &CFString, value: bool) {
    d.set(key, CFBoolean::new(value));
}

pub fn as_cfdict(d: &Dict) -> &CFDictionary {
    // SAFETY: CFMutableDictionary<K, V> tiene la misma representación que CFDictionary.
    unsafe { &*(&**d as *const CFMutableDictionary<CFString, CFType> as *const CFDictionary) }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

pub struct BufferPool {
    pool: CFRetained<CVPixelBufferPool>,
    pub width: u32,
    pub height: u32,
    matrix: ColorMatrix,
}

// SAFETY: CVPixelBufferPool es thread-safe.
unsafe impl Send for BufferPool {}

impl BufferPool {
    pub fn new(width: u32, height: u32, pixel_format: u32, matrix: ColorMatrix) -> Option<Self> {
        let attrs = dict();
        unsafe {
            set_i32(&attrs, kCVPixelBufferPixelFormatTypeKey, pixel_format as i32);
            set_i32(&attrs, kCVPixelBufferWidthKey, width as i32);
            set_i32(&attrs, kCVPixelBufferHeightKey, height as i32);
            set_bool(&attrs, kCVPixelBufferMetalCompatibilityKey, true);
            let surface_props = dict();
            attrs.set(kCVPixelBufferIOSurfacePropertiesKey, &surface_props);
        }
        let mut pool: *mut CVPixelBufferPool = std::ptr::null_mut();
        let status = unsafe {
            CVPixelBufferPool::create(None, None, Some(as_cfdict(&attrs)), NonNull::from(&mut pool))
        };
        let pool = NonNull::new(pool)?;
        if status != 0 {
            return None;
        }
        // SAFETY: Create devuelve +1.
        let pool = unsafe { CFRetained::from_raw(pool) };
        Some(Self { pool, width, height, matrix })
    }

    pub fn next(&self) -> Option<PixelBuffer> {
        let mut buf: *mut CVPixelBuffer = std::ptr::null_mut();
        let status =
            unsafe { CVPixelBufferPool::create_pixel_buffer(None, &self.pool, NonNull::from(&mut buf)) };
        let buf = NonNull::new(buf)?;
        if status != 0 {
            return None;
        }
        let buf = unsafe { CFRetained::from_raw(buf) };
        unsafe {
            let matrix = match self.matrix {
                ColorMatrix::Bt601 => kCVImageBufferYCbCrMatrix_ITU_R_601_4,
                ColorMatrix::Bt709 => kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            };
            let mode = CVAttachmentMode::ShouldPropagate;
            CVBuffer::set_attachment(&buf, kCVImageBufferYCbCrMatrixKey, matrix, mode);
            CVBuffer::set_attachment(&buf, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2, mode);
            CVBuffer::set_attachment(&buf, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_ITU_R_709_2, mode);
        }
        Some(PixelBuffer(buf))
    }
}

/// Tiempo monotónico en nanosegundos.
pub fn now_ns() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// ¿La imagen es negra (o casi)? Muestrea una rejilla de 48×27 puntos del plano
/// de luma (NV12) o de los colores (BGRA): barato, sólo para avisos.
pub fn is_black(frame: &PixelBuffer) -> bool {
    use objc2_core_video::{
        CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRow,
        CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetPixelFormatType, CVPixelBufferIsPlanar,
        CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
        kCVPixelFormatType_32BGRA,
    };
    let buf = &frame.0;
    let (w, h) = (frame.width(), frame.height());
    if w == 0 || h == 0 {
        return false;
    }
    unsafe {
        if CVPixelBufferLockBaseAddress(buf, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return false;
        }
        let planar = CVPixelBufferIsPlanar(buf);
        let bgra = CVPixelBufferGetPixelFormatType(buf) == kCVPixelFormatType_32BGRA;
        let (base, stride) = if planar {
            (CVPixelBufferGetBaseAddressOfPlane(buf, 0) as *const u8, CVPixelBufferGetBytesPerRowOfPlane(buf, 0))
        } else {
            (CVPixelBufferGetBaseAddress(buf) as *const u8, CVPixelBufferGetBytesPerRow(buf))
        };
        let mut brightest = 0u8;
        if !base.is_null() && (planar || bgra) {
            for gy in 0..27 {
                let y = (gy * 2 + 1) * h / 54;
                for gx in 0..48 {
                    let x = (gx * 2 + 1) * w / 96;
                    let value = if planar {
                        *base.add(y * stride + x)
                    } else {
                        let px = base.add(y * stride + x * 4);
                        (*px).max(*px.add(1)).max(*px.add(2))
                    };
                    brightest = brightest.max(value);
                }
            }
        }
        CVPixelBufferUnlockBaseAddress(buf, CVPixelBufferLockFlags::ReadOnly);
        // Negro en rango vídeo es 16; se da margen para el ruido de una cámara tapada.
        !base.is_null() && (planar || bgra) && brightest <= 30
    }
}
