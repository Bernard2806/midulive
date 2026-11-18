//! Grabación local reutilizando el mismo flujo codificado que el directo
//! (sin segunda codificación). Contenedores: MP4 nativo o FLV.

use super::flv::{self, AAC_LC_48K_STEREO_ASC, MediaPacket, PacketKind, StreamInfo};
use super::output::Headers;
use crate::config::RecordFormat;
use anyhow::{Context, Result};
use crossbeam_channel::{Sender, bounded};
use parking_lot::Mutex;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

enum Msg {
    Packet(MediaPacket),
    Stop,
}

pub struct Recorder {
    tx: Sender<Msg>,
    pub path: PathBuf,
    pub bytes: Arc<AtomicU64>,
    pub error: Arc<Mutex<Option<String>>>,
    pub dropped: AtomicU64,
}

impl Recorder {
    pub fn start(
        dir: &str,
        format: RecordFormat,
        info: StreamInfo,
        headers: Headers,
        request_keyframe: impl Fn(),
    ) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("No se pudo crear la carpeta {dir}"))?;
        let ext = match format {
            RecordFormat::Mp4 => "mp4",
            RecordFormat::Flv => "flv",
        };
        let path = unique_path(Path::new(dir), ext);
        let file = File::create(&path).with_context(|| format!("No se pudo crear {}", path.display()))?;
        let writer = BufWriter::with_capacity(1 << 20, file);
        let mut container: Box<dyn Container> = match format {
            RecordFormat::Mp4 => Box::new(Mp4Writer::new(writer, &info)?),
            RecordFormat::Flv => Box::new(FlvWriter::new(writer, &info)?),
        };
        let (tx, rx) = bounded::<Msg>(4096);
        let bytes = Arc::new(AtomicU64::new(0));
        let error = Arc::new(Mutex::new(None));
        let (bytes2, error2) = (bytes.clone(), error.clone());
        std::thread::Builder::new()
            .name("midulive-record".into())
            .spawn(move || {
                let mut state = Rebase::default();
                let mut run = || -> std::io::Result<()> {
                    for pkt in headers.video.iter().filter(|p| p.track == 0).chain(&headers.audio) {
                        state.feed(pkt, container.as_mut())?;
                    }
                    while let Ok(Msg::Packet(pkt)) = rx.recv() {
                        state.feed(&pkt, container.as_mut())?;
                        bytes2.store(container.bytes_written(), Ordering::Relaxed);
                    }
                    Ok(())
                };
                let result = run().and_then(|()| container.finish());
                if let Err(e) = result {
                    *error2.lock() = Some(e.to_string());
                }
            })
            .context("No se pudo iniciar el hilo de grabación")?;
        request_keyframe();
        Ok(Self { tx, path, bytes, error, dropped: AtomicU64::new(0) })
    }

    pub fn push(&self, pkt: &MediaPacket) {
        if pkt.kind == PacketKind::Script {
            return;
        }
        if self.tx.try_send(Msg::Packet(pkt.clone())).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Finaliza el archivo en segundo plano.
    pub fn stop(self) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Stop);
        });
    }
}

fn unique_path(dir: &Path, ext: &str) -> PathBuf {
    let stamp = local_timestamp();
    let mut path = dir.join(format!("Midulive {stamp}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("Midulive {stamp} ({n}).{ext}"));
        n += 1;
    }
    path
}

fn local_timestamp() -> String {
    // SAFETY: localtime_r con punteros válidos.
    unsafe {
        let now = libc_time();
        let mut tm: Tm = std::mem::zeroed();
        localtime_r(&now, &mut tm);
        format!(
            "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

#[repr(C)]
struct Tm {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
    tm_gmtoff: i64,
    tm_zone: *const i8,
}

unsafe extern "C" {
    fn time(t: *mut i64) -> i64;
    fn localtime_r(t: *const i64, tm: *mut Tm) -> *mut Tm;
}

unsafe fn libc_time() -> i64 {
    unsafe { time(std::ptr::null_mut()) }
}

/// Espera al primer keyframe y rebasa los timestamps a cero.
#[derive(Default)]
struct Rebase {
    base_ms: Option<u32>,
}

impl Rebase {
    fn feed(&mut self, pkt: &MediaPacket, out: &mut dyn Container) -> std::io::Result<()> {
        let data = &pkt.data[..];
        match pkt.kind {
            PacketKind::Video => {
                let hevc = data.first().is_some_and(|b| b & 0x80 != 0);
                let (payload_at, cts_at) = if hevc { (8, 5) } else { (5, 2) };
                if pkt.header {
                    let config = data.get(5..).unwrap_or(&[]);
                    return out.video_config(config, hevc);
                }
                if data.len() <= payload_at {
                    return Ok(());
                }
                if self.base_ms.is_none() {
                    if !pkt.keyframe {
                        return Ok(());
                    }
                    self.base_ms = Some(pkt.ts_ms);
                }
                let cts = i32::from_be_bytes([0, data[cts_at], data[cts_at + 1], data[cts_at + 2]]);
                let ts = pkt.ts_ms.wrapping_sub(self.base_ms.unwrap());
                out.video(ts, cts, pkt.keyframe, &data[payload_at..])
            }
            PacketKind::Audio => {
                if pkt.header || data.len() <= 2 {
                    return Ok(());
                }
                let Some(base) = self.base_ms else { return Ok(()) };
                if pkt.ts_ms < base {
                    return Ok(());
                }
                out.audio(pkt.ts_ms - base, &data[2..])
            }
            PacketKind::Script => Ok(()),
        }
    }
}

trait Container: Send {
    fn video_config(&mut self, config: &[u8], hevc: bool) -> std::io::Result<()>;
    fn video(&mut self, ts_ms: u32, cts_ms: i32, keyframe: bool, data: &[u8]) -> std::io::Result<()>;
    fn audio(&mut self, ts_ms: u32, data: &[u8]) -> std::io::Result<()>;
    fn bytes_written(&self) -> u64;
    fn finish(&mut self) -> std::io::Result<()>;
}

// ---------- FLV ----------

struct FlvWriter<W: Write> {
    w: W,
    bytes: u64,
    hevc: bool,
    wrote_audio_header: bool,
}

impl<W: Write> FlvWriter<W> {
    fn new(mut w: W, info: &StreamInfo) -> std::io::Result<Self> {
        flv::write_flv_header(&mut w)?;
        let meta = flv::metadata_body(info);
        flv::write_flv_tag(&mut w, 18, 0, &meta)?;
        Ok(Self { w, bytes: 13 + 15 + meta.len() as u64, hevc: info.hevc, wrote_audio_header: false })
    }

    fn tag(&mut self, kind: PacketKind, ts: u32, body: &[u8]) -> std::io::Result<()> {
        flv::write_flv_tag(&mut self.w, kind.tag_type(), ts, body)?;
        self.bytes += body.len() as u64 + 15;
        Ok(())
    }
}

impl<W: Write + Send> Container for FlvWriter<W> {
    fn video_config(&mut self, config: &[u8], hevc: bool) -> std::io::Result<()> {
        self.hevc = hevc;
        let pkt = flv::video_sequence_header(config, hevc);
        self.tag(PacketKind::Video, 0, &pkt.data)
    }

    fn video(&mut self, ts_ms: u32, cts_ms: i32, keyframe: bool, data: &[u8]) -> std::io::Result<()> {
        let pkt = flv::video_frame(data, keyframe, ts_ms, cts_ms, self.hevc);
        self.tag(PacketKind::Video, ts_ms, &pkt.data)
    }

    fn audio(&mut self, ts_ms: u32, data: &[u8]) -> std::io::Result<()> {
        if !self.wrote_audio_header {
            self.wrote_audio_header = true;
            let header = flv::audio_sequence_header();
            self.tag(PacketKind::Audio, 0, &header.data)?;
        }
        let pkt = flv::audio_frame(data, ts_ms);
        self.tag(PacketKind::Audio, ts_ms, &pkt.data)
    }

    fn bytes_written(&self) -> u64 {
        self.bytes
    }

    fn finish(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }
}

// ---------- MP4 ----------

struct VideoSample {
    offset: u64,
    size: u32,
    dts_ms: u32,
    cts_ms: i32,
    keyframe: bool,
}

struct Mp4Writer<W: Write + Seek> {
    w: W,
    pos: u64,
    mdat_start: u64,
    width: u32,
    height: u32,
    fps: u32,
    audio_bitrate: u32,
    hevc: bool,
    video_config: Vec<u8>,
    video: Vec<VideoSample>,
    audio_offsets: Vec<u64>,
    audio_sizes: Vec<u32>,
    audio_first_ts: Option<u32>,
}

const VIDEO_TIMESCALE: u32 = 1000;
const AUDIO_TIMESCALE: u32 = 48_000;
const MOVIE_TIMESCALE: u32 = 1000;

impl<W: Write + Seek> Mp4Writer<W> {
    fn new(mut w: W, info: &StreamInfo) -> std::io::Result<Self> {
        let mut head = Vec::new();
        mp4_box(&mut head, b"ftyp", |b| {
            b.extend_from_slice(b"isom");
            b.extend_from_slice(&0x200u32.to_be_bytes());
            b.extend_from_slice(b"isomiso2mp41");
        });
        let mdat_start = head.len() as u64;
        // mdat con tamaño de 64 bits (se parchea al terminar).
        head.extend_from_slice(&1u32.to_be_bytes());
        head.extend_from_slice(b"mdat");
        head.extend_from_slice(&0u64.to_be_bytes());
        w.write_all(&head)?;
        Ok(Self {
            w,
            pos: head.len() as u64,
            mdat_start,
            width: info.width,
            height: info.height,
            fps: info.fps.max(1),
            audio_bitrate: info.audio_kbps * 1000,
            hevc: info.hevc,
            video_config: Vec::new(),
            video: Vec::new(),
            audio_offsets: Vec::new(),
            audio_sizes: Vec::new(),
            audio_first_ts: None,
        })
    }

    fn build_moov(&self) -> Vec<u8> {
        let frame_ms = (1000 / self.fps).max(1);
        // Duraciones de vídeo a partir del siguiente DTS.
        let durations: Vec<u32> = (0..self.video.len())
            .map(|i| match self.video.get(i + 1) {
                Some(next) => next.dts_ms.saturating_sub(self.video[i].dts_ms).max(1),
                None => frame_ms,
            })
            .collect();
        let video_duration: u64 = durations.iter().map(|d| *d as u64).sum();
        let audio_duration = self.audio_sizes.len() as u64 * 1024;
        let audio_duration_ms = audio_duration * 1000 / AUDIO_TIMESCALE as u64;
        let movie_duration = video_duration.max(audio_duration_ms);
        let has_audio = !self.audio_sizes.is_empty();
        let has_ctts = self.video.iter().any(|s| s.cts_ms != 0);

        let mut moov = Vec::new();
        mp4_box(&mut moov, b"moov", |b| {
            full_box(b, b"mvhd", 0, 0, |b| {
                put32(b, 0);
                put32(b, 0);
                put32(b, MOVIE_TIMESCALE);
                put32(b, movie_duration as u32);
                put32(b, 0x0001_0000);
                put16(b, 0x0100);
                b.extend_from_slice(&[0; 10]);
                put_matrix(b);
                b.extend_from_slice(&[0; 24]);
                put32(b, 3);
            });
            // --- pista de vídeo ---
            mp4_box(b, b"trak", |b| {
                tkhd(b, 1, video_duration as u32, false, self.width, self.height);
                mp4_box(b, b"mdia", |b| {
                    mdhd(b, VIDEO_TIMESCALE, video_duration as u32);
                    hdlr(b, b"vide", "VideoHandler");
                    mp4_box(b, b"minf", |b| {
                        full_box(b, b"vmhd", 0, 1, |b| b.extend_from_slice(&[0; 8]));
                        dinf(b);
                        mp4_box(b, b"stbl", |b| {
                            full_box(b, b"stsd", 0, 0, |b| {
                                put32(b, 1);
                                let (entry, config_box) =
                                    if self.hevc { (b"hvc1", b"hvcC") } else { (b"avc1", b"avcC") };
                                mp4_box(b, entry, |b| {
                                    b.extend_from_slice(&[0; 6]);
                                    put16(b, 1);
                                    b.extend_from_slice(&[0; 16]);
                                    put16(b, self.width as u16);
                                    put16(b, self.height as u16);
                                    put32(b, 0x0048_0000);
                                    put32(b, 0x0048_0000);
                                    put32(b, 0);
                                    put16(b, 1);
                                    b.extend_from_slice(&[0; 32]);
                                    put16(b, 0x0018);
                                    put16(b, 0xFFFF);
                                    mp4_box(b, config_box, |b| b.extend_from_slice(&self.video_config));
                                });
                            });
                            full_box(b, b"stts", 0, 0, |b| run_length(b, &durations));
                            if has_ctts {
                                full_box(b, b"ctts", 1, 0, |b| {
                                    let offsets: Vec<u32> =
                                        self.video.iter().map(|s| s.cts_ms as u32).collect();
                                    run_length(b, &offsets);
                                });
                            }
                            full_box(b, b"stss", 0, 0, |b| {
                                let keys: Vec<u32> = self
                                    .video
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, s)| s.keyframe)
                                    .map(|(i, _)| i as u32 + 1)
                                    .collect();
                                put32(b, keys.len() as u32);
                                keys.iter().for_each(|k| put32(b, *k));
                            });
                            one_sample_per_chunk(b);
                            full_box(b, b"stsz", 0, 0, |b| {
                                put32(b, 0);
                                put32(b, self.video.len() as u32);
                                self.video.iter().for_each(|s| put32(b, s.size));
                            });
                            full_box(b, b"co64", 0, 0, |b| {
                                put32(b, self.video.len() as u32);
                                self.video.iter().for_each(|s| b.extend_from_slice(&s.offset.to_be_bytes()));
                            });
                        });
                    });
                });
            });
            // --- pista de audio ---
            if has_audio {
                mp4_box(b, b"trak", |b| {
                    tkhd(b, 2, audio_duration_ms as u32, true, 0, 0);
                    mp4_box(b, b"mdia", |b| {
                        mdhd(b, AUDIO_TIMESCALE, audio_duration as u32);
                        hdlr(b, b"soun", "SoundHandler");
                        mp4_box(b, b"minf", |b| {
                            full_box(b, b"smhd", 0, 0, |b| put32(b, 0));
                            dinf(b);
                            mp4_box(b, b"stbl", |b| {
                                full_box(b, b"stsd", 0, 0, |b| {
                                    put32(b, 1);
                                    mp4_box(b, b"mp4a", |b| {
                                        b.extend_from_slice(&[0; 6]);
                                        put16(b, 1);
                                        b.extend_from_slice(&[0; 8]);
                                        put16(b, 2);
                                        put16(b, 16);
                                        put32(b, 0);
                                        put32(b, AUDIO_TIMESCALE << 16);
                                        full_box(b, b"esds", 0, 0, |b| {
                                            // ES_Descriptor
                                            b.extend_from_slice(&[0x03, 25, 0x00, 0x02, 0x00]);
                                            // DecoderConfigDescriptor: AAC, AudioStream
                                            b.extend_from_slice(&[0x04, 17, 0x40, 0x15, 0, 0, 0]);
                                            put32(b, self.audio_bitrate);
                                            put32(b, self.audio_bitrate);
                                            b.extend_from_slice(&[0x05, 2]);
                                            b.extend_from_slice(&AAC_LC_48K_STEREO_ASC);
                                            // SLConfigDescriptor
                                            b.extend_from_slice(&[0x06, 1, 0x02]);
                                        });
                                    });
                                });
                                full_box(b, b"stts", 0, 0, |b| {
                                    put32(b, 1);
                                    put32(b, self.audio_sizes.len() as u32);
                                    put32(b, 1024);
                                });
                                one_sample_per_chunk(b);
                                full_box(b, b"stsz", 0, 0, |b| {
                                    put32(b, 0);
                                    put32(b, self.audio_sizes.len() as u32);
                                    self.audio_sizes.iter().for_each(|s| put32(b, *s));
                                });
                                full_box(b, b"co64", 0, 0, |b| {
                                    put32(b, self.audio_offsets.len() as u32);
                                    self.audio_offsets.iter().for_each(|o| b.extend_from_slice(&o.to_be_bytes()));
                                });
                            });
                        });
                    });
                });
            }
        });
        moov
    }
}

impl<W: Write + Seek + Send> Container for Mp4Writer<W> {
    fn video_config(&mut self, config: &[u8], hevc: bool) -> std::io::Result<()> {
        if self.video_config.is_empty() {
            self.video_config = config.to_vec();
            self.hevc = hevc;
        }
        Ok(())
    }

    fn video(&mut self, ts_ms: u32, cts_ms: i32, keyframe: bool, data: &[u8]) -> std::io::Result<()> {
        self.w.write_all(data)?;
        self.video.push(VideoSample { offset: self.pos, size: data.len() as u32, dts_ms: ts_ms, cts_ms, keyframe });
        self.pos += data.len() as u64;
        Ok(())
    }

    fn audio(&mut self, ts_ms: u32, data: &[u8]) -> std::io::Result<()> {
        self.audio_first_ts.get_or_insert(ts_ms);
        self.w.write_all(data)?;
        self.audio_offsets.push(self.pos);
        self.audio_sizes.push(data.len() as u32);
        self.pos += data.len() as u64;
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.pos
    }

    fn finish(&mut self) -> std::io::Result<()> {
        let moov = self.build_moov();
        self.w.write_all(&moov)?;
        let mdat_size = self.pos - self.mdat_start;
        self.w.seek(SeekFrom::Start(self.mdat_start + 8))?;
        self.w.write_all(&mdat_size.to_be_bytes())?;
        self.w.flush()
    }
}

fn put16(b: &mut Vec<u8>, v: u16) {
    b.extend_from_slice(&v.to_be_bytes());
}

fn put32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_be_bytes());
}

fn put_matrix(b: &mut Vec<u8>) {
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        put32(b, v);
    }
}

fn mp4_box(out: &mut Vec<u8>, kind: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(kind);
    body(out);
    let size = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

fn full_box(out: &mut Vec<u8>, kind: &[u8; 4], version: u8, flags: u32, body: impl FnOnce(&mut Vec<u8>)) {
    mp4_box(out, kind, |b| {
        put32(b, ((version as u32) << 24) | (flags & 0xFF_FFFF));
        body(b);
    });
}

fn tkhd(b: &mut Vec<u8>, track_id: u32, duration: u32, audio: bool, width: u32, height: u32) {
    full_box(b, b"tkhd", 0, 0x7, |b| {
        put32(b, 0);
        put32(b, 0);
        put32(b, track_id);
        put32(b, 0);
        put32(b, duration);
        b.extend_from_slice(&[0; 8]);
        put16(b, 0);
        put16(b, 0);
        put16(b, if audio { 0x0100 } else { 0 });
        put16(b, 0);
        put_matrix(b);
        put32(b, width << 16);
        put32(b, height << 16);
    });
}

fn mdhd(b: &mut Vec<u8>, timescale: u32, duration: u32) {
    full_box(b, b"mdhd", 0, 0, |b| {
        put32(b, 0);
        put32(b, 0);
        put32(b, timescale);
        put32(b, duration);
        put16(b, 0x55C4); // 'und'
        put16(b, 0);
    });
}

fn hdlr(b: &mut Vec<u8>, kind: &[u8; 4], name: &str) {
    full_box(b, b"hdlr", 0, 0, |b| {
        put32(b, 0);
        b.extend_from_slice(kind);
        b.extend_from_slice(&[0; 12]);
        b.extend_from_slice(name.as_bytes());
        b.push(0);
    });
}

fn dinf(b: &mut Vec<u8>) {
    mp4_box(b, b"dinf", |b| {
        full_box(b, b"dref", 0, 0, |b| {
            put32(b, 1);
            full_box(b, b"url ", 0, 1, |_| {});
        });
    });
}

fn one_sample_per_chunk(b: &mut Vec<u8>) {
    full_box(b, b"stsc", 0, 0, |b| {
        put32(b, 1);
        put32(b, 1);
        put32(b, 1);
        put32(b, 1);
    });
}

/// Tabla (count, value) comprimida por repeticiones.
fn run_length(b: &mut Vec<u8>, values: &[u32]) {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for v in values {
        match runs.last_mut() {
            Some((count, value)) if value == v => *count += 1,
            _ => runs.push((1, *v)),
        }
    }
    put32(b, runs.len() as u32);
    for (count, value) in runs {
        put32(b, count);
        put32(b, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_length_compresses() {
        let mut b = Vec::new();
        run_length(&mut b, &[33, 33, 34, 33]);
        assert_eq!(b.len(), 4 + 3 * 8);
        assert_eq!(&b[..4], &3u32.to_be_bytes());
        assert_eq!(&b[4..12], &[0, 0, 0, 2, 0, 0, 0, 33]);
    }

    #[test]
    fn box_sizes_are_patched() {
        let mut b = Vec::new();
        mp4_box(&mut b, b"moov", |b| full_box(b, b"mvhd", 0, 0, |b| put32(b, 7)));
        assert_eq!(&b[..8], &[0, 0, 0, 24, b'm', b'o', b'o', b'v']);
        assert_eq!(&b[8..12], &16u32.to_be_bytes());
    }

    #[test]
    fn rebase_waits_for_keyframe() {
        struct Log(Vec<(char, u32)>);
        impl Container for Log {
            fn video_config(&mut self, _: &[u8], _: bool) -> std::io::Result<()> {
                Ok(())
            }
            fn video(&mut self, ts: u32, _: i32, _: bool, _: &[u8]) -> std::io::Result<()> {
                self.0.push(('v', ts));
                Ok(())
            }
            fn audio(&mut self, ts: u32, _: &[u8]) -> std::io::Result<()> {
                self.0.push(('a', ts));
                Ok(())
            }
            fn bytes_written(&self) -> u64 {
                0
            }
            fn finish(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut log = Log(Vec::new());
        let mut rebase = Rebase::default();
        let nal = [0, 0, 0, 1, 0x65];
        rebase.feed(&flv::audio_frame(&[1, 2, 3], 5000), &mut log).unwrap();
        rebase.feed(&flv::video_frame(&nal, false, 5010, 0, false), &mut log).unwrap();
        rebase.feed(&flv::video_frame(&nal, true, 5040, 0, false), &mut log).unwrap();
        rebase.feed(&flv::audio_frame(&[1, 2, 3], 5030), &mut log).unwrap();
        rebase.feed(&flv::audio_frame(&[1, 2, 3], 5051), &mut log).unwrap();
        rebase.feed(&flv::video_frame(&nal, false, 5073, 0, false), &mut log).unwrap();
        assert_eq!(log.0, vec![('v', 0), ('a', 11), ('v', 33)]);
    }
}
