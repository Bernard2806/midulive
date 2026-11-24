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
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSAttributedStringNSExtendedStringDrawing, NSFont, NSGraphicsContext, NSStringDrawingOptions,
};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGBitmapContextCreateImage, CGColor, CGContext, CGImage};
use objc2_core_image::CIImage;
use objc2_core_video::{
    CVPixelBufferGetHeightOfPlane, CVPixelBufferGetIOSurface, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidthOfPlane, kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_foundation::{NSAttributedString, NSString, ns_string};
use platform::ci::ImageExt;
use platform::consts::{
    NSFontDescriptorSystemDesignRounded, NSFontDescriptorSystemDesignSerif, NSFontWeightBlack, NSFontWeightBold,
    NSFontWeightRegular, NSFontWeightSemibold,
};
use platform::metal::RenderEncoderExt;
use objc2_metal::{
    MTLBlendFactor, MTLBlendOperation, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
    MTLCommandBufferStatus, MTLCompileOptions, MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary, MTLLoadAction, MTLPixelFormat,
    MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLSamplerAddressMode, MTLSamplerDescriptor, MTLSamplerMinMagFilter,
    MTLSamplerState, MTLStoreAction, MTLTexture, MTLTextureDescriptor, MTLTextureUsage, MTLViewport,
};
use std::collections::HashMap;

const SHADERS: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct Uniforms {
    float4 rect;   // esquinas en clip space: x0, y0 (arriba-izq), x1, y1 (abajo-der)
    float4 color;  // color sólido (modo 0)
    float4 decode; // y_offset, y_scale, c_scale, opacidad
    float4 region; // parte visible de la textura (recorte): u0, v0, u1, v1
    int4 modes;    // origen (0 color, 1 BGRA, 2 NV12), color origen (bit0 = BT.709, bit1 = Display P3),
                   // plano destino (1 = Y, 2 = CbCr), flags destino (bit0 = 709, bit1 = rango vídeo)
    float4 shape;  // forma en px de destino: ancho, alto, radio de las esquinas, grosor del borde
    float4 quad;   // quad en px de destino: ancho, alto; sombra: desenfoque (px), opacidad
    float4 border; // color del borde (rgb)
    int4 fx;       // x: recortar a la forma, y: máscara de persona (textura 2), z: capa de sombra; w: hay recorte de UV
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
float2 inside(float2 uv, constant Uniforms &u, texture2d<float> t) {
    if (!u.fx.w) return uv; // El sampler ClampToEdge ya limita la textura completa.
    float4 region = u.region;
    float2 half_texel = 0.5 / float2(t.get_width(), t.get_height());
    float2 mid = (region.xy + region.zw) * 0.5;
    float2 lo = min(region.xy + half_texel, mid);
    float2 hi = max(region.zw - half_texel, mid);
    return clamp(uv, lo, hi);
}

// Muestreo nítido para reducciones >1,25× (p. ej. pantalla 4K Retina o cámara 4K → 1080p):
// filtro Lanczos-2 separable de 4×4 taps en espacio de píxel de destino.
float4 sample_bgra(texture2d<float> t, sampler smp, float2 uv, constant Uniforms &u) {
    float2 dst_step = (u.region.zw - u.region.xy) / max(u.quad.xy, float2(1.0));
    float2 scale = dst_step * float2(t.get_width(), t.get_height());
    if (max(scale.x, scale.y) <= 1.25) {
        return t.sample(smp, inside(uv, u, t));
    }
    const float off[4] = { -1.25, -0.4167, 0.4167, 1.25 };
    const float w[4]   = { -0.0704, 0.5704, 0.5704, -0.0704 };
    float4 sum = float4(0.0);
    for (int j = 0; j < 4; j++) {
        float4 row = float4(0.0);
        for (int i = 0; i < 4; i++) {
            float2 p = inside(uv + float2(off[i], off[j]) * dst_step, u, t);
            row += t.sample(smp, p) * w[i];
        }
        sum += row * w[j];
    }
    sum = saturate(sum);
    sum.rgb = min(sum.rgb, sum.aaa);
    return sum;
}

float sample_luma(texture2d<float> t, sampler smp, float2 uv, constant Uniforms &u) {
    float2 dst_step = (u.region.zw - u.region.xy) / max(u.quad.xy, float2(1.0));
    float2 scale = dst_step * float2(t.get_width(), t.get_height());
    if (max(scale.x, scale.y) <= 1.25) {
        return t.sample(smp, inside(uv, u, t)).r;
    }
    const float off[4] = { -1.25, -0.4167, 0.4167, 1.25 };
    const float w[4]   = { -0.0704, 0.5704, 0.5704, -0.0704 };
    float sum = 0.0;
    for (int j = 0; j < 4; j++) {
        float row = 0.0;
        for (int i = 0; i < 4; i++) {
            float2 p = inside(uv + float2(off[i], off[j]) * dst_step, u, t);
            row += t.sample(smp, p).r * w[i];
        }
        sum += row * w[j];
    }
    return saturate(sum);
}

// Distancia con signo (en px) al rectángulo redondeado centrado: negativa dentro.
float rounded_box(float2 p, float2 half_size, float r) {
    r = clamp(r, 0.0, min(half_size.x, half_size.y));
    float2 q = abs(p) - half_size + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

// Máscara de la persona con contraste: lo que Vision ve a medias (fondo que
// asoma, objetos dudosos) desaparece y el borde se afila sin perder el antialias.
float matte(texture2d<float> person, sampler smp, float2 uv) {
    return smoothstep(0.3, 0.7, person.sample(smp, uv).r);
}

float3 srgb_to_linear(float3 c) {
    return select(pow((c + 0.055) / 1.055, 2.4), c / 12.92, c <= 0.04045);
}

float3 linear_to_srgb(float3 c) {
    c = saturate(c);
    return select(1.055 * pow(c, 1.0 / 2.4) - 0.055, c * 12.92, c <= 0.0031308);
}

// Convierte primarios Display P3 (D65) a sRGB / Rec. 709 en luz lineal.
float3 p3_to_srgb(float3 c) {
    float3 lin = srgb_to_linear(saturate(c));
    float3 out = float3(
         1.2249401 * lin.r - 0.2249401 * lin.g,
        -0.0420569 * lin.r + 1.0420569 * lin.g,
        -0.0196376 * lin.r - 0.0786361 * lin.g + 1.0982737 * lin.b
    );
    return linear_to_srgb(out);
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
                    sum += matte(person, smp, in.uv + float2(i, j) * step);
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
        float4 c = sample_bgra(tex0, smp, in.uv, u); // ya premultiplicado
        if ((u.modes.y & 2) != 0 && c.a > 0.0001) {
            c.rgb = p3_to_srgb(c.rgb / c.a) * c.a;
        }
        rgb = c.rgb * opacity;
        alpha = c.a * opacity;
    } else {
        float y = (sample_luma(tex0, smp, in.uv, u) - u.decode.x) * u.decode.y;
        float c_center = (u.decode.x > 0.0) ? (128.0 / 255.0) : 0.5;
        float2 c = (tex1.sample(smp, inside(in.uv, u, tex1)).rg - c_center) * u.decode.z;
        float3 v;
        if ((u.modes.y & 1) != 0) {
            v = float3(y + 1.5748 * c.y, y - 0.1873 * c.x - 0.4681 * c.y, y + 1.8556 * c.x);
        } else {
            v = float3(y + 1.402 * c.y, y - 0.3441 * c.x - 0.7141 * c.y, y + 1.772 * c.x);
        }
        if ((u.modes.y & 2) != 0) {
            v = p3_to_srgb(v);
        }
        rgb = saturate(v) * opacity;
        alpha = opacity;
    }

    // Quitar el fondo: la máscara de Vision deja sólo a la persona.
    if (u.fx.y == 1) {
        float m = matte(person, smp, in.uv);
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

impl Uniforms {
    fn set_nv12(&mut self, bt601: bool, video_range: bool, p3: bool) {
        self.modes[0] = 2;
        self.modes[1] = i32::from(!bt601) | (i32::from(p3) << 1);
        if video_range {
            self.decode[0] = 16.0 / 255.0;
            self.decode[1] = 255.0 / 219.0;
            self.decode[2] = 255.0 / 224.0;
        }
    }
}

#[derive(Clone)]
enum LayerContent {
    Color(u32),
    Frame(LayerFrame),
    /// Planos recién renderizados en el mismo comando Metal.
    Rendered([Texture; 2], Format),
}

#[derive(Clone)]
enum LayerFrame {
    Live(PixelBuffer),
    Raster(std::rc::Rc<Raster>),
}

impl LayerFrame {
    fn buffer(&self) -> &PixelBuffer {
        match self {
            Self::Live(frame) => frame,
            Self::Raster(image) => &image.buffer,
        }
    }
}

/// Una textura Metal por imagen visible, compartida entre los dos lienzos.
/// Vive exactamente lo que la imagen rasterizada, nunca retiene una captura.
struct Raster {
    buffer: PixelBuffer,
    texture: std::cell::OnceCell<Texture>,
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

impl Format {
    /// El mismo color opaco que escribe to_target, para el clear de cada plano.
    fn background(self, rgb: u32) -> [f64; 3] {
        let r = ((rgb >> 16) & 255) as f32 / 255.0;
        let g = ((rgb >> 8) & 255) as f32 / 255.0;
        let b = (rgb & 255) as f32 / 255.0;
        let (y, cb, cr) = match self.matrix {
            ColorMatrix::Bt709 => {
                let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                (y, (b - y) / 1.8556, (r - y) / 1.5748)
            }
            ColorMatrix::Bt601 => {
                let y = 0.299 * r + 0.587 * g + 0.114 * b;
                (y, (b - y) / 1.772, (r - y) / 1.402)
            }
        };
        if self.video_range {
            [16.0 / 255.0 + y * (219.0 / 255.0), 128.0 / 255.0 + cb * (224.0 / 255.0), 128.0 / 255.0 + cr * (224.0 / 255.0)].map(f64::from)
        } else {
            [y, 0.5 + cb, 0.5 + cr].map(f64::from)
        }
    }
}

/// Dónde se renderiza: la salida de programa (lienzo completo, para el
/// codificador) o el preview (al tamaño exacto en pantalla).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Program,
    Preview(u32, u32),
}

impl Target {
    fn format(self) -> Format {
        match self {
            Target::Program => Format { matrix: ColorMatrix::Bt709, video_range: true },
            Target::Preview(..) => Format { matrix: ColorMatrix::Bt601, video_range: false },
        }
    }
}

struct CachedImage {
    kind: SourceKind,
    detail: ImageDetail,
    raster: Option<std::rc::Rc<Raster>>,
}

// Estado visible que no forma parte de la configuración de la fuente.
#[derive(PartialEq)]
enum ImageDetail {
    Static,
    Countdown { seconds: u64, finished: bool },
    Chat(std::sync::Arc<ChatHighlight>, f32),
}

type Device = Retained<ProtocolObject<dyn MTLDevice>>;
type CommandBuffer = ProtocolObject<dyn MTLCommandBuffer>;
type Texture = Retained<ProtocolObject<dyn MTLTexture>>;

#[derive(Clone)]
pub struct MetalResources {
    device: Device,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline_y: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    pipeline_cbcr: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    sampler: Retained<ProtocolObject<dyn MTLSamplerState>>,
}

/// Imágenes ya rasterizadas (archivos, textos, cuentas atrás, chat) por fuente.
/// La comparten los dos lienzos: una imagen no se rasteriza ni se guarda dos
/// veces. Una fuente puede tener una variante por lienzo (el chat se parte según
/// su ancho en cada uno).
type ImageCache = std::rc::Rc<std::cell::RefCell<HashMap<u64, Vec<CachedImage>>>>;

// Sólo guarda descriptores. Las superficies de captura y de los pools conservan
// su ciclo de vida aunque cambien las resoluciones o desaparezca una fuente.
type TextureLayout = (MTLPixelFormat, usize, usize, MTLTextureUsage);
const MAX_TEXTURE_LAYOUTS: usize = 24;

pub struct Compositor {
    metal: MetalResources,
    canvas: (u32, u32),
    out_pool: Option<BufferPool>,
    preview_pool: Option<BufferPool>,
    cache: ImageCache,
    descriptors: std::collections::VecDeque<(TextureLayout, Retained<MTLTextureDescriptor>)>,
    warned_format: bool,
    /// Tamaño nativo de cada fuente (según el último frame o recurso cargado).
    pub native_sizes: HashMap<u64, (f32, f32)>,
    sizes_changed: bool,
    /// Mensaje del chat que pintan las fuentes «Mensaje del chat»; sin él no se ven.
    chat: Option<std::sync::Arc<ChatHighlight>>,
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
    let attachment = platform::metal::pipeline_color_attachment(&descriptor);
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

impl MetalResources {
    pub fn prepare() -> Option<Self> {
        let start = std::time::Instant::now();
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
        if super::frame_timings_enabled() {
            log::info!("Preparación Metal: {:.2} ms", start.elapsed().as_secs_f64() * 1000.0);
        }
        Some(Self { device, queue, pipeline_y, pipeline_cbcr, sampler })
    }
}

impl Compositor {
    pub fn new(metal: MetalResources) -> Self {
        Self {
            metal,
            canvas: (0, 0),
            out_pool: None,
            preview_pool: None,
            cache: ImageCache::default(),
            descriptors: Default::default(),
            warned_format: false,
            native_sizes: HashMap::new(),
            sizes_changed: false,
            chat: None,
        }
    }

    /// Dispositivo Metal con el que compone.
    pub fn renderer(&self) -> super::gpu::Renderer {
        super::gpu::Renderer::Metal { name: self.metal.device.name().to_string(), registry_id: self.metal.device.registryID() }
    }

    pub fn set_canvas(&mut self, width: u32, height: u32) {
        if self.canvas != (width, height) {
            self.canvas = (width, height);
            self.out_pool = None;
        }
    }

    pub fn release_unused_pools(&mut self, program: bool, preview: bool) {
        if !program {
            self.out_pool = None;
        }
        if !preview {
            self.preview_pool = None;
        }
    }

    /// Al acabar el fundido sólo sobran los buffers intermedios. CoreVideo
    /// conserva las superficies que sigue usando el preview o VideoToolbox.
    pub fn finish_transition(&self) {
        for pool in self.out_pool.iter().chain(&self.preview_pool) {
            pool.release_unused();
        }
    }

    /// Usa la caché de imágenes de `other` (deben componer en el mismo hilo).
    pub fn share_images(&mut self, other: &Compositor) {
        self.cache = other.cache.clone();
    }

    /// Ambos lienzos están inactivos. Al despertar se resolverá la escena actual.
    pub fn clear_images(&self) {
        self.cache.borrow_mut().clear();
    }

    /// Conserva el tamaño de las fuentes de ambas escenas para el editor.
    /// Sólo los ids con valor true siguen mostrando una imagen en algún lienzo.
    pub fn retain_sources(&mut self, keep: &HashMap<u64, bool>, chat: Option<std::sync::Arc<ChatHighlight>>) {
        let chat_changed = self.chat != chat;
        self.chat = chat;
        self.cache.borrow_mut().retain(|id, entries| {
            keep.get(id) == Some(&true) && !(chat_changed && entries.iter().any(|e| matches!(e.detail, ImageDetail::Chat(..))))
        });
        let previous = self.native_sizes.len();
        self.native_sizes.retain(|id, _| keep.contains_key(id));
        self.sizes_changed |= self.native_sizes.len() != previous;
    }

    fn note_size(&mut self, id: u64, size: (f32, f32)) {
        self.sizes_changed |= self.native_sizes.insert(id, size) != Some(size);
    }

    pub fn take_sizes_changed(&mut self) -> bool {
        std::mem::take(&mut self.sizes_changed)
    }

    /// Resuelve la escena en una lista de capas (no renderiza aún).
    pub fn compose(&mut self, scene: &Scene, mut frame_for: impl FnMut(usize) -> Option<SourceFrame>) -> Vec<Layer> {
        let mut layers = Vec::with_capacity(scene.sources.len());
        for (index, source) in scene.sources.iter().enumerate() {
            if !source.visible || source.w < 1.0 || source.h < 1.0 || source.opacity <= 0.001 {
                continue;
            }
            let frame = match &source.kind {
                SourceKind::Color { rgb } => {
                    self.note_size(source.id, (source.w, source.h));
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
                    self.cached(source, ImageDetail::Static, |this| this.rasterize(load_image(path)?))
                        .map(|image| (LayerFrame::Raster(image), None))
                }
                SourceKind::Text { text, size, rgb } => {
                    self.cached(source, ImageDetail::Static, |_| rasterize_card(&text_card(text, *size, *rgb)?))
                        .map(|image| (LayerFrame::Raster(image), None))
                }
                SourceKind::Countdown(countdown) => {
                    let now = crate::config::now_ms();
                    let detail = ImageDetail::Countdown { seconds: countdown.remaining_secs(now), finished: countdown.is_finished(now) };
                    self.cached(source, detail, |_| {
                        rasterize_card(&countdown_card(&countdown.display_text(now), &countdown.style)?)
                    }).map(|image| (LayerFrame::Raster(image), None))
                }
                SourceKind::Chat(style) => {
                    let Some(chat) = self.chat.clone() else { continue };
                    let wrap = source.w.max(120.0);
                    let image = self.cached(source, ImageDetail::Chat(chat.clone(), wrap), |_| {
                        rasterize_card(&chat_card(&chat, style, wrap)?)
                    });
                    let Some(frame) = image else { continue };
                    let (iw, ih) = (frame.buffer.width() as f32, frame.buffer.height() as f32);
                    if iw < 1.0 || ih < 1.0 {
                        continue;
                    }
                    self.note_size(source.id, (iw, ih));
                    // Pegado al borde inferior izquierdo del rectángulo; si no cabe, se reduce.
                    let scale = (source.w / iw).min(source.h / ih).min(1.0);
                    let (w, h) = (iw * scale, ih * scale);
                    layers.push(Layer {
                        content: LayerContent::Frame(LayerFrame::Raster(frame)),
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
                | SourceKind::Browser(_) => frame_for(index).map(|s| (LayerFrame::Live(s.frame), s.person)),
            };
            let Some((frame, person)) = frame else { continue };
            let (iw, ih) = (frame.buffer().width() as f32, frame.buffer().height() as f32);
            if iw < 1.0 || ih < 1.0 {
                continue;
            }
            // Se guarda el tamaño sin recortar: es la referencia del recorte.
            self.note_size(source.id, (iw, ih));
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
        source: &Source,
        detail: ImageDetail,
        make: impl FnOnce(&mut Self) -> Option<PixelBuffer>,
    ) -> Option<std::rc::Rc<Raster>> {
        if let Some(entries) = self.cache.borrow_mut().get_mut(&source.id) {
            if let Some(hit) = entries.iter().find(|e| e.kind == source.kind && e.detail == detail) {
                return hit.raster.clone();
            }
            // Sólo el chat tiene dos variantes simultáneas (ancho por lienzo).
            // Suelta el segundo anterior de la cuenta atrás antes de rasterizar el nuevo.
            entries.retain(|e| matches!(detail, ImageDetail::Chat(..)) && e.kind == source.kind);
            if entries.len() == 2 {
                entries.remove(0);
            }
        }
        let raster = make(self).map(|buffer| std::rc::Rc::new(Raster { buffer, texture: Default::default() }));
        self.cache.borrow_mut().entry(source.id).or_default().push(CachedImage {
            kind: source.kind.clone(), detail, raster: raster.clone(),
        });
        raster
    }

    /// Dibuja una imagen de CoreImage (texto, archivo) en un buffer BGRA premultiplicado.
    fn rasterize(&mut self, image: Retained<CIImage>) -> Option<PixelBuffer> {
        let extent = image.bounds();
        let (w, h) = (extent.size.width.ceil(), extent.size.height.ceil());
        if !(w.is_finite() && h.is_finite()) || w < 1.0 || h < 1.0 || w > 16384.0 || h > 16384.0 {
            return None;
        }
        // Contexto efímero: CoreImage retiene cientos de MB en cachés durante varios
        // segundos, y aquí sólo se usa al cargar una imagen (una vez por archivo).
        let pool = BufferPool::new(w as u32, h as u32, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709)?;
        let mut buffer = pool.next_mut()?;
        let color_space = platform::cg::srgb()?;
        platform::ci::render(&self.metal.device, &image, &mut buffer, extent, &color_space);
        Some(buffer.into_shared())
    }

    /// Renderiza las capas en `target`: la salida de programa a resolución de
    /// lienzo (NV12 rango vídeo BT.709, para el codificador) o el preview a su
    /// tamaño en pantalla (NV12 rango completo BT.601).
    pub fn render(&mut self, layers: &[Layer], target: Target) -> Option<PixelBuffer> {
        self.render_frame(layers, target, None).map(|(frame, _)| frame)
    }

    /// La previsualización opcional lee los mismos planos que acaba de escribir
    /// Metal. Ambos trabajos se completan antes de publicar cualquiera de los dos.
    pub fn render_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let command = self.metal.queue.commandBuffer()?;
        let frame = self.finish_frame(layers, target, preview_size, &command);
        // Un fallo en la conversión opcional no debe estropear el fotograma de emisión.
        frame.or_else(|| preview_size.and_then(|_| self.render(layers, target).map(|frame| (frame, None))))
    }

    /// Las escenas intermedias, el fundido y su preview comparten un envío. Las
    /// capas mantienen vivos los buffers del pool hasta que termina la GPU.
    pub fn render_transition(
        &mut self,
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let command = self.metal.queue.commandBuffer()?;
        // Conserva las superficies durante todo el comando. El pase final lee
        // las mismas texturas Metal para que el driver vea la dependencia.
        let (_first_frame, first_planes) = self.encode_layers(first, target, &command)?;
        let second_frame = match second {
            Some(layers) => Some(self.encode_layers(layers, target, &command)?),
            None => None,
        };
        let mut layers = arrayvec::ArrayVec::<Layer, 2>::new();
        let format = target.format();
        let first_opacity = if second_frame.is_some() { 1.0 } else { opacity };
        layers.push(self.full_canvas_layer(LayerContent::Rendered(first_planes, format), first_opacity));
        if let Some((_, planes)) = &second_frame {
            layers.push(self.full_canvas_layer(LayerContent::Rendered(planes.clone(), format), opacity));
        }
        self.finish_frame(&layers, target, preview_size, &command)
    }

    fn encode_layers(&mut self, layers: &[Layer], target: Target, command: &CommandBuffer) -> Option<(PixelBuffer, [Texture; 2])> {
        let buffer = match target {
            Target::Program => {
                let (w, h) = self.canvas;
                if self.out_pool.as_ref().is_none_or(|p| (p.width, p.height) != (w, h)) {
                    self.out_pool =
                        BufferPool::new(w, h, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, ColorMatrix::Bt709);
                }
                self.out_pool.as_ref()?.next()?
            }
            Target::Preview(pw, ph) => self.preview_buffer(pw, ph)?,
        };
        let targets = self.nv12_textures(&buffer, MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead)?;
        self.draw(layers, &targets, command, target.format())?;
        Some((buffer, targets))
    }

    fn finish_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
        command: &CommandBuffer,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        debug_assert!(preview_size.is_none() || target == Target::Program);
        let (buffer, targets) = self.encode_layers(layers, target, command)?;
        let preview = preview_size.and_then(|(w, h)| {
            let buffer = self.preview_buffer(w, h)?;
            let dest = self.nv12_textures(&buffer, MTLTextureUsage::RenderTarget)?;
            let layer = self.full_canvas_layer(LayerContent::Rendered(targets, target.format()), 1.0);
            self.draw(&[layer], &dest, command, Target::Preview(w, h).format())?;
            Some(buffer)
        });
        command.commit();
        command.waitUntilCompleted();
        (command.status() == MTLCommandBufferStatus::Completed).then_some((buffer, preview))
    }

    fn preview_buffer(&mut self, pw: u32, ph: u32) -> Option<PixelBuffer> {
        let (pw, ph) = (pw.max(16) & !1, ph.max(16) & !1);
        if self.preview_pool.as_ref().is_none_or(|p| (p.width, p.height) != (pw, ph)) {
            self.preview_pool = BufferPool::new(pw, ph, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, ColorMatrix::Bt601);
        }
        self.preview_pool.as_ref()?.next()
    }

    /// Capa que cubre todo el lienzo con `frame` (un render anterior).
    pub fn full_layer(&self, frame: PixelBuffer, opacity: f32) -> Layer {
        self.full_canvas_layer(LayerContent::Frame(LayerFrame::Live(frame)), opacity)
    }

    fn full_canvas_layer(&self, content: LayerContent, opacity: f32) -> Layer {
        Layer {
            content,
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

    fn nv12_textures(&mut self, buffer: &PixelBuffer, usage: MTLTextureUsage) -> Option<[Texture; 2]> {
        Some([
            self.plane_texture(buffer, 0, MTLPixelFormat::R8Unorm, usage)?,
            self.plane_texture(buffer, 1, MTLPixelFormat::RG8Unorm, usage)?,
        ])
    }

    fn plane_texture(&mut self, buffer: &PixelBuffer, plane: usize, format: MTLPixelFormat, usage: MTLTextureUsage) -> Option<Texture> {
        let surface = CVPixelBufferGetIOSurface(Some(&buffer.0))?;
        let width = CVPixelBufferGetWidthOfPlane(&buffer.0, plane);
        let height = CVPixelBufferGetHeightOfPlane(&buffer.0, plane);
        // Los buffers no planares (BGRA) devuelven 0 en las consultas por plano.
        let (width, height) = if width == 0 { (buffer.width(), buffer.height()) } else { (width, height) };
        let layout = (format, width, height, usage);
        let descriptor = if let Some((_, hit)) = self.descriptors.iter().find(|(key, _)| *key == layout) {
            hit
        } else {
            let descriptor = platform::metal::texture_2d_descriptor(format, width, height);
            descriptor.setUsage(usage);
            if self.descriptors.len() == MAX_TEXTURE_LAYOUTS {
                self.descriptors.pop_front();
            }
            self.descriptors.push_back((layout, descriptor));
            &self.descriptors.back()?.1
        };
        self.metal.device.newTextureWithDescriptor_iosurface_plane(descriptor, &surface, plane)
    }

    fn draw(&mut self, layers: &[Layer], planes: &[Texture; 2], command: &CommandBuffer, target: Format) -> Option<()> {
        let (cw, ch) = (self.canvas.0 as f32, self.canvas.1 as f32);
        // Píxeles de destino por píxel de lienzo (para el antialias de las formas).
        let k = planes[0].width() as f32 / cw.max(1.0);
        // Una capa de color opaco que cubre todo el destino tapa por completo las
        // anteriores. Sus tamaños nativos ya se han resuelto para el editor.
        let background = layers.iter().enumerate().rev().find_map(|(i, layer)| {
            let LayerContent::Color(rgb) = layer.content else { return None };
            (layer.opacity >= 1.0 && layer.fx.shadow.is_none() && layer.fx.shape.is_none() && layer.fx.person.is_none()
                && layer.x <= 0.0 && layer.y <= 0.0 && layer.x + layer.w >= cw && layer.y + layer.h >= ch)
                .then_some((i + 1, rgb))
        });
        let (first, rgb) = background.unwrap_or((0, 0));
        let layers = &layers[first..];
        // Texturas de origen (una vez por capa, compartidas por ambos pases).
        let mut prepared: Vec<(Uniforms, Option<Texture>, Option<Texture>, Option<Texture>)> =
            Vec::with_capacity(layers.len());
        for layer in layers {
            if layer.x >= cw || layer.y >= ch || layer.x + layer.w <= 0.0 || layer.y + layer.h <= 0.0 {
                continue;
            }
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
                fx: [0, 0, 0, i32::from(layer.region != FULL_REGION)],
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
                Some(mask) => match self.plane_texture(mask, 0, MTLPixelFormat::R8Unorm, MTLTextureUsage::ShaderRead) {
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
                LayerContent::Rendered([y, cbcr], format) => {
                    uniforms.set_nv12(format.matrix == ColorMatrix::Bt601, format.video_range, false);
                    prepared.push((uniforms, Some(y.clone()), Some(cbcr.clone()), None));
                }
                LayerContent::Frame(LayerFrame::Raster(image)) => {
                    let texture = match image.texture.get() {
                        Some(texture) => texture.clone(),
                        None => {
                            let Some(texture) = self.plane_texture(&image.buffer, 0, MTLPixelFormat::BGRA8Unorm, MTLTextureUsage::ShaderRead) else {
                                continue;
                            };
                            let _ = image.texture.set(texture.clone());
                            texture
                        }
                    };
                    uniforms.modes[0] = 1;
                    prepared.push((uniforms, Some(texture), None, person));
                }
                LayerContent::Frame(LayerFrame::Live(frame)) => {
                    let format = CVPixelBufferGetPixelFormatType(&frame.0);
                    let p3 = frame.is_p3();
                    if format == kCVPixelFormatType_32BGRA {
                        let Some(tex) = self.plane_texture(frame, 0, MTLPixelFormat::BGRA8Unorm, MTLTextureUsage::ShaderRead) else {
                            continue;
                        };
                        uniforms.modes[0] = 1;
                        uniforms.modes[1] = 1 | (i32::from(p3) << 1);
                        prepared.push((uniforms, Some(tex), None, person));
                    } else if format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                        || format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
                    {
                        let Some([y, c]) = self.nv12_textures(frame, MTLTextureUsage::ShaderRead) else { continue };
                        uniforms.set_nv12(is_bt601(frame), format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, p3);
                        prepared.push((uniforms, Some(y), Some(c), person));
                    } else if !self.warned_format {
                        self.warned_format = true;
                        log::warn!("Formato de píxel no soportado en una fuente: {format:#x}");
                    }
                }
            }
        }

        let flags = (target.matrix == ColorMatrix::Bt709) as i32 | ((target.video_range as i32) << 1);
        let [y, cb, cr] = target.background(rgb);
        let passes = [
            (&planes[0], &self.metal.pipeline_y, 1i32, [y, 0.0]),
            (&planes[1], &self.metal.pipeline_cbcr, 2i32, [cb, cr]),
        ];
        for (texture, pipeline, plane_mode, clear) in passes {
            let descriptor = MTLRenderPassDescriptor::new();
            let attachment = platform::metal::pass_color_attachment(&descriptor);
            attachment.setTexture(Some(texture));
            attachment.setLoadAction(MTLLoadAction::Clear);
            attachment.setStoreAction(MTLStoreAction::Store);
            attachment.setClearColor(MTLClearColor { red: clear[0], green: clear[1], blue: 0.0, alpha: 1.0 });
            let encoder = command.renderCommandEncoderWithDescriptor(&descriptor)?;
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: texture.width() as f64,
                height: texture.height() as f64,
                znear: 0.0,
                zfar: 1.0,
            });
            encoder.setRenderPipelineState(pipeline);
            encoder.set_fragment_sampler(&self.metal.sampler, 0);
            for (uniforms, tex0, tex1, person) in &prepared {
                let mut uniforms = *uniforms;
                uniforms.modes[2] = plane_mode;
                uniforms.modes[3] = flags;
                encoder.set_vertex_value(&uniforms, 0);
                encoder.set_fragment_value(&uniforms, 0);
                encoder.set_fragment_texture(tex0.as_deref(), 0);
                encoder.set_fragment_texture(tex1.as_deref().or(tex0.as_deref()), 1);
                encoder.set_fragment_texture(person.as_deref(), 2);
                encoder.draw_triangles(0, 6);
            }
            encoder.endEncoding();
        }
        Some(())
    }
}

/// ¿El frame declara matriz BT.601? (Por defecto se asume BT.709.)
fn is_bt601(frame: &PixelBuffer) -> bool {
    frame.is_bt601()
}

fn load_image(path: &str) -> Option<Retained<CIImage>> {
    if path.is_empty() || !std::path::Path::new(path).is_file() {
        return None;
    }
    platform::ci::load(path)
}

/// Tamaño en píxeles de una imagen en disco.
pub fn image_size(path: &str) -> Option<(f32, f32)> {
    objc2::rc::autoreleasepool(|_| {
        let extent = load_image(path)?.bounds();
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
    platform::text::attributed(text, font, rgb)
}

fn text_block(text: &str, font: &NSFont, rgb: u32) -> Option<TextBlock> {
    if text.is_empty() {
        return None;
    }
    let string = attributed(text, font, rgb);
    let extent = platform::ci::text_image(&string)?.bounds();
    Some(TextBlock { string, extent })
}

fn text_card(text: &str, size: f32, rgb: u32) -> Option<Card> {
    let font = NSFont::boldSystemFontOfSize(size.clamp(4.0, 2000.0) as f64);
    text_block(text, &font, rgb).map(Card::text)
}

/// Contexto de mapa de bits BGRA premultiplicado (el formato de las fuentes).
fn bgra_context(w: usize, h: usize) -> Option<CFRetained<CGContext>> {
    let color_space = platform::cg::srgb()?;
    // kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little = BGRA premultiplicado.
    platform::cg::bitmap_context(w, h, 8, &color_space, 2 | (2 << 12))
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
    let ctx = bgra_context(w.max(1), h.max(1))?;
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
        let linear = platform::cg::extended_linear_srgb()?;
        // kCGImageAlphaPremultipliedLast | kCGBitmapFloatComponents | kCGBitmapByteOrder16Little.
        let ctx = platform::cg::bitmap_context(wu, hu, 16, &linear, 1 | (1 << 8) | (1 << 12))?;
        if let Some((rgb, alpha, radius)) = card.background {
            let color = CGColor::new_srgb(
                ((rgb >> 16) & 0xFF) as f64 / 255.0,
                ((rgb >> 8) & 0xFF) as f64 / 255.0,
                (rgb & 0xFF) as f64 / 255.0,
                alpha,
            );
            let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(card.size.0, card.size.1));
            let radius = radius.clamp(0.0, card.size.0.min(card.size.1) / 2.0);
            let path = platform::cg::rounded_rect(rect, radius);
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
    let image = match composed {
        Some(image) => image,
        None => {
            // Un texto suelto, dibujado a su tamaño (el de la tarjeta).
            let ctx = bgra_context(wu, hu)?;
            if let Some((block, origin)) = card.texts.first() {
                draw_text(&ctx, block, *origin);
            }
            CGBitmapContextCreateImage(Some(&ctx))?
        }
    };
    let pool = BufferPool::new(wu as u32, hu as u32, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709)?;
    let mut buffer = pool.next_mut()?;
    let color_space = platform::cg::srgb()?;
    buffer.draw_image(&image, &color_space).then(|| buffer.into_shared())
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
            // La palabra no cabe en una línea: se parte en los trozos más largos que
            // caben, buscados por bisección (un enlace o un mensaje de spam de cientos
            // de caracteres no puede costar una medida por carácter en el hilo de
            // composición).
            let chars: Vec<char> = word.chars().collect();
            let piece = |range: std::ops::Range<usize>| chars[range].iter().collect::<String>();
            let mut start = 0;
            while start < chars.len() {
                let (mut lo, mut hi) = (start + 1, chars.len());
                while lo < hi {
                    let mid = (lo + hi).div_ceil(2);
                    if measure(&piece(start..mid)) <= max { lo = mid } else { hi = mid - 1 }
                }
                let text = piece(start..lo);
                start = lo;
                if start < chars.len() {
                    lines.push(text);
                } else {
                    line = text;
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
    let weight = match style.weight {
        CountdownWeight::Regular => NSFontWeightRegular(),
        CountdownWeight::Semibold => NSFontWeightSemibold(),
        CountdownWeight::Bold => NSFontWeightBold(),
        CountdownWeight::Black => NSFontWeightBlack(),
    };
    let design = match style.font {
        CountdownFont::System => return NSFont::monospacedDigitSystemFontOfSize_weight(size, weight),
        CountdownFont::Mono => return NSFont::monospacedSystemFontOfSize_weight(size, weight),
        CountdownFont::Rounded => NSFontDescriptorSystemDesignRounded(),
        CountdownFont::Serif => NSFontDescriptorSystemDesignSerif(),
    };
    let base = NSFont::monospacedDigitSystemFontOfSize_weight(size, weight);
    let Some(descriptor) = base.fontDescriptor().fontDescriptorWithDesign(design) else { return base };
    // Cifras tabulares.
    let descriptor = platform::text::tabular_digits(&descriptor);
    NSFont::fontWithDescriptor_size(&descriptor, size).unwrap_or(base)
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
        objc2::rc::autoreleasepool(|_| {
            let card = chat_card(&chat, &ChatOverlayStyle::default(), 640.0).unwrap();
            let buffer = rasterize_card(&card).unwrap();
            platform::ci::write_png(&buffer, &path).unwrap();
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

    fn ci_text(text: &str, font: &NSFont, rgb: u32) -> Option<Retained<CIImage>> {
        platform::ci::text_image(&attributed(text, font, rgb))
    }

    fn ci_rounded(w: f64, h: f64, rgb: u32, alpha: f64, radius: f64) -> Retained<CIImage> {
        let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h));
        let fill = [
            ((rgb >> 16) & 0xFF) as f64 / 255.0,
            ((rgb >> 8) & 0xFF) as f64 / 255.0,
            (rgb & 0xFF) as f64 / 255.0,
            alpha,
        ];
        platform::ci::rounded_rect(rect, radius.min(w.min(h) / 2.0), fill).unwrap()
    }

    fn moved(image: &CIImage, tx: f64, ty: f64) -> Retained<CIImage> {
        image.translated(tx, ty)
    }

    /// Referencia: la cuenta atrás compuesta con CoreImage.
    fn ci_countdown(text: &str, style: &CountdownStyle) -> Option<Retained<CIImage>> {
        let text_image = ci_text(text, &countdown_font(style), style.rgb)?;
        if !style.background {
            return Some(text_image);
        }
        let extent = text_image.bounds();
        let pad = style.bg_padding.clamp(0.0, 1000.0).round() as f64;
        let (w, h) = (extent.size.width.ceil() + pad * 2.0, extent.size.height.ceil() + pad * 2.0);
        let radius = (style.bg_radius.max(0.0) as f64).min(w.min(h) / 2.0);
        let background = ci_rounded(w, h, style.bg_rgb, style.bg_opacity.clamp(0.0, 1.0) as f64, radius);
        let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h));
        let text = moved(&text_image, pad - extent.origin.x, pad - extent.origin.y);
        Some(text.over(&background).cropped(rect))
    }

    /// Referencia: la tarjeta del chat compuesta con CoreImage.
    fn ci_chat(chat: &ChatHighlight, style: &ChatOverlayStyle, max_width: f32) -> Option<Retained<CIImage>> {
        let size = style.size.clamp(8.0, 400.0) as f64;
        let (pad, gap) = ((size * 0.6).round(), (size * 0.25).round());
        let (name_font, text_font) = (NSFont::boldSystemFontOfSize(size * 0.8), NSFont::systemFontOfSize(size));
        let inner = (max_width as f64 - pad * 2.0).max(size * 4.0);
        let width_of = |text: &str| ci_text(text, &text_font, 0xFFFFFF).map_or(0.0, |i| i.bounds().size.width);
        let mut parts = Vec::new();
        if let Some(name) = ci_text(chat.name.trim(), &name_font, chat.color) {
            parts.push((name, gap));
        }
        for line in wrap_lines(&chat.text, inner, width_of) {
            parts.push((ci_text(&line, &text_font, 0xFFFFFF)?, 0.0));
        }
        let extents: Vec<CGRect> = parts.iter().map(|(image, _)| image.bounds()).collect();
        let content_w = extents.iter().map(|e| e.size.width.ceil()).fold(0.0, f64::max);
        let content_h: f64 = extents.iter().zip(&parts).map(|(e, (_, after))| e.size.height.ceil() + after).sum();
        let (w, h) = ((content_w + pad * 2.0).ceil(), (content_h + pad * 2.0).ceil());
        let mut image = ci_rounded(w, h, 0x0E0F13, 0.85, size * 0.5);
        let mut top = pad;
        for ((part, after), extent) in parts.iter().zip(&extents) {
            let line_h = extent.size.height.ceil();
            image = moved(part, pad - extent.origin.x, h - top - line_h - extent.origin.y).over(&image);
            top += line_h + after;
        }
        Some(image.cropped(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h))))
    }

    fn pixels(buffer: &PixelBuffer) -> Vec<u8> {
        let lock = buffer.lock_read().expect("bloqueo");
        let plane = lock.plane(0).expect("plano");
        let mut out = Vec::with_capacity(buffer.width() * buffer.height() * 4);
        for row in 0..buffer.height() {
            out.extend_from_slice(plane.row(row, buffer.width() * 4));
        }
        out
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
            let mut comp = Compositor::new(MetalResources::prepare().expect("Metal"));
            comp.set_canvas(16, 16);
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

#[cfg(test)]
mod preview_tests {
    use super::*;

    fn nv12_pixels(frame: &PixelBuffer) -> Vec<u8> {
        let mut bytes = Vec::new();
        let lock = frame.lock_read().expect("bloqueo");
        for index in 0..2 {
            let plane = lock.plane(index).expect("plano");
            for row in 0..plane.height {
                bytes.extend_from_slice(plane.row(row, frame.width()));
            }
        }
        bytes
    }

    #[test]
    fn opaque_clear_matches_the_drawn_background() {
        objc2::rc::autoreleasepool(|_| {
            let mut comp = Compositor::new(MetalResources::prepare().expect("Metal"));
            comp.set_canvas(32, 32);
            let mut scene = Scene::new("Fondo");
            scene.sources.push(Source::new("Color", SourceKind::Color { rgb: 0 }, (32, 32)));
            for rgb in [0, 0xffffff, 0x808080, 0xff0000, 0x00ff00, 0x0000ff, 0x1e3a8a, 0x166534] {
                scene.sources[0].kind = SourceKind::Color { rgb };
                let mut layers = comp.compose(&scene, |_| None);
                for target in [Target::Program, Target::Preview(32, 32)] {
                    layers[0].w = 32.0;
                    let clear = nv12_pixels(&comp.render(&layers, target).unwrap());
                    layers[0].w = 30.0;
                    let draw = nv12_pixels(&comp.render(&layers, target).unwrap());
                    for (a, b) in clear.chunks_exact(32).zip(draw.chunks_exact(32)) {
                        assert_eq!(&a[..28], &b[..28], "{rgb:06x} {target:?}");
                    }
                }
            }
        });
    }

    #[test]
    fn batched_transitions_match_separate_submissions() {
        objc2::rc::autoreleasepool(|_| {
            let mut comp = Compositor::new(MetalResources::prepare().expect("Metal"));
            comp.set_canvas(96, 64);
            let mut scene = Scene::new("Fundido");
            scene.sources.push(Source::new("Base", SourceKind::Color { rgb: 0x406020 }, (96, 64)));
            let first = comp.compose(&scene, |_| None);
            scene.sources[0].kind = SourceKind::Color { rgb: 0x3070ff };
            scene.sources[0].set_rect((11.0, 9.0, 51.0, 40.0));
            let second = comp.compose(&scene, |_| None);
            for target in [Target::Program, Target::Preview(64, 40)] {
                let preview = (target == Target::Program).then_some((30, 22));
                for second in [None, Some(second.as_slice())] {
                    let opacity = 0.37;
                    let buffer = comp.render(&first, target).unwrap();
                    let mut layers = vec![comp.full_layer(buffer, if second.is_some() { 1.0 } else { opacity })];
                    if let Some(second) = second {
                        let buffer = comp.render(second, target).unwrap();
                        layers.push(comp.full_layer(buffer, opacity));
                    }
                    let (expected, scaled) = comp.render_frame(&layers, target, preview).unwrap();
                    let (actual, actual_scaled) = comp.render_transition(&first, second, opacity, target, preview).unwrap();
                    assert!(nv12_pixels(&actual) == nv12_pixels(&expected), "target {target:?}, crossfade {}", second.is_some());
                    assert_eq!(actual_scaled.as_ref().map(nv12_pixels), scaled.as_ref().map(nv12_pixels));
                }
            }
        });
    }

    #[test]
    fn program_and_scaled_preview_match_separate_passes() {
        objc2::rc::autoreleasepool(|_| {
            let mut comp = Compositor::new(MetalResources::prepare().expect("Metal"));
            let size = (192, 108);
            comp.set_canvas(size.0, size.1);
            let mut scene = Scene::new("Preview");
            for (i, rgb) in [0xff0000, 0x00ff00, 0x0000ff, 0x7f91a3, 0xffffff].into_iter().enumerate() {
                let mut source = Source::new("Banda", SourceKind::Color { rgb }, size);
                source.set_rect((i as f32 * 35.0, i as f32 * 3.0, 44.0, 89.0));
                scene.sources.push(source);
            }
            let layers = comp.compose(&scene, |_| None);
            let reference = comp.render(&layers, Target::Program).unwrap();
            for size in [(192, 108), (98, 62), (227, 151), (1, 1)] {
                let (program, preview) = comp.render_frame(&layers, Target::Program, Some(size)).unwrap();
                assert_eq!(nv12_pixels(&program), nv12_pixels(&reference));
                let preview = preview.expect("preview en el mismo envío a Metal");
                let expected = comp.render_preview_from_output(&reference, size.0, size.1).unwrap();
                assert_eq!((preview.width(), preview.height()), (expected.width(), expected.height()));
                assert_eq!(nv12_pixels(&preview), nv12_pixels(&expected), "preview {size:?}");
            }
        });
    }
}

#[cfg(test)]
mod image_cache_tests {
    use super::*;
    use crate::config::{Scene, Source};

    fn frame_of(comp: &mut Compositor, scene: &Scene) -> PixelBuffer {
        let layers = comp.compose(scene, |_| None);
        match layers.into_iter().next().map(|l| l.content) {
            Some(LayerContent::Frame(frame)) => frame.buffer().clone(),
            _ => panic!("sin imagen"),
        }
    }

    #[test]
    fn clearing_a_highlight_releases_both_wrapped_cards() {
        objc2::rc::autoreleasepool(|_| {
            let mut comp = Compositor::new(MetalResources::prepare().unwrap());
            let mut scene = Scene::new("Chat");
            scene.sources.push(Source::new("Chat", SourceKind::Chat(Default::default()), (400, 300)));
            let id = scene.sources[0].id;
            let keep = HashMap::from([(id, true)]);
            let chat = ChatHighlight { name: "Midu".into(), color: 0xffffff, text: "Un mensaje de prueba".into() };
            comp.retain_sources(&keep, Some(std::sync::Arc::new(chat)));
            scene.sources[0].w = 400.0;
            let wide = frame_of(&mut comp, &scene);
            scene.sources[0].w = 180.0;
            assert_ne!(frame_of(&mut comp, &scene), wide);
            scene.sources[0].w = 400.0;
            assert_eq!(frame_of(&mut comp, &scene), wide);
            comp.retain_sources(&keep, None);
            assert!(!comp.cache.borrow().contains_key(&id));
            assert!(comp.compose(&scene, |_| None).is_empty());
        });
    }

    #[test]
    fn raster_texture_is_shared_and_released_on_idle() {
        objc2::rc::autoreleasepool(|_| {
            let metal = MetalResources::prepare().unwrap();
            let (mut main, mut vertical) = (Compositor::new(metal.clone()), Compositor::new(metal));
            vertical.share_images(&main);
            let mut scene = Scene::new("Prueba");
            scene.sources.push(Source::new("Texto", SourceKind::Text { text: "GPU".into(), size: 24., rgb: 0xffffff }, (128, 64)));
            let id = scene.sources[0].id;
            let mut texture: Option<Texture> = None;
            for comp in [&mut main, &mut vertical] {
                comp.set_canvas(128, 64);
                let layers = comp.compose(&scene, |_| None);
                comp.render(&layers, Target::Program).unwrap();
                let cache = comp.cache.borrow();
                let raster = cache[&id][0].raster.as_ref().unwrap();
                let current = raster.texture.get().unwrap();
                if let Some(previous) = &texture {
                    assert!(std::ptr::eq(&**current, &**previous));
                }
                texture = Some(current.clone());
            }
            let weak = std::rc::Rc::downgrade(main.cache.borrow()[&id][0].raster.as_ref().unwrap());
            drop(texture);
            main.retain_sources(&HashMap::from([(id, false)]), None);
            assert!(weak.upgrade().is_none());
            assert!(main.native_sizes.contains_key(&id));
            frame_of(&mut main, &scene);
            main.clear_images();
            assert!(vertical.cache.borrow().is_empty());
        });
    }

    /// Los dos lienzos comparten las imágenes rasterizadas; al cambiar la fuente
    /// se rehace y la versión anterior se suelta.
    #[test]
    fn canvases_share_rasterized_images() {
        objc2::rc::autoreleasepool(|_| {
            let metal = MetalResources::prepare().expect("Metal");
            let (mut main, mut vertical) = (Compositor::new(metal.clone()), Compositor::new(metal));
            vertical.share_images(&main);
            let mut scene = Scene::new("Prueba");
            let text = SourceKind::Text { text: "Hola".into(), size: 48.0, rgb: 0xFFFFFF };
            scene.sources.push(Source::new("Texto", text, (1920, 1080)));
            let first = frame_of(&mut main, &scene);
            assert_eq!(frame_of(&mut vertical, &scene), first, "el vertical reutiliza la imagen");
            assert_eq!(frame_of(&mut main, &scene), first);

            scene.sources[0].kind = SourceKind::Text { text: "Adiós".into(), size: 48.0, rgb: 0xFFFFFF };
            let second = frame_of(&mut vertical, &scene);
            assert_ne!(second, first);
            assert_eq!(frame_of(&mut main, &scene), second);
            let id = scene.sources[0].id;
            assert_eq!(main.cache.borrow()[&id].len(), 1, "no se queda la imagen del texto anterior");
        });
    }
}
