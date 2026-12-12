//! Codificador AAC-LC sobre GStreamer para Linux (`fdkaacenc` / `avenc_aac` / `faac`).

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_audio as gst_audio;

/// Codifica bloques de PCM float32 intercalado en paquetes AAC-LC crudos (sin cabecera ADTS).
pub struct AacEncoder {
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    appsink: gst_app::AppSink,
    sample_rate: u32,
    channels: u32,
    frames_per_packet: u32,
    pts_frames: u64,
    out: Vec<u8>,
}

impl AacEncoder {
    /// `frames_per_packet` es el tamaño de bloque de `encode` (1024 en AAC-LC).
    pub fn new(
        sample_rate: u32,
        output_rate: u32,
        channels: u32,
        frames_per_packet: u32,
        bitrate_bps: u32,
    ) -> Result<Self, i32> {
        if !(8_000..=384_000).contains(&sample_rate)
            || !(8_000..=96_000).contains(&output_rate)
            || !(1..=8).contains(&channels)
            || !(1..=4096).contains(&frames_per_packet)
        {
            return Err(-50);
        }
        gst::init().map_err(|_| -1)?;

        let pipeline = gst::Pipeline::new();
        let appsrc = gst_app::AppSrc::builder()
            .name("aac-src")
            .format(gst::Format::Time)
            .is_live(false)
            .build();
        let in_info = gst_audio::AudioInfo::builder(gst_audio::AudioFormat::F32le, sample_rate, channels)
            .layout(gst_audio::AudioLayout::Interleaved)
            .build()
            .map_err(|_| -2)?;
        appsrc.set_caps(Some(&in_info.to_caps().map_err(|_| -3)?));

        let convert = gst::ElementFactory::make("audioconvert").build().map_err(|_| -4)?;
        let resample = gst::ElementFactory::make("audioresample").build().map_err(|_| -5)?;

        let rate_caps = gst::ElementFactory::make("capsfilter").build().map_err(|_| -6)?;
        rate_caps.set_property(
            "caps",
            gst::Caps::builder("audio/x-raw")
                .field("rate", output_rate as i32)
                .field("channels", channels as i32)
                .build(),
        );

        let encoder = make_aac_encoder(bitrate_bps).ok_or(-7)?;

        let out_caps = gst::ElementFactory::make("capsfilter").build().map_err(|_| -8)?;
        out_caps.set_property(
            "caps",
            gst::Caps::builder("audio/mpeg")
                .field("mpegversion", 4i32)
                .field("stream-format", "raw")
                .build(),
        );

        let appsink = gst_app::AppSink::builder()
            .name("aac-sink")
            .sync(false)
            .max_buffers(32)
            .build();

        pipeline
            .add_many([
                appsrc.upcast_ref(),
                &convert,
                &resample,
                &rate_caps,
                &encoder,
                &out_caps,
                appsink.upcast_ref(),
            ])
            .map_err(|_| -9)?;
        gst::Element::link_many([
            appsrc.upcast_ref(),
            &convert,
            &resample,
            &rate_caps,
            &encoder,
            &out_caps,
            appsink.upcast_ref(),
        ])
        .map_err(|_| -10)?;

        pipeline.set_state(gst::State::Playing).map_err(|_| -11)?;

        Ok(Self {
            pipeline,
            appsrc,
            appsink,
            sample_rate,
            channels,
            frames_per_packet,
            pts_frames: 0,
            out: Vec::with_capacity(4096),
        })
    }

    pub fn leading_frames(&self) -> u32 {
        1024
    }

    /// Codifica exactamente un bloque (`frames_per_packet` frames intercalados).
    /// Devuelve el paquete AAC-LC crudo, o `None` si el codificador aún retiene el priming.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        let samples = (self.frames_per_packet as usize).saturating_mul(self.channels as usize);
        if pcm.len() != samples {
            return Err(-50);
        }
        let byte_len = std::mem::size_of_val(pcm);
        let mut buffer = gst::Buffer::with_size(byte_len).map_err(|_| -12)?;
        {
            let buf_mut = buffer.get_mut().ok_or(-13)?;
            let pts_ns = self.pts_frames.saturating_mul(1_000_000_000) / u64::from(self.sample_rate);
            let dur_ns = u64::from(self.frames_per_packet).saturating_mul(1_000_000_000) / u64::from(self.sample_rate);
            buf_mut.set_pts(gst::ClockTime::from_nseconds(pts_ns));
            buf_mut.set_duration(gst::ClockTime::from_nseconds(dur_ns));
            let mut map = buf_mut.map_writable().map_err(|_| -14)?;
            let dst = map.as_mut_slice();
            for (chunk, &s) in dst.chunks_exact_mut(4).zip(pcm.iter()) {
                chunk.copy_from_slice(&s.to_le_bytes());
            }
        }
        self.pts_frames = self.pts_frames.saturating_add(u64::from(self.frames_per_packet));
        self.appsrc.push_buffer(buffer).map_err(|_| -15)?;

        // Intenta extraer el paquete codificado sin bloquear indefinidamente si está en priming.
        let sample = self.appsink.try_pull_sample(gst::ClockTime::from_mseconds(25));
        let Some(sample) = sample else {
            return Ok(None);
        };
        let Some(buf) = sample.buffer() else {
            return Ok(None);
        };
        let map = buf.map_readable().map_err(|_| -16)?;
        self.out.clear();
        self.out.extend_from_slice(map.as_slice());
        Ok((!self.out.is_empty()).then_some(self.out.as_slice()))
    }

    /// Descarta el estado retenido tras una discontinuidad.
    pub fn reset(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Ready);
        let _ = self.pipeline.set_state(gst::State::Playing);
        self.pts_frames = 0;
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn make_aac_encoder(bitrate_bps: u32) -> Option<gst::Element> {
    if let Ok(el) = gst::ElementFactory::make("fdkaacenc").build() {
        el.set_property("bitrate", bitrate_bps as i32);
        return Some(el);
    }
    if let Ok(el) = gst::ElementFactory::make("avenc_aac").build() {
        el.set_property("bitrate", bitrate_bps as i32);
        return Some(el);
    }
    if let Ok(el) = gst::ElementFactory::make("faac").build() {
        el.set_property("bitrate", bitrate_bps as i32);
        return Some(el);
    }
    log::error!("AAC: no se encontró ningún plugin GStreamer (fdkaacenc / avenc_aac / faac)");
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_aac_blocks() {
        let mut enc = AacEncoder::new(48_000, 48_000, 2, 1024, 128_000).expect("AAC encoder");
        let block = vec![0.1f32; 1024 * 2];
        let mut got = 0;
        for _ in 0..8 {
            if let Ok(Some(pkt)) = enc.encode(&block)
                && !pkt.is_empty()
            {
                got += 1;
            }
        }
        assert!(got > 0, "el codificador AAC debe emitir paquetes");
    }
}
