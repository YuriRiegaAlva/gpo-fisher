//! Detección HSV de una sola captura con búsqueda columnar acotada por bordes.
//!
//! **Propósito:** Analizar un `FrameBuffer` de la ROI y detectar sin doble captura
//! la pantalla negra anti-macro, el indicador azul de la barra de pesca (inmune al
//! agua del océano), la zona objetivo blanca y la barra gris oscura del jugador.
//!
//! **Conexiones:**
//! - Llamado por `state::FishingSession` en cada tick de espera y pesca.
//! - Consumido por `gpo-gui` para dibujar overlays (`blue_x`, `target_y`, `bar_y`,
//!   `track_top_y`, `track_bottom_y`) y el motivo de rechazo ([`RejectReason`]).
//!
//! **Tipos principales expuestos:** `DetectionResult`, `RejectReason`,
//! `FrameObservation`, `analyze_frame`.

use crate::config::VisionConfig;
use crate::frame::{rgb_to_hsv, FrameBuffer, Rgb};

/// Motivo por el cual [`analyze_frame`] no detectó el minijuego completo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// No se halló ninguna columna azul vertical acotada por bordes oscuros.
    NoBlue,
    /// Se halló la columna azul, pero no se detectaron bordes superior/inferior de pista.
    NoTrack,
    /// Se halló la pista, pero falta la línea/zona objetivo blanca.
    NoWhite,
    /// Se halló pista y blanco, pero falta la barra gris oscura del jugador.
    NoBar,
}

impl RejectReason {
    /// Etiqueta corta en español lista para mostrar en la vista previa de `gpo-gui`.
    pub fn as_label(self) -> &'static str {
        match self {
            Self::NoBlue => "SIN AZUL",
            Self::NoTrack => "SIN PISTA",
            Self::NoWhite => "SIN BLANCO",
            Self::NoBar => "SIN BARRA",
        }
    }
}

/// Resultado de detección válido cuando el minijuego está activo.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DetectionResult {
    /// Centro vertical (en píxeles relativos a la ROI) de la zona objetivo blanca.
    pub target_y: f32,
    /// Centro vertical (en píxeles relativos a la ROI) de la barra gris oscura.
    pub bar_y: f32,
    /// Altura de la zona objetivo blanca en píxeles.
    pub target_height: f32,
    /// Coordenada X seleccionada (columna de la barra azul acotada) dentro de la ROI.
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
    /// No se detecta el minijuego completo (incluye diagnóstico y `blue_x` si existió).
    Idle {
        black_ratio: f32,
        blue_x: Option<u32>,
        reason: RejectReason,
    },
    /// Todos los elementos del minijuego fueron detectados con éxito.
    Active(DetectionResult),
}

/// Analiza `buf` usando rangos HSV de `cfg` en una única lectura de la ROI.
///
/// Invariantes clave:
/// 1. El agua del océano puede compartir tono azul con la barra `HOLD CLICK`. Por eso,
///    en vez de promediar `x` globalmente, se busca la columna con la corrida vertical
///    azul más larga (huecos `<= 4 px`) **acotada por bordes `dark_gray`**.
/// 2. El recorte de bordes superior/inferior se limita a `max_border_px` (y ~3% de la
///    altura de pista) para no descartar la barra del jugador cuando descansa en un extremo.
pub fn analyze_frame(buf: &FrameBuffer, cfg: &VisionConfig) -> FrameObservation {
    let w = buf.width;
    let h = buf.height;
    let total_pixels = (w as usize).saturating_mul(h as usize);
    if total_pixels == 0 {
        return FrameObservation::Idle {
            black_ratio: 0.0,
            blue_x: None,
            reason: RejectReason::NoBlue,
        };
    }

    // Pasada única en RAM: conteo de negros + clasificación booleana azul/gris por píxel.
    let mut black_count: usize = 0;
    let mut blue_mask = vec![false; total_pixels];
    let mut gray_mask = vec![false; total_pixels];

    let w_us = w as usize;
    let h_us = h as usize;
    for y in 0..h_us {
        let row_base = y * w_us;
        let byte_base = row_base * 4;
        for x in 0..w_us {
            let idx = byte_base + x * 4;
            if idx + 2 >= buf.bgra.len() {
                break;
            }
            let hsv = rgb_to_hsv(Rgb {
                b: buf.bgra[idx],
                g: buf.bgra[idx + 1],
                r: buf.bgra[idx + 2],
            });
            if hsv.v <= cfg.black_v_max {
                black_count += 1;
            }
            let cell = row_base + x;
            if cfg.blue.contains(hsv) {
                blue_mask[cell] = true;
            }
            if cfg.dark_gray.contains(hsv) {
                gray_mask[cell] = true;
            }
        }
    }

    let black_ratio = black_count as f32 / total_pixels as f32;
    if black_ratio >= cfg.black_screen_threshold {
        return FrameObservation::AntiMacro { black_ratio };
    }

    let Some(blue_x) = find_bordered_blue_column(&blue_mask, &gray_mask, w_us, h_us) else {
        return FrameObservation::Idle {
            black_ratio,
            blue_x: None,
            reason: RejectReason::NoBlue,
        };
    };

    let band_w = cfg.band_width_px.max(1);
    let half = band_w / 2;
    let x_start = blue_x.saturating_sub(half);
    let x_end = blue_x.saturating_add(band_w - half).min(w);
    if x_start >= x_end {
        return FrameObservation::Idle {
            black_ratio,
            blue_x: Some(blue_x),
            reason: RejectReason::NoTrack,
        };
    }

    // Clasificar cada fila dentro de la banda vertical centrada en `blue_x`.
    let mut gray_rows = Vec::with_capacity(h_us);
    let mut white_rows = Vec::with_capacity(h_us);

    for y in 0..h_us {
        let mut row_has_gray = false;
        let mut row_has_white = false;
        let row_base = y * w_us;
        for x in x_start..x_end {
            if gray_mask[row_base + x as usize] {
                row_has_gray = true;
            }
            if !row_has_white {
                if let Some(rgb) = buf.get_rgb(x, y as u32) {
                    if cfg.white.contains(rgb_to_hsv(rgb)) {
                        row_has_white = true;
                    }
                }
            }
            if row_has_gray && row_has_white {
                break;
            }
        }
        gray_rows.push(row_has_gray);
        white_rows.push(row_has_white);
    }

    let Some(track_top_y) = gray_rows.iter().position(|&v| v).map(|v| v as u32) else {
        return FrameObservation::Idle {
            black_ratio,
            blue_x: Some(blue_x),
            reason: RejectReason::NoTrack,
        };
    };
    let Some(track_bottom_y) = gray_rows.iter().rposition(|&v| v).map(|v| v as u32) else {
        return FrameObservation::Idle {
            black_ratio,
            blue_x: Some(blue_x),
            reason: RejectReason::NoTrack,
        };
    };
    if track_top_y >= track_bottom_y {
        return FrameObservation::Idle {
            black_ratio,
            blue_x: Some(blue_x),
            reason: RejectReason::NoTrack,
        };
    }

    let track_h = track_bottom_y - track_top_y + 1;
    // Invariante: recortar bordes superior/inferior de forma ACOTADA para no eliminar
    // la barra deslizante del jugador cuando descansa pegada a un extremo de la pista.
    let max_strip = if track_h >= 12 {
        cfg.max_border_px
            .min(((track_h as f32) * 0.03).round() as u32)
            .max(2) as usize
    } else {
        0
    };

    let mut interior_start = track_top_y as usize;
    let top_limit = (track_top_y as usize + max_strip).min(track_bottom_y as usize);
    while interior_start < top_limit && gray_rows[interior_start] {
        interior_start += 1;
    }

    let mut interior_end = track_bottom_y as usize;
    let bottom_limit = (track_bottom_y as usize)
        .saturating_sub(max_strip)
        .max(interior_start);
    while interior_end > bottom_limit && gray_rows[interior_end] {
        interior_end -= 1;
    }

    if interior_start > interior_end {
        return FrameObservation::Idle {
            black_ratio,
            blue_x: Some(blue_x),
            reason: RejectReason::NoTrack,
        };
    }

    // Buscar zona objetivo blanca dentro de la pista (excluyendo bordes acotados).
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
        return FrameObservation::Idle {
            black_ratio,
            blue_x: Some(blue_x),
            reason: RejectReason::NoWhite,
        };
    };

    let target_height = (white_bottom - white_top + 1) as f32;
    let target_y = (white_top as f32 + white_bottom as f32) * 0.5;

    // Agrupar filas gris oscuro interiores con tolerancia de hueco.
    let gap_tolerance = (target_height * cfg.gap_tolerance_mult).max(1.0) as usize;
    let mut bar_cluster = find_largest_gray_cluster(
        &gray_rows,
        interior_start,
        interior_end,
        gap_tolerance,
    );

    // Respaldo: si tras el recorte estricto no quedó grupo, buscar dentro de
    // `[track_top_y + 2 ..= track_bottom_y - 2]` (barra pegada a un extremo).
    if bar_cluster.is_none() && track_h >= 6 {
        let fb_start = (track_top_y + 2) as usize;
        let fb_end = (track_bottom_y - 2) as usize;
        if fb_start <= fb_end {
            bar_cluster = find_largest_contiguous_gray(&gray_rows, fb_start, fb_end);
        }
    }

    let Some((best_start, best_end)) = bar_cluster else {
        return FrameObservation::Idle {
            black_ratio,
            blue_x: Some(blue_x),
            reason: RejectReason::NoBar,
        };
    };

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

/// Busca la columna con la corrida vertical azul más larga (huecos `<= 4 px`, mínimo `10 px`)
/// que además tenga píxeles `dark_gray` en los bordes laterales (`x ± 2..=12`) o extremos
/// superior/inferior (`<= 8 px`), evitando falsos positivos en extensiones abiertas de agua.
fn find_bordered_blue_column(
    blue_mask: &[bool],
    gray_mask: &[bool],
    w: usize,
    h: usize,
) -> Option<u32> {
    const MAX_GAP: usize = 4;
    const MIN_RUN_SPAN: usize = 10;

    let mut best_col: Option<u32> = None;
    let mut best_span: usize = 0;
    let mut best_density: usize = 0;

    for x in 0..w {
        let mut run_start: Option<usize> = None;
        let mut run_last: usize = 0;
        let mut run_count: usize = 0;

        let mut col_best: Option<(usize, usize, usize)> = None; // (start, end, count)

        for y in 0..h {
            if !blue_mask[y * w + x] {
                continue;
            }
            match run_start {
                None => {
                    run_start = Some(y);
                    run_last = y;
                    run_count = 1;
                }
                Some(s) => {
                    if y - run_last <= MAX_GAP + 1 {
                        run_last = y;
                        run_count += 1;
                    } else {
                        let span = run_last - s + 1;
                        if span >= MIN_RUN_SPAN {
                            let replace = match col_best {
                                None => true,
                                Some((bs, be, bc)) => {
                                    let bspan = be - bs + 1;
                                    span > bspan || (span == bspan && run_count > bc)
                                }
                            };
                            if replace {
                                col_best = Some((s, run_last, run_count));
                            }
                        }
                        run_start = Some(y);
                        run_last = y;
                        run_count = 1;
                    }
                }
            }
        }
        if let Some(s) = run_start {
            let span = run_last - s + 1;
            if span >= MIN_RUN_SPAN {
                let replace = match col_best {
                    None => true,
                    Some((bs, be, bc)) => {
                        let bspan = be - bs + 1;
                        span > bspan || (span == bspan && run_count > bc)
                    }
                };
                if replace {
                    col_best = Some((s, run_last, run_count));
                }
            }
        }

        let Some((s, e, count)) = col_best else {
            continue;
        };

        if !has_adjacent_dark_borders(gray_mask, w, h, x, s, e) {
            continue;
        }

        let span = e - s + 1;
        if span > best_span || (span == best_span && count > best_density) {
            best_span = span;
            best_density = count;
            best_col = Some(x as u32);
        }
    }

    best_col
}

/// Comprueba si la corrida vertical `(x, s..=e)` tiene bordes `dark_gray` en los
/// costados (`x ± 2..=12`) o en sus extremos superior/inferior (`<= 8 px`).
fn has_adjacent_dark_borders(
    gray_mask: &[bool],
    w: usize,
    h: usize,
    x: usize,
    start_y: usize,
    end_y: usize,
) -> bool {
    let span = end_y.saturating_sub(start_y) + 1;
    let step = (span / 6).max(1);
    let mut left_hits = 0usize;
    let mut right_hits = 0usize;

    let mut y = start_y;
    while y <= end_y {
        let row = y * w;
        for dx in 2..=12 {
            if let Some(lx) = x.checked_sub(dx) {
                if gray_mask[row + lx] {
                    left_hits += 1;
                    break;
                }
            }
        }
        for dx in 2..=12 {
            let rx = x + dx;
            if rx < w && gray_mask[row + rx] {
                right_hits += 1;
                break;
            }
        }
        if left_hits >= 1 && right_hits >= 1 {
            return true;
        }
        y = y.saturating_add(step);
    }

    // Fallback: verificar bordes superior e inferior cercanos al tramo azul.
    let top_min = start_y.saturating_sub(8);
    let top_ok = (top_min..start_y).any(|ty| gray_mask[ty * w + x]);
    let bot_max = (end_y + 8).min(h.saturating_sub(1));
    let bot_ok = (end_y + 1..=bot_max).any(|by| gray_mask[by * w + x]);
    top_ok && bot_ok
}

fn find_largest_gray_cluster(
    gray_rows: &[bool],
    start: usize,
    end: usize,
    gap_tolerance: usize,
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize, usize)> = None; // (s, e, len)
    let mut cur_start: Option<usize> = None;
    let mut cur_last = 0usize;
    let mut cur_len = 0usize;

    for (y, &is_gray) in gray_rows.iter().enumerate().take(end + 1).skip(start) {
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
                    if best.map(|(_, _, bl)| cur_len > bl).unwrap_or(true) {
                        best = Some((s, cur_last, cur_len));
                    }
                    cur_start = Some(y);
                    cur_last = y;
                    cur_len = 1;
                }
            }
        }
    }
    if let Some(s) = cur_start {
        if best.map(|(_, _, bl)| cur_len > bl).unwrap_or(true) {
            best = Some((s, cur_last, cur_len));
        }
    }
    best.map(|(s, e, _)| (s, e))
}

fn find_largest_contiguous_gray(
    gray_rows: &[bool],
    start: usize,
    end: usize,
) -> Option<(usize, usize)> {
    find_largest_gray_cluster(gray_rows, start, end, 1)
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
        fill_bg(&mut buf, 100, 120, 140);

        let gray = (clamp(25 + shift), clamp(25 + shift), clamp(25 + shift));
        // Bordes verticales laterales del track (x=35 y x=45) + bordes top/bottom.
        for y in 10..=189 {
            buf.set_rgba(35, y, gray.0, gray.1, gray.2, 255);
            buf.set_rgba(45, y, gray.0, gray.1, gray.2, 255);
        }
        for x in 35..=45 {
            for y in 10..=14 {
                buf.set_rgba(x, y, gray.0, gray.1, gray.2, 255);
            }
            for y in 185..=189 {
                buf.set_rgba(x, y, gray.0, gray.1, gray.2, 255);
            }
        }

        // Indicador azul vertical en x=38..=42 (con hueco por la línea blanca).
        for y in 15..185 {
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

    /// Escena real medida de la captura GPO 2026:
    /// - ~65% agua saturada RGB(5, 92, 223) (S ≈ 0.98)
    /// - Barra `HOLD CLICK` RGB(85, 170, 255) (S ≈ 0.67) en x=39..=44
    /// - Barra derecha de progreso gris oscuro en x=72..=86
    /// - Línea blanca objetivo con centro teñido cian RGB(208, 255, 255) (S ≈ 0.184)
    /// - Barra deslizante de jugador (34 px) descansando en el borde inferior
    fn build_real_gpo_scene() -> FrameBuffer {
        let mut buf = FrameBuffer::new_empty();
        buf.resize_for(150, 305);
        // Agua del océano saturada
        fill_bg(&mut buf, 5, 92, 223);

        // Barra izquierda `HOLD CLICK` (x=39..=44, y=45..=265)
        for y in 45..=265 {
            for x in 39..=44 {
                buf.set_rgba(x, y, 85, 170, 255, 255);
            }
        }
        // Bordes top (3 px) y bottom (3 px) + laterales
        for x in 37..=46 {
            for y in 42..=44 {
                buf.set_rgba(x, y, 26, 24, 27, 255);
            }
            for y in 266..=268 {
                buf.set_rgba(x, y, 26, 24, 27, 255);
            }
        }
        for y in 42..=268 {
            buf.set_rgba(37, y, 26, 24, 27, 255);
            buf.set_rgba(46, y, 26, 24, 27, 255);
        }

        // Línea blanca objetivo con centro cian (y=155..=156)
        for y in 155..=156 {
            for x in 37..=46 {
                if (39..=44).contains(&x) {
                    buf.set_rgba(x, y, 208, 255, 255, 255); // S ≈ 0.184
                } else {
                    buf.set_rgba(x, y, 232, 250, 255, 255);
                }
            }
        }

        // Barra deslizante del jugador de 34px apoyada en el borde inferior (y=232..=265)
        for y in 232..=265 {
            for x in 38..=45 {
                buf.set_rgba(x, y, 28, 24, 24, 255);
            }
        }

        // Barra derecha de progreso gris oscuro (x=72..=86, y=90..=230)
        for y in 90..=230 {
            for x in 72..=86 {
                buf.set_rgba(x, y, 32, 34, 30, 255);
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
                    assert!(
                        (det.target_y - 74.5).abs() < 0.6,
                        "shift={shift} target={}",
                        det.target_y
                    );
                    assert!(
                        (det.bar_y - 114.5).abs() < 0.6,
                        "shift={shift} bar={}",
                        det.bar_y
                    );
                    assert!((det.target_height - 10.0).abs() < 0.6);
                    assert!((38..=42).contains(&det.blue_x), "blue_x={}", det.blue_x);
                }
                other => panic!("Esperaba Active para shift={shift}, obtuvo {other:?}"),
            }
        }
    }

    #[test]
    fn detects_fishing_bar_with_saturated_ocean_water_and_progress_bar() {
        let cfg = Config::optimized_defaults().vision;
        let buf = build_real_gpo_scene();
        match analyze_frame(&buf, &cfg) {
            FrameObservation::Active(det) => {
                assert!((39..=44).contains(&det.blue_x), "blue_x={}", det.blue_x);
                assert!((det.target_y - 155.5).abs() < 1.0, "target_y={}", det.target_y);
                // Barra en y=232..=265 -> centro ~248.5
                assert!((det.bar_y - 248.5).abs() < 3.0, "bar_y={}", det.bar_y);
            }
            other => panic!("Esperaba Active en escena real GPO, obtuvo {other:?}"),
        }
    }

    #[test]
    fn detects_bar_even_when_blue_s_max_is_one() {
        let mut cfg = Config::optimized_defaults().vision;
        cfg.blue.s_max = 1.0; // simula usuario con rango azul laxo
        let buf = build_real_gpo_scene();
        match analyze_frame(&buf, &cfg) {
            FrameObservation::Active(det) => {
                assert!(
                    (39..=44).contains(&det.blue_x),
                    "El agua secuestró blue_x={}",
                    det.blue_x
                );
                assert!((det.target_y - 155.5).abs() < 1.0);
            }
            other => panic!("Esperaba Active incluso con s_max=1.0, obtuvo {other:?}"),
        }
    }

    #[test]
    fn excludes_static_track_borders_from_bar_clustering() {
        let cfg = Config::optimized_defaults().vision;
        let mut buf = FrameBuffer::new_empty();
        buf.resize_for(80, 200);
        fill_bg(&mut buf, 100, 120, 140);

        for x in 36..=44 {
            for y in 0..5 {
                buf.set_rgba(x, y, 25, 25, 25, 255);
            }
            for y in 195..200 {
                buf.set_rgba(x, y, 25, 25, 25, 255);
            }
        }
        // Tramo azul vertical acotado por los bordes top/bottom.
        for x in 39..=41 {
            for y in 6..194 {
                buf.set_rgba(x, y, 85, 170, 255, 255);
            }
        }
        // Blanco en y=60..=65 y barra interior en y=120..=129 (centro = 124.5)
        for x in 36..=44 {
            for y in 60..=65 {
                buf.set_rgba(x, y, 255, 255, 255, 255);
            }
            for y in 120..=129 {
                buf.set_rgba(x, y, 25, 25, 25, 255);
            }
        }

        match analyze_frame(&buf, &cfg) {
            FrameObservation::Active(det) => {
                assert!(
                    (det.bar_y - 124.5).abs() < 0.6,
                    "bar_y contaminada: {}",
                    det.bar_y
                );
            }
            other => panic!("Esperaba Active, obtuvo {other:?}"),
        }
    }

    #[test]
    fn reports_exact_reject_reason_for_missing_elements() {
        let cfg = Config::optimized_defaults().vision;

        // Sin azul
        let mut buf = FrameBuffer::new_empty();
        buf.resize_for(80, 120);
        fill_bg(&mut buf, 100, 120, 140);
        assert!(matches!(
            analyze_frame(&buf, &cfg),
            FrameObservation::Idle {
                reason: RejectReason::NoBlue,
                blue_x: None,
                ..
            }
        ));

        // Azul con bordes laterales pero sin bordes top/bottom en la banda -> NoTrack
        for y in 10..=100 {
            buf.set_rgba(37, y, 25, 25, 25, 255);
            buf.set_rgba(43, y, 25, 25, 25, 255);
            for x in 39..=41 {
                buf.set_rgba(x, y, 85, 170, 255, 255);
            }
        }
        assert!(matches!(
            analyze_frame(&buf, &cfg),
            FrameObservation::Idle {
                reason: RejectReason::NoTrack,
                blue_x: Some(_),
                ..
            }
        ));

        // Agregar bordes top/bottom en la banda, pero sin línea blanca -> NoWhite
        for x in 37..=43 {
            buf.set_rgba(x, 10, 25, 25, 25, 255);
            buf.set_rgba(x, 100, 25, 25, 25, 255);
        }
        assert!(matches!(
            analyze_frame(&buf, &cfg),
            FrameObservation::Idle {
                reason: RejectReason::NoWhite,
                blue_x: Some(_),
                ..
            }
        ));

        // Azul + bordes + blanco, pero sin barra interior gris oscura -> NoBar
        for y in 40..=45 {
            for x in 39..=41 {
                buf.set_rgba(x, y, 255, 255, 255, 255);
            }
        }
        assert!(matches!(
            analyze_frame(&buf, &cfg),
            FrameObservation::Idle {
                reason: RejectReason::NoBar,
                blue_x: Some(_),
                ..
            }
        ));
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
