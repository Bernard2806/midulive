//! Multistream: un único flujo codificado se reparte a N destinos RTMP.
//!
//! Cada destino tiene su hilo y su cola acotada; un destino lento o caído
//! descarta frames por su cuenta sin afectar al resto.

use super::flv::{MediaPacket, PacketKind};
use super::rtmp::RtmpClient;
use crate::config::Destination;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const QUEUE_CAPACITY: usize = 320;

#[derive(Clone, Debug, PartialEq)]
pub enum DestState {
    Connecting,
    Live,
    Reconnecting { attempt: u32, error: String },
    Failed(String),
    Stopped,
}

pub struct DestStatus {
    pub id: u64,
    pub name: String,
    state: Mutex<DestState>,
    pub bytes_sent: AtomicU64,
    pub dropped_frames: AtomicU64,
    /// Fotogramas de vídeo recibidos para este destino, enviados o descartados.
    pub total_frames: AtomicU64,
    pub kbps: AtomicU32,
}

impl DestStatus {
    pub fn state(&self) -> DestState {
        self.state.lock().clone()
    }
    fn set(&self, state: DestState) {
        *self.state.lock() = state;
    }
}

/// Cabeceras necesarias para (re)iniciar un destino en cualquier momento.
#[derive(Default, Clone)]
pub struct Headers {
    pub metadata: Option<MediaPacket>,
    /// Cabecera de secuencia de cada pista de vídeo, por número de pista.
    pub video: Vec<MediaPacket>,
    pub audio: Option<MediaPacket>,
}

impl Headers {
    pub fn update(&mut self, pkt: &MediaPacket) {
        if !pkt.header {
            return;
        }
        match pkt.kind {
            PacketKind::Script => self.metadata = Some(pkt.clone()),
            PacketKind::Video => {
                self.video.retain(|p| p.track != pkt.track);
                self.video.push(pkt.clone());
                self.video.sort_by_key(|p| p.track);
            }
            PacketKind::Audio => self.audio = Some(pkt.clone()),
        }
    }
}

enum Msg {
    Packet(MediaPacket),
    Stop,
}

struct Output {
    tx: Sender<Msg>,
    status: Arc<DestStatus>,
    /// Lado productor: la cola se llenó y estas pistas (bit por pista) esperan
    /// un keyframe.
    dropping: AtomicU32,
    stop: Arc<AtomicBool>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[derive(Clone, Copy)]
pub struct BroadcastOptions {
    /// Anuncia HEVC al conectar (`fourCcList`).
    pub hevc: bool,
    pub auto_reconnect: bool,
    pub max_reconnect_attempts: u32,
}

pub struct Broadcaster {
    outputs: Vec<Output>,
    headers: Arc<Mutex<Headers>>,
    options: BroadcastOptions,
    request_keyframe: Arc<dyn Fn() + Send + Sync>,
}

impl Broadcaster {
    pub fn start(
        destinations: &[Destination],
        options: BroadcastOptions,
        headers: Headers,
        request_keyframe: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let mut broadcaster =
            Self { outputs: Vec::new(), headers: Arc::new(Mutex::new(headers)), options, request_keyframe };
        for dest in destinations {
            broadcaster.add(dest);
        }
        broadcaster
    }

    /// Empieza a enviar a otro destino (también en pleno directo: arranca en
    /// el siguiente keyframe, como al reconectar).
    pub fn add(&mut self, dest: &Destination) {
        if self.outputs.iter().any(|o| o.status.id == dest.id) {
            return;
        }
        let (tx, rx) = bounded(QUEUE_CAPACITY);
        let status = Arc::new(DestStatus {
            id: dest.id,
            name: dest.name.clone(),
            state: Mutex::new(DestState::Connecting),
            bytes_sent: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            total_frames: AtomicU64::new(0),
            kbps: AtomicU32::new(0),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            stop: stop.clone(),
            server: dest.server.clone(),
            key: dest.key.clone(),
            hevc: self.options.hevc,
            auto_reconnect: self.options.auto_reconnect,
            max_attempts: self.options.max_reconnect_attempts,
            rx,
            status: status.clone(),
            headers: self.headers.clone(),
            request_keyframe: self.request_keyframe.clone(),
        };
        let handle = std::thread::Builder::new()
            .name(format!("midulive-rtmp-{}", dest.name))
            .spawn(move || worker.run())
            .expect("spawn rtmp thread");
        self.outputs.push(Output { tx, status, dropping: AtomicU32::new(0), stop, handle: Mutex::new(Some(handle)) });
    }

    /// Deja de enviar a un destino (el cierre de red sigue en segundo plano).
    /// `false` si no estaba.
    pub fn remove(&mut self, id: u64) -> bool {
        let Some(ix) = self.outputs.iter().position(|o| o.status.id == id) else { return false };
        stop_outputs(vec![self.outputs.remove(ix)]);
        true
    }

    pub fn is_empty(&self) -> bool {
        self.outputs.is_empty()
    }

    pub fn statuses(&self) -> Vec<Arc<DestStatus>> {
        self.outputs.iter().map(|o| o.status.clone()).collect()
    }

    /// Cada destino con lo llena que está su cola (0 = vacía, 1 = llena): si
    /// crece, la red no da abasto con el bitrate actual.
    pub fn queue_fill(&self) -> Vec<(Arc<DestStatus>, f32)> {
        self.outputs.iter().map(|o| (o.status.clone(), o.tx.len() as f32 / QUEUE_CAPACITY as f32)).collect()
    }

    /// Reparte un paquete a todos los destinos. Nunca bloquea.
    pub fn push(&self, pkt: &MediaPacket) {
        if pkt.header {
            self.headers.lock().update(pkt);
        }
        let is_video_frame = pkt.kind == PacketKind::Video && !pkt.header;
        let track_bit = track_bit(pkt.track);
        for out in &self.outputs {
            // Con varias pistas sólo cuenta la principal (son las mismas imágenes).
            if is_video_frame && pkt.track == 0 {
                out.status.total_frames.fetch_add(1, Ordering::Relaxed);
            }
            if is_video_frame && !pkt.keyframe && out.dropping.load(Ordering::Relaxed) & track_bit != 0 {
                if pkt.track == 0 {
                    out.status.dropped_frames.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }
            match out.tx.try_send(Msg::Packet(pkt.clone())) {
                Ok(()) => {
                    if is_video_frame && pkt.keyframe {
                        out.dropping.fetch_and(!track_bit, Ordering::Relaxed);
                    }
                }
                Err(TrySendError::Full(_)) => {
                    if is_video_frame && pkt.track == 0 {
                        out.status.dropped_frames.fetch_add(1, Ordering::Relaxed);
                    }
                    // Todas las pistas vuelven a empezar en su siguiente keyframe.
                    out.dropping.store(u32::MAX, Ordering::Relaxed);
                }
                Err(TrySendError::Disconnected(_)) => {}
            }
        }
    }

    /// Detiene todos los destinos en segundo plano (el cierre de red puede tardar).
    pub fn stop(self) {
        stop_outputs(self.outputs);
    }
}

fn track_bit(track: u8) -> u32 {
    1 << track.min(31)
}

fn stop_outputs(outputs: Vec<Output>) {
    for out in &outputs {
        out.stop.store(true, Ordering::Relaxed);
        let _ = out.tx.try_send(Msg::Stop);
    }
    std::thread::spawn(move || {
        for out in &outputs {
            if let Some(handle) = out.handle.lock().take() {
                let _ = handle.join();
            }
            out.status.set(DestState::Stopped);
        }
    });
}

struct Worker {
    stop: Arc<AtomicBool>,
    server: String,
    key: String,
    hevc: bool,
    auto_reconnect: bool,
    max_attempts: u32,
    rx: Receiver<Msg>,
    status: Arc<DestStatus>,
    headers: Arc<Mutex<Headers>>,
    request_keyframe: Arc<dyn Fn() + Send + Sync>,
}

enum Exit {
    Stopped,
    Error(String),
}

impl Worker {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn run(self) {
        let mut attempt = 0u32;
        while !self.stopped() {
            let error = match RtmpClient::connect(&self.server, &self.key, self.hevc) {
                Ok(client) => {
                    attempt = 0;
                    self.status.set(DestState::Live);
                    match self.publish(client) {
                        Exit::Stopped => break,
                        Exit::Error(error) => error,
                    }
                }
                // `{:#}` incluye la causa (p. ej. clave incorrecta, DNS, TLS).
                Err(error) => format!("{error:#}"),
            };
            log::warn!("[{}] {error}", self.status.name);
            if !self.wait_before_retry(&mut attempt, error) {
                break;
            }
        }
        self.status.kbps.store(0, Ordering::Relaxed);
        if !matches!(self.status.state(), DestState::Failed(_)) {
            self.status.set(DestState::Stopped);
        }
    }

    /// Espera con backoff descartando paquetes. Devuelve false si hay que abandonar.
    fn wait_before_retry(&self, attempt: &mut u32, error: String) -> bool {
        *attempt += 1;
        self.status.kbps.store(0, Ordering::Relaxed);
        let give_up = !self.auto_reconnect || *attempt > self.max_attempts;
        let until = if give_up {
            self.status.set(DestState::Failed(error));
            None
        } else {
            self.status.set(DestState::Reconnecting { attempt: *attempt, error });
            Some(Instant::now() + Duration::from_secs((1u64 << (*attempt).min(4)).min(15)))
        };
        // Si se abandona, se sigue drenando la cola hasta que llegue el stop.
        loop {
            if self.stopped() {
                return false;
            }
            if until.is_some_and(|t| Instant::now() >= t) {
                return true;
            }
            match self.rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => return false,
                Ok(Msg::Packet(_)) | Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn publish(&self, mut client: RtmpClient) -> Exit {
        // Descarta lo acumulado durante la conexión y arranca limpio en un keyframe.
        while let Ok(msg) = self.rx.try_recv() {
            if matches!(msg, Msg::Stop) {
                client.close();
                return Exit::Stopped;
            }
        }
        let headers = self.headers.lock().clone();
        let all = headers.metadata.iter().chain(&headers.video).chain(&headers.audio);
        for pkt in all {
            if let Err(e) = client.send(pkt) {
                return Exit::Error(e.to_string());
            }
        }
        (self.request_keyframe)();
        // Bit por pista: cada una arranca en su primer keyframe.
        let mut waiting_keyframe = u32::MAX;
        let mut window_start = Instant::now();
        let mut window_bytes = 0u64;
        loop {
            if self.stopped() {
                client.close();
                return Exit::Stopped;
            }
            match self.rx.recv_timeout(Duration::from_millis(250)) {
                Ok(Msg::Packet(pkt)) => {
                    let is_video_frame = pkt.kind == PacketKind::Video && !pkt.header;
                    if is_video_frame && waiting_keyframe & track_bit(pkt.track) != 0 {
                        if !pkt.keyframe {
                            continue;
                        }
                        waiting_keyframe &= !track_bit(pkt.track);
                    }
                    match client.send(&pkt) {
                        Ok(n) => {
                            window_bytes += n as u64;
                            self.status.bytes_sent.fetch_add(n as u64, Ordering::Relaxed);
                        }
                        Err(e) => return Exit::Error(friendly_io_error(&e)),
                    }
                }
                Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => {
                    client.close();
                    return Exit::Stopped;
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            let elapsed = window_start.elapsed();
            if elapsed >= Duration::from_secs(1) {
                let kbps = (window_bytes as f64 * 8.0 / 1000.0 / elapsed.as_secs_f64()) as u32;
                self.status.kbps.store(kbps, Ordering::Relaxed);
                window_start = Instant::now();
                window_bytes = 0;
                if let Err(e) = client.poll_incoming() {
                    return Exit::Error(format!("{e:#}"));
                }
            }
        }
    }
}

fn friendly_io_error(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        WouldBlock | TimedOut => "Tiempo de espera agotado al enviar (red saturada)".into(),
        BrokenPipe | ConnectionReset | ConnectionAborted => "El servidor cerró la conexión".into(),
        _ => e.to_string(),
    }
}
