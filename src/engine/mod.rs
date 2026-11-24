pub mod audio;
pub mod browser;
pub mod capture;
pub mod compositor;
pub mod core;
pub mod devices;
pub mod enhanced;
pub mod flv;
pub mod gpu;
pub mod media;
pub mod output;
pub mod recorder;
pub mod rtmp;
pub mod segment;
pub mod sys;
pub mod video_encoder;

pub use self::core::{DestStats, Engine, FrameHealth, Stats};
pub use self::output::DestState;

use self::audio::AudioInput;
use self::capture::{CaptureKey, FrameSlot};
use crate::config::VideoSettings;
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub(super) fn frame_timings_enabled() -> bool {
    std::env::var_os("MIDULIVE_FRAME_TIMINGS").is_some_and(|v| v == "1")
}

/// Arranca la captura de vídeo para `key`. La sesión se detiene al soltar el valor devuelto.
/// `control` sólo se usa con vídeos: su audio y si se repite. `consuming` indica
/// si alguien usa los frames (las páginas web no se capturan si no).
pub fn start_capture(
    key: &CaptureKey,
    slot: Arc<FrameSlot>,
    video: &VideoSettings,
    control: Option<Arc<media::VideoControl>>,
    consuming: &Arc<AtomicBool>,
) -> Box<dyn Any + Send> {
    use devices::{AvCapture, ScreenCapture, ScreenTarget};
    match key {
        CaptureKey::Display { id, cursor } => {
            let target = ScreenTarget::Display { id: *id, cursor: *cursor };
            Box::new(ScreenCapture::start(target, Some(slot), None, video, Some(consuming.clone())))
        }
        CaptureKey::Window(id) => {
            let target = ScreenTarget::Window(*id);
            Box::new(ScreenCapture::start(target, Some(slot), None, video, Some(consuming.clone())))
        }
        CaptureKey::Camera(device) => {
            Box::new(AvCapture::camera(device, slot, video.height.min(video.width), consuming.clone()))
        }
        CaptureKey::Video(path) => {
            Box::new(media::VideoPlayer::start(path, slot, control.unwrap_or_default(), consuming.clone(), video.fps))
        }
        CaptureKey::Browser(source) => Box::new(browser::BrowserCapture::start(source, slot, consuming.clone())),
    }
}

pub fn start_mic(device: Option<&str>, input: Arc<AudioInput>) -> Option<Box<dyn Any + Send>> {
    Some(Box::new(devices::AvCapture::microphone(device, input)))
}

pub fn start_system_audio(input: Arc<AudioInput>) -> Option<Box<dyn Any + Send>> {
    let video = VideoSettings::default();
    Some(Box::new(devices::ScreenCapture::start(devices::ScreenTarget::SystemAudio, None, Some(input), &video, None)))
}
