//! Consulta de metadatos de archivos de vídeo en Linux mediante GStreamer.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use std::path::Path;

/// Devuelve `(ancho, alto)` de la pista de vídeo de `path` (si existe).
pub fn video_size(path: &str) -> Option<(f32, f32)> {
    if !Path::new(path).is_file() {
        return None;
    }
    gst::init().ok()?;
    let uri = file_uri(path)?;
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("uridecodebin").property("uri", &uri).build().ok()?;
    let sink = gst_app::AppSink::builder().sync(false).max_buffers(1).build();
    sink.set_caps(Some(&gst::Caps::builder("video/x-raw").build()));
    pipeline.add_many([&src, sink.upcast_ref()]).ok()?;
    let sink_weak = sink.downgrade();
    src.connect_pad_added(move |_, pad| {
        if let Some(sink) = sink_weak.upgrade()
            && let Some(sink_pad) = sink.static_pad("sink")
            && !sink_pad.is_linked()
        {
            let _ = pad.link(&sink_pad);
        }
    });
    pipeline.set_state(gst::State::Paused).ok()?;
    let _ = pipeline.state(gst::ClockTime::from_seconds(3));
    let size = sink
        .static_pad("sink")
        .and_then(|p| p.current_caps())
        .and_then(|caps| gst_video::VideoInfo::from_caps(&caps).ok())
        .map(|info| (info.width() as f32, info.height() as f32));
    let _ = pipeline.set_state(gst::State::Null);
    size.filter(|&(w, h)| w > 0.0 && h > 0.0)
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
