//! Tipos geométricos, conversión de color RGB/HSV y buffer de imagen reutilizable.
//!
//! **Propósito:** Representar coordenadas normalizadas `[0.0, 1.0]` independientes de
//! la resolución, convertir píxeles RGB a HSV y almacenar frames BGRA sin asignaciones
//! de memoria por frame.
//!
//! **Conexiones:**
//! - Consumido por `vision`, `config` y `state` dentro de `gpo-core`.
//! - Usado por `gpo-platform` como destino de `capture_roi`/`capture_full`.
//! - Usado por `gpo-gui` para renderizar snapshots y overlays de calibración.
//!
//! **Tipos principales expuestos:** `Rect`, `NormRect`, `NormPoint`, `CaptureInfo`,
//! `Rgb`, `Hsv`, `HsvRange`, `FrameBuffer`, `rgb_to_hsv`.

/// Rectángulo en píxeles de pantalla.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// Rectángulo normalizado en `[0.0, 1.0]` independiente de la resolución.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormRect {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
}

impl NormRect {
    /// Valida que todas las coordenadas sean finitas, estén en `[0.0, 1.0]` y
    /// tengan área positiva (`x1 < x2`, `y1 < y2`).
    pub fn is_valid(&self) -> bool {
        let vals = [self.x1, self.y1, self.x2, self.y2];
        vals.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v))
            && self.x1 < self.x2
            && self.y1 < self.y2
    }

    /// Convierte el rectángulo normalizado a píxeles para una pantalla `w × h`.
    pub fn to_px(&self, screen_w: u32, screen_h: u32) -> Rect {
        let sw = screen_w as f32;
        let sh = screen_h as f32;
        let x1 = (self.x1.clamp(0.0, 1.0) * sw).round() as i32;
        let y1 = (self.y1.clamp(0.0, 1.0) * sh).round() as i32;
        let x2 = (self.x2.clamp(0.0, 1.0) * sw).round() as i32;
        let y2 = (self.y2.clamp(0.0, 1.0) * sh).round() as i32;
        let w = (x2 - x1).max(1) as u32;
        let h = (y2 - y1).max(1) as u32;
        Rect { x: x1, y: y1, w, h }
    }

    /// Crea un rectángulo normalizado a partir de un [`Rect`] en píxeles.
    pub fn from_px(rect: Rect, screen_w: u32, screen_h: u32) -> Self {
        let sw = screen_w.max(1) as f32;
        let sh = screen_h.max(1) as f32;
        Self {
            x1: (rect.x as f32 / sw).clamp(0.0, 1.0),
            y1: (rect.y as f32 / sh).clamp(0.0, 1.0),
            x2: ((rect.x + rect.w as i32) as f32 / sw).clamp(0.0, 1.0),
            y2: ((rect.y + rect.h as i32) as f32 / sh).clamp(0.0, 1.0),
        }
    }
}

/// Punto normalizado en `[0.0, 1.0]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormPoint {
    pub x: f32,
    pub y: f32,
}

impl NormPoint {
    /// Valida que ambas coordenadas sean finitas y estén en `[0.0, 1.0]`.
    pub fn is_valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && (0.0..=1.0).contains(&self.x)
            && (0.0..=1.0).contains(&self.y)
    }

    /// Convierte el punto normalizado a coordenadas de píxel `(x, y)`.
    pub fn to_px(&self, screen_w: u32, screen_h: u32) -> (i32, i32) {
        let x = (self.x.clamp(0.0, 1.0) * screen_w as f32).round() as i32;
        let y = (self.y.clamp(0.0, 1.0) * screen_h as f32).round() as i32;
        (x, y)
    }

    /// Construye un punto normalizado desde coordenadas en píxeles.
    pub fn from_px(x: i32, y: i32, screen_w: u32, screen_h: u32) -> Self {
        let sw = screen_w.max(1) as f32;
        let sh = screen_h.max(1) as f32;
        Self {
            x: (x as f32 / sw).clamp(0.0, 1.0),
            y: (y as f32 / sh).clamp(0.0, 1.0),
        }
    }
}

/// Metadatos del monitor o fuente de captura activa.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureInfo {
    pub screen_w: u32,
    pub screen_h: u32,
    pub scale_factor: f32,
}

/// Color RGB de 8 bits por canal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// Color HSV con `h` en `[0.0, 360.0]`, `s` en `[0.0, 1.0]` y `v` en `[0.0, 1.0]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hsv {
    pub h: f32,
    pub s: f32,
    pub v: f32,
}

/// Rango de color HSV. Si `h_min > h_max` se interpreta como rango envolvente
/// (cruzando `360° -> 0°`, útil para rojos).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HsvRange {
    pub h_min: f32,
    pub h_max: f32,
    pub s_min: f32,
    pub s_max: f32,
    pub v_min: f32,
    pub v_max: f32,
}

impl HsvRange {
    /// Indica si el color `hsv` cae dentro del rango configurado.
    #[inline]
    pub fn contains(&self, hsv: Hsv) -> bool {
        let h_ok = if self.h_min <= self.h_max {
            hsv.h >= self.h_min && hsv.h <= self.h_max
        } else {
            // Rango envolvente: p.ej. 350°..=15°
            hsv.h >= self.h_min || hsv.h <= self.h_max
        };
        h_ok && hsv.s >= self.s_min
            && hsv.s <= self.s_max
            && hsv.v >= self.v_min
            && hsv.v <= self.v_max
    }

    /// Comprueba si todos los límites son finitos y coherentes.
    pub fn is_valid(&self) -> bool {
        let all_finite = [
            self.h_min, self.h_max, self.s_min, self.s_max, self.v_min, self.v_max,
        ]
        .iter()
        .all(|v| v.is_finite());
        all_finite
            && (0.0..=360.0).contains(&self.h_min)
            && (0.0..=360.0).contains(&self.h_max)
            && (0.0..=1.0).contains(&self.s_min)
            && (0.0..=1.0).contains(&self.s_max)
            && self.s_min <= self.s_max
            && (0.0..=1.0).contains(&self.v_min)
            && (0.0..=1.0).contains(&self.v_max)
            && self.v_min <= self.v_max
    }
}

/// Convierte un color [`Rgb`] (0..=255) a [`Hsv`] (`h` en `[0, 360)`, `s/v` en `[0, 1]`).
#[inline]
pub fn rgb_to_hsv(rgb: Rgb) -> Hsv {
    let r = rgb.r as f32 / 255.0;
    let g = rgb.g as f32 / 255.0;
    let b = rgb.b as f32 / 255.0;

    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;

    let h = if delta <= f32::EPSILON {
        0.0
    } else if (max - r).abs() <= f32::EPSILON {
        60.0 * (((g - b) / delta).rem_euclid(6.0))
    } else if (max - g).abs() <= f32::EPSILON {
        60.0 * (((b - r) / delta) + 2.0)
    } else {
        60.0 * (((r - g) / delta) + 4.0)
    };

    let s = if max <= f32::EPSILON { 0.0 } else { delta / max };
    Hsv { h, s, v: max }
}

/// Buffer reutilizable en formato **BGRA** (4 bytes por píxel).
///
/// Evita asignaciones en el heap en cada iteración de captura llamando a
/// [`FrameBuffer::resize_for`], que reutiliza la capacidad del `Vec<u8>`.
#[derive(Debug, Clone, Default)]
pub struct FrameBuffer {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl FrameBuffer {
    /// Crea un buffer vacío sin reservar memoria.
    pub fn new_empty() -> Self {
        Self {
            width: 0,
            height: 0,
            bgra: Vec::new(),
        }
    }

    /// Ajusta dimensiones y longitud del buffer reutilizando la capacidad existente.
    pub fn resize_for(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        let needed = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        if self.bgra.len() != needed {
            self.bgra.resize(needed, 0);
        }
    }

    /// Obtiene el color RGB en `(x, y)` o `None` si está fuera de límites.
    #[inline]
    pub fn get_rgb(&self, x: u32, y: u32) -> Option<Rgb> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        if idx + 2 >= self.bgra.len() {
            return None;
        }
        Some(Rgb {
            b: self.bgra[idx],
            g: self.bgra[idx + 1],
            r: self.bgra[idx + 2],
        })
    }

    /// Escribe un píxel RGBA (almacenado internamente en orden BGRA).
    #[inline]
    pub fn set_rgba(&mut self, x: u32, y: u32, r: u8, g: u8, b: u8, a: u8) {
        if x >= self.width || y >= self.height {
            return;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        if idx + 3 >= self.bgra.len() {
            return;
        }
        self.bgra[idx] = b;
        self.bgra[idx + 1] = g;
        self.bgra[idx + 2] = r;
        self.bgra[idx + 3] = a;
    }

    /// Recorta la subregión `roi` hacia `out` reutilizando la capacidad de `out`.
    pub fn crop_into(&self, roi: Rect, out: &mut FrameBuffer) {
        let start_x = roi.x.max(0) as u32;
        let start_y = roi.y.max(0) as u32;
        let end_x = start_x.saturating_add(roi.w).min(self.width);
        let end_y = start_y.saturating_add(roi.h).min(self.height);

        if end_x <= start_x || end_y <= start_y {
            out.resize_for(0, 0);
            return;
        }

        let out_w = end_x - start_x;
        let out_h = end_y - start_y;
        out.resize_for(out_w, out_h);

        let src_stride = (self.width as usize) * 4;
        let row_bytes = (out_w as usize) * 4;
        for row in 0..out_h as usize {
            let src_start = ((start_y as usize) + row) * src_stride + (start_x as usize) * 4;
            let dst_start = row * row_bytes;
            out.bgra[dst_start..dst_start + row_bytes]
                .copy_from_slice(&self.bgra[src_start..src_start + row_bytes]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_conversions_roundtrip() {
        let r = NormRect {
            x1: 0.5,
            y1: 0.25,
            x2: 0.75,
            y2: 0.75,
        };
        assert!(r.is_valid());
        let px = r.to_px(1000, 1000);
        assert_eq!(
            px,
            Rect {
                x: 500,
                y: 250,
                w: 250,
                h: 500
            }
        );
        let back = NormRect::from_px(px, 1000, 1000);
        assert!((back.x1 - 0.5).abs() < 1e-4);
        assert!((back.y2 - 0.75).abs() < 1e-4);
    }

    #[test]
    fn rgb_to_hsv_known_colors() {
        let blue = rgb_to_hsv(Rgb {
            r: 85,
            g: 170,
            b: 255,
        });
        assert!((blue.h - 210.0).abs() < 0.5);
        assert!((blue.s - (170.0 / 255.0)).abs() < 0.01);
        assert!((blue.v - 1.0).abs() < 0.01);

        let white = rgb_to_hsv(Rgb {
            r: 255,
            g: 255,
            b: 255,
        });
        assert!(white.s < 1e-4);
        assert!((white.v - 1.0).abs() < 1e-4);
    }

    #[test]
    fn frame_buffer_reuses_capacity_and_crops() {
        let mut buf = FrameBuffer::new_empty();
        buf.resize_for(10, 10);
        let cap = buf.bgra.capacity();
        buf.resize_for(8, 8);
        assert!(buf.bgra.capacity() >= cap);
        buf.set_rgba(3, 4, 85, 170, 255, 255);
        assert_eq!(
            buf.get_rgb(3, 4),
            Some(Rgb {
                r: 85,
                g: 170,
                b: 255
            })
        );

        let mut cropped = FrameBuffer::new_empty();
        buf.crop_into(
            Rect {
                x: 2,
                y: 3,
                w: 3,
                h: 3,
            },
            &mut cropped,
        );
        assert_eq!(cropped.width, 3);
        assert_eq!(cropped.height, 3);
        assert_eq!(
            cropped.get_rgb(1, 1),
            Some(Rgb {
                r: 85,
                g: 170,
                b: 255
            })
        );
    }
}
