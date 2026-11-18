//! Mezclador de audio (48 kHz estéreo float) y codificador AAC-LC (AudioToolbox).

use super::flv::{self, MediaPacket};
use anyhow::{Result, bail};
use objc2_audio_toolbox::{
    AudioConverterDispose, AudioConverterFillComplexBuffer, AudioConverterNew, AudioConverterRef,
    AudioConverterSetProperty, kAudioConverterEncodeBitRate,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioStreamPacketDescription,
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked, kAudioFormatLinearPCM, kAudioFormatMPEG4AAC,
};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const SAMPLE_RATE: u32 = 48_000;
pub const BLOCK_FRAMES: usize = 1024;
const CHANNELS: usize = 2;
/// Latencia máxima acumulada por entrada antes de descartar (≈170 ms).
const MAX_BUFFERED: usize = BLOCK_FRAMES * 8 * CHANNELS;
const PRIME_LEVEL: usize = BLOCK_FRAMES * 2 * CHANNELS;

fn load_f32(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}

fn store_f32(a: &AtomicU32, v: f32) {
    a.store(v.to_bits(), Ordering::Relaxed);
}

/// Una entrada del mezclador (micrófono, audio del sistema…).
pub struct AudioInput {
    buf: Mutex<VecDeque<f32>>,
    primed: AtomicBool,
    volume: AtomicU32,
    muted: AtomicBool,
    peak: [AtomicU32; 2],
    /// Marca de tiempo (ns) del último push; para saber si la entrada está viva.
    last_push_ns: AtomicU64,
}

impl Default for AudioInput {
    fn default() -> Self {
        Self {
            buf: Mutex::new(VecDeque::with_capacity(MAX_BUFFERED)),
            primed: AtomicBool::new(false),
            volume: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
            peak: [AtomicU32::new(0), AtomicU32::new(0)],
            last_push_ns: AtomicU64::new(0),
        }
    }
}

impl AudioInput {
    pub fn set_volume(&self, v: f32) {
        store_f32(&self.volume, v.clamp(0.0, 2.0));
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::Relaxed);
    }

    /// Pico por canal (0..1+) desde la última lectura.
    pub fn take_peak(&self) -> (f32, f32) {
        (
            f32::from_bits(self.peak[0].swap(0, Ordering::Relaxed)),
            f32::from_bits(self.peak[1].swap(0, Ordering::Relaxed)),
        )
    }

    pub fn is_live(&self) -> bool {
        let last = self.last_push_ns.load(Ordering::Relaxed);
        last != 0 && super::sys::now_ns().saturating_sub(last) < 500_000_000
    }

    pub fn clear(&self) {
        self.buf.lock().clear();
        self.primed.store(false, Ordering::Relaxed);
    }

    fn push_with(&self, frames: usize, mut sample: impl FnMut(usize) -> (f32, f32)) {
        let mut buf = self.buf.lock();
        buf.reserve(frames * CHANNELS);
        buf.extend((0..frames).flat_map(|i| {
            let (l, r) = sample(i);
            [l, r]
        }));
        if buf.len() > MAX_BUFFERED {
            let excess = buf.len() - MAX_BUFFERED / 2;
            buf.drain(..excess & !1);
        }
        self.last_push_ns.store(super::sys::now_ns(), Ordering::Relaxed);
    }

    /// Muestras intercaladas con `channels` canales.
    pub fn push_interleaved(&self, samples: &[f32], channels: usize) {
        match channels {
            0 => {}
            1 => self.push_with(samples.len(), |i| (samples[i], samples[i])),
            n => self.push_with(samples.len() / n, |i| (samples[i * n], samples[i * n + 1])),
        }
    }

    pub fn push_planar(&self, left: &[f32], right: &[f32]) {
        let frames = left.len().min(right.len());
        self.push_with(frames, |i| (left[i], right[i]));
    }

    pub fn push_i16_interleaved(&self, samples: &[i16], channels: usize) {
        let s = |v: i16| v as f32 / 32768.0;
        match channels {
            0 => {}
            1 => self.push_with(samples.len(), |i| (s(samples[i]), s(samples[i]))),
            n => self.push_with(samples.len() / n, |i| (s(samples[i * n]), s(samples[i * n + 1]))),
        }
    }

    /// Suma un bloque al `mix`. Devuelve false si no había audio disponible.
    fn mix_into(&self, mix: &mut [f32]) -> bool {
        let mut buf = self.buf.lock();
        if !self.primed.load(Ordering::Relaxed) {
            if buf.len() < PRIME_LEVEL {
                return false;
            }
            self.primed.store(true, Ordering::Relaxed);
        }
        if buf.len() < mix.len() {
            // Underrun: se vuelve a acumular antes de reanudar para evitar chasquidos continuos.
            self.primed.store(false, Ordering::Relaxed);
            if buf.is_empty() {
                return false;
            }
        }
        let gain = if self.muted.load(Ordering::Relaxed) { 0.0 } else { load_f32(&self.volume) };
        let mut peak = [0f32; 2];
        let n = mix.len().min(buf.len());
        // Por tramos contiguos del búfer circular (bucles que el compilador vectoriza).
        let (front, back) = buf.as_slices();
        let front = &front[..n.min(front.len())];
        let back = &back[..n - front.len()];
        let mut at = 0;
        for part in [front, back] {
            for (i, (out, sample)) in mix[at..at + part.len()].iter_mut().zip(part).enumerate() {
                let v = sample * gain;
                *out += v;
                let ch = (at + i) & 1;
                peak[ch] = peak[ch].max(v.abs());
            }
            at += part.len();
        }
        buf.drain(..n);
        for ch in 0..2 {
            let prev = load_f32(&self.peak[ch]);
            if peak[ch] > prev {
                store_f32(&self.peak[ch], peak[ch]);
            }
        }
        true
    }
}

// ---------- AAC ----------

pub struct AacEncoder {
    converter: AudioConverterRef,
    out: Vec<u8>,
}

// SAFETY: el conversor sólo se usa desde el hilo del mezclador.
unsafe impl Send for AacEncoder {}

struct InputState {
    data: *const f32,
    frames: u32,
    consumed: bool,
}

const NO_MORE_DATA: i32 = 0x6D69_6475; // 'midu': código propio, no es un error real.

unsafe extern "C-unwind" fn input_proc(
    _converter: AudioConverterRef,
    io_packets: NonNull<u32>,
    io_data: NonNull<AudioBufferList>,
    _out_desc: *mut *mut AudioStreamPacketDescription,
    user: *mut c_void,
) -> i32 {
    unsafe {
        let state = &mut *(user as *mut InputState);
        let list = &mut *io_data.as_ptr();
        if state.consumed {
            *io_packets.as_ptr() = 0;
            list.mBuffers[0].mData = std::ptr::null_mut();
            list.mBuffers[0].mDataByteSize = 0;
            return NO_MORE_DATA;
        }
        state.consumed = true;
        *io_packets.as_ptr() = state.frames;
        list.mNumberBuffers = 1;
        list.mBuffers[0].mNumberChannels = CHANNELS as u32;
        list.mBuffers[0].mData = state.data as *mut c_void;
        list.mBuffers[0].mDataByteSize = state.frames * (CHANNELS * 4) as u32;
        0
    }
}

impl AacEncoder {
    pub fn new(bitrate_kbps: u32) -> Result<Self> {
        let mut input = AudioStreamBasicDescription {
            mSampleRate: SAMPLE_RATE as f64,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            mBytesPerPacket: (CHANNELS * 4) as u32,
            mFramesPerPacket: 1,
            mBytesPerFrame: (CHANNELS * 4) as u32,
            mChannelsPerFrame: CHANNELS as u32,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        let mut output = AudioStreamBasicDescription {
            mSampleRate: SAMPLE_RATE as f64,
            mFormatID: kAudioFormatMPEG4AAC,
            mFormatFlags: 2, // kMPEG4Object_AAC_LC
            mBytesPerPacket: 0,
            mFramesPerPacket: BLOCK_FRAMES as u32,
            mBytesPerFrame: 0,
            mChannelsPerFrame: CHANNELS as u32,
            mBitsPerChannel: 0,
            mReserved: 0,
        };
        let mut converter: AudioConverterRef = std::ptr::null_mut();
        let status = unsafe {
            AudioConverterNew(NonNull::from(&mut input), NonNull::from(&mut output), NonNull::from(&mut converter))
        };
        if status != 0 || converter.is_null() {
            bail!("No se pudo crear el codificador AAC (AudioToolbox {status})");
        }
        let mut bitrate: u32 = bitrate_kbps.clamp(64, 320) * 1000;
        unsafe {
            AudioConverterSetProperty(
                converter,
                kAudioConverterEncodeBitRate,
                4,
                NonNull::from(&mut bitrate).cast(),
            );
        }
        Ok(Self { converter, out: vec![0u8; 8192] })
    }

    /// Codifica exactamente `BLOCK_FRAMES` frames intercalados. Devuelve el paquete AAC crudo.
    pub fn encode(&mut self, pcm: &[f32]) -> Option<&[u8]> {
        debug_assert_eq!(pcm.len(), BLOCK_FRAMES * CHANNELS);
        let mut state = InputState { data: pcm.as_ptr(), frames: BLOCK_FRAMES as u32, consumed: false };
        let mut packets: u32 = 1;
        let mut list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: CHANNELS as u32,
                mDataByteSize: self.out.len() as u32,
                mData: self.out.as_mut_ptr() as *mut c_void,
            }],
        };
        let status = unsafe {
            AudioConverterFillComplexBuffer(
                self.converter,
                Some(input_proc),
                &mut state as *mut InputState as *mut c_void,
                NonNull::from(&mut packets),
                NonNull::from(&mut list),
                std::ptr::null_mut(),
            )
        };
        if (status != 0 && status != NO_MORE_DATA) || packets == 0 {
            return None;
        }
        let len = list.mBuffers[0].mDataByteSize as usize;
        (len > 0).then(|| &self.out[..len])
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        unsafe { AudioConverterDispose(self.converter) };
    }
}

// ---------- Mezclador ----------

pub type AudioSinkFn = Box<dyn Fn(MediaPacket) + Send + Sync>;

struct Encoding {
    encoder: AacEncoder,
    sink: AudioSinkFn,
    blocks: u64,
    sent_header: bool,
}

pub struct Mixer {
    pub mic: Arc<AudioInput>,
    pub system: Arc<AudioInput>,
    /// Entradas que van y vienen (audio de las fuentes de vídeo). Se sueltan
    /// solas cuando su dueño desaparece.
    media: Mutex<Vec<Weak<AudioInput>>>,
    encoding: Mutex<Option<Encoding>>,
    master_peak: [AtomicU32; 2],
    running: AtomicBool,
}

impl Mixer {
    pub fn start() -> Arc<Self> {
        let mixer = Arc::new(Self {
            mic: Arc::new(AudioInput::default()),
            system: Arc::new(AudioInput::default()),
            media: Mutex::new(Vec::new()),
            encoding: Mutex::new(None),
            master_peak: [AtomicU32::new(0), AtomicU32::new(0)],
            running: AtomicBool::new(true),
        });
        let weak = Arc::downgrade(&mixer);
        std::thread::Builder::new()
            .name("midulive-audio".into())
            .spawn(move || {
                let block = Duration::from_nanos(BLOCK_FRAMES as u64 * 1_000_000_000 / SAMPLE_RATE as u64);
                let mut deadline = Instant::now() + block;
                let mut mix = vec![0f32; BLOCK_FRAMES * CHANNELS];
                loop {
                    let now = Instant::now();
                    if deadline > now {
                        std::thread::sleep(deadline - now);
                    }
                    let Some(mixer) = weak.upgrade() else { break };
                    if !mixer.running.load(Ordering::Relaxed) {
                        break;
                    }
                    let late = Instant::now().saturating_duration_since(deadline);
                    let skipped = if late > Duration::from_millis(250) {
                        // El sistema estuvo suspendido o muy cargado: resincroniza.
                        let n = (late.as_nanos() / block.as_nanos()) as u64;
                        deadline += block * n as u32;
                        n
                    } else {
                        0
                    };
                    deadline += block;
                    mixer.process(&mut mix, skipped);
                }
            })
            .expect("spawn audio thread");
        mixer
    }

    fn process(&self, mix: &mut [f32], skipped_blocks: u64) {
        mix.fill(0.0);
        self.mic.mix_into(mix);
        self.system.mix_into(mix);
        self.media.lock().retain(|input| {
            input.upgrade().map(|input| input.mix_into(mix)).is_some()
        });
        let mut peak = [0f32; 2];
        for (i, s) in mix.iter_mut().enumerate() {
            // Limitador suave: lineal hasta 0.9 y compresión por encima.
            let a = s.abs();
            if a > 0.9 {
                let over = a - 0.9;
                *s = s.signum() * (0.9 + 0.1 * (over / (over + 0.1)));
            }
            peak[i & 1] = peak[i & 1].max(s.abs());
        }
        for ch in 0..2 {
            if peak[ch] > load_f32(&self.master_peak[ch]) {
                store_f32(&self.master_peak[ch], peak[ch]);
            }
        }
        let mut guard = self.encoding.lock();
        if let Some(enc) = guard.as_mut() {
            enc.blocks += skipped_blocks;
            if !enc.sent_header {
                (enc.sink)(flv::audio_sequence_header());
                enc.sent_header = true;
            }
            let ts_ms = enc.blocks * BLOCK_FRAMES as u64 * 1000 / SAMPLE_RATE as u64;
            enc.blocks += 1;
            if let Some(aac) = enc.encoder.encode(mix) {
                let packet = flv::audio_frame(aac, ts_ms as u32);
                (enc.sink)(packet);
            }
        }
    }

    /// Añade una entrada a la mezcla mientras siga viva.
    pub fn add_input(&self, input: &Arc<AudioInput>) {
        self.media.lock().push(Arc::downgrade(input));
    }

    pub fn take_master_peak(&self) -> (f32, f32) {
        (
            f32::from_bits(self.master_peak[0].swap(0, Ordering::Relaxed)),
            f32::from_bits(self.master_peak[1].swap(0, Ordering::Relaxed)),
        )
    }

    pub fn start_encoding(&self, bitrate_kbps: u32, sink: AudioSinkFn) -> Result<()> {
        let encoder = AacEncoder::new(bitrate_kbps)?;
        *self.encoding.lock() = Some(Encoding { encoder, sink, blocks: 0, sent_header: false });
        Ok(())
    }

    pub fn stop_encoding(&self) {
        *self.encoding.lock() = None;
    }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_noise(bitrate_kbps: u32) -> (usize, usize) {
        let mut enc = AacEncoder::new(bitrate_kbps).expect("encoder");
        let (mut produced, mut bytes) = (0, 0);
        let mut seed = 0x2545_F491u32;
        for _ in 0..60 {
            let pcm: Vec<f32> = (0..BLOCK_FRAMES * CHANNELS)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    (seed as f32 / u32::MAX as f32 - 0.5) * 0.8
                })
                .collect();
            if let Some(aac) = enc.encode(&pcm) {
                produced += 1;
                bytes += aac.len();
            }
        }
        (produced, bytes / produced.max(1))
    }

    #[test]
    fn aac_encodes_blocks_at_requested_bitrate() {
        let (produced, avg_low) = encode_noise(96);
        assert!(produced >= 58, "sólo {produced} paquetes AAC");
        let (_, avg_high) = encode_noise(256);
        // 96 kbps ≈ 256 bytes/paquete; 256 kbps ≈ 683 bytes/paquete.
        assert!((180..330).contains(&avg_low), "96 kbps → {avg_low} bytes");
        assert!((520..800).contains(&avg_high), "256 kbps → {avg_high} bytes");
    }

    #[test]
    fn input_mixes_and_reports_peaks() {
        let input = AudioInput::default();
        let mut mix = vec![0f32; BLOCK_FRAMES * CHANNELS];
        assert!(!input.mix_into(&mut mix), "sin datos no debe mezclar");
        input.push_interleaved(&vec![0.5f32; BLOCK_FRAMES * 3], 1);
        input.set_volume(0.5);
        assert!(input.mix_into(&mut mix));
        assert!((mix[0] - 0.25).abs() < 1e-6 && (mix[1] - 0.25).abs() < 1e-6);
        let (l, r) = input.take_peak();
        assert!((l - 0.25).abs() < 1e-6 && (r - 0.25).abs() < 1e-6);
        input.set_muted(true);
        mix.fill(0.0);
        input.mix_into(&mut mix);
        assert_eq!(mix[0], 0.0);
    }

    #[test]
    fn media_inputs_mix_until_dropped() {
        let mixer = Mixer {
            mic: Arc::new(AudioInput::default()),
            system: Arc::new(AudioInput::default()),
            media: Mutex::new(Vec::new()),
            encoding: Mutex::new(None),
            master_peak: [AtomicU32::new(0), AtomicU32::new(0)],
            running: AtomicBool::new(false),
        };
        let input = Arc::new(AudioInput::default());
        mixer.add_input(&input);
        input.push_interleaved(&vec![0.25f32; BLOCK_FRAMES * 6], 2);
        let mut mix = vec![0f32; BLOCK_FRAMES * CHANNELS];
        mixer.process(&mut mix, 0);
        assert!((mix[0] - 0.25).abs() < 1e-6, "el audio del vídeo debe sonar");
        drop(input);
        mixer.process(&mut mix, 0);
        assert!(mixer.media.lock().is_empty(), "la entrada soltada debe salir de la mezcla");
    }

    #[test]
    fn master_peak_follows_input_volume() {
        // La salida se mide después del volumen de cada entrada: es lo que se emite.
        let mixer = Mixer {
            mic: Arc::new(AudioInput::default()),
            system: Arc::new(AudioInput::default()),
            media: Mutex::new(Vec::new()),
            encoding: Mutex::new(None),
            master_peak: [AtomicU32::new(0), AtomicU32::new(0)],
            running: AtomicBool::new(false),
        };
        let mut mix = vec![0f32; BLOCK_FRAMES * CHANNELS];
        mixer.mic.push_interleaved(&vec![0.4f32; BLOCK_FRAMES * 8], 1);
        mixer.process(&mut mix, 0);
        let (full, _) = mixer.take_master_peak();
        assert!((full - 0.4).abs() < 1e-6);
        mixer.mic.set_volume(0.5);
        mixer.process(&mut mix, 0);
        let (half, _) = mixer.take_master_peak();
        assert!((half - 0.2).abs() < 1e-6, "con el micro al 50 % la salida marca {half}");
        mixer.mic.set_muted(true);
        mixer.process(&mut mix, 0);
        assert_eq!(mixer.take_master_peak(), (0., 0.));
    }

    #[test]
    fn mixes_in_order_when_the_ring_buffer_wraps() {
        let input = AudioInput::default();
        let mut mix = vec![0f32; BLOCK_FRAMES * CHANNELS];
        // Llenar y vaciar a destiempo hace que el búfer circular dé la vuelta.
        let block = |l: f32, r: f32, frames: usize| -> Vec<f32> { (0..frames).flat_map(|_| [l, r]).collect() };
        for round in 0..20 {
            input.push_interleaved(&block(0.1, 0.9, BLOCK_FRAMES + 333), 2);
            mix.fill(0.0);
            if input.mix_into(&mut mix) {
                assert!(mix.chunks(2).all(|f| f == [0.1, 0.9]), "ronda {round}: L/R intercalados en orden");
                let (l, r) = input.take_peak();
                assert!((l - 0.1).abs() < 1e-6 && (r - 0.9).abs() < 1e-6, "picos por canal: {l} {r}");
            }
        }
    }

    #[test]
    fn input_caps_latency() {
        let input = AudioInput::default();
        for _ in 0..100 {
            input.push_interleaved(&vec![0.1f32; BLOCK_FRAMES * 2], 2);
        }
        assert!(input.buf.lock().len() <= MAX_BUFFERED);
    }
}
