//! Composición de la escena en GPU con Metal, directamente sobre IOSurfaces.
//!
//! Cada capa es un quad; el mismo shader escribe en los planos Y y CbCr del
//! buffer de destino, así que no hay texturas intermedias ni copias por CPU:
//! - salida de programa: NV12 rango vídeo BT.709 a resolución de lienzo → codificador
//! - preview: NV12 rango completo BT.601 a resolución de pantalla → `gpui::surface`
//!
//! CoreImage sólo se usa para rasterizar texto e imágenes una vez (al cambiar).

use super::sys::{BufferPool, ColorMatrix, PixelBuffer};
use crate::config::{
    ChatHighlight, ChatOverlayStyle, Countdown, CountdownFont, CountdownStyle, CountdownWeight, Mask, Scene, Source,
    SourceKind, contain,
};
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_app_kit::{
    NSAttributedStringNSExtendedStringDrawing, NSColor, NSFont, NSFontAttributeName,
    NSFontDescriptorSystemDesignRounded, NSFontDescriptorSystemDesignSerif, NSFontFeatureSelectorIdentifierKey,
    NSFontFeatureSettingsAttribute, NSFontFeatureTypeIdentifierKey, NSFontWeightBlack, NSFontWeightBold,
    NSFontWeightRegular, NSFontWeightSemibold, NSForegroundColorAttributeName, NSGraphicsContext,
    NSStringDrawingOptions,
};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColor, CGColorSpace, CGContext, CGImage, CGPath,
    kCGColorSpaceExtendedLinearSRGB,
};
use objc2_core_image::{CIContext, CIFilter, CIImage};
use objc2_core_video::{
    CVBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferGetIOSurface, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidthOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVImageBufferYCbCrMatrixKey,
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_foundation::{
    NSArray, NSAttributedString, NSDictionary, NSNumber, NSObjectNSKeyValueCoding, NSString, NSURL, ns_string,
};
use objc2_metal::{
    MTLBlendFactor, MTLBlendOperation, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
    MTLCompileOptions, MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary, MTLLoadAction, MTLPixelFormat,
    MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLSamplerAddressMode, MTLSamplerDescriptor, MTLSamplerMinMagFilter,
    MTLSamplerState, MTLStoreAction, MTLTexture, MTLTextureDescriptor, MTLTextureUsage, MTLViewport,
};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;

const SHADERS: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct Uniforms {
    float4 rect;   // esquinas en clip space: x0, y0 (arriba-izq), x1, y1 (abajo-der)
    float4 color;  // color sólido (modo 0)
    float4 decode; // y_offset, y_scale, c_scale, opacidad
    float4 region; // parte visible de la textura (recorte): u0, v0, u1, v1
    int4 modes;    // origen (0 color, 1 BGRA, 2 NV12), matriz origen (0=601, 1=709),
                   // plano destino (1 = Y, 2 = CbCr), flags destino (bit0 = 709, bit1 = rango vídeo)
    float4 shape;  // forma en px de destino: ancho, alto, radio de las esquinas, grosor del borde
    float4 quad;   // quad en px de destino: ancho, alto; sombra: desenfoque (px), opacidad
    float4 border; // color del borde (rgb)
    int4 fx;       // x: recortar a la forma, y: máscara de persona (textura 2), z: capa de sombra
};

struct VertexOut {
    float4 position [[position]];
    float2 uv;
    float2 local; // 0..1 dentro del quad
};

vertex VertexOut layer_vertex(uint vid [[vertex_id]], constant Uniforms &u [[buffer(0)]]) {
    const float2 unit[6] = {
        float2(0, 0), float2(1, 0), float2(0, 1),
        float2(1, 0), float2(1, 1), float2(0, 1),
    };
    float2 p = unit[vid];
    VertexOut out;
    out.position = float4(mix(u.rect.x, u.rect.z, p.x), mix(u.rect.y, u.rect.w, p.y), 0.0, 1.0);
    out.uv = mix(u.region.xy, u.region.zw, p);
    out.local = p;
    return out;
}

// Mantiene la muestra dentro del recorte: el filtrado lineal no debe mezclar
// el texel vecino que queda fuera (aparecería como una línea en el borde).
float2 inside(float2 uv, float4 region, texture2d<float> t) {
    float2 half_texel = 0.5 / float2(t.get_width(), t.get_height());
    float2 mid = (region.xy + region.zw) * 0.5;
    float2 lo = min(region.xy + half_texel, mid);
    float2 hi = max(region.zw - half_texel, mid);
    return clamp(uv, lo, hi);
}

// Distancia con signo (en px) al rectángulo redondeado centrado: negativa dentro.
float rounded_box(float2 p, float2 half_size, float r) {
    r = clamp(r, 0.0, min(half_size.x, half_size.y));
    float2 q = abs(p) - half_size + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

float4 to_target(float3 rgb, float alpha, constant Uniforms &u) {
    bool bt709 = (u.modes.w & 1) != 0;
    bool video_range = (u.modes.w & 2) != 0;
    float3 k = bt709 ? float3(0.2126, 0.7152, 0.0722) : float3(0.299, 0.587, 0.114);
    float luma = dot(k, rgb); // premultiplicada
    if (u.modes.z == 1) {
        float value = video_range ? (16.0 / 255.0) * alpha + luma * (219.0 / 255.0) : luma;
        return float4(value, 0.0, 0.0, alpha);
    }
    float cb = (rgb.b - luma) / (bt709 ? 1.8556 : 1.772);
    float cr = (rgb.r - luma) / (bt709 ? 1.5748 : 1.402);
    float scale = video_range ? 224.0 / 255.0 : 1.0;
    float center = video_range ? 128.0 / 255.0 : 0.5;
    return float4(center * alpha + cb * scale, center * alpha + cr * scale, 0.0, alpha);
}

fragment float4 layer_fragment(VertexOut in [[stage_in]],
                               constant Uniforms &u [[buffer(0)]],
                               texture2d<float> tex0 [[texture(0)]],
                               texture2d<float> tex1 [[texture(1)]],
                               texture2d<float> person [[texture(2)]],
                               sampler smp [[sampler(0)]]) {
    float opacity = u.decode.w;

    // Sombra: negro con la forma (o la silueta de la persona) desenfocada.
    if (u.fx.z == 1) {
        float a;
        if (u.fx.y == 1) {
            float2 step = u.quad.z / max(u.quad.xy, float2(1.0)) * (u.region.zw - u.region.xy);
            float sum = 0.0;
            for (int i = -1; i <= 1; i++) {
                for (int j = -1; j <= 1; j++) {
                    sum += person.sample(smp, in.uv + float2(i, j) * step).r;
                }
            }
            a = sum / 9.0;
        } else {
            float2 p = (in.local - 0.5) * u.quad.xy;
            float d = rounded_box(p, u.shape.xy * 0.5, u.shape.z);
            float blur = max(u.quad.z, 0.5);
            a = 1.0 - smoothstep(-blur, blur, d);
        }
        a *= u.quad.w * opacity;
        return to_target(float3(0.0), a, u);
    }

    // Color premultiplicado de la capa.
    float3 rgb;
    float alpha;
    if (u.modes.x == 0) {
        rgb = u.color.rgb * opacity;
        alpha = opacity;
    } else if (u.modes.x == 1) {
        float4 c = tex0.sample(smp, inside(in.uv, u.region, tex0)); // ya premultiplicado
        rgb = c.rgb * opacity;
        alpha = c.a * opacity;
    } else {
        float y = (tex0.sample(smp, inside(in.uv, u.region, tex0)).r - u.decode.x) * u.decode.y;
        float2 c = (tex1.sample(smp, inside(in.uv, u.region, tex1)).rg - 0.5) * u.decode.z;
        float3 v;
        if (u.modes.y == 1) {
            v = float3(y + 1.5748 * c.y, y - 0.1873 * c.x - 0.4681 * c.y, y + 1.8556 * c.x);
        } else {
            v = float3(y + 1.402 * c.y, y - 0.3441 * c.x - 0.7141 * c.y, y + 1.772 * c.x);
        }
        rgb = saturate(v) * opacity;
        alpha = opacity;
    }

    // Quitar el fondo: la máscara de Vision deja sólo a la persona.
    if (u.fx.y == 1) {
        float m = person.sample(smp, in.uv).r;
        rgb *= m;
        alpha *= m;
    }

    // Máscara redondeada o circular y borde (antialias de 1 px).
    if (u.fx.x == 1) {
        float2 p = (in.local - 0.5) * u.quad.xy;
        float d = rounded_box(p, u.shape.xy * 0.5, u.shape.z);
        float outer = saturate(0.5 - d);
        float bw = u.shape.w;
        if (bw > 0.0) {
            float inner = saturate(0.5 - (d + bw));
            float ring = outer - inner;
            rgb = rgb * inner + u.border.rgb * ring * opacity;
            alpha = alpha * inner + ring * opacity;
        } else {
            rgb *= outer;
            alpha *= outer;
        }
    }
    return to_target(rgb, alpha, u);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct Uniforms {
    rect: [f32; 4],
    color: [f32; 4],
    decode: [f32; 4],
    region: [f32; 4],
    modes: [i32; 4],
    shape: [f32; 4],
    quad: [f32; 4],
    border: [f32; 4],
    fx: [i32; 4],
}

#[derive(Clone)]
enum LayerContent {
    Color(u32),
    Frame(PixelBuffer),
}

/// Frame de una fuente y, si se le quita el fondo, la máscara de la persona.
pub struct SourceFrame {
    pub frame: PixelBuffer,
    pub person: Option<PixelBuffer>,
}

/// Forma a la que se recorta una capa (px de lienzo).
#[derive(Clone, Copy)]
struct Shape {
    w: f32,
    h: f32,
    radius: f32,
    border: f32,
    border_rgb: u32,
}

#[derive(Clone, Default)]
struct LayerFx {
    /// Máscara de la persona (quitar el fondo).
    person: Option<PixelBuffer>,
    /// Recorta a esta forma (y dibuja su borde).
    shape: Option<Shape>,
    /// Capa de sombra: desenfoque (px de lienzo) y opacidad. Usa `shape` (o la
    /// silueta de `person`) como forma.
    shadow: Option<(f32, f32)>,
}

/// Una capa ya resuelta: contenido + rectángulo de destino en coordenadas de lienzo.
#[derive(Clone)]
pub struct Layer {
    content: LayerContent,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    opacity: f32,
    /// Parte del contenido que se dibuja (u0, v0, u1, v1).
    region: [f32; 4],
    fx: LayerFx,
}

const FULL_REGION: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

/// Formato de color del buffer de destino.
#[derive(Clone, Copy)]
struct Format {
    matrix: ColorMatrix,
    video_range: bool,
}

/// Dónde se renderiza: la salida de programa (lienzo completo, para el
/// codificador) o el preview (al tamaño exacto en pantalla).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Program,
    Preview(u32, u32),
}

struct CachedImage {
    key: String,
    buffer: Option<PixelBuffer>,
}

type Device = Retained<ProtocolObject<dyn MTLDevice>>;
type Texture = Retained<ProtocolObject<dyn MTLTexture>>;

pub struct Compositor {
    device: Device,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline_y: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    pipeline_cbcr: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    sampler: Retained<ProtocolObject<dyn MTLSamplerState>>,
    canvas: (u32, u32),
    out_pool: Option<BufferPool>,
    preview_pool: Option<BufferPool>,
    cache: HashMap<u64, CachedImage>,
    warned_format: bool,
    /// Tamaño nativo de cada fuente (según el último frame o recurso cargado).
    pub native_sizes: HashMap<u64, (f32, f32)>,
    /// Mensaje del chat que pintan las fuentes «Mensaje del chat»; sin él no se ven.
    pub chat: Option<ChatHighlight>,
}

// SAFETY: los objetos Metal usados son thread-safe y el compositor vive en un único hilo.
unsafe impl Send for Compositor {}

pub fn nsdict(pairs: &[(&NSString, &AnyObject)]) -> Retained<NSDictionary<NSString, AnyObject>> {
    let keys: Vec<&NSString> = pairs.iter().map(|(k, _)| *k).collect();
    let values: Vec<&AnyObject> = pairs.iter().map(|(_, v)| *v).collect();
    NSDictionary::from_slices(&keys, &values)
}

fn build_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    library: &ProtocolObject<dyn MTLLibrary>,
    format: MTLPixelFormat,
) -> Option<Retained<ProtocolObject<dyn MTLRenderPipelineState>>> {
    let vertex = library.newFunctionWithName(ns_string!("layer_vertex"))?;
    let fragment = library.newFunctionWithName(ns_string!("layer_fragment"))?;
    let descriptor = MTLRenderPipelineDescriptor::new();
    descriptor.setVertexFunction(Some(&vertex));
    descriptor.setFragmentFunction(Some(&fragment));
    let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
    attachment.setPixelFormat(format);
    // Mezcla "source-over" con color premultiplicado.
    attachment.setBlendingEnabled(true);
    attachment.setRgbBlendOperation(MTLBlendOperation::Add);
    attachment.setAlphaBlendOperation(MTLBlendOperation::Add);
    attachment.setSourceRGBBlendFactor(MTLBlendFactor::One);
    attachment.setSourceAlphaBlendFactor(MTLBlendFactor::One);
    attachment.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
    attachment.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
    match device.newRenderPipelineStateWithDescriptor_error(&descriptor) {
        Ok(state) => Some(state),
        Err(e) => {
            log::warn!("Metal: no se pudo crear el pipeline: {}", e.localizedDescription());
            None
        }
    }
}

impl Compositor {
    pub fn new(width: u32, height: u32) -> Option<Self> {
        let device = MTLCreateSystemDefaultDevice()?;
        let queue = device.newCommandQueue()?;
        let library = match device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADERS), Some(&MTLCompileOptions::new()))
        {
            Ok(library) => library,
            Err(e) => {
                log::warn!("Metal: error compilando shaders: {}", e.localizedDescription());
                return None;
            }
        };
        let pipeline_y = build_pipeline(&device, &library, MTLPixelFormat::R8Unorm)?;
        let pipeline_cbcr = build_pipeline(&device, &library, MTLPixelFormat::RG8Unorm)?;
        let sampler_desc = MTLSamplerDescriptor::new();
        sampler_desc.setMinFilter(MTLSamplerMinMagFilter::Linear);
        sampler_desc.setMagFilter(MTLSamplerMinMagFilter::Linear);
        sampler_desc.setSAddressMode(MTLSamplerAddressMode::ClampToEdge);
        sampler_desc.setTAddressMode(MTLSamplerAddressMode::ClampToEdge);
        let sampler = device.newSamplerStateWithDescriptor(&sampler_desc)?;
        Some(Self {
            device,
            queue,
            pipeline_y,
            pipeline_cbcr,
            sampler,
            canvas: (width, height),
            out_pool: None,
            preview_pool: None,
            cache: HashMap::new(),
            warned_format: false,
            native_sizes: HashMap::new(),
            chat: None,
        })
    }

    /// Dispositivo Metal con el que compone.
    pub fn renderer(&self) -> super::gpu::Renderer {
        super::gpu::Renderer::Metal { name: self.device.name().to_string(), registry_id: self.device.registryID() }
    }

    pub fn set_canvas(&mut self, width: u32, height: u32) {
        if self.canvas != (width, height) {
            self.canvas = (width, height);
            self.out_pool = None;
        }
    }

    /// Olvida las imágenes en caché y los tamaños de las fuentes que ya no están
    /// en ninguna de las escenas que se componen.
    pub fn retain_sources(&mut self, keep: &std::collections::HashSet<u64>) {
        self.cache.retain(|id, _| keep.contains(id));
        self.native_sizes.retain(|id, _| keep.contains(id));
    }

    /// Resuelve la escena en una lista de capas (no renderiza aún).
    pub fn compose(&mut self, scene: &Scene, mut frame_for: impl FnMut(&Source) -> Option<SourceFrame>) -> Vec<Layer> {
        let mut layers = Vec::with_capacity(scene.sources.len());
        for source in &scene.sources {
            if !source.visible || source.w < 1.0 || source.h < 1.0 || source.opacity <= 0.001 {
                continue;
            }
            let frame = match &source.kind {
                SourceKind::Color { rgb } => {
                    self.native_sizes.insert(source.id, (source.w, source.h));
                    layers.push(Layer {
                        content: LayerContent::Color(*rgb),
                        x: source.x,
                        y: source.y,
                        w: source.w,
                        h: source.h,
                        opacity: source.opacity,
                        region: FULL_REGION,
                        fx: LayerFx::default(),
                    });
                    continue;
                }
                SourceKind::Image { path } => {
                    let path = path.clone();
                    self.cached(source.id, path.clone(), move |this| this.rasterize(load_image(&path)?))
                        .map(|frame| SourceFrame { frame, person: None })
                }
                SourceKind::Text { text, size, rgb } => {
                    let key = format!("{text}\u{0}{size}\u{0}{rgb}");
                    let (text, size, rgb) = (text.clone(), *size, *rgb);
                    self.cached(source.id, key, move |_| rasterize_card(&text_card(&text, size, rgb)?))
                        .map(|frame| SourceFrame { frame, person: None })
                }
                SourceKind::Countdown(countdown) => {
                    // Sólo se vuelve a rasterizar cuando cambia el texto visible (una vez por segundo).
                    let text = countdown.display_text(crate::config::now_ms());
                    let key = format!("{text}\u{0}{:?}", countdown.style);
                    let style = countdown.style.clone();
                    self.cached(source.id, key, move |_| rasterize_card(&countdown_card(&text, &style)?))
                        .map(|frame| SourceFrame { frame, person: None })
                }
                SourceKind::Chat(style) => {
                    let Some(chat) = self.chat.clone() else { continue };
                    let wrap = source.w.max(120.0);
                    let key = format!("{}\u{0}{}\u{0}{}\u{0}{:?}\u{0}{wrap}", chat.name, chat.color, chat.text, style);
                    let style = style.clone();
                    let image = self.cached(source.id, key, move |_| rasterize_card(&chat_card(&chat, &style, wrap)?));
                    let Some(frame) = image else { continue };
                    let (iw, ih) = (frame.width() as f32, frame.height() as f32);
                    if iw < 1.0 || ih < 1.0 {
                        continue;
                    }
                    self.native_sizes.insert(source.id, (iw, ih));
                    // Pegado al borde inferior izquierdo del rectángulo; si no cabe, se reduce.
                    let scale = (source.w / iw).min(source.h / ih).min(1.0);
                    let (w, h) = (iw * scale, ih * scale);
                    layers.push(Layer {
                        content: LayerContent::Frame(frame),
                        x: source.x,
                        y: source.y + source.h - h,
                        w,
                        h,
                        opacity: source.opacity,
                        region: FULL_REGION,
                        fx: LayerFx::default(),
                    });
                    continue;
                }
                SourceKind::Display { .. }
                | SourceKind::Window { .. }
                | SourceKind::Camera { .. }
                | SourceKind::Video { .. }
                | SourceKind::Browser(_) => frame_for(source),
            };
            let Some(SourceFrame { frame, person }) = frame else { continue };
            let (iw, ih) = (frame.width() as f32, frame.height() as f32);
            if iw < 1.0 || ih < 1.0 {
                continue;
            }
            // Se guarda el tamaño sin recortar: es la referencia del recorte.
            self.native_sizes.insert(source.id, (iw, ih));
            // "Contain": la parte visible nunca se deforma dentro de su rectángulo.
            let ((x, y, w, h), _) = contain(source.rect(), source.crop.visible((iw, ih)));
            let region = source.crop.uv((iw, ih));
            let effects = &source.effects;
            let person = person.filter(|_| effects.remove_background);
            let radius = match effects.mask {
                Mask::None => 0.0,
                Mask::Rounded => effects.radius.max(0.0),
                Mask::Circle => 1.0e6,
            };
            let border = effects.border_width.clamp(0.0, w.min(h) / 2.0);
            // El círculo es de verdad un círculo, centrado en la imagen (no una cápsula).
            let (shape_w, shape_h) = if effects.mask == Mask::Circle { (w.min(h), w.min(h)) } else { (w, h) };
            let shape = Shape { w: shape_w, h: shape_h, radius, border, border_rgb: effects.border_rgb };
            if effects.shadow {
                let blur = (w.min(h) * 0.05).clamp(6.0, 48.0);
                let dy = blur * 0.45;
                // La silueta de la persona proyecta su sombra en el mismo rectángulo;
                // la forma, en uno ampliado para que quepa el desenfoque.
                let (sx, sy, sw, sh) = if person.is_some() {
                    (x, y + dy, w, h)
                } else {
                    (x - blur * 1.5, y - blur * 1.5 + dy, w + blur * 3.0, h + blur * 3.0)
                };
                layers.push(Layer {
                    content: LayerContent::Color(0),
                    x: sx,
                    y: sy,
                    w: sw,
                    h: sh,
                    opacity: source.opacity,
                    region,
                    fx: LayerFx { person: person.clone(), shape: Some(shape), shadow: Some((blur, 0.5)) },
                });
            }
            let shaped = effects.mask != Mask::None || border > 0.0;
            layers.push(Layer {
                content: LayerContent::Frame(frame),
                x,
                y,
                w,
                h,
                opacity: source.opacity,
                region,
                fx: LayerFx { person, shape: shaped.then_some(shape), shadow: None },
            });
        }
        layers
    }

    fn cached(
        &mut self,
        id: u64,
        key: String,
        make: impl FnOnce(&mut Self) -> Option<PixelBuffer>,
    ) -> Option<PixelBuffer> {
        match self.cache.get(&id) {
            Some(entry) if entry.key == key => entry.buffer.clone(),
            _ => {
                let buffer = make(self);
                self.cache.insert(id, CachedImage { key, buffer: buffer.clone() });
                buffer
            }
        }
    }

    /// Dibuja una imagen de CoreImage (texto, archivo) en un buffer BGRA premultiplicado.
    fn rasterize(&mut self, image: Retained<CIImage>) -> Option<PixelBuffer> {
        let extent = unsafe { image.extent() };
        let (w, h) = (extent.size.width.ceil(), extent.size.height.ceil());
        if !(w.is_finite() && h.is_finite()) || w < 1.0 || h < 1.0 || w > 16384.0 || h > 16384.0 {
            return None;
        }
        // Contexto efímero: CoreImage retiene cientos de MB en cachés durante varios
        // segundos, y aquí sólo se usa al cargar una imagen (una vez por archivo).
        let ctx = unsafe { CIContext::contextWithMTLDevice(&self.device) };
        let pool = BufferPool::new(w as u32, h as u32, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709)?;
        let buffer = pool.next()?;
        let color_space = CGColorSpace::new_device_rgb()?;
        unsafe {
            ctx.render_toCVPixelBuffer_bounds_colorSpace(&image, &buffer.0, extent, Some(&color_space));
            ctx.clearCaches();
        }
        Some(buffer)
    }

    /// Renderiza las capas en `target`: la salida de programa a resolución de
    /// lienzo (NV12 rango vídeo BT.709, para el codificador) o el preview a su
    /// tamaño en pantalla (NV12 rango completo BT.601).
    pub fn render(&mut self, layers: &[Layer], target: Target) -> Option<PixelBuffer> {
        match target {
            Target::Program => {
                let (w, h) = self.canvas;
                if self.out_pool.as_ref().is_none_or(|p| (p.width, p.height) != (w, h)) {
                    self.out_pool =
                        BufferPool::new(w, h, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, ColorMatrix::Bt709);
                }
                let buffer = self.out_pool.as_ref()?.next()?;
                let format = Format { matrix: ColorMatrix::Bt709, video_range: true };
                self.draw(layers, &buffer, format).then_some(buffer)
            }
            Target::Preview(pw, ph) => {
                let (pw, ph) = ((pw.max(16)) & !1, (ph.max(16)) & !1);
                if self.preview_pool.as_ref().is_none_or(|p| (p.width, p.height) != (pw, ph)) {
                    self.preview_pool =
                        BufferPool::new(pw, ph, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, ColorMatrix::Bt601);
                }
                let buffer = self.preview_pool.as_ref()?.next()?;
                let format = Format { matrix: ColorMatrix::Bt601, video_range: false };
                self.draw(layers, &buffer, format).then_some(buffer)
            }
        }
    }

    /// Capa que cubre todo el lienzo con `frame` (un render anterior).
    pub fn full_layer(&self, frame: PixelBuffer, opacity: f32) -> Layer {
        Layer {
            content: LayerContent::Frame(frame),
            x: 0.0,
            y: 0.0,
            w: self.canvas.0 as f32,
            h: self.canvas.1 as f32,
            opacity,
            region: FULL_REGION,
            fx: LayerFx::default(),
        }
    }

    /// Preview a partir de la salida de programa ya renderizada (una sola capa).
    pub fn render_preview_from_output(&mut self, output: &PixelBuffer, pw: u32, ph: u32) -> Option<PixelBuffer> {
        let layer = self.full_layer(output.clone(), 1.0);
        self.render(&[layer], Target::Preview(pw, ph))
    }

    fn plane_texture(&self, buffer: &PixelBuffer, plane: usize, format: MTLPixelFormat, target: bool) -> Option<Texture> {
        let surface = CVPixelBufferGetIOSurface(Some(&buffer.0))?;
        let width = CVPixelBufferGetWidthOfPlane(&buffer.0, plane);
        let height = CVPixelBufferGetHeightOfPlane(&buffer.0, plane);
        // Los buffers no planares (BGRA) devuelven 0 en las consultas por plano.
        let (width, height) = if width == 0 { (buffer.width(), buffer.height()) } else { (width, height) };
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format, width, height, false,
            )
        };
        descriptor.setUsage(if target {
            MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead
        } else {
            MTLTextureUsage::ShaderRead
        });
        self.device.newTextureWithDescriptor_iosurface_plane(&descriptor, &surface, plane)
    }

    /// Dibuja las capas en los dos planos de `buffer`. Bloquea hasta que la GPU termina,
    /// porque el buffer se entrega acto seguido al codificador o a la UI.
    fn draw(&mut self, layers: &[Layer], buffer: &PixelBuffer, target: Format) -> bool {
        let (cw, ch) = (self.canvas.0 as f32, self.canvas.1 as f32);
        // Píxeles de destino por píxel de lienzo (para el antialias de las formas).
        let k = buffer.width() as f32 / cw.max(1.0);
        // Texturas de origen (una vez por capa, compartidas por ambos pases).
        let mut prepared: Vec<(Uniforms, Option<Texture>, Option<Texture>, Option<Texture>)> =
            Vec::with_capacity(layers.len());
        for layer in layers {
            let mut uniforms = Uniforms {
                rect: [
                    layer.x / cw * 2.0 - 1.0,
                    1.0 - layer.y / ch * 2.0,
                    (layer.x + layer.w) / cw * 2.0 - 1.0,
                    1.0 - (layer.y + layer.h) / ch * 2.0,
                ],
                color: [0.0; 4],
                decode: [0.0, 1.0, 1.0, layer.opacity.clamp(0.0, 1.0)],
                region: layer.region,
                modes: [0, 1, 0, 0],
                shape: [0.0; 4],
                quad: [layer.w * k, layer.h * k, 0.0, 0.0],
                border: [0.0; 4],
                fx: [0; 4],
            };
            if let Some(shape) = layer.fx.shape {
                uniforms.fx[0] = layer.fx.shadow.is_none() as i32;
                uniforms.shape = [shape.w * k, shape.h * k, shape.radius * k, shape.border * k];
                uniforms.border = [
                    ((shape.border_rgb >> 16) & 0xFF) as f32 / 255.0,
                    ((shape.border_rgb >> 8) & 0xFF) as f32 / 255.0,
                    (shape.border_rgb & 0xFF) as f32 / 255.0,
                    1.0,
                ];
            }
            if let Some((blur, alpha)) = layer.fx.shadow {
                uniforms.fx[2] = 1;
                uniforms.quad[2] = blur * k;
                uniforms.quad[3] = alpha;
            }
            let person = match &layer.fx.person {
                Some(mask) => match self.plane_texture(mask, 0, MTLPixelFormat::R8Unorm, false) {
                    Some(texture) => {
                        uniforms.fx[1] = 1;
                        Some(texture)
                    }
                    None => None,
                },
                None => None,
            };
            match &layer.content {
                LayerContent::Color(rgb) => {
                    uniforms.color = [
                        ((rgb >> 16) & 0xFF) as f32 / 255.0,
                        ((rgb >> 8) & 0xFF) as f32 / 255.0,
                        (rgb & 0xFF) as f32 / 255.0,
                        1.0,
                    ];
                    prepared.push((uniforms, None, None, person));
                }
                LayerContent::Frame(frame) => {
                    let format = CVPixelBufferGetPixelFormatType(&frame.0);
                    if format == kCVPixelFormatType_32BGRA {
                        let Some(tex) = self.plane_texture(frame, 0, MTLPixelFormat::BGRA8Unorm, false) else {
                            continue;
                        };
                        uniforms.modes[0] = 1;
                        prepared.push((uniforms, Some(tex), None, person));
                    } else if format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                        || format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
                    {
                        let y = self.plane_texture(frame, 0, MTLPixelFormat::R8Unorm, false);
                        let c = self.plane_texture(frame, 1, MTLPixelFormat::RG8Unorm, false);
                        let (Some(y), Some(c)) = (y, c) else { continue };
                        uniforms.modes[0] = 2;
                        uniforms.modes[1] = if is_bt601(frame) { 0 } else { 1 };
                        if format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange {
                            uniforms.decode[0] = 16.0 / 255.0;
                            uniforms.decode[1] = 255.0 / 219.0;
                            uniforms.decode[2] = 255.0 / 224.0;
                        }
                        prepared.push((uniforms, Some(y), Some(c), person));
                    } else if !self.warned_format {
                        self.warned_format = true;
                        log::warn!("Formato de píxel no soportado en una fuente: {format:#x}");
                    }
                }
            }
        }

        let Some(command_buffer) = self.queue.commandBuffer() else { return false };
        let flags = (target.matrix == ColorMatrix::Bt709) as i32 | ((target.video_range as i32) << 1);
        let (luma_black, chroma_center) =
            if target.video_range { (16.0 / 255.0, 128.0 / 255.0) } else { (0.0, 0.5) };
        let passes = [
            (0usize, MTLPixelFormat::R8Unorm, &self.pipeline_y, 1i32, [luma_black, 0.0]),
            (1usize, MTLPixelFormat::RG8Unorm, &self.pipeline_cbcr, 2i32, [chroma_center, chroma_center]),
        ];
        for (plane, format, pipeline, plane_mode, clear) in passes {
            let Some(texture) = self.plane_texture(buffer, plane, format, true) else { return false };
            let descriptor = MTLRenderPassDescriptor::new();
            let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
            attachment.setTexture(Some(&texture));
            attachment.setLoadAction(MTLLoadAction::Clear);
            attachment.setStoreAction(MTLStoreAction::Store);
            attachment.setClearColor(MTLClearColor { red: clear[0], green: clear[1], blue: 0.0, alpha: 1.0 });
            let Some(encoder) = command_buffer.renderCommandEncoderWithDescriptor(&descriptor) else {
                return false;
            };
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: texture.width() as f64,
                height: texture.height() as f64,
                znear: 0.0,
                zfar: 1.0,
            });
            encoder.setRenderPipelineState(pipeline);
            unsafe { encoder.setFragmentSamplerState_atIndex(Some(&self.sampler), 0) };
            for (uniforms, tex0, tex1, person) in &prepared {
                let mut uniforms = *uniforms;
                uniforms.modes[2] = plane_mode;
                uniforms.modes[3] = flags;
                let bytes = NonNull::from(&uniforms).cast::<c_void>();
                let size = std::mem::size_of::<Uniforms>();
                unsafe {
                    encoder.setVertexBytes_length_atIndex(bytes, size, 0);
                    encoder.setFragmentBytes_length_atIndex(bytes, size, 0);
                    encoder.setFragmentTexture_atIndex(tex0.as_deref(), 0);
                    encoder.setFragmentTexture_atIndex(tex1.as_deref().or(tex0.as_deref()), 1);
                    encoder.setFragmentTexture_atIndex(person.as_deref(), 2);
                    encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 6);
                }
            }
            encoder.endEncoding();
        }
        command_buffer.commit();
        command_buffer.waitUntilCompleted();
        true
    }
}

/// ¿El frame declara matriz BT.601? (Por defecto se asume BT.709.)
fn is_bt601(frame: &PixelBuffer) -> bool {
    let attachment = unsafe { CVBuffer::attachment(&frame.0, kCVImageBufferYCbCrMatrixKey, std::ptr::null_mut()) };
    let Some(value) = attachment else { return false };
    // Comparación de identidad con la constante de CoreVideo.
    let expected = unsafe { kCVImageBufferYCbCrMatrix_ITU_R_601_4 } as *const _ as *const c_void;
    CFRetained::as_ptr(&value).as_ptr() as *const c_void == expected
}

fn load_image(path: &str) -> Option<Retained<CIImage>> {
    if path.is_empty() || !std::path::Path::new(path).is_file() {
        return None;
    }
    unsafe {
        let url = NSURL::fileURLWithPath(&NSString::from_str(path));
        CIImage::imageWithContentsOfURL(&url)
    }
}

/// Tamaño en píxeles de una imagen en disco.
pub fn image_size(path: &str) -> Option<(f32, f32)> {
    objc2::rc::autoreleasepool(|_| {
        let extent = unsafe { load_image(path)?.extent() };
        Some((extent.size.width as f32, extent.size.height as f32))
    })
}

// ---------- Textos con CoreGraphics ----------
//
// Textos, cuentas atrás y mensajes del chat cambian a menudo (una cuenta atrás,
// cada segundo). Rasterizarlos con CoreImage obliga a crear un `CIContext`:
// ~20 ms de CPU en el hilo de composición, escrituras en disco (caché de
// librerías Metal) y un pico de ~150 MB. Con CoreGraphics cuesta ~1 ms y da los
// mismos píxeles: el texto se dibuja como `CIAttributedTextImageGenerator`
// (AppKit sin suavizado de fuentes) y, si hay fondo, se compone en luz lineal
// como haría CoreImage. Las cajas siguen saliendo del generador de CoreImage
// (medir no necesita contexto), así que los tamaños no cambian.

/// Texto listo para dibujar con su caja (la que le da CoreImage).
struct TextBlock {
    string: Retained<NSAttributedString>,
    extent: CGRect,
}

/// Imagen hecha de un fondo redondeado opcional y textos, en coordenadas con
/// el origen abajo a la izquierda (como CoreImage).
struct Card {
    size: (f64, f64),
    /// Color, opacidad y radio del fondo.
    background: Option<(u32, f64, f64)>,
    /// Cada texto con la esquina inferior izquierda de su caja.
    texts: Vec<(TextBlock, CGPoint)>,
}

impl Card {
    /// Un texto suelto, del tamaño de su caja.
    fn text(block: TextBlock) -> Self {
        let size = (block.extent.size.width.ceil(), block.extent.size.height.ceil());
        Self { size, background: None, texts: vec![(block, CGPoint::new(0.0, 0.0))] }
    }

    fn pixel_size(&self) -> (f32, f32) {
        (self.size.0.ceil() as f32, self.size.1.ceil() as f32)
    }
}

fn attributed(text: &str, font: &NSFont, rgb: u32) -> Retained<NSAttributedString> {
    unsafe {
        let color = NSColor::colorWithSRGBRed_green_blue_alpha(
            ((rgb >> 16) & 0xFF) as f64 / 255.0,
            ((rgb >> 8) & 0xFF) as f64 / 255.0,
            (rgb & 0xFF) as f64 / 255.0,
            1.0,
        );
        let attrs = nsdict(&[(NSFontAttributeName, font), (NSForegroundColorAttributeName, &color)]);
        NSAttributedString::initWithString_attributes(NSAttributedString::alloc(), &NSString::from_str(text), Some(&attrs))
    }
}

fn text_block(text: &str, font: &NSFont, rgb: u32) -> Option<TextBlock> {
    if text.is_empty() {
        return None;
    }
    let string = attributed(text, font, rgb);
    let extent = unsafe {
        let filter = CIFilter::filterWithName(ns_string!("CIAttributedTextImageGenerator"))?;
        filter.setValue_forKey(Some(&string), ns_string!("inputText"));
        filter.setValue_forKey(Some(&NSNumber::new_f64(1.0)), ns_string!("inputScaleFactor"));
        filter.outputImage()?.extent()
    };
    Some(TextBlock { string, extent })
}

fn text_card(text: &str, size: f32, rgb: u32) -> Option<Card> {
    let font = NSFont::boldSystemFontOfSize(size.clamp(4.0, 2000.0) as f64);
    text_block(text, &font, rgb).map(Card::text)
}

/// Contexto de mapa de bits BGRA premultiplicado (el formato de las fuentes).
fn bgra_context(data: *mut c_void, w: usize, h: usize, stride: usize) -> Option<CFRetained<CGContext>> {
    let color_space = CGColorSpace::new_device_rgb()?;
    // kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little = BGRA premultiplicado.
    unsafe { CGBitmapContextCreate(data, w, h, 8, stride, Some(&color_space), 2 | (2 << 12)) }
}

/// Dibuja `block` con su caja empezando en `origin`, como CoreImage: sin
/// suavizado de fuentes (que engorda los trazos sobre fondo transparente).
fn draw_text(ctx: &CGContext, block: &TextBlock, origin: CGPoint) {
    CGContext::set_should_smooth_fonts(Some(ctx), false);
    CGContext::set_allows_font_smoothing(Some(ctx), false);
    let graphics = NSGraphicsContext::graphicsContextWithCGContext_flipped(ctx, false);
    let previous = NSGraphicsContext::currentContext();
    NSGraphicsContext::setCurrentContext(Some(&graphics));
    let size = CGSize::new(block.extent.size.width.ceil(), block.extent.size.height.ceil());
    block.string.drawWithRect_options_context(
        CGRect::new(origin, size),
        NSStringDrawingOptions::UsesLineFragmentOrigin,
        None,
    );
    NSGraphicsContext::setCurrentContext(previous.as_deref());
}

/// El texto rasterizado a su tamaño (como la imagen del generador de CoreImage).
fn text_bitmap(block: &TextBlock) -> Option<CFRetained<CGImage>> {
    let (w, h) = (block.extent.size.width.ceil() as usize, block.extent.size.height.ceil() as usize);
    let ctx = bgra_context(std::ptr::null_mut(), w.max(1), h.max(1), 0)?;
    draw_text(&ctx, block, CGPoint::new(0.0, 0.0));
    CGBitmapContextCreateImage(Some(&ctx))
}

/// Rasteriza `card` en un buffer BGRA premultiplicado con IOSurface.
fn rasterize_card(card: &Card) -> Option<PixelBuffer> {
    let (w, h) = (card.size.0.ceil(), card.size.1.ceil());
    if !(w.is_finite() && h.is_finite()) || w < 1.0 || h < 1.0 || w > 16384.0 || h > 16384.0 {
        return None;
    }
    let (wu, hu) = (w as usize, h as usize);
    // Para la composición: el resultado en luz lineal (16 bits, como CoreImage).
    let composed = if card.background.is_none() && card.texts.len() == 1 {
        None
    } else {
        let linear = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceExtendedLinearSRGB }))?;
        // kCGImageAlphaPremultipliedLast | kCGBitmapFloatComponents | kCGBitmapByteOrder16Little.
        let ctx = unsafe { CGBitmapContextCreate(std::ptr::null_mut(), wu, hu, 16, 0, Some(&linear), 1 | (1 << 8) | (1 << 12)) }?;
        if let Some((rgb, alpha, radius)) = card.background {
            let color = CGColor::new_srgb(
                ((rgb >> 16) & 0xFF) as f64 / 255.0,
                ((rgb >> 8) & 0xFF) as f64 / 255.0,
                (rgb & 0xFF) as f64 / 255.0,
                alpha,
            );
            let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(card.size.0, card.size.1));
            let radius = radius.clamp(0.0, card.size.0.min(card.size.1) / 2.0);
            let path = unsafe { CGPath::with_rounded_rect(rect, radius, radius, std::ptr::null()) };
            CGContext::set_fill_color_with_color(Some(&ctx), Some(&color));
            CGContext::add_path(Some(&ctx), Some(&path));
            CGContext::fill_path(Some(&ctx));
        }
        for (block, origin) in &card.texts {
            let Some(bitmap) = text_bitmap(block) else { continue };
            let size = CGSize::new(block.extent.size.width.ceil(), block.extent.size.height.ceil());
            CGContext::draw_image(Some(&ctx), CGRect::new(*origin, size), Some(&bitmap));
        }
        Some(CGBitmapContextCreateImage(Some(&ctx))?)
    };
    let pool = BufferPool::new(wu as u32, hu as u32, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709)?;
    let buffer = pool.next()?;
    unsafe {
        if CVPixelBufferLockBaseAddress(&buffer.0, CVPixelBufferLockFlags(0)) != 0 {
            return None;
        }
        let data = CVPixelBufferGetBaseAddress(&buffer.0);
        let stride = CVPixelBufferGetBytesPerRow(&buffer.0);
        let drawn = !data.is_null()
            && bgra_context(data, wu, hu, stride).is_some_and(|ctx| {
                std::ptr::write_bytes(data as *mut u8, 0, stride * hu);
                match (&composed, card.texts.first()) {
                    (Some(image), _) => {
                        let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h));
                        CGContext::draw_image(Some(&ctx), rect, Some(image));
                    }
                    (None, Some((block, origin))) => draw_text(&ctx, block, *origin),
                    (None, None) => {}
                }
                CGContext::flush(Some(&ctx));
                true
            });
        CVPixelBufferUnlockBaseAddress(&buffer.0, CVPixelBufferLockFlags(0));
        drawn.then_some(buffer)
    }
}

// ---------- Mensaje del chat ----------

/// Reparte `text` en líneas que no superan `max` según `measure`. Las palabras
/// más largas que una línea se parten por caracteres.
fn wrap_lines(text: &str, max: f64, mut measure: impl FnMut(&str) -> f64) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            let candidate = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
            if measure(&candidate) <= max {
                line = candidate;
                continue;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            if measure(word) <= max {
                line = word.to_string();
                continue;
            }
            for c in word.chars() {
                let candidate = format!("{line}{c}");
                if !line.is_empty() && measure(&candidate) > max {
                    lines.push(std::mem::replace(&mut line, c.to_string()));
                } else {
                    line = candidate;
                }
            }
        }
        if !line.is_empty() {
            lines.push(line);
        }
    }
    lines
}

/// Tarjeta del mensaje destacado: nombre (en su color) y texto partido en
/// líneas de como mucho `max_width` píxeles, sobre una caja redondeada.
fn chat_card(chat: &ChatHighlight, style: &ChatOverlayStyle, max_width: f32) -> Option<Card> {
    let size = style.size.clamp(8.0, 400.0) as f64;
    let pad = (size * 0.6).round();
    let gap = (size * 0.25).round();
    let name_font = NSFont::boldSystemFontOfSize(size * 0.8);
    let text_font = NSFont::systemFontOfSize(size);
    let inner = (max_width as f64 - pad * 2.0).max(size * 4.0);
    let width_of = |text: &str| text_block(text, &text_font, 0xFFFFFF).map_or(0.0, |block| block.extent.size.width);
    let mut parts = Vec::new();
    if let Some(name) = text_block(chat.name.trim(), &name_font, chat.color) {
        parts.push((name, gap));
    }
    for line in wrap_lines(&chat.text, inner, width_of) {
        if let Some(block) = text_block(&line, &text_font, 0xFFFFFF) {
            parts.push((block, 0.0));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let content_w = parts.iter().map(|(b, _)| b.extent.size.width.ceil()).fold(0.0, f64::max);
    let content_h: f64 = parts.iter().map(|(b, after)| b.extent.size.height.ceil() + after).sum();
    let (w, h) = ((content_w + pad * 2.0).ceil(), (content_h + pad * 2.0).ceil());
    // El origen está abajo: se colocan de arriba abajo.
    let mut top = pad;
    let texts = parts
        .into_iter()
        .map(|(block, after)| {
            let line_h = block.extent.size.height.ceil();
            let origin = CGPoint::new(pad, h - top - line_h);
            top += line_h + after;
            (block, origin)
        })
        .collect();
    Some(Card { size: (w, h), background: Some((0x0E0F13, 0.85, size * 0.5)), texts })
}

/// Tamaño de la tarjeta de un mensaje (para pruebas y la interfaz).
pub fn chat_size(chat: &ChatHighlight, style: &ChatOverlayStyle, max_width: f32) -> Option<(f32, f32)> {
    objc2::rc::autoreleasepool(|_| chat_card(chat, style, max_width).map(|card| card.pixel_size()))
}

// ---------- Cuenta atrás ----------

/// Fuente de la cuenta atrás, siempre con cifras de ancho fijo.
fn countdown_font(style: &CountdownStyle) -> Retained<NSFont> {
    let size = style.size.clamp(4.0, 2000.0) as f64;
    let weight = unsafe {
        match style.weight {
            CountdownWeight::Regular => NSFontWeightRegular,
            CountdownWeight::Semibold => NSFontWeightSemibold,
            CountdownWeight::Bold => NSFontWeightBold,
            CountdownWeight::Black => NSFontWeightBlack,
        }
    };
    let design = match style.font {
        CountdownFont::System => return NSFont::monospacedDigitSystemFontOfSize_weight(size, weight),
        CountdownFont::Mono => return NSFont::monospacedSystemFontOfSize_weight(size, weight),
        CountdownFont::Rounded => unsafe { NSFontDescriptorSystemDesignRounded },
        CountdownFont::Serif => unsafe { NSFontDescriptorSystemDesignSerif },
    };
    let base = NSFont::monospacedDigitSystemFontOfSize_weight(size, weight);
    let Some(descriptor) = base.fontDescriptor().fontDescriptorWithDesign(design) else { return base };
    unsafe {
        // Cifras tabulares: kNumberSpacingType (6) → kMonospacedNumbersSelector (0).
        let (kind, selector) = (NSNumber::new_i64(6), NSNumber::new_i64(0));
        let feature = nsdict(&[(NSFontFeatureTypeIdentifierKey, &kind), (NSFontFeatureSelectorIdentifierKey, &selector)]);
        let features = NSArray::from_retained_slice(&[feature]);
        let attrs = nsdict(&[(NSFontFeatureSettingsAttribute, &features)]);
        let descriptor = descriptor.fontDescriptorByAddingAttributes(&attrs);
        NSFont::fontWithDescriptor_size(&descriptor, size).unwrap_or(base)
    }
}

/// Texto de la cuenta atrás con su caja de fondo opcional (esquinas redondeadas).
fn countdown_card(text: &str, style: &CountdownStyle) -> Option<Card> {
    let block = text_block(text, &countdown_font(style), style.rgb)?;
    if !style.background {
        return Some(Card::text(block));
    }
    let pad = style.bg_padding.clamp(0.0, 1000.0).round() as f64;
    let extent = block.extent;
    let (w, h) = (extent.size.width.ceil() + pad * 2.0, extent.size.height.ceil() + pad * 2.0);
    let radius = (style.bg_radius.max(0.0) as f64).min(w.min(h) / 2.0);
    let background = (style.bg_rgb, style.bg_opacity.clamp(0.0, 1.0) as f64, radius);
    let origin = CGPoint::new(pad - extent.origin.x, pad - extent.origin.y);
    Some(Card { size: (w, h), background: Some(background), texts: vec![(block, origin)] })
}

/// Tamaño de la caja de una cuenta atrás: el de su texto más ancho (duración
/// completa o texto final), en píxeles de lienzo.
pub fn countdown_size(countdown: &Countdown) -> Option<(f32, f32)> {
    objc2::rc::autoreleasepool(|_| {
        countdown
            .layout_texts()
            .iter()
            .filter_map(|text| countdown_card(text, &countdown.style))
            .map(|card| card.pixel_size())
            .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
    })
}

#[cfg(test)]
mod chat_tests {
    use super::*;

    #[test]
    fn wraps_words_and_long_words() {
        let measure = |t: &str| t.chars().count() as f64 * 10.0;
        assert_eq!(wrap_lines("hola que tal estas", 90.0, measure), ["hola que", "tal estas"]);
        assert_eq!(wrap_lines("abcdefghijkl", 50.0, measure), ["abcde", "fghij", "kl"]);
        assert_eq!(wrap_lines("uno\ndos", 500.0, measure), ["uno", "dos"]);
        assert!(wrap_lines("   ", 50.0, measure).is_empty());
    }

    #[test]
    fn chat_card_wraps_to_width() {
        let style = ChatOverlayStyle::default();
        let short = ChatHighlight { name: "midudev".into(), color: 0xFF4500, text: "Hola".into() };
        let long = ChatHighlight { text: "Este es un mensaje bastante largo que tiene que ocupar varias líneas en la tarjeta".into(), ..short.clone() };
        let (sw, sh) = chat_size(&short, &style, 600.0).unwrap();
        let (lw, lh) = chat_size(&long, &style, 600.0).unwrap();
        assert!(sw < 600.0 && lw <= 600.0, "{sw} {lw}");
        assert!(lh > sh * 1.5, "el mensaje largo ocupa varias líneas: {sh} → {lh}");
    }

    /// `MIDULIVE_CHAT_PNG=/ruta.png cargo test -- --ignored chat_card_png`: guarda la tarjeta para verla.
    #[test]
    #[ignore]
    fn chat_card_png() {
        let path = std::env::var("MIDULIVE_CHAT_PNG").expect("MIDULIVE_CHAT_PNG");
        let chat = ChatHighlight {
            name: "midudev".into(),
            color: 0x9146FF,
            text: "¿Alguien ha probado ya el nuevo modo de Midulive para enseñar mensajes del chat en el directo? 🚀".into(),
        };
        objc2::rc::autoreleasepool(|_| unsafe {
            let card = chat_card(&chat, &ChatOverlayStyle::default(), 640.0).unwrap();
            let buffer = rasterize_card(&card).unwrap();
            let image = CIImage::imageWithCVPixelBuffer(&buffer.0);
            let ctx = CIContext::new();
            let space = CGColorSpace::new_device_rgb().unwrap();
            let url = NSURL::fileURLWithPath(&NSString::from_str(&path));
            ctx.writePNGRepresentationOfImage_toURL_format_colorSpace_options_error(
                &image,
                &url,
                objc2_core_image::kCIFormatRGBA8,
                &space,
                &NSDictionary::new(),
            )
            .unwrap();
        });
    }
}

#[cfg(test)]
mod countdown_tests {
    use super::*;

    #[core::prelude::v1::test]
    fn countdown_box_follows_font_size_and_background() {
        let mut countdown = Countdown::default();
        let (w, h) = countdown_size(&countdown).expect("medida");
        assert!(w > h && h > countdown.style.size, "caja {w}×{h}");
        countdown.style.size *= 2.0;
        let (w2, _) = countdown_size(&countdown).unwrap();
        assert!(w2 > w * 1.5, "al duplicar la letra la caja crece ({w} → {w2})");
        countdown.style.background = false;
        let (w3, h3) = countdown_size(&countdown).unwrap();
        assert!(w3 < w2 && h3 < h * 2.0);
        for font in CountdownFont::ALL {
            countdown.style.font = font;
            assert!(countdown_size(&countdown).is_some(), "{font:?}");
        }
    }

    #[core::prelude::v1::test]
    fn countdown_fonts_are_distinct() {
        let names: Vec<String> = CountdownFont::ALL
            .iter()
            .map(|font| {
                let style = CountdownStyle { font: *font, ..CountdownStyle::default() };
                countdown_font(&style).fontName().to_string()
            })
            .collect();
        for (i, a) in names.iter().enumerate() {
            assert!(names[i + 1..].iter().all(|b| b != a), "tipografías repetidas: {names:?}");
        }
    }

    #[core::prelude::v1::test]
    fn countdown_digits_have_fixed_width() {
        for font in CountdownFont::ALL {
            let mut countdown = Countdown::default();
            countdown.style.font = font;
            countdown.duration_secs = 11 * 60 + 11;
            let ones = countdown_size(&countdown).unwrap();
            countdown.duration_secs = 8 * 60 + 8;
            let eights = countdown_size(&countdown).unwrap();
            assert!((ones.0 - eights.0).abs() <= 1.0, "{font:?}: {ones:?} vs {eights:?}");
        }
    }
}


/// Los textos se rasterizan con CoreGraphics: deben dar los mismos tamaños y
/// (salvo redondeos) los mismos píxeles que la composición con CoreImage.
#[cfg(test)]
mod core_image_parity {
    use super::*;
    use objc2_core_foundation::CGAffineTransform;
    use objc2_core_image::{CIColor, CIVector};

    fn ci_text(text: &str, font: &NSFont, rgb: u32) -> Option<Retained<CIImage>> {
        unsafe {
            let filter = CIFilter::filterWithName(ns_string!("CIAttributedTextImageGenerator"))?;
            filter.setValue_forKey(Some(&attributed(text, font, rgb)), ns_string!("inputText"));
            filter.setValue_forKey(Some(&NSNumber::new_f64(1.0)), ns_string!("inputScaleFactor"));
            filter.outputImage()
        }
    }

    fn ci_rounded(w: f64, h: f64, rgb: u32, alpha: f64, radius: f64) -> Retained<CIImage> {
        let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h));
        unsafe {
            let fill = CIColor::colorWithRed_green_blue_alpha(
                ((rgb >> 16) & 0xFF) as f64 / 255.0,
                ((rgb >> 8) & 0xFF) as f64 / 255.0,
                (rgb & 0xFF) as f64 / 255.0,
                alpha,
            );
            let filter = CIFilter::filterWithName(ns_string!("CIRoundedRectangleGenerator")).unwrap();
            filter.setValue_forKey(Some(&CIVector::vectorWithCGRect(rect)), ns_string!("inputExtent"));
            filter.setValue_forKey(Some(&NSNumber::new_f64(radius.min(w.min(h) / 2.0))), ns_string!("inputRadius"));
            filter.setValue_forKey(Some(&fill), ns_string!("inputColor"));
            filter.outputImage().unwrap()
        }
    }

    fn moved(image: &CIImage, tx: f64, ty: f64) -> Retained<CIImage> {
        unsafe { image.imageByApplyingTransform(CGAffineTransform { a: 1.0, b: 0.0, c: 0.0, d: 1.0, tx, ty }) }
    }

    /// Referencia: la cuenta atrás compuesta con CoreImage.
    fn ci_countdown(text: &str, style: &CountdownStyle) -> Option<Retained<CIImage>> {
        let text_image = ci_text(text, &countdown_font(style), style.rgb)?;
        if !style.background {
            return Some(text_image);
        }
        unsafe {
            let extent = text_image.extent();
            let pad = style.bg_padding.clamp(0.0, 1000.0).round() as f64;
            let (w, h) = (extent.size.width.ceil() + pad * 2.0, extent.size.height.ceil() + pad * 2.0);
            let radius = (style.bg_radius.max(0.0) as f64).min(w.min(h) / 2.0);
            let background = ci_rounded(w, h, style.bg_rgb, style.bg_opacity.clamp(0.0, 1.0) as f64, radius);
            let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h));
            let text = moved(&text_image, pad - extent.origin.x, pad - extent.origin.y);
            Some(text.imageByCompositingOverImage(&background).imageByCroppingToRect(rect))
        }
    }

    /// Referencia: la tarjeta del chat compuesta con CoreImage.
    fn ci_chat(chat: &ChatHighlight, style: &ChatOverlayStyle, max_width: f32) -> Option<Retained<CIImage>> {
        let size = style.size.clamp(8.0, 400.0) as f64;
        let (pad, gap) = ((size * 0.6).round(), (size * 0.25).round());
        let (name_font, text_font) = (NSFont::boldSystemFontOfSize(size * 0.8), NSFont::systemFontOfSize(size));
        let inner = (max_width as f64 - pad * 2.0).max(size * 4.0);
        let width_of = |text: &str| ci_text(text, &text_font, 0xFFFFFF).map_or(0.0, |i| unsafe { i.extent().size.width });
        let mut parts = Vec::new();
        if let Some(name) = ci_text(chat.name.trim(), &name_font, chat.color) {
            parts.push((name, gap));
        }
        for line in wrap_lines(&chat.text, inner, width_of) {
            parts.push((ci_text(&line, &text_font, 0xFFFFFF)?, 0.0));
        }
        unsafe {
            let extents: Vec<CGRect> = parts.iter().map(|(image, _)| image.extent()).collect();
            let content_w = extents.iter().map(|e| e.size.width.ceil()).fold(0.0, f64::max);
            let content_h: f64 = extents.iter().zip(&parts).map(|(e, (_, after))| e.size.height.ceil() + after).sum();
            let (w, h) = ((content_w + pad * 2.0).ceil(), (content_h + pad * 2.0).ceil());
            let mut image = ci_rounded(w, h, 0x0E0F13, 0.85, size * 0.5);
            let mut top = pad;
            for ((part, after), extent) in parts.iter().zip(&extents) {
                let line_h = extent.size.height.ceil();
                image = moved(part, pad - extent.origin.x, h - top - line_h - extent.origin.y).imageByCompositingOverImage(&image);
                top += line_h + after;
            }
            Some(image.imageByCroppingToRect(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h))))
        }
    }

    fn pixels(buffer: &PixelBuffer) -> Vec<u8> {
        unsafe {
            CVPixelBufferLockBaseAddress(&buffer.0, CVPixelBufferLockFlags::ReadOnly);
            let stride = CVPixelBufferGetBytesPerRow(&buffer.0);
            let base = CVPixelBufferGetBaseAddress(&buffer.0) as *const u8;
            let mut out = Vec::with_capacity(buffer.width() * buffer.height() * 4);
            for row in 0..buffer.height() {
                out.extend_from_slice(std::slice::from_raw_parts(base.add(row * stride), buffer.width() * 4));
            }
            CVPixelBufferUnlockBaseAddress(&buffer.0, CVPixelBufferLockFlags::ReadOnly);
            out
        }
    }

    /// Mismo tamaño y, por canal, diferencia máxima y media acotadas.
    fn assert_same(label: &str, reference: Retained<CIImage>, card: Card, comp: &mut Compositor, max_allowed: u8) {
        let expected = comp.rasterize(reference).expect("referencia de CoreImage");
        let actual = rasterize_card(&card).expect("tarjeta");
        let size = (expected.width(), expected.height());
        assert_eq!(size, (actual.width(), actual.height()), "{label}: tamaño");
        assert_eq!(card.pixel_size(), (size.0 as f32, size.1 as f32), "{label}: tamaño medido");
        let (a, b) = (pixels(&expected), pixels(&actual));
        let max = a.iter().zip(&b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0);
        let mean = a.iter().zip(&b).map(|(x, y)| x.abs_diff(*y) as f64).sum::<f64>() / a.len() as f64;
        assert!(max <= max_allowed && mean < 0.3, "{label}: diferencia máxima {max}, media {mean:.3}");
    }

    #[test]
    fn text_countdown_and_chat_match_core_image() {
        objc2::rc::autoreleasepool(|_| {
            let mut comp = Compositor::new(16, 16).expect("Metal");
            for (text, size, rgb) in [
                ("Midulive en directo", 120.0, 0xFFFFFF),
                ("Hola", 13.0, 0xFF8800),
                ("Línea uno\nlínea dos más larga", 48.0, 0x22CC88),
                ("emoji 🚀 ñ", 40.0, 0xFFFFFF),
            ] {
                let font = NSFont::boldSystemFontOfSize(size as f64);
                assert_same(text, ci_text(text, &font, rgb).unwrap(), text_card(text, size, rgb).unwrap(), &mut comp, 8);
            }
            let styles = [
                CountdownStyle::default(),
                CountdownStyle { background: false, ..CountdownStyle::default() },
                CountdownStyle { bg_rgb: 0xCC2244, bg_opacity: 0.9, rgb: 0xFFEE00, bg_radius: 60.0, ..CountdownStyle::default() },
                CountdownStyle { font: CountdownFont::Serif, weight: CountdownWeight::Black, size: 64.0, ..CountdownStyle::default() },
            ];
            for style in &styles {
                for text in ["04:59", "Empezamos en 00:07", "¡Empezamos!"] {
                    let label = format!("{text} {style:?}");
                    assert_same(&label, ci_countdown(text, style).unwrap(), countdown_card(text, style).unwrap(), &mut comp, 16);
                }
            }
            let chat = ChatHighlight {
                name: "midudev".into(),
                color: 0x9146FF,
                text: "¿Alguien ha probado ya el nuevo modo para enseñar mensajes del chat en el directo? 🚀".into(),
            };
            let style = ChatOverlayStyle::default();
            // Las esquinas redondeadas difieren en algún píxel del borde (antialias).
            assert_same("chat", ci_chat(&chat, &style, 640.0).unwrap(), chat_card(&chat, &style, 640.0).unwrap(), &mut comp, 24);
        });
    }
}
