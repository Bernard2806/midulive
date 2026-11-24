//! AVFoundation: lectura de archivos de vídeo y audio (AVAssetReader).

use crate::capture::pcm_settings;
use crate::cf::{ns, nsdict};
use crate::cm::seconds;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_av_foundation::{
    AVAsset, AVAssetReader, AVAssetReaderAudioMixOutput, AVAssetReaderOutput, AVAssetReaderStatus,
    AVAssetReaderTrackOutput, AVAssetReaderVideoCompositionOutput, AVAssetTrack, AVMediaTypeAudio, AVMediaTypeVideo,
    AVURLAsset, AVVideoComposition,
};
use objc2_core_foundation::{CGAffineTransform, CGSize};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags, CMTimeRange, kCMTimePositiveInfinity};
use objc2_core_video::{
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSURL};
use std::time::Duration;

/// Archivo audiovisual abierto.
pub struct Asset(Retained<AVURLAsset>);

impl Asset {
    pub fn open(path: &str) -> Self {
        let url = NSURL::fileURLWithPath(&NSString::from_str(path));
        // SAFETY: URL válida; sin opciones.
        Self(unsafe { AVURLAsset::URLAssetWithURL_options(&url, None) })
    }

    /// Duración en segundos (NaN o 0 si no se conoce).
    pub fn duration_secs(&self) -> f64 {
        // SAFETY: recurso válido; sólo lee.
        seconds(unsafe { self.0.duration() })
    }

    fn tracks(&self, video: bool) -> Option<Retained<NSArray<AVAssetTrack>>> {
        // SAFETY: constantes inmutables del framework.
        let media = unsafe { if video { AVMediaTypeVideo } else { AVMediaTypeAudio } }?;
        #[allow(deprecated)] // La variante asíncrona no aporta nada en un hilo propio.
        // SAFETY: recurso y tipo de medio válidos.
        let tracks = unsafe { self.0.tracksWithMediaType(media) };
        Some(tracks)
    }

    pub fn has_audio(&self) -> bool {
        self.tracks(false).is_some_and(|t| t.count() > 0)
    }

    /// Tamaño natural y transformación de la primera pista de vídeo.
    pub fn video_geometry(&self) -> Option<(CGSize, CGAffineTransform)> {
        let track = self.tracks(true)?.firstObject()?;
        // SAFETY: pista válida; sólo lee.
        unsafe { Some((track.naturalSize(), track.preferredTransform())) }
    }

    /// Lector desde `start` (posición en el archivo), con imagen sólo si
    /// `with_video` y con el audio en PCM float32 intercalado a `audio_rate`
    /// con `channels` canales. El error explica por qué no se pudo abrir.
    pub fn reader(&self, start: Duration, with_video: bool, audio_rate: u32, channels: u32) -> Result<Reader, String> {
        // SAFETY: objetos de AVFoundation válidos y recién creados; las claves de
        // los ajustes son las documentadas.
        unsafe {
            let asset: &AVAsset = &self.0;
            let reader = AVAssetReader::assetReaderWithAsset_error(asset)
                .map_err(|e| format!("AVAssetReader: {}", e.localizedDescription()))?;
            if !start.is_zero() {
                let start = CMTime { value: start.as_micros() as i64, timescale: 1_000_000, flags: CMTimeFlags::Valid, epoch: 0 };
                reader.setTimeRange(CMTimeRange { start, duration: kCMTimePositiveInfinity });
            }
            let video_tracks = self.tracks(true).ok_or("Sin tipo de medio de vídeo")?;
            let audio_tracks = self.tracks(false).ok_or("Sin tipo de medio de audio")?;

            let video = video_tracks.firstObject().filter(|_| with_video).map(|track| -> Retained<AVAssetReaderOutput> {
                let surface = NSDictionary::<NSString, AnyObject>::new();
                let settings = |format: u32| {
                    nsdict(&[
                        (ns(kCVPixelBufferPixelFormatTypeKey), &NSNumber::new_u32(format)),
                        (ns(kCVPixelBufferIOSurfacePropertiesKey), &surface),
                        (ns(kCVPixelBufferMetalCompatibilityKey), &NSNumber::new_bool(true)),
                    ])
                };
                let t = track.preferredTransform();
                let rotated = (t.a, t.b, t.c, t.d) != (1.0, 0.0, 0.0, 1.0);
                if rotated {
                    // Vídeo girado (móvil en vertical): la composición aplica la
                    // orientación. Sale en BGRA, el formato que admite sin sorpresas.
                    let output = AVAssetReaderVideoCompositionOutput::assetReaderVideoCompositionOutputWithVideoTracks_videoSettings(
                        &video_tracks,
                        Some(&settings(kCVPixelFormatType_32BGRA)),
                    );
                    #[allow(deprecated)]
                    output.setVideoComposition(Some(&AVVideoComposition::videoCompositionWithPropertiesOfAsset(asset)));
                    output.setAlwaysCopiesSampleData(false);
                    Retained::into_super(output)
                } else {
                    // NV12 directo del decodificador: el compositor lo lee sin conversiones.
                    let output = AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
                        &track,
                        Some(&settings(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)),
                    );
                    output.setAlwaysCopiesSampleData(false);
                    Retained::into_super(output)
                }
            });
            let audio = (audio_tracks.count() > 0).then(|| -> Retained<AVAssetReaderOutput> {
                let output = AVAssetReaderAudioMixOutput::assetReaderAudioMixOutputWithAudioTracks_audioSettings(
                    &audio_tracks,
                    Some(&pcm_settings(audio_rate, channels)),
                );
                output.setAlwaysCopiesSampleData(false);
                Retained::into_super(output)
            });
            if video.is_none() && audio.is_none() {
                return Err("El archivo no tiene pistas de vídeo ni de audio".into());
            }
            for output in video.iter().chain(audio.iter()) {
                if !reader.canAddOutput(output) {
                    return Err(format!("AVAssetReader no admite la salida de {}", output.mediaType()));
                }
                reader.addOutput(output);
            }
            if !reader.startReading() {
                let error = reader.error().map(|e| e.localizedDescription().to_string()).unwrap_or_default();
                return Err(format!("No se pudo leer el vídeo: {error}"));
            }
            Ok(Reader { reader, video, audio })
        }
    }
}

/// Una pasada de lectura por el archivo.
pub struct Reader {
    reader: Retained<AVAssetReader>,
    video: Option<Retained<AVAssetReaderOutput>>,
    audio: Option<Retained<AVAssetReaderOutput>>,
}

fn next(output: &Option<Retained<AVAssetReaderOutput>>) -> Option<Retained<CMSampleBuffer>> {
    // SAFETY: salida válida añadida a un lector en marcha.
    output.as_ref().and_then(|o| unsafe { o.copyNextSampleBuffer() })
}

impl Reader {
    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    /// Siguiente fotograma (`None` al acabar o sin vídeo).
    pub fn next_video(&self) -> Option<Retained<CMSampleBuffer>> {
        next(&self.video)
    }

    /// Siguiente bloque de audio (`None` al acabar o sin audio).
    pub fn next_audio(&self) -> Option<Retained<CMSampleBuffer>> {
        next(&self.audio)
    }

    /// Termina la pasada: cancela la lectura si sigue en curso y devuelve el
    /// error si falló.
    pub fn finish(&self) -> Option<String> {
        // SAFETY: lector válido.
        let status = unsafe { self.reader.status() };
        if status == AVAssetReaderStatus::Failed {
            // SAFETY: lector válido.
            let error = unsafe { self.reader.error() };
            return Some(error.map(|e| e.localizedDescription().to_string()).unwrap_or_default());
        }
        if status == AVAssetReaderStatus::Reading {
            // SAFETY: lector válido.
            unsafe { self.reader.cancelReading() };
        }
        None
    }
}
