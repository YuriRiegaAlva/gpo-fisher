//! Detección HSV de una sola pasada para el minijuego de pesca.
//!
//! **Propósito:** Analizar un `FrameBuffer` de la ROI y detectar en una sola pasada
//! (sin doble captura) la pantalla negra anti-macro, el indicador azul, la zona
//! objetivo blanca y la barra gris oscura excluyendo los bordes estáticos de la pista.
//!
//! **Conexiones:**
//! - Llamado por `state::FishingSession` en cada tick de espera y pesca.
//! - Consumido opcionalmente por `gpo-gui` para dibujar overlays de depuración.
//!
//! **Tipos principales expuestos:** `DetectionResult`, `FrameObservation`, `analyze_frame`.

use crate::config::VisionConfig;
use crate::frame::{rgb_to_hsv, FrameBuffer};

/// Resultado de detección válido cuando el minijuego está activo.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DetectionResult {
    /// Centro vertical (en píxeles relativos a la ROI) de la zona objetivo blanca.
    pub target_y: f32,
    /// Centro vertical (en píxeles relativos a la ROI) de la barra gris oscura.
    pub bar_y: f32,
    /// Altura de la zona objetivo blanca en píxeles.
    pub target_height: f32,
    /// Coordenada X promedio (centroide) del indicador azul dentro de la ROI.
    pub blue_x: u32,
    /// Proporción de píxeles negros en la ROI (`[0.0, 1.0]`).
    pub black_ratio: f32,
    /// Fila superior detectada del borde de la pista.
    pub track_top_y: u32,
    /// Fila inferior detectada del borde de la pista.
    pub track_bottom_y: u32,
}

/// Observación de alto nivel producida por [`analyze_frame`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FrameObservation {
    /// La ROI supera `black_screen_threshold`: posible pantalla anti-macro.
    AntiMacro { black_ratio: f32 },
    /// No se detecta el minijuego completo (aún esperando o ya terminó).
    Idle { black_ratio: f32 },
    /// Todos los elementos del minijuego fueron detectados con éxito.
    Active(DetectionResult),
}

/// Analiza `buf` usando rangos HSV de `cfg` en una sola pasada global.
///
/// Invariante de diseño:
/// 1. Recorre el buffer una única vez para contar píxeles negros y promediar `blue_x`.
/// 2. Evalúa una banda vertical de ancho `band_width_px` (mín. 1) centrada en `blue_x`
///    para resistir anti-aliasing.
/// 3. **Excluye explícitamente** las corridas contiguas de bordes superior e inferior
///    antes de agrupar los píxeles gris oscuro interiores para calcular `bar_y`.
pub fn analyze_frame(buf: &FrameBuffer, cfg: &VisionConfig) -> FrameObservation {
    let w = buf.width;
    let h = buf.height;
    let total_pixels = (w as usize).saturating_mul(h as usize);
    if total_pixels == 0 {
        return FrameObservation::Idle { black_ratio: 0.0 };
    }

    // Pasada 1 (única sobre toda la imagen): conteo de negros + centroide X del azul.
    let mut black_count: usize = 0;
    let mut blue_x_sum: u64 = 0;
    let mut blue_count: u64 = 0;

    for y in 0..h {
        let row_base = (y as usize) * (w as usize) * 4;
        for x in 0..w {
            let idx = row_base + (x as usize) * 4;
            if idx + 2 >= buf.bgra.len() {
                break;
            }
            let hsv = rgb_to_hsv(crate::frame::Rgb {
                b: buf.bgra[idx],
                g: buf.bgra[idx + 1],
                r: buf.bgra[idx + 2],
            });
            if hsv.v <= cfg.black_v_max {
                black_count += 1;
            }
            if cfg.blue.contains(hsv) {
                blue_x_sum += x as u64;
                blue_count += 1;
            }
        }
    }

    let black_ratio = black_count as f32 / total_pixels as f32;
    if black_ratio >= cfg.black_screen_threshold {
        return FrameObservation::AntiMacro { black_ratio };
    }
    if blue_count == 0 {
        return FrameObservation::Idle { black_ratio };
    }

    let blue_x = (blue_x_sum / blue_count) as u32;
    let band_w = cfg.band_width_px.max(1);
    let half = band_w / 2;
    let x_start = blue_x.saturating_sub(half);
    let x_end = blue_x.saturating_add(band_w - half).min(w);
    if x_start >= x_end {
        return FrameObservation::Idle { black_ratio };
    }

    // Clasificar cada fila dentro de la banda vertical centrada en `blue_x`.
    let mut gray_rows = Vec::with_capacity(h as usize);
    let mut white_rows = Vec::with_capacity(h as usize);

    for y in 0..h {
        let mut row_has_gray = false;
        let mut row_has_white = false;
        for x in x_start..x_end {
            if let Some(rgb) = buf.get_rgb(x, y) {
                let hsv = rgb_to_hsv(rgb);
                if cfg.dark_gray.contains(hsv) {
                    row_has_gray = true;
                }
                if cfg.white.contains(hsv) {
                    row_has_white = true;
                }
                if row_has_gray && row_has_white {
                    break;
                }
            }
        }
        gray_rows.push(row_has_gray);
        white_rows.push(row_has_white);
    }

    let Some(track_top_y) = gray_rows.iter().position(|&v| v).map(|v| v as u32) else {
        return FrameObservation::Idle { black_ratio };
    };
    let Some(track_bottom_y) = gray_rows.iter().rposition(|&v| v).map(|v| v as u32) else {
        return FrameObservation::Idle { black_ratio };
    };
    if track_top_y >= track_bottom_y {
        return FrameObservation::Idle { black_ratio };
    }

    // Invariante: avanzar más allá de la corrida contigua superior del borde y
    // retroceder antes de la corrida contigua inferior del borde para que los
    // bordes estáticos de la pista NUNCA contaminen el clustering de `bar_y`.
    let mut interior_start = track_top_y as usize;
    while interior_start <= track_bottom_y as usize && gray_rows[interior_start] {
        interior_start += 1;
    }
    let mut interior_end = track_bottom_y as usize;
    while interior_end >= interior_start && gray_rows[interior_end] {
        if interior_end == 0 {
            break;
        }
        interior_end -= 1;
    }
    if interior_start > interior_end {
        return FrameObservation::Idle { black_ratio };
    }

    // Buscar zona objetivo blanca dentro de la pista (excluyendo bordes).
    let mut top_white: Option<u32> = None;
    let mut bottom_white: Option<u32> = None;
    for (y, &is_white) in white_rows
        .iter()
        .enumerate()
        .take(interior_end + 1)
        .skip(interior_start)
    {
        if is_white {
            if top_white.is_none() {
                top_white = Some(y as u32);
            }
            bottom_white = Some(y as u32);
        }
    }
    let (Some(white_top), Some(white_bottom)) = (top_white, bottom_white) else {
        return FrameObservation::Idle { black_ratio };
    };

    let target_height = (white_bottom - white_top + 1) as f32;
    let target_y = (white_top as f32 + white_bottom as f32) * 0.5;

    // Agrupar filas gris oscuro estrictamente interiores con tolerancia de hueco.
    let gap_tolerance = (target_height * cfg.gap_tolerance_mult).max(1.0) as usize;
    let mut best_start = 0usize;
    let mut best_end = 0usize;
    let mut best_len = 0usize;

    let mut cur_start: Option<usize> = None;
    let mut cur_last = 0usize;
    let mut cur_len = 0usize;

    for (y, &is_gray) in gray_rows
        .iter()
        .enumerate()
        .take(interior_end + 1)
        .skip(interior_start)
    {
        if !is_gray {
            continue;
        }
        match cur_start {
            None => {
                cur_start = Some(y);
                cur_last = y;
                cur_len = 1;
            }
            Some(s) => {
                if y - cur_last <= gap_tolerance {
                    cur_last = y;
                    cur_len += 1;
                } else {
                    if cur_len > best_len {
                        best_len = cur_len;
                        best_start = s;
                        best_end = cur_last;
                    }
                    cur_start = Some(y);
                    cur_last = y;
                    cur_len = 1;
                }
            }
        }
    }
    if let Some(s) = cur_start {
        if cur_len > best_len {
            best_len = cur_len;
            best_start = s;
            best_end = cur_last;
        }
    }

    if best_len == 0 {
        return FrameObservation::Idle { black_ratio };
    }

    let bar_y = (best_start as f32 + best_end as f32) * 0.5;

    FrameObservation::Active(DetectionResult {
        target_y,
        bar_y,
        target_height,
        blue_x,
        black_ratio,
        track_top_y,
        track_bottom_y,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn fill_bg(buf: &mut FrameBuffer, r: u8, g: u8, b: u8) {
        for y in 0..buf.height {
            for x in 0..buf.width {
                buf.set_rgba(x, y, r, g, b, 255);
            }
        }
    }

    fn build_minigame_frame(shift: i16) -> FrameBuffer {
        let clamp = |v: i16| v.clamp(0, 255) as u8;
        let mut buf = FrameBuffer::new_empty();
        buf.resize_for(80, 200);
        // Fondo neutro para no disparar anti-macro.
        fill_bg(&mut buf, 100, 120, 140);

        // Indicador azul en x=38..=42
        for y in 40..46 {
            for x in 38..=42 {
                buf.set_rgba(
                    x,
                    y,
                    clamp(85 + shift),
                    clamp(170 + shift),
                    clamp(255 + shift),
                    255,
                );
            }
        }

        let gray = (
            clamp(25 + shift),
            clamp(25 + shift),
            clamp(25 + shift),
        );
        // Bordes estáticos superior (y=10..=14) e inferior (y=185..=189).
        for x in 35..=45 {
            for y in 10..=14 {
                buf.set_rgba(x, y, gray.0, gray.1, gray.2, 255);
            }
            for y in 185..=189 {
                buf.set_rgba(x, y, gray.0, gray.1, gray.2, 255);
            }
        }

        // Zona objetivo blanca en y=70..=79 (target_y = 74.5).
        let white = clamp(255 + shift);
        for x in 36..=44 {
            for y in 70..=79 {
                buf.set_rgba(x, y, white, white, white, 255);
            }
        }

        // Barra gris oscura interior en y=110..=119 (bar_y = 114.5).
        for x in 36..=44 {
            for y in 110..=119 {
                buf.set_rgba(x, y, gray.0, gray.1, gray.2, 255);
            }
        }
        buf
    }

    #[test]
    fn detects_legacy_exact_rgb_and_lighting_shift() {
        let cfg = Config::optimized_defaults().vision;

        for shift in [0i16, -20, 20, 24] {
            let buf = build_minigame_frame(shift);
            match analyze_frame(&buf, &cfg) {
                FrameObservation::Active(det) => {
                    assert!((det.target_y - 74.5).abs() < 0.6, "shift={shift} target={}", det.target_y);
                    assert!((det.bar_y - 114.5).abs() < 0.6, "shift={shift} bar={}", det.bar_y);
                    assert!((det.target_height - 10.0).abs() < 0.6);
                    assert_eq!(det.blue_x, 40);
                }
                other => panic!("Esperaba Active para shift={shift}, obtuvo {other:?}"),
            }
        }
    }

    #[test]
    fn excludes_static_track_borders_from_bar_clustering() {
        let cfg = Config::optimized_defaults().vision;
        let mut buf = FrameBuffer::new_empty();
        buf.resize_for(80, 200);
        fill_bg(&mut buf, 100, 120, 140);

        // Indicador azul centrado en x=40.
        for x in 39..=41 {
            buf.set_rgba(x, 30, 85, 170, 255, 255);
        }
        // Bordes superior e inferior MUY gruesos (más grandes que la barra real).
        for x in 36..=44 {
            for y in 0..25 {
                buf.set_rgba(x, y, 25, 25, 25, 255);
            }
            for y in 175..200 {
                buf.set_rgba(x, y, 25, 25, 25, 255);
            }
            // Blanco en y=60..=65
            for y in 60..=65 {
                buf.set_rgba(x, y, 255, 255, 255, 255);
            }
            // Barra interior pequeña en y=120..=124 (centro = 122.0)
            for y in 120..=124 {
                buf.set_rgba(x, y, 25, 25, 25, 255);
            }
        }

        match analyze_frame(&buf, &cfg) {
            FrameObservation::Active(det) => {
                // Si los bordes no se hubieran excluido, bar_y habría saltado a ~12 o ~187.
                assert!((det.bar_y - 122.0).abs() < 0.6, "bar_y contaminada: {}", det.bar_y);
            }
            other => panic!("Esperaba Active, obtuvo {other:?}"),
        }
    }

    #[test]
    fn detects_anti_macro_black_screen() {
        let cfg = Config::optimized_defaults().vision;
        let mut buf = FrameBuffer::new_empty();
        buf.resize_for(40, 40);
        fill_bg(&mut buf, 0, 0, 0);
        match analyze_frame(&buf, &cfg) {
            FrameObservation::AntiMacro { black_ratio } => {
                assert!(black_ratio > 0.99);
            }
            other => panic!("Esperaba AntiMacro, obtuvo {other:?}"),
        }
    }
}
