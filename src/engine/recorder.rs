//! Grabación local en MP4 nativo, con codificador dedicado de alta calidad
//! o reutilizando el flujo codificado del directo.

use super::flv::{AAC_LC_48K_STEREO_ASC, MediaPacket, PacketKind, StreamInfo};
use super::output::{Headers, OutputWorkers};
use anyhow::{Context, Result};
use crossbeam_channel::{Sender, bounded};
use parking_lot::Mutex;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub struct Recorder {
    tx: Sender<MediaPacket>,
    pub path: PathBuf,
    pub bytes: Arc<AtomicU64>,
    pub error: Arc<Mutex<Option<String>>>,
    pub dropped: AtomicU64,
}

impl Recorder {
    pub fn start(
        dir: &str,
        info: StreamInfo,
        headers: Headers,
        workers: &OutputWorkers,
    ) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("No se pudo crear la carpeta {dir}"))?;
        let path = unique_path(Path::new(dir), "mp4");
        let file = File::create(&path).with_context(|| format!("No se pudo crear {}", path.display()))?;
        let writer = BufWriter::with_capacity(1 << 20, file);
        let mut container = Mp4Writer::new(writer, &info)?;
        let (tx, rx) = bounded::<MediaPacket>(4096);
        let bytes = Arc::new(AtomicU64::new(0));
        let error = Arc::new(Mutex::new(None));
        let (bytes2, error2) = (bytes.clone(), error.clone());
        let space_dir = PathBuf::from(dir);
        let worker = std::thread::Builder::new()
            .name("midulive-record".into())
            .spawn(move || {
                let mut state = Rebase::default();
                let mut next_space_check = std::time::Instant::now();
                let mut last_checkpoint = std::time::Instant::now();
                let mut run = || -> std::io::Result<()> {
                    for pkt in headers.video.iter().filter(|p| p.track == 0).chain(&headers.audio) {
                        state.feed(pkt, &mut container)?;
                    }
                    while let Ok(pkt) = rx.recv() {
                        state.feed(&pkt, &mut container)?;
                        bytes2.store(container.bytes_written(), Ordering::Relaxed);
                        let now = std::time::Instant::now();
                        if now >= next_space_check {
                            next_space_check = now + SPACE_CHECK_INTERVAL;
                            check_free_space(&space_dir)?;
                        }
                        if container.checkpoint_due(now.duration_since(last_checkpoint)) {
                            last_checkpoint = now;
                            container.checkpoint()?;
                        }
                    }
                    Ok(())
                };
                // Aunque falle la escritura, se intenta cerrar el MP4: sin el índice
                // final (moov) no se podría abrir nada de lo grabado.
                let result = run();
                let finished = container.finish();
                if let Err(e) = result.and(finished) {
                    log::error!("Grabación detenida: {e}");
                    *error2.lock() = Some(e.to_string());
                }
            })
            .context("No se pudo iniciar el hilo de grabación")?;
        workers.track(worker);
        Ok(Self { tx, path, bytes, error, dropped: AtomicU64::new(0) })
    }

    pub fn push(&self, pkt: &MediaPacket) {
        if pkt.kind == PacketKind::Script {
            return;
        }
        if self.tx.try_send(pkt.clone()).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Con menos espacio libre que esto se cierra la grabación (aún cabe su índice
/// y el sistema, y el directo, siguen funcionando con el disco sin llenar).
const MIN_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const SPACE_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

fn check_free_space(dir: &Path) -> std::io::Result<()> {
    let Ok(stats) = rustix::fs::statvfs(dir) else { return Ok(()) };
    let free = stats.f_bavail.saturating_mul(stats.f_frsize);
    if free < MIN_FREE_BYTES {
        let gb = free as f64 / 1e9;
        return Err(std::io::Error::other(format!("Queda poco espacio en el disco ({gb:.1} GB): grabación cerrada")));
    }
    Ok(())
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
    chrono::Local::now().format("%Y-%m-%d %H-%M-%S").to_string()
}

/// Espera al primer keyframe y rebasa los timestamps a cero.
#[derive(Default)]
struct Rebase {
    base_ms: Option<u32>,
}

impl Rebase {
    fn feed(&mut self, pkt: &MediaPacket, out: &mut dyn Container) -> std::io::Result<()> {
        let ts = match pkt.kind {
            PacketKind::Video if pkt.header => 0,
            PacketKind::Video => {
                if pkt.data.len() <= video_header_len(pkt) {
                    return Ok(());
                }
                let base = match self.base_ms {
                    Some(base) => base,
                    None if pkt.keyframe => *self.base_ms.insert(pkt.ts_ms),
                    None => return Ok(()),
                };
                pkt.ts_ms.wrapping_sub(base)
            }
            PacketKind::Audio if !pkt.header && pkt.data.len() > 2 => {
                let Some(ts) = self.base_ms.and_then(|base| pkt.ts_ms.checked_sub(base)) else { return Ok(()) };
                ts
            }
            _ => return Ok(()),
        };
        out.packet(ts, pkt)
    }
}

fn video_header_len(pkt: &MediaPacket) -> usize {
    if pkt.data.first().is_some_and(|b| b & 0x80 != 0) { 8 } else { 5 }
}

trait Container: Send {
    fn packet(&mut self, ts_ms: u32, pkt: &MediaPacket) -> std::io::Result<()>;
    fn bytes_written(&self) -> u64;
    fn finish(&mut self) -> std::io::Result<()>;
    /// ¿Toca dejar el archivo legible (ver `Mp4Writer::checkpoint`)?
    fn checkpoint_due(&self, _since_last: std::time::Duration) -> bool {
        false
    }
    fn checkpoint(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Salida que se puede asegurar en disco (en los tests, en memoria).
trait Durable: Write {
    fn sync(&mut self) -> std::io::Result<()>;
}

impl Durable for BufWriter<File> {
    fn sync(&mut self) -> std::io::Result<()> {
        self.flush()?;
        self.get_ref().sync_data()
    }
}

impl Durable for std::io::Cursor<Vec<u8>> {
    fn sync(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Puntos de control: cada cierto tiempo se cierra el bloque de datos y se
/// escribe detrás un índice (moov) válido. Si la app se cierra de golpe (o se
/// va la luz), el archivo se abre con todo lo grabado hasta el último.
const CHECKPOINT_MIN: std::time::Duration = std::time::Duration::from_secs(30);
const CHECKPOINT_MAX: std::time::Duration = std::time::Duration::from_secs(300);
/// Cada índice intermedio se queda en el archivo (como `free`): no puede
/// ocupar más de 1/50 (2 %) de lo grabado desde el anterior.
const CHECKPOINT_RATIO: u64 = 50;
/// Un índice de hasta este tamaño (unos minutos de grabación) se repite cada
/// `CHECKPOINT_MIN` aunque se haya grabado poco (escena quieta).
const CHECKPOINT_SMALL: u64 = 256 * 1024;

// ---------- MP4 ----------

mod index;
use index::{Boxes, Runs, Table};

#[derive(Default)]
struct TrackIndex {
    sizes: Table,
    offsets: Table,
    count: u32,
    timing: Runs,
}

impl TrackIndex {
    fn sample(&mut self, offset: u64, size: u32) -> std::io::Result<()> {
        self.sizes.append(&size.to_be_bytes())?;
        self.offsets.append(&offset.to_be_bytes())?;
        self.count += 1;
        Ok(())
    }

    fn write<'a>(&'a self, b: &mut Boxes<'a>) {
        one_sample_per_chunk(b);
        full_box(b, b"stsz", 0, 0, |b| {
            put32(b, 0);
            put32(b, self.count);
            b.table(&self.sizes);
        });
        full_box(b, b"co64", 0, 0, |b| {
            put32(b, self.count);
            b.table(&self.offsets);
        });
    }
}

struct Mp4Writer<W: Write + Seek> {
    w: W,
    pos: u64,
    mdat_start: u64,
    index: MovieIndex,
    /// Posición y tamaño del último índice intermedio.
    checkpoint: Option<(u64, u64)>,
}

struct MovieIndex {
    width: u32,
    height: u32,
    fps: u32,
    audio_bitrate: u32,
    hevc: bool,
    video_config: Vec<u8>,
    video: TrackIndex,
    audio: TrackIndex,
    video_previous: Option<u32>,
    video_duration: u64,
    cts: Runs,
    has_cts: bool,
    keyframes: Table,
    keyframe_count: u32,
    audio_first: Option<u64>,
    audio_last: u64,
}

const VIDEO_TIMESCALE: u32 = 1000;
const AUDIO_TIMESCALE: u32 = 48_000;
const MOVIE_TIMESCALE: u32 = 1000;

impl<W: Write + Seek> Mp4Writer<W> {
    fn new(mut w: W, info: &StreamInfo) -> std::io::Result<Self> {
        let mut head = Boxes::default();
        mp4_box(&mut head, b"ftyp", |b| {
            b.bytes.extend_from_slice(b"isom");
            b.bytes.extend_from_slice(&0x200u32.to_be_bytes());
            b.bytes.extend_from_slice(b"isomiso2mp41");
        });
        let mdat_start = head.len();
        head.bytes.extend_from_slice(&OPEN_MDAT);
        head.write_to(&mut w)?;
        Ok(Self {
            w,
            checkpoint: None,
            pos: head.len(),
            mdat_start,
            index: MovieIndex {
                width: info.width,
                height: info.height,
                fps: info.fps.max(1),
                audio_bitrate: info.audio_kbps * 1000,
                hevc: info.hevc,
                video_config: Vec::new(),
                video: TrackIndex::default(),
                audio: TrackIndex::default(),
                video_previous: None,
                video_duration: 0,
                cts: Runs::default(),
                has_cts: false,
                keyframes: Table::default(),
                keyframe_count: 0,
                audio_first: None,
                audio_last: 0,
            },
        })
    }
}

/// Cabecera de un mdat abierto: tamaño 0 («hasta el final del archivo»,
/// válido para la última caja) y 8 bytes de relleno donde irá el tamaño de
/// 64 bits al cerrarlo (ver `Mp4Writer::close_mdat`).
const OPEN_MDAT: [u8; 16] = [0, 0, 0, 0, b'm', b'd', b'a', b't', 0, 0, 0, 0, 0, 0, 0, 0];

impl<W: Write + Seek + Durable> Mp4Writer<W> {
    /// Pone su tamaño real al mdat abierto.
    fn close_mdat(&mut self) -> std::io::Result<()> {
        let size = self.pos - self.mdat_start;
        let mut header = [0u8; 16];
        header[..4].copy_from_slice(&1u32.to_be_bytes());
        header[4..8].copy_from_slice(b"mdat");
        header[8..].copy_from_slice(&size.to_be_bytes());
        self.w.seek(SeekFrom::Start(self.mdat_start))?;
        self.w.write_all(&header)?;
        self.w.seek(SeekFrom::Start(self.pos))?;
        Ok(())
    }

    /// El índice intermedio anterior pasa a ser relleno (`free`): sólo vale el último.
    fn retire_checkpoint(&mut self) -> std::io::Result<()> {
        if let Some((at, _)) = self.checkpoint.take() {
            self.w.seek(SeekFrom::Start(at + 4))?;
            self.w.write_all(b"free")?;
            self.w.seek(SeekFrom::Start(self.pos))?;
        }
        Ok(())
    }

    /// Deja el archivo legible tal como está: cierra el mdat, escribe detrás
    /// un índice con todo lo grabado, lo asegura en disco, retira el anterior
    /// y abre otro mdat. En cualquier punto de un cierre brusco queda al menos
    /// un índice válido (el nuevo o, si no llegó a disco, el anterior).
    fn write_checkpoint(&mut self) -> std::io::Result<()> {
        if self.index.video_config.is_empty() || self.index.video.count == 0 {
            return Ok(());
        }
        self.close_mdat()?;
        let at = self.pos;
        let moov = self.index.build_moov_at(true);
        let len = moov.len();
        moov.write_to(&mut self.w)?;
        self.pos += len;
        self.w.sync()?;
        self.retire_checkpoint()?;
        self.checkpoint = Some((at, len));
        self.mdat_start = self.pos;
        self.w.write_all(&OPEN_MDAT)?;
        self.pos += OPEN_MDAT.len() as u64;
        Ok(())
    }
}

impl MovieIndex {
    // Completa la duración de la última muestra de cada pista una sola vez.
    fn finish_timing(&mut self) -> std::io::Result<()> {
        if self.video.count != 0 {
            let last = (VIDEO_TIMESCALE / self.fps).max(1);
            self.video.timing.push(last)?;
            self.video_duration += u64::from(last);
        }
        if self.audio.count != 0 {
            self.audio.timing.push(1024)?;
        }
        Ok(())
    }

    fn build_moov(&self) -> Boxes<'_> {
        self.build_moov_at(false)
    }

    /// `pending`: índice intermedio, sin `finish_timing` (se cuenta la duración
    /// de la última muestra de cada pista sin añadirla).
    fn build_moov_at(&self, pending: bool) -> Boxes<'_> {
        let video_extra = (pending && self.video.count != 0).then(|| (VIDEO_TIMESCALE / self.fps.max(1)).max(1));
        let audio_extra = (pending && self.audio.count != 0).then_some(1024);
        let video_duration = self.video_duration + u64::from(video_extra.unwrap_or(0));
        let audio_first = self.audio_first.unwrap_or(0);
        let audio_duration = self.audio_first.map_or(0, |first| self.audio_last + 1024 - first);
        let audio_duration_ms = (audio_duration * 1000).div_ceil(u64::from(AUDIO_TIMESCALE));
        let audio_start = (audio_first * 1000 / u64::from(AUDIO_TIMESCALE)) as u32;
        let audio_end = u64::from(audio_start) + audio_duration_ms;
        let movie_duration = video_duration.max(audio_end);
        let has_audio = self.audio_first.is_some();
        let mut moov = Boxes::default();
        mp4_box(&mut moov, b"moov", |b| {
            full_box(b, b"mvhd", 0, 0, |b| {
                put32(b, 0);
                put32(b, 0);
                put32(b, MOVIE_TIMESCALE);
                put32(b, movie_duration as u32);
                put32(b, 0x0001_0000);
                put16(b, 0x0100);
                b.bytes.extend_from_slice(&[0; 10]);
                put_matrix(b);
                b.bytes.extend_from_slice(&[0; 24]);
                put32(b, 3);
            });
            // --- pista de vídeo ---
            mp4_box(b, b"trak", |b| {
                tkhd(b, 1, video_duration as u32, false, self.width, self.height);
                mp4_box(b, b"mdia", |b| {
                    mdhd(b, VIDEO_TIMESCALE, video_duration);
                    hdlr(b, b"vide", "VideoHandler");
                    mp4_box(b, b"minf", |b| {
                        full_box(b, b"vmhd", 0, 1, |b| b.bytes.extend_from_slice(&[0; 8]));
                        dinf(b);
                        mp4_box(b, b"stbl", |b| {
                            full_box(b, b"stsd", 0, 0, |b| {
                                put32(b, 1);
                                let (entry, config_box) =
                                    if self.hevc { (b"hvc1", b"hvcC") } else { (b"avc1", b"avcC") };
                                mp4_box(b, entry, |b| {
                                    b.bytes.extend_from_slice(&[0; 6]);
                                    put16(b, 1);
                                    b.bytes.extend_from_slice(&[0; 16]);
                                    put16(b, self.width as u16);
                                    put16(b, self.height as u16);
                                    put32(b, 0x0048_0000);
                                    put32(b, 0x0048_0000);
                                    put32(b, 0);
                                    put16(b, 1);
                                    b.bytes.extend_from_slice(&[0; 32]);
                                    put16(b, 0x0018);
                                    put16(b, 0xFFFF);
                                    mp4_box(b, config_box, |b| b.bytes.extend_from_slice(&self.video_config));
                                    mp4_box(b, b"colr", |b| {
                                        b.bytes.extend_from_slice(b"nclx");
                                        put16(b, 1); // BT.709 primaries
                                        put16(b, 13); // sRGB transfer (IEC 61966-2-1)
                                        put16(b, 1); // BT.709 matrix
                                        b.bytes.push(0); // video range
                                    });
                                });
                            });
                            full_box(b, b"stts", 0, 0, |b| self.video.timing.write_with(b, video_extra));
                            if self.has_cts {
                                full_box(b, b"ctts", 1, 0, |b| self.cts.write(b));
                            }
                            full_box(b, b"stss", 0, 0, |b| {
                                put32(b, self.keyframe_count);
                                b.table(&self.keyframes);
                            });
                            self.video.write(b);
                        });
                    });
                });
            });
            // --- pista de audio ---
            if has_audio {
                mp4_box(b, b"trak", |b| {
                    tkhd(b, 2, audio_end as u32, true, 0, 0);
                    if audio_start != 0 {
                        // El primer AAC puede empezar después del primer fotograma.
                        mp4_box(b, b"edts", |b| full_box(b, b"elst", 0, 0, |b| {
                            put32(b, 2);
                            for (duration, media_time) in [(audio_start, u32::MAX), (audio_duration_ms as u32, 0)] {
                                put32(b, duration);
                                put32(b, media_time);
                                put32(b, 0x0001_0000);
                            }
                        }));
                    }
                    mp4_box(b, b"mdia", |b| {
                        mdhd(b, AUDIO_TIMESCALE, audio_duration);
                        hdlr(b, b"soun", "SoundHandler");
                        mp4_box(b, b"minf", |b| {
                            full_box(b, b"smhd", 0, 0, |b| put32(b, 0));
                            dinf(b);
                            mp4_box(b, b"stbl", |b| {
                                full_box(b, b"stsd", 0, 0, |b| {
                                    put32(b, 1);
                                    mp4_box(b, b"mp4a", |b| {
                                        b.bytes.extend_from_slice(&[0; 6]);
                                        put16(b, 1);
                                        b.bytes.extend_from_slice(&[0; 8]);
                                        put16(b, 2);
                                        put16(b, 16);
                                        put32(b, 0);
                                        put32(b, AUDIO_TIMESCALE << 16);
                                        full_box(b, b"esds", 0, 0, |b| {
                                            // ES_Descriptor
                                            b.bytes.extend_from_slice(&[0x03, 25, 0x00, 0x02, 0x00]);
                                            // DecoderConfigDescriptor: AAC, AudioStream
                                            b.bytes.extend_from_slice(&[0x04, 17, 0x40, 0x15, 0, 0, 0]);
                                            put32(b, self.audio_bitrate);
                                            put32(b, self.audio_bitrate);
                                            b.bytes.extend_from_slice(&[0x05, 2]);
                                            b.bytes.extend_from_slice(&AAC_LC_48K_STEREO_ASC);
                                            // SLConfigDescriptor
                                            b.bytes.extend_from_slice(&[0x06, 1, 0x02]);
                                        });
                                    });
                                });
                                full_box(b, b"stts", 0, 0, |b| {
                                    self.audio.timing.write_with(b, audio_extra);
                                });
                                self.audio.write(b);
                            });
                        });
                    });
                });
            }
        });
        moov
    }
}

impl<W: Write + Seek + Send + Durable> Container for Mp4Writer<W> {
    fn packet(&mut self, ts_ms: u32, pkt: &MediaPacket) -> std::io::Result<()> {
        let index = &mut self.index;
        let at = match pkt.kind {
            PacketKind::Video if pkt.header => {
                if index.video_config.is_empty() {
                    index.video_config.extend_from_slice(pkt.data.get(5..).unwrap_or_default());
                    index.hevc = video_header_len(pkt) == 8;
                }
                return Ok(());
            }
            PacketKind::Video => video_header_len(pkt),
            PacketKind::Audio => 2,
            PacketKind::Script => return Ok(()),
        };
        let data = &pkt.data[at..];
        let size = u32::try_from(data.len()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "Muestra demasiado grande para la tabla stsz")
        })?;
        self.w.write_all(data)?;

        if pkt.kind == PacketKind::Video {
            let cts_ms = u32::from_be_bytes([0, pkt.data[at - 3], pkt.data[at - 2], pkt.data[at - 1]]);
            index.has_cts |= cts_ms != 0;
            index.cts.push(cts_ms)?;
            if let Some(previous) = index.video_previous.replace(ts_ms) {
                let duration = ts_ms.saturating_sub(previous).max(1);
                index.video.timing.push(duration)?;
                index.video_duration += u64::from(duration);
            }
            index.video.sample(self.pos, size)?;
            if pkt.keyframe {
                index.keyframes.append(&index.video.count.to_be_bytes())?;
                index.keyframe_count += 1;
            }
        } else {
            let wire_dts = u64::from(ts_ms) * u64::from(AUDIO_TIMESCALE) / 1000;
            if index.audio_first.is_some() {
                let expected = index.audio_last + 1024;
                // El redondeo de RTMP llega a 1 ms. Sólo un hueco real cambia
                // la duración AAC nominal de 1024 muestras.
                let next = if wire_dts > expected + u64::from(AUDIO_TIMESCALE / 1000) { wire_dts } else { expected };
                index.audio.timing.push(u32::try_from(next - index.audio_last)
                    .map_err(|_| std::io::Error::other("Hueco de audio fuera de rango"))?)?;
                index.audio_last = next;
            } else {
                index.audio_first = Some(wire_dts);
                index.audio_last = wire_dts;
            }
            index.audio.sample(self.pos, size)?;
        }
        self.pos += u64::from(size);
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.pos
    }

    fn finish(&mut self) -> std::io::Result<()> {
        self.close_mdat()?;
        self.index.finish_timing()?;
        self.index.build_moov().write_to(&mut self.w)?;
        self.w.sync()?;
        self.retire_checkpoint()?;
        self.w.flush()
    }

    fn checkpoint_due(&self, since_last: std::time::Duration) -> bool {
        let written = self.pos - self.mdat_start;
        let last = self.checkpoint.map_or(0, |(_, len)| len);
        let worth_it = last <= CHECKPOINT_SMALL || written >= last.saturating_mul(CHECKPOINT_RATIO);
        since_last >= CHECKPOINT_MAX || (since_last >= CHECKPOINT_MIN && worth_it)
    }

    fn checkpoint(&mut self) -> std::io::Result<()> {
        self.write_checkpoint()
    }
}

fn put16(b: &mut Boxes<'_>, v: u16) {
    b.bytes.extend_from_slice(&v.to_be_bytes());
}

fn put32(b: &mut Boxes<'_>, v: u32) {
    b.bytes.extend_from_slice(&v.to_be_bytes());
}

fn put_matrix(b: &mut Boxes<'_>) {
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        put32(b, v);
    }
}

fn mp4_box<'a>(out: &mut Boxes<'a>, kind: &[u8; 4], body: impl FnOnce(&mut Boxes<'a>)) {
    let start = out.len();
    let header = out.bytes.len();
    out.bytes.extend_from_slice(&[0; 4]);
    out.bytes.extend_from_slice(kind);
    body(out);
    let size = (out.len() - start) as u32;
    out.bytes[header..header + 4].copy_from_slice(&size.to_be_bytes());
}

fn full_box<'a>(out: &mut Boxes<'a>, kind: &[u8; 4], version: u8, flags: u32, body: impl FnOnce(&mut Boxes<'a>)) {
    mp4_box(out, kind, |b| {
        put32(b, ((version as u32) << 24) | (flags & 0xFF_FFFF));
        body(b);
    });
}

fn tkhd(b: &mut Boxes<'_>, track_id: u32, duration: u32, audio: bool, width: u32, height: u32) {
    full_box(b, b"tkhd", 0, 0x7, |b| {
        put32(b, 0);
        put32(b, 0);
        put32(b, track_id);
        put32(b, 0);
        put32(b, duration);
        b.bytes.extend_from_slice(&[0; 8]);
        put16(b, 0);
        put16(b, 0);
        put16(b, if audio { 0x0100 } else { 0 });
        put16(b, 0);
        put_matrix(b);
        put32(b, width << 16);
        put32(b, height << 16);
    });
}

fn mdhd(b: &mut Boxes<'_>, timescale: u32, duration: u64) {
    // A 48 kHz la duración supera los 32 bits tras 24 h 51 min de grabación.
    let wide = duration > u64::from(u32::MAX);
    full_box(b, b"mdhd", u8::from(wide), 0, |b| {
        b.bytes.extend_from_slice(if wide { &[0; 16][..] } else { &[0; 8][..] });
        put32(b, timescale);
        if wide {
            b.bytes.extend_from_slice(&duration.to_be_bytes());
        } else {
            put32(b, duration as u32);
        }
        put16(b, 0x55C4); // 'und'
        put16(b, 0);
    });
}

fn hdlr(b: &mut Boxes<'_>, kind: &[u8; 4], name: &str) {
    full_box(b, b"hdlr", 0, 0, |b| {
        put32(b, 0);
        b.bytes.extend_from_slice(kind);
        b.bytes.extend_from_slice(&[0; 12]);
        b.bytes.extend_from_slice(name.as_bytes());
        b.bytes.push(0);
    });
}

fn dinf(b: &mut Boxes<'_>) {
    mp4_box(b, b"dinf", |b| {
        full_box(b, b"dref", 0, 0, |b| {
            put32(b, 1);
            full_box(b, b"url ", 0, 1, |_| {});
        });
    });
}

fn one_sample_per_chunk(b: &mut Boxes<'_>) {
    full_box(b, b"stsc", 0, 0, |b| {
        put32(b, 1);
        put32(b, 1);
        put32(b, 1);
        put32(b, 1);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::flv;

    #[test]
    fn video_timing_preserves_short_and_long_gaps() {
        let info = StreamInfo { width: 320, height: 180, fps: 60, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let mut mp4 = Mp4Writer::new(std::io::Cursor::new(Vec::new()), &info).unwrap();
        for ts in [5, 21, 38, 293, 549, 549, 500, u32::MAX] {
            mp4.packet(ts, &flv::video_frame(&[1], true, ts, 0, false)).unwrap();
        }
        mp4.index.finish_timing().unwrap();
        let mut boxes = Boxes::default();
        mp4.index.video.timing.write(&mut boxes);
        let mut data = Vec::new();
        boxes.write_to(&mut data).unwrap();
        let mut durations = Vec::new();
        for run in data[4..].as_chunks::<8>().0 {
            let count = u32::from_be_bytes(run[..4].try_into().unwrap());
            let value = u32::from_be_bytes(run[4..].try_into().unwrap());
            durations.extend(std::iter::repeat_n(value, count as usize));
        }
        assert_eq!(durations, [16, 17, 255, 256, 1, 1, u32::MAX - 500, 16]);
        assert_eq!(mp4.index.video_duration, durations.into_iter().map(u64::from).sum::<u64>());
    }

    #[test]
    fn box_sizes_are_patched() {
        let mut b = Boxes::default();
        mp4_box(&mut b, b"moov", |b| full_box(b, b"mvhd", 0, 0, |b| put32(b, 7)));
        assert_eq!(&b.bytes[..8], &[0, 0, 0, 24, b'm', b'o', b'o', b'v']);
        assert_eq!(&b.bytes[8..12], &16u32.to_be_bytes());
    }

    #[test]
    fn mp4_preserves_audio_start_and_discontinuities() {
        let info = StreamInfo { width: 320, height: 180, fps: 60, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let mut mp4 = Mp4Writer::new(std::io::Cursor::new(Vec::new()), &info).unwrap();
        for ts in [15, 36, 58, 215, 236] {
            mp4.packet(ts, &flv::audio_frame(&[1], ts)).unwrap();
        }
        mp4.index.finish_timing().unwrap();
        let mut moov = Vec::new();
        mp4.index.build_moov().write_to(&mut moov).unwrap();
        let colr = moov.windows(4).position(|tag| tag == b"colr").unwrap();
        assert_eq!(&moov[colr + 4..colr + 15], &[b'n', b'c', b'l', b'x', 0, 1, 0, 13, 0, 1, 0]);
        let stts = moov.windows(4).rposition(|tag| tag == b"stts").unwrap();
        let runs: Vec<_> = moov[stts + 8..stts + 36].chunks_exact(4)
            .map(|bytes| u32::from_be_bytes(bytes.try_into().unwrap())).collect();
        assert_eq!(runs, [3, 2, 1024, 1, 7552, 2, 1024]);
        let edit = moov.windows(4).position(|tag| tag == b"elst").unwrap();
        assert_eq!(&moov[edit + 8..edit + 20], &[0, 0, 0, 2, 0, 0, 0, 15, 255, 255, 255, 255]);
    }

    #[test]
    #[ignore = "26 horas de índices a 60 fps con AAC a 48 kHz"]
    fn day_long_recording_writes_full_index_in_blocks() {
        use std::io::{Read, SeekFrom};
        let info = StreamInfo { width: 1920, height: 1080, fps: 60, video_kbps: 6000, audio_kbps: 128, hevc: false };
        let output = BufWriter::new(tempfile::tempfile().unwrap());
        let mut mp4 = Mp4Writer::new(output, &info).unwrap();
        let mut video = flv::video_frame(&[1], true, 0, 0, false);
        let audio = flv::audio_frame(&[1], 0);
        let frames = 26 * 3600 * 60;
        let mut audio_packets = 0u64;
        for frame in 0..frames {
            let ts = (u64::from(frame) * 1000 / 60) as u32;
            video.keyframe = frame % 120 == 0;
            mp4.packet(ts, &video).unwrap();
            while audio_packets * 1024 * 1000 / 48_000 <= u64::from(ts) {
                mp4.packet((audio_packets * 1024 * 1000 / 48_000) as u32, &audio).unwrap();
                audio_packets += 1;
            }
        }
        let moov_at = mp4.pos;
        mp4.finish().unwrap();
        let index = &mp4.index;
        assert_eq!(index.video.count, frames);
        assert_eq!(u64::from(index.audio.count), audio_packets);
        let moov = index.build_moov();
        assert!(moov.bytes.len() < 2048 && moov.len() > 128 * 1024 * 1024);
        assert_eq!(mp4.w.get_ref().metadata().unwrap().len(), moov_at + moov.len());
        let mdhd = moov.bytes.windows(4).rposition(|b| b == b"mdhd").unwrap();
        assert_eq!(moov.bytes[mdhd + 4], 1);
        assert_eq!(&moov.bytes[mdhd + 28..mdhd + 36], &(audio_packets * 1024).to_be_bytes());
        let last_audio_offset = mp4.mdat_start + 16 + u64::from(frames) + audio_packets - 2;
        let mut file = mp4.w.into_inner().unwrap();
        file.seek(SeekFrom::End(-8)).unwrap();
        let mut last = [0; 8];
        file.read_exact(&mut last).unwrap();
        // El audio o el vídeo puede ser la última muestra de mdat.
        assert!((last_audio_offset..=last_audio_offset + 1).contains(&u64::from_be_bytes(last)));
        println!("{frames} fotogramas, {audio_packets} paquetes AAC, {} bytes de índice", moov.len());
    }

    /// Cajas de primer nivel: (tipo, posición, tamaño).
    fn top_level_boxes(bytes: &[u8]) -> Vec<(String, u64, u64)> {
        let mut boxes = Vec::new();
        let mut at = 0u64;
        while at + 8 <= bytes.len() as u64 {
            let i = at as usize;
            let size32 = u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap()) as u64;
            let kind = String::from_utf8_lossy(&bytes[i + 4..i + 8]).to_string();
            let size = match size32 {
                0 => bytes.len() as u64 - at,
                1 => u64::from_be_bytes(bytes[i + 8..i + 16].try_into().unwrap()),
                n => n,
            };
            boxes.push((kind, at, size));
            if size < 8 {
                break;
            }
            at += size;
        }
        boxes
    }

    /// Número de muestras de vídeo (stsz) del moov en `bytes[at..]`.
    fn video_samples_in_moov(bytes: &[u8], at: u64) -> u32 {
        let moov = &bytes[at as usize..];
        let stsz = moov.windows(4).position(|tag| tag == b"stsz").unwrap();
        u32::from_be_bytes(moov[stsz + 12..stsz + 16].try_into().unwrap())
    }

    #[test]
    fn checkpoints_keep_the_file_readable_if_the_app_dies() {
        use std::io::Read;
        let info = StreamInfo { width: 320, height: 180, fps: 30, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let file = tempfile::tempfile().unwrap();
        let mut mp4 = Mp4Writer::new(BufWriter::new(file.try_clone().unwrap()), &info).unwrap();
        mp4.packet(0, &flv::video_sequence_header_track(&[1, 0x64, 0, 0x1f, 0xff], false, 0)).unwrap();
        let mut ts = 0;
        let mut feed = |mp4: &mut Mp4Writer<BufWriter<File>>, frames: u32| {
            for _ in 0..frames {
                mp4.packet(ts, &flv::video_frame(&[7; 300], ts % 1000 == 0, ts, 0, false)).unwrap();
                mp4.packet(ts, &flv::audio_frame(&[3; 40], ts)).unwrap();
                ts += 33;
            }
        };
        let read = |file: &File| {
            let mut bytes = Vec::new();
            let mut file = file.try_clone().unwrap();
            file.seek(SeekFrom::Start(0)).unwrap();
            file.read_to_end(&mut bytes).unwrap();
            bytes
        };
        feed(&mut mp4, 90);
        mp4.checkpoint().unwrap();
        feed(&mut mp4, 60);
        mp4.checkpoint().unwrap();
        feed(&mut mp4, 30);
        mp4.w.flush().unwrap();
        // La app muere aquí: hay un índice válido con las 150 primeras muestras.
        let bytes = read(&file);
        let boxes = top_level_boxes(&bytes);
        let kinds: Vec<_> = boxes.iter().map(|(k, ..)| k.as_str()).collect();
        assert_eq!(kinds, ["ftyp", "mdat", "free", "mdat", "moov", "mdat"]);
        assert_eq!(video_samples_in_moov(&bytes, boxes[4].1), 150);
        // Cada muestra que cita el índice está dentro de un mdat cerrado.
        let last_mdat = &boxes[3];
        assert_eq!(last_mdat.1 + last_mdat.2, boxes[4].1);
        // Al terminar bien, un solo índice al final con todo.
        mp4.finish().unwrap();
        let bytes = read(&file);
        let boxes = top_level_boxes(&bytes);
        let kinds: Vec<_> = boxes.iter().map(|(k, ..)| k.as_str()).collect();
        assert_eq!(kinds, ["ftyp", "mdat", "free", "mdat", "free", "mdat", "moov"]);
        assert_eq!(video_samples_in_moov(&bytes, boxes[6].1), 180);
        assert_eq!(boxes[6].1 + boxes[6].2, bytes.len() as u64);
    }

    #[test]
    fn checkpoint_index_stays_small_relative_to_the_recording() {
        let info = StreamInfo { width: 320, height: 180, fps: 30, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let mut mp4 = Mp4Writer::new(std::io::Cursor::new(Vec::new()), &info).unwrap();
        mp4.checkpoint = Some((0, 1_000_000));
        mp4.pos = mp4.mdat_start + 10_000_000;
        assert!(!mp4.checkpoint_due(CHECKPOINT_MIN), "1 MB de índice para 10 MB de datos: espera");
        assert!(mp4.checkpoint_due(CHECKPOINT_MAX), "pero nunca más de 5 minutos");
        mp4.pos = mp4.mdat_start + 50_000_000;
        assert!(mp4.checkpoint_due(CHECKPOINT_MIN));
        // Con un índice pequeño, cada 30 s aunque apenas se haya grabado.
        mp4.checkpoint = Some((0, 40_000));
        mp4.pos = mp4.mdat_start + 100_000;
        assert!(mp4.checkpoint_due(CHECKPOINT_MIN));
    }

    #[test]
    fn interleaved_offsets_cross_four_gib() {
        let info = StreamInfo { width: 320, height: 180, fps: 60, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let mut mp4 = Mp4Writer::new(std::io::Cursor::new(Vec::new()), &info).unwrap();
        let first = mp4.pos;
        for (kind, size) in [(PacketKind::Audio, 128u32), (PacketKind::Video, u32::MAX), (PacketKind::Audio, 80), (PacketKind::Video, 4)] {
            let track = if kind == PacketKind::Video { &mut mp4.index.video } else { &mut mp4.index.audio };
            track.sample(mp4.pos, size).unwrap();
            mp4.pos += u64::from(size);
        }
        for (track, expected) in [
            (PacketKind::Audio, [first, first + 128 + u64::from(u32::MAX)]),
            (PacketKind::Video, [first + 128, first + 208 + u64::from(u32::MAX)]),
        ] {
            let mut table = Vec::new();
            let mut boxes = Boxes::default();
            if track == PacketKind::Video { &mp4.index.video } else { &mp4.index.audio }.write(&mut boxes);
            boxes.write_to(&mut table).unwrap();
            let at = table.windows(4).position(|tag| tag == b"co64").unwrap() + 12;
            assert_eq!(&table[at..], expected.map(u64::to_be_bytes).as_flattened());
        }
    }

    #[test]
    fn rebase_waits_for_keyframe() {
        struct Log(Vec<(char, u32)>);
        impl Container for Log {
            fn packet(&mut self, ts: u32, pkt: &MediaPacket) -> std::io::Result<()> {
                self.0.push((if pkt.kind == PacketKind::Audio { 'a' } else { 'v' }, ts));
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
