//! Exportación de imágenes PNG desde `PixelBuffer` (BGRA o NV12) en Linux.

use crate::cv::{ColorMatrix, PIXEL_FORMAT_BGRA, PIXEL_FORMAT_NV12_FULL, PIXEL_FORMAT_NV12_VIDEO, PixelBuffer};
use image::{ImageBuffer, Rgba};

/// Guarda un `PixelBuffer` como archivo PNG en `path`.
pub fn write_png(frame: &PixelBuffer, path: &str) -> Result<(), String> {
    let w = frame.width();
    let h = frame.height();
    if w == 0 || h == 0 {
        return Err("buffer vacío".into());
    }
    let rgba = to_rgba(frame).ok_or_else(|| "no se pudo leer el buffer de píxeles".to_string())?;
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_raw(w as u32, h as u32, rgba).ok_or_else(|| "dimensiones de imagen inválidas".to_string())?;
    img.save(path).map_err(|e| format!("error al escribir PNG: {e}"))
}

/// Convierte un `PixelBuffer` (BGRA o NV12) a RGBA8 recto contiguo (`w * h * 4`).
pub fn to_rgba(frame: &PixelBuffer) -> Option<Vec<u8>> {
    let w = frame.width();
    let h = frame.height();
    let lock = frame.lock_read()?;
    let mut out = vec![0u8; w.checked_mul(h)?.checked_mul(4)?];
    match frame.pixel_format() {
        PIXEL_FORMAT_BGRA => {
            let p = lock.plane(0)?;
            for y in 0..h {
                let src = p.row(y, w * 4);
                let dst = &mut out[y * w * 4..(y + 1) * w * 4];
                for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
            }
            Some(out)
        }
        fmt @ (PIXEL_FORMAT_NV12_VIDEO | PIXEL_FORMAT_NV12_FULL) => {
            let yp = lock.plane(0)?;
            let uvp = lock.plane(1)?;
            let video_range = fmt == PIXEL_FORMAT_NV12_VIDEO;
            let bt709 = frame.color_matrix() == ColorMatrix::Bt709;
            let (y_off, y_scale, c_scale) =
                if video_range { (16.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0) } else { (0.0, 1.0, 1.0) };
            for y in 0..h {
                let y_row = yp.row(y, w);
                let uv_row = uvp.row(y / 2, w.div_ceil(2) * 2);
                let dst = &mut out[y * w * 4..(y + 1) * w * 4];
                for x in 0..w {
                    let yv = (f32::from(y_row[x]) / 255.0 - y_off) * y_scale;
                    let ux = (x / 2) * 2;
                    let cb = (f32::from(*uv_row.get(ux).unwrap_or(&128)) / 255.0 - 0.5) * c_scale;
                    let cr = (f32::from(*uv_row.get(ux + 1).unwrap_or(&128)) / 255.0 - 0.5) * c_scale;
                    let (r, g, b) = if bt709 {
                        (yv + 1.5748 * cr, yv - 0.1873 * cb - 0.4681 * cr, yv + 1.8556 * cb)
                    } else {
                        (yv + 1.402 * cr, yv - 0.344136 * cb - 0.714136 * cr, yv + 1.772 * cb)
                    };
                    let di = x * 4;
                    dst[di] = (r.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    dst[di + 1] = (g.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    dst[di + 2] = (b.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    dst[di + 3] = 255;
                }
            }
            Some(out)
        }
        _ => None,
    }
}
