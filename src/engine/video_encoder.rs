//! Codificador de vídeo con VideoToolbox (H.264 / HEVC, hardware o software).

use super::flv::{self, MediaPacket};
use super::sys::{PixelBuffer, as_cfdict, dict, set_bool};
use crate::config::{EncoderKind, H264Profile, RateControl};
use anyhow::{Result, bail};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFData, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::{
    CMSampleBuffer, CMTime, CMTimeFlags, kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms,
    kCMSampleAttachmentKey_NotSync, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_ITU_R_709_2,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionCopyProperty, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_ConstantBitRate,
    kVTCompressionPropertyKey_DataRateLimits, kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_H264EntropyMode, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, kVTCompressionPropertyKey_ProfileLevel,
    kVTCompressionPropertyKey_RealTime, kVTCompressionPropertyKey_TransferFunction,
    kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
    kVTCompressionPropertyKey_YCbCrMatrix, kVTEncodeFrameOptionKey_ForceKeyFrame,
    kVTH264EntropyMode_CABAC, kVTProfileLevel_H264_Baseline_AutoLevel,
    kVTProfileLevel_H264_High_AutoLevel, kVTProfileLevel_H264_Main_AutoLevel,
    kVTProfileLevel_HEVC_Main_AutoLevel,
    kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
};
use parking_lot::Mutex;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

#[derive(Clone, Debug)]
pub struct VideoEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub keyframe_sec: u32,
    pub kind: EncoderKind,
    pub profile: H264Profile,
    pub rate_control: RateControl,
}

pub type PacketSink = Box<dyn Fn(MediaPacket) + Send + Sync>;

struct CallbackCtx {
    sink: PacketSink,
    hevc: bool,
    /// Pista de vídeo de los paquetes (Enhanced RTMP multipista; 0 normalmente).
    track: u8,
    last_config: Mutex<Vec<u8>>,
    encoded: AtomicU64,
    failed: AtomicU64,
}

pub struct VideoEncoder {
    session: CFRetained<VTCompressionSession>,
    ctx: *mut CallbackCtx,
    force_keyframe: AtomicBool,
    /// La sesión acepta `ConstantBitRate` (si no, va por bitrate medio con límites).
    cbr: bool,
    rate_control: RateControl,
    bitrate_kbps: AtomicU32,
    /// VideoToolbox confirma que codifica el chip (`None`: no lo informa).
    hardware: Option<bool>,
}

// SAFETY: VTCompressionSession es thread-safe; el contexto sólo contiene tipos Sync.
unsafe impl Send for VideoEncoder {}
unsafe impl Sync for VideoEncoder {}

fn set(session: &VTCompressionSession, key: &CFString, value: &CFType) -> i32 {
    unsafe { VTSessionSetProperty(session, key, Some(value)) }
}

/// Bitrate medio con un límite duro por ventana de 1 s.
unsafe fn set_average(s: &VTCompressionSession, bps: i32, rate_control: RateControl) -> bool {
    let ok = set(s, unsafe { kVTCompressionPropertyKey_AverageBitRate }, &CFNumber::new_i32(bps)) == 0;
    let factor = if rate_control == RateControl::Cbr { 1.15 } else { 1.5 };
    let bytes = CFNumber::new_i32((bps as f64 * factor / 8.0) as i32);
    let secs = CFNumber::new_f64(1.0);
    let limits = CFArray::<CFType>::from_objects(&[&**bytes, &**secs]);
    set(s, unsafe { kVTCompressionPropertyKey_DataRateLimits }, &limits);
    ok
}

/// Lo que VideoToolbox dice que usa de verdad la sesión.
fn using_hardware(s: &VTCompressionSession) -> Option<bool> {
    let mut value: *const CFType = std::ptr::null();
    let status = unsafe {
        VTSessionCopyProperty(
            s,
            kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
            None,
            &mut value as *mut _ as *mut c_void,
        )
    };
    let value = NonNull::new(value as *mut CFType).filter(|_| status == 0)?;
    // SAFETY: Copy devuelve +1.
    let value = unsafe { CFRetained::from_raw(value) };
    value.downcast_ref::<CFBoolean>().map(|b| b.as_bool())
}

impl VideoEncoder {
    pub fn new(cfg: &VideoEncoderConfig, sink: PacketSink) -> Result<Self> {
        Self::new_track(cfg, 0, sink)
    }

    /// Codificador cuyos paquetes van a la pista `track` de una conexión
    /// multipista. Acepta frames de cualquier tamaño: VideoToolbox los escala
    /// al de la sesión (así cada calidad sale del mismo frame compuesto).
    pub fn new_track(cfg: &VideoEncoderConfig, track: u8, sink: PacketSink) -> Result<Self> {
        let hevc = cfg.kind.is_hevc();
        let codec = if hevc { kCMVideoCodecType_HEVC } else { kCMVideoCodecType_H264 };
        let spec = dict();
        unsafe {
            match cfg.kind {
                EncoderKind::H264Hardware | EncoderKind::HevcHardware => {
                    set_bool(&spec, kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder, true);
                    set_bool(&spec, kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder, true);
                }
                EncoderKind::H264Software => {
                    set_bool(&spec, kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder, false);
                }
            }
        }
        let ctx = Box::into_raw(Box::new(CallbackCtx {
            sink,
            hevc,
            track,
            last_config: Mutex::new(Vec::new()),
            encoded: AtomicU64::new(0),
            failed: AtomicU64::new(0),
        }));
        let mut session: *mut VTCompressionSession = std::ptr::null_mut();
        let status = unsafe {
            VTCompressionSession::create(
                None,
                cfg.width as i32,
                cfg.height as i32,
                codec,
                Some(as_cfdict(&spec)),
                None,
                None,
                Some(output_callback),
                ctx as *mut c_void,
                NonNull::from(&mut session),
            )
        };
        let Some(session) = NonNull::new(session).filter(|_| status == 0) else {
            // SAFETY: la sesión no se creó; nadie más referencia el contexto.
            drop(unsafe { Box::from_raw(ctx) });
            bail!("No se pudo crear el codificador {} (VideoToolbox {status})", cfg.kind.label());
        };
        let session = unsafe { CFRetained::from_raw(session) };
        let s = &*session;
        let bps = cfg.bitrate_kbps.max(100) as i32 * 1000;
        let fps = cfg.fps.max(1) as i32;
        unsafe {
            set(s, kVTCompressionPropertyKey_RealTime, CFBoolean::new(true));
            set(s, kVTCompressionPropertyKey_AllowFrameReordering, CFBoolean::new(false));
            let profile = if hevc {
                kVTProfileLevel_HEVC_Main_AutoLevel
            } else {
                match cfg.profile {
                    H264Profile::Baseline => kVTProfileLevel_H264_Baseline_AutoLevel,
                    H264Profile::Main => kVTProfileLevel_H264_Main_AutoLevel,
                    H264Profile::High => kVTProfileLevel_H264_High_AutoLevel,
                }
            };
            set(s, kVTCompressionPropertyKey_ProfileLevel, profile);
            if !hevc && cfg.profile != H264Profile::Baseline {
                set(s, kVTCompressionPropertyKey_H264EntropyMode, kVTH264EntropyMode_CABAC);
            }
            set(s, kVTCompressionPropertyKey_ExpectedFrameRate, &CFNumber::new_i32(fps));
            let key_sec = cfg.keyframe_sec.clamp(1, 10) as i32;
            set(s, kVTCompressionPropertyKey_MaxKeyFrameInterval, &CFNumber::new_i32(fps * key_sec));
            set(s, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, &CFNumber::new_f64(key_sec as f64));
            set(s, kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2);
            set(s, kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2);
            set(s, kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2);

            let cbr_ok = cfg.rate_control == RateControl::Cbr
                && set(s, kVTCompressionPropertyKey_ConstantBitRate, &CFNumber::new_i32(bps)) == 0;
            if !cbr_ok {
                set_average(s, bps, cfg.rate_control);
            }
            s.prepare_to_encode_frames();
            let hardware = using_hardware(s);
            if cfg.kind != EncoderKind::H264Software && hardware == Some(false) {
                log::warn!("VideoToolbox: {} no usa el codificador por hardware", cfg.kind.label());
            }
            Ok(Self {
                session,
                ctx,
                force_keyframe: AtomicBool::new(true),
                cbr: cbr_ok,
                rate_control: cfg.rate_control,
                bitrate_kbps: AtomicU32::new(cfg.bitrate_kbps.max(100)),
                hardware,
            })
        }
    }

    /// ¿Codifica el chip? (`None`: VideoToolbox no lo informa).
    pub fn hardware(&self) -> Option<bool> {
        self.hardware
    }

    /// Bitrate de vídeo actual (kbps).
    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::Relaxed)
    }

    /// Cambia el bitrate sin reiniciar la sesión (bitrate dinámico).
    pub fn set_bitrate(&self, kbps: u32) -> bool {
        let kbps = kbps.max(100);
        let bps = kbps as i32 * 1000;
        let s = &*self.session;
        let ok = unsafe {
            if self.cbr {
                set(s, kVTCompressionPropertyKey_ConstantBitRate, &CFNumber::new_i32(bps)) == 0
            } else {
                set_average(s, bps, self.rate_control)
            }
        };
        if ok {
            self.bitrate_kbps.store(kbps, Ordering::Relaxed);
        }
        ok
    }

    /// Fuerza que el siguiente frame sea un keyframe (p. ej. al reconectar un destino).
    pub fn request_keyframe(&self) {
        self.force_keyframe.store(true, Ordering::Relaxed);
    }

    pub fn encode(&self, frame: &PixelBuffer, pts_ms: u64, duration_ms: u64) -> bool {
        let pts = CMTime { value: pts_ms as i64, timescale: 1000, flags: CMTimeFlags::Valid, epoch: 0 };
        let duration =
            CMTime { value: duration_ms as i64, timescale: 1000, flags: CMTimeFlags::Valid, epoch: 0 };
        let props = if self.force_keyframe.swap(false, Ordering::Relaxed) {
            let d = dict();
            unsafe { set_bool(&d, kVTEncodeFrameOptionKey_ForceKeyFrame, true) };
            Some(d)
        } else {
            None
        };
        let mut flags = VTEncodeInfoFlags(0);
        let status = unsafe {
            self.session.encode_frame(
                &frame.0,
                pts,
                duration,
                props.as_ref().map(as_cfdict),
                std::ptr::null_mut(),
                &mut flags,
            )
        };
        status == 0
    }

    pub fn frames_encoded(&self) -> u64 {
        unsafe { (*self.ctx).encoded.load(Ordering::Relaxed) }
    }

    pub fn frames_failed(&self) -> u64 {
        unsafe { (*self.ctx).failed.load(Ordering::Relaxed) }
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        unsafe {
            let invalid = CMTime { value: 0, timescale: 0, flags: CMTimeFlags(0), epoch: 0 };
            self.session.complete_frames(invalid);
            self.session.invalidate();
            // SAFETY: tras invalidate no habrá más callbacks.
            drop(Box::from_raw(self.ctx));
        }
    }
}

unsafe extern "C-unwind" fn output_callback(
    refcon: *mut c_void,
    _source_refcon: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    let ctx = unsafe { &*(refcon as *const CallbackCtx) };
    let Some(sample) = (unsafe { sample.as_ref() }).filter(|_| status == 0) else {
        ctx.failed.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let keyframe = unsafe { is_keyframe(sample) };
    if keyframe {
        if let Some(config) = unsafe { codec_config(sample, ctx.hevc) } {
            let mut last = ctx.last_config.lock();
            if *last != config {
                (ctx.sink)(flv::video_sequence_header_track(&config, ctx.hevc, ctx.track));
                *last = config;
            }
        }
    }
    let Some(block) = (unsafe { sample.data_buffer() }) else { return };
    let len = unsafe { block.data_length() };
    if len == 0 {
        return;
    }
    let pts = unsafe { sample.presentation_time_stamp() };
    let dts = unsafe { sample.decode_time_stamp() };
    let pts_ms = time_ms(pts);
    let dts_ms = if dts.flags.contains(CMTimeFlags::Valid) { time_ms(dts) } else { pts_ms };
    let cts = (pts_ms - dts_ms).clamp(0, 10_000) as i32;
    let packet = flv::video_frame_track(len, keyframe, dts_ms.max(0) as u32, cts, ctx.hevc, ctx.track, |dst| unsafe {
        block.copy_data_bytes(0, len, NonNull::new_unchecked(dst.as_mut_ptr() as *mut c_void)) == 0
    });
    if let Some(packet) = packet {
        ctx.encoded.fetch_add(1, Ordering::Relaxed);
        (ctx.sink)(packet);
    }
}

fn time_ms(t: CMTime) -> i64 {
    if t.timescale == 0 {
        return 0;
    }
    (t.value as i128 * 1000 / t.timescale as i128) as i64
}

unsafe fn is_keyframe(sample: &CMSampleBuffer) -> bool {
    let Some(array) = (unsafe { sample.sample_attachments_array(false) }) else { return true };
    // SAFETY: el array contiene CFDictionary<CFString, CFType>.
    let array: &CFArray<CFDictionary<CFString, CFType>> = unsafe { &*(&*array as *const CFArray as *const _) };
    let Some(attachments) = array.get(0) else { return true };
    match attachments.get(unsafe { kCMSampleAttachmentKey_NotSync }) {
        Some(value) => value.downcast_ref::<CFBoolean>().is_some_and(|b| !b.as_bool()),
        None => true,
    }
}

/// Extrae el registro avcC / hvcC del format description.
unsafe fn codec_config(sample: &CMSampleBuffer, hevc: bool) -> Option<Vec<u8>> {
    let desc = unsafe { sample.format_description() }?;
    let atoms = unsafe { desc.extension(kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms) }?;
    let atoms = atoms.downcast::<CFDictionary>().ok()?;
    // SAFETY: claves CFString, valores CFData.
    let atoms: &CFDictionary<CFString, CFType> = unsafe { &*(&*atoms as *const CFDictionary as *const _) };
    let key = CFString::from_static_str(if hevc { "hvcC" } else { "avcC" });
    let data = atoms.get(&key)?.downcast::<CFData>().ok()?;
    Some(data.to_vec())
}
