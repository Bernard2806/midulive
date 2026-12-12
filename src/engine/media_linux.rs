//! Fuente de vídeo en Linux: decodifica archivos multimedia mediante GStreamer
//! (`uridecodebin`) publicando imagen BGRA al reloj y audio PCM 48 kHz al mezclador.

use super::audio::{AudioInput, SAMPLE_RATE};
use super::capture::FrameSlot;
use super::sys::PixelBuffer;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_audio as gst_audio;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub struct VideoControl {
    pub audio: Arc<AudioInput>,
    pub looping: AtomicBool,
}

impl Default for VideoControl {
    fn default() -> Self {
        Self { audio: Arc::new(AudioInput::default()), looping: AtomicBool::new(true) }
    }
}

pub struct VideoPlayer {
    cancelled: Arc<AtomicBool>,
    control: Arc<VideoControl>,
}

impl VideoPlayer {
    pub fn start(path: &str, slot: Arc<FrameSlot>, control: Arc<VideoControl>, active: Arc<AtomicBool>, _fps: u32) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (path, stop, ctl) = (path.to_string(), cancelled.clone(), control.clone());
        let spawned = std::thread::Builder::new().name("midulive-video".into()).spawn(move || {
            platform::process::set_thread_qos(platform::process::ThreadQos::UserInitiated);
            play(&path, &slot, &ctl, &stop, &active);
        });
        if let Err(e) = spawned {
            log::warn!("No se pudo arrancar el hilo de vídeo: {e}");
        }
        Self { cancelled, control }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.control.audio.clear();
    }
}

fn play(path: &str, slot: &Arc<FrameSlot>, control: &Arc<VideoControl>, stop: &Arc<AtomicBool>, active: &Arc<AtomicBool>) {
    if path.is_empty() || gst::init().is_err() {
        return;
    }
    while !std::path::Path::new(path).is_file() {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let Some(uri) = file_uri(path) else { return };

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        run_once(&uri, slot, control, stop, active);
        if stop.load(Ordering::Relaxed) || !control.looping.load(Ordering::Relaxed) {
            break;
        }
    }
}

fn run_once(
    uri: &str,
    slot: &Arc<FrameSlot>,
    control: &Arc<VideoControl>,
    stop: &Arc<AtomicBool>,
    active: &Arc<AtomicBool>,
) {
    let pipeline = gst::Pipeline::new();
    let Ok(decode) = gst::ElementFactory::make("uridecodebin").property("uri", uri).build() else {
        return;
    };
    let Ok(vq) = gst::ElementFactory::make("queue").build() else { return };
    let Ok(vconv) = gst::ElementFactory::make("videoconvert").build() else { return };
    let vsink = gst_app::AppSink::builder().sync(true).max_buffers(4).build();
    vsink.set_caps(Some(&gst::Caps::builder("video/x-raw").field("format", "BGRA").build()));

    let Ok(aq) = gst::ElementFactory::make("queue").build() else { return };
    let Ok(aconv) = gst::ElementFactory::make("audioconvert").build() else { return };
    let Ok(aresample) = gst::ElementFactory::make("audioresample").build() else { return };
    let asink = gst_app::AppSink::builder().sync(true).max_buffers(8).build();
    if let Ok(info) = gst_audio::AudioInfo::builder(gst_audio::AudioFormat::F32le, SAMPLE_RATE, 2)
        .layout(gst_audio::AudioLayout::Interleaved)
        .build()
        && let Ok(caps) = info.to_caps()
    {
        asink.set_caps(Some(&caps));
    }

    if pipeline
        .add_many([
            &decode,
            &vq,
            &vconv,
            vsink.upcast_ref(),
            &aq,
            &aconv,
            &aresample,
            asink.upcast_ref(),
        ])
        .is_err()
    {
        return;
    }
    if gst::Element::link_many([&vq, &vconv, vsink.upcast_ref()]).is_err()
        || gst::Element::link_many([&aq, &aconv, &aresample, asink.upcast_ref()]).is_err()
    {
        return;
    }

    let vq_weak = vq.downgrade();
    let aq_weak = aq.downgrade();
    decode.connect_pad_added(move |_, pad| {
        let Some(caps) = pad.current_caps().or_else(|| Some(pad.query_caps(None))) else {
            return;
        };
        let Some(s) = caps.structure(0) else { return };
        let name = s.name();
        if name.starts_with("video/") {
            if let Some(q) = vq_weak.upgrade()
                && let Some(sp) = q.static_pad("sink")
                && !sp.is_linked()
            {
                let _ = pad.link(&sp);
            }
        } else if name.starts_with("audio/")
            && let Some(q) = aq_weak.upgrade()
            && let Some(sp) = q.static_pad("sink")
            && !sp.is_linked()
        {
            let _ = pad.link(&sp);
        }
    });

    let slot_cb = slot.clone();
    let active_cb = active.clone();
    vsink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if !active_cb.load(Ordering::Relaxed) {
                    return Ok(gst::FlowSuccess::Ok);
                }
                let (Some(caps), Some(buf)) = (sample.caps(), sample.buffer()) else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let Ok(info) = gst_video::VideoInfo::from_caps(caps) else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let Ok(frame) = gst_video::VideoFrameRef::from_buffer_ref_readable(buf, &info) else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let w = frame.width() as usize;
                let h = frame.height() as usize;
                if let Ok(data) = frame.plane_data(0) {
                    let stride = frame.plane_stride()[0] as usize;
                    let row_bytes = w * 4;
                    let mut bgra = vec![0u8; row_bytes * h];
                    for y in 0..h {
                        let s0 = y * stride;
                        let d0 = y * row_bytes;
                        if s0 + row_bytes <= data.len() {
                            bgra[d0..d0 + row_bytes].copy_from_slice(&data[s0..s0 + row_bytes]);
                        }
                    }
                    if let Some(pb) = PixelBuffer::from_bgra(w, h, bgra) {
                        slot_cb.schedule(Instant::now(), pb);
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );

    let audio_cb = control.audio.clone();
    asink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let Some(buf) = sample.buffer() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                if let Ok(map) = buf.map_readable() {
                    let samples: Vec<f32> = map
                        .as_slice()
                        .chunks_exact(4)
                        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                        .collect();
                    if !samples.is_empty() {
                        audio_cb.push_interleaved(&samples, 2, None);
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );

    if pipeline.set_state(gst::State::Playing).is_err() {
        return;
    }
    let Some(bus) = pipeline.bus() else {
        let _ = pipeline.set_state(gst::State::Null);
        return;
    };
    while !stop.load(Ordering::Relaxed) {
        if let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(50)) {
            match msg.view() {
                gst::MessageView::Eos(_) | gst::MessageView::Error(_) => break,
                _ => {}
            }
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
}

fn file_uri(path: &str) -> Option<String> {
    let abs = std::fs::canonicalize(path).ok()?;
    let s = abs.to_str()?;
    let mut uri = String::from("file://");
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => uri.push(b as char),
            _ => {
                use std::fmt::Write;
                let _ = write!(uri, "%{b:02X}");
            }
        }
    }
    Some(uri)
}
