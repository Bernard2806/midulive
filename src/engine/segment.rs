//! Quitar el fondo de la cámara sin croma: Vision calcula, en el Neural Engine,
//! una máscara de la persona para cada frame nuevo. Sólo hay hilo (y consumo)
//! mientras alguna fuente visible lo pide.

use super::capture::{FrameSlot, MaskedSlot};
use super::sys::{BufferPool, ColorMatrix, PixelBuffer};
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetIOSurface, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_OneComponent8,
};
use objc2_foundation::NSArray;
use objc2_vision::{
    VNGeneratePersonSegmentationRequest, VNGeneratePersonSegmentationRequestQualityLevel, VNRequest,
    VNSequenceRequestHandler,
};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub struct Segmenter {
    pub output: Arc<MaskedSlot>,
    /// Calidad «rápida» (menos CPU) en vez de «equilibrada».
    pub fast: bool,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Segmenter {
    /// `active`: si alguien usa los frames. Mientras no (ventana oculta y sin
    /// emisión ni grabación) no se calcula la máscara, que es lo caro.
    pub fn start(input: Arc<FrameSlot>, fast: bool, active: Arc<AtomicBool>) -> Self {
        let output = Arc::new(MaskedSlot::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (out, flag) = (output.clone(), stop.clone());
        let handle = std::thread::Builder::new()
            .name("midulive-segment".into())
            .spawn(move || run(input, out, flag, fast, active))
            .ok();
        Self { output, fast, stop, handle }
    }
}

impl Drop for Segmenter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            // Sin esperar: el hilo sale en cuanto termina el frame en curso.
            std::thread::spawn(move || {
                let _ = handle.join();
            });
        }
    }
}

fn run(input: Arc<FrameSlot>, output: Arc<MaskedSlot>, stop: Arc<AtomicBool>, fast: bool, active: Arc<AtomicBool>) {
    // SAFETY: objetos de Vision creados y usados sólo en este hilo.
    let (handler, request) = unsafe {
        let handler = VNSequenceRequestHandler::init(VNSequenceRequestHandler::alloc());
        let request = VNGeneratePersonSegmentationRequest::new();
        // «Balanced» va sobrado a 30-60 fps en Apple Silicon con bordes limpios;
        // «Fast» gasta la mitad.
        request.setQualityLevel(if fast {
            VNGeneratePersonSegmentationRequestQualityLevel::Fast
        } else {
            VNGeneratePersonSegmentationRequestQualityLevel::Balanced
        });
        request.setOutputPixelFormat(kCVPixelFormatType_OneComponent8);
        (handler, request)
    };
    let as_request: &VNRequest = &request;
    let requests = NSArray::from_slice(&[as_request]);
    let mut pool: Option<BufferPool> = None;
    let mut generation = 0u64;
    let mut warned = false;
    while !stop.load(Ordering::Relaxed) {
        let Some((frame, next)) = input.wait_newer(generation, Duration::from_millis(200)) else { continue };
        generation = next;
        if !active.load(Ordering::Relaxed) {
            continue;
        }
        objc2::rc::autoreleasepool(|_| {
            // SAFETY: el buffer es válido mientras dura la llamada.
            let result = unsafe { handler.performRequests_onCVPixelBuffer_error(&requests, &frame.0) };
            if let Err(error) = result {
                if !warned {
                    warned = true;
                    log::warn!("Vision no pudo segmentar el frame: {}", error.localizedDescription());
                }
                return;
            }
            let mask = unsafe { request.results() }
                .and_then(|results| results.firstObject())
                .map(|observation| unsafe { observation.pixelBuffer() });
            if let Some(mask) = mask.and_then(|mask| gpu_mask(mask, &mut pool)) {
                output.publish(frame, mask);
            }
        });
    }
}

/// La máscara como `PixelBuffer` con IOSurface (lo que necesita Metal). Si Vision
/// la entrega en memoria normal, se copia (es pequeña: unos cientos de KB).
fn gpu_mask(mask: Retained<CVPixelBuffer>, pool: &mut Option<BufferPool>) -> Option<PixelBuffer> {
    // SAFETY: se transfiere la referencia (+1) de `Retained` a `CFRetained`.
    let mask = unsafe { CFRetained::from_raw(NonNull::new(Retained::into_raw(mask))?) };
    if CVPixelBufferGetIOSurface(Some(&mask)).is_some() {
        return Some(PixelBuffer(mask));
    }
    let (w, h) = (CVPixelBufferGetWidth(&mask), CVPixelBufferGetHeight(&mask));
    if pool.as_ref().is_none_or(|p| (p.width as usize, p.height as usize) != (w, h)) {
        *pool = BufferPool::new(w as u32, h as u32, kCVPixelFormatType_OneComponent8, ColorMatrix::Bt709);
    }
    let target = pool.as_ref()?.next()?;
    unsafe {
        CVPixelBufferLockBaseAddress(&mask, CVPixelBufferLockFlags::ReadOnly);
        CVPixelBufferLockBaseAddress(&target.0, CVPixelBufferLockFlags(0));
        let (src, dst) = (CVPixelBufferGetBaseAddress(&mask) as *const u8, CVPixelBufferGetBaseAddress(&target.0) as *mut u8);
        let (src_stride, dst_stride) = (CVPixelBufferGetBytesPerRow(&mask), CVPixelBufferGetBytesPerRow(&target.0));
        if !src.is_null() && !dst.is_null() {
            for row in 0..h {
                std::ptr::copy_nonoverlapping(src.add(row * src_stride), dst.add(row * dst_stride), w.min(dst_stride));
            }
        }
        CVPixelBufferUnlockBaseAddress(&target.0, CVPixelBufferLockFlags(0));
        CVPixelBufferUnlockBaseAddress(&mask, CVPixelBufferLockFlags::ReadOnly);
    }
    Some(target)
}
