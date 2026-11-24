//! Metal: descriptores y comandos de render con índices y tamaños comprobados.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPassColorAttachmentDescriptor,
    MTLRenderPassDescriptor, MTLRenderPipelineColorAttachmentDescriptor, MTLRenderPipelineDescriptor,
    MTLSamplerState, MTLTexture, MTLTextureDescriptor,
};
use std::ffi::c_void;
use std::ptr::NonNull;

/// Índices de buffer, textura y sampler admitidos por Metal en cada etapa.
const MAX_BUFFER_INDEX: usize = 31;
const MAX_TEXTURE_INDEX: usize = 128;
const MAX_SAMPLER_INDEX: usize = 16;
/// Tamaño máximo de `setVertexBytes`/`setFragmentBytes`.
const MAX_INLINE_BYTES: usize = 4096;

/// Primer adjunto de color de un pipeline.
pub fn pipeline_color_attachment(
    descriptor: &MTLRenderPipelineDescriptor,
) -> Retained<MTLRenderPipelineColorAttachmentDescriptor> {
    // SAFETY: el índice 0 siempre existe (hay 8 adjuntos de color).
    unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
}

/// Primer adjunto de color de un pase de render.
pub fn pass_color_attachment(descriptor: &MTLRenderPassDescriptor) -> Retained<MTLRenderPassColorAttachmentDescriptor> {
    // SAFETY: el índice 0 siempre existe (hay 8 adjuntos de color).
    unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
}

/// Descriptor de textura 2D sin mipmaps.
pub fn texture_2d_descriptor(format: MTLPixelFormat, width: usize, height: usize) -> Retained<MTLTextureDescriptor> {
    // SAFETY: crea un descriptor nuevo; Metal valida el tamaño al crear la textura.
    unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(format, width, height, false) }
}

/// Comandos de render seguros.
pub trait RenderEncoderExt {
    fn set_fragment_sampler(&self, sampler: &ProtocolObject<dyn MTLSamplerState>, index: usize);
    /// Copia `value` (≤ 4 KB) al buffer `index` del vertex shader.
    fn set_vertex_value<T: Copy>(&self, value: &T, index: usize);
    /// Copia `value` (≤ 4 KB) al buffer `index` del fragment shader.
    fn set_fragment_value<T: Copy>(&self, value: &T, index: usize);
    fn set_fragment_texture(&self, texture: Option<&ProtocolObject<dyn MTLTexture>>, index: usize);
    /// Dibuja `count` vértices como triángulos. Los vértices los genera el
    /// shader del pipeline: `count` debe corresponder con lo que espera.
    fn draw_triangles(&self, start: usize, count: usize);
}

fn bytes<T: Copy>(value: &T) -> (NonNull<c_void>, usize) {
    let size = size_of::<T>();
    assert!(size > 0 && size <= MAX_INLINE_BYTES, "Metal: {size} bytes en línea");
    (NonNull::from(value).cast(), size)
}

impl RenderEncoderExt for ProtocolObject<dyn MTLRenderCommandEncoder> {
    fn set_fragment_sampler(&self, sampler: &ProtocolObject<dyn MTLSamplerState>, index: usize) {
        assert!(index < MAX_SAMPLER_INDEX);
        // SAFETY: sampler válido e índice dentro del rango de Metal.
        unsafe { self.setFragmentSamplerState_atIndex(Some(sampler), index) };
    }

    fn set_vertex_value<T: Copy>(&self, value: &T, index: usize) {
        assert!(index < MAX_BUFFER_INDEX);
        let (ptr, size) = bytes(value);
        // SAFETY: `ptr` apunta a `size` bytes legibles (≤ 4 KB) que Metal copia
        // durante la llamada; índice dentro del rango.
        unsafe { self.setVertexBytes_length_atIndex(ptr, size, index) };
    }

    fn set_fragment_value<T: Copy>(&self, value: &T, index: usize) {
        assert!(index < MAX_BUFFER_INDEX);
        let (ptr, size) = bytes(value);
        // SAFETY: ver `set_vertex_value`.
        unsafe { self.setFragmentBytes_length_atIndex(ptr, size, index) };
    }

    fn set_fragment_texture(&self, texture: Option<&ProtocolObject<dyn MTLTexture>>, index: usize) {
        assert!(index < MAX_TEXTURE_INDEX);
        // SAFETY: textura válida (o ninguna) e índice dentro del rango.
        unsafe { self.setFragmentTexture_atIndex(texture, index) };
    }

    fn draw_triangles(&self, start: usize, count: usize) {
        // SAFETY: sólo encola trabajo para la GPU y no toca memoria de la CPU. Un
        // `count` que no case con el shader daría vértices erróneos en la GPU,
        // cuyo acceso a memoria limita su propia MMU a los recursos del proceso.
        unsafe { self.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, start, count) };
    }
}
