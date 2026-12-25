//! Selector interactivo de ROI y puntos de calibración sobre un snapshot en GUI.
//!
//! **Propósito:** Permitir calibrar `roi.area` y los seis puntos de clic de
//! `gpo_core::config::Config` directamente dentro de `egui`, sin ventanas externas
//! ni overlays transparentes que fallen en Wayland.
//!
//! **Conexiones:**
//! - Incrustado en la pestaña *Calibración* de `main.rs`.
//! - Opera exclusivamente con coordenadas normalizadas (`NormPoint`, `NormRect`) de
//!   `gpo-core` para ser independiente de la resolución y el factor DPI.
//!
//! **Tipos/funciones principales:** `PickerMode`, `PickerAction`, `SnapshotPicker`,
//! `fit_rect_in_container`, `canvas_to_norm`, `norm_to_canvas`, `norm_rect_from_drag`.

use eframe::egui;
use gpo_core::config::Config;
use gpo_core::frame::{NormPoint, NormRect};

/// Herramienta activa en el selector de calibración.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerMode {
    AreaBox,
    WaterPoint,
    BaitPoint,
    StoreFruitPoint,
    BuyLeft,
    BuyMid,
    BuyRight,
}

impl PickerMode {
    /// Etiqueta corta en español para botones de la barra de herramientas.
    pub fn label(self) -> &'static str {
        match self {
            PickerMode::AreaBox => "Área ROI",
            PickerMode::WaterPoint => "Agua",
            PickerMode::BaitPoint => "Cebo",
            PickerMode::StoreFruitPoint => "Guardar Fruta",
            PickerMode::BuyLeft => "Compra Izq.",
            PickerMode::BuyMid => "Compra Centro",
            PickerMode::BuyRight => "Compra Der.",
        }
    }

    /// Todos los modos disponibles en orden lógico de calibración.
    pub const ALL: [PickerMode; 7] = [
        PickerMode::AreaBox,
        PickerMode::WaterPoint,
        PickerMode::BaitPoint,
        PickerMode::StoreFruitPoint,
        PickerMode::BuyLeft,
        PickerMode::BuyMid,
        PickerMode::BuyRight,
    ];
}

/// Evento devuelto por [`SnapshotPicker::show`] hacia `GpoApp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerAction {
    None,
    RequestCapture,
    ConfigChanged,
}

/// Estado visual e interactivo del selector de snapshot.
pub struct SnapshotPicker {
    pub mode: PickerMode,
    texture: Option<egui::TextureHandle>,
    image_size: [usize; 2],
    drag_start: Option<NormPoint>,
    drag_current: Option<NormPoint>,
    status_msg: Option<String>,
}

impl Default for SnapshotPicker {
    fn default() -> Self {
        Self {
            mode: PickerMode::AreaBox,
            texture: None,
            image_size: [0, 0],
            drag_start: None,
            drag_current: None,
            status_msg: None,
        }
    }
}

impl SnapshotPicker {
    /// Carga o actualiza la textura del snapshot capturado desde el worker.
    pub fn set_snapshot(&mut self, ctx: &egui::Context, img: egui::ColorImage) {
        self.image_size = img.size;
        match &mut self.texture {
            Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
            None => {
                self.texture = Some(ctx.load_texture(
                    "gpo_calibration_snapshot",
                    img,
                    egui::TextureOptions::LINEAR,
                ));
            }
        }
        self.drag_start = None;
        self.drag_current = None;
        self.status_msg = Some(format!(
            "Snapshot actualizado ({}×{}).",
            self.image_size[0], self.image_size[1]
        ));
    }

    /// Renderiza la barra de herramientas, el lienzo interactivo y los pines superpuestos.
    pub fn show(&mut self, ui: &mut egui::Ui, cfg: &mut Config) -> PickerAction {
        let mut action = PickerAction::None;

        ui.horizontal_wrapped(|ui| {
            if ui.button("Capturar Snapshot").clicked() {
                action = PickerAction::RequestCapture;
                self.status_msg = Some("Solicitando snapshot al worker...".to_string());
            }
            ui.separator();
            for mode in PickerMode::ALL {
                if ui.selectable_label(self.mode == mode, mode.label()).clicked() {
                    self.mode = mode;
                    self.drag_start = None;
                    self.drag_current = None;
                }
            }
        });

        ui.add_space(4.0);
        let hint = match self.mode {
            PickerMode::AreaBox => {
                "Arrastra sobre el snapshot para definir el rectángulo de la ROI del minijuego."
            }
            _ => "Haz clic sobre el snapshot para fijar la coordenada normalizada seleccionada.",
        };
        ui.label(egui::RichText::new(hint).weak().small());
        if let Some(msg) = &self.status_msg {
            ui.label(egui::RichText::new(msg).small().color(egui::Color32::LIGHT_BLUE));
        }

        ui.add_space(6.0);

        let avail = ui.available_size();
        let canvas_h = (avail.y - 44.0).max(240.0);
        let canvas_w = avail.x.max(320.0);
        let (container_rect, response) =
            ui.allocate_exact_size(egui::vec2(canvas_w, canvas_h), egui::Sense::click_and_drag());

        let painter = ui.painter_at(container_rect);
        painter.rect_filled(container_rect, 4.0, egui::Color32::from_rgb(20, 22, 28));

        let (img_w, img_h) = if self.image_size[0] > 0 && self.image_size[1] > 0 {
            (self.image_size[0] as u32, self.image_size[1] as u32)
        } else {
            // Lienzo de referencia 16:9 cuando aún no se ha capturado un snapshot.
            (16, 9)
        };
        // Invariante: el mapeo usa siempre `image_rect` (con letterboxing) para mantener
        // precisión exacta entre cualquier relación de aspecto y escala DPI.
        let image_rect = fit_rect_in_container(container_rect, img_w, img_h);

        if let Some(tex) = &self.texture {
            painter.image(
                tex.id(),
                image_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        } else {
            painter.rect_filled(image_rect, 2.0, egui::Color32::from_rgb(32, 36, 46));
            painter.rect_stroke(
                image_rect,
                2.0,
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(70, 78, 96)),
                egui::StrokeKind::Inside,
            );
            painter.text(
                image_rect.center(),
                egui::Align2::CENTER_CENTER,
                "Sin snapshot.\nPulsa \"Capturar Snapshot\" (o F2) para ver la pantalla.",
                egui::FontId::proportional(14.0),
                egui::Color32::from_rgb(175, 185, 200),
            );
        }

        // Interacción de ratón sobre el lienzo.
        match self.mode {
            PickerMode::AreaBox => {
                if response.drag_started() {
                    if let Some(pos) = response.interact_pointer_pos() {
                        if let Some(norm) = canvas_to_norm(pos, image_rect) {
                            self.drag_start = Some(norm);
                            self.drag_current = Some(norm);
                        }
                    }
                }
                if response.dragged() {
                    if let Some(pos) = response.interact_pointer_pos() {
                        if let Some(norm) = canvas_to_norm(pos, image_rect) {
                            self.drag_current = Some(norm);
                        }
                    }
                }
                if response.drag_stopped() {
                    if let (Some(a), Some(b)) = (self.drag_start.take(), self.drag_current.take()) {
                        if let Some(rect) = norm_rect_from_drag(a, b) {
                            cfg.roi.area = rect;
                            action = PickerAction::ConfigChanged;
                            self.status_msg = Some(format!(
                                "ROI actualizada: ({:.4}, {:.4}) -> ({:.4}, {:.4})",
                                rect.x1, rect.y1, rect.x2, rect.y2
                            ));
                        }
                    }
                }
            }
            point_mode => {
                if response.clicked() {
                    if let Some(pos) = response.interact_pointer_pos() {
                        if let Some(norm) = canvas_to_norm(pos, image_rect) {
                            apply_point(cfg, point_mode, norm);
                            action = PickerAction::ConfigChanged;
                            self.status_msg = Some(format!(
                                "{}: ({:.4}, {:.4})",
                                point_mode.label(),
                                norm.x,
                                norm.y
                            ));
                        }
                    }
                }
            }
        }

        // Dibujar ROI guardada actualmente.
        let roi_min = norm_to_canvas(
            NormPoint {
                x: cfg.roi.area.x1,
                y: cfg.roi.area.y1,
            },
            image_rect,
        );
        let roi_max = norm_to_canvas(
            NormPoint {
                x: cfg.roi.area.x2,
                y: cfg.roi.area.y2,
            },
            image_rect,
        );
        let roi_canvas = egui::Rect::from_min_max(roi_min, roi_max);
        painter.rect_filled(
            roi_canvas,
            0.0,
            egui::Color32::from_rgba_unmultiplied(0, 210, 255, 28),
        );
        painter.rect_stroke(
            roi_canvas,
            0.0,
            egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(0, 210, 255)),
            egui::StrokeKind::Inside,
        );
        painter.text(
            egui::pos2(roi_canvas.min.x + 4.0, roi_canvas.min.y + 4.0),
            egui::Align2::LEFT_TOP,
            "ROI",
            egui::FontId::proportional(11.0),
            egui::Color32::from_rgb(130, 240, 255),
        );

        // Dibujar rectángulo temporal mientras se arrastra.
        if let (Some(a), Some(b)) = (self.drag_start, self.drag_current) {
            let pa = norm_to_canvas(a, image_rect);
            let pb = norm_to_canvas(b, image_rect);
            let tmp = egui::Rect::from_two_pos(pa, pb);
            painter.rect_stroke(
                tmp,
                0.0,
                egui::Stroke::new(2.0_f32, egui::Color32::YELLOW),
                egui::StrokeKind::Inside,
            );
        }

        // Dibujar todos los puntos de calibración con etiqueta y color distintivo.
        let pins = [
            ("Agua", cfg.points.water_point, egui::Color32::from_rgb(80, 175, 255)),
            ("Cebo", cfg.points.bait_point, egui::Color32::from_rgb(255, 190, 60)),
            ("Fruta", cfg.points.store_fruit_point, egui::Color32::from_rgb(220, 110, 255)),
            ("Izq.", cfg.points.left_point, egui::Color32::from_rgb(95, 225, 120)),
            ("Centro", cfg.points.middle_point, egui::Color32::from_rgb(50, 200, 180)),
            ("Der.", cfg.points.right_point, egui::Color32::from_rgb(255, 120, 110)),
        ];
        for (label, norm, color) in pins {
            let pos = norm_to_canvas(norm, image_rect);
            painter.circle_filled(pos, 5.5, color);
            painter.circle_stroke(pos, 5.5, egui::Stroke::new(1.5_f32, egui::Color32::BLACK));
            painter.text(
                egui::pos2(pos.x + 8.0, pos.y - 7.0),
                egui::Align2::LEFT_CENTER,
                label,
                egui::FontId::proportional(11.0),
                color,
            );
        }

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(format!(
                    "ROI: [{:.4}, {:.4}]–[{:.4}, {:.4}]",
                    cfg.roi.area.x1, cfg.roi.area.y1, cfg.roi.area.x2, cfg.roi.area.y2
                ))
                .monospace()
                .small(),
            );
        });

        action
    }
}

fn apply_point(cfg: &mut Config, mode: PickerMode, pt: NormPoint) {
    match mode {
        PickerMode::WaterPoint => cfg.points.water_point = pt,
        PickerMode::BaitPoint => cfg.points.bait_point = pt,
        PickerMode::StoreFruitPoint => cfg.points.store_fruit_point = pt,
        PickerMode::BuyLeft => cfg.points.left_point = pt,
        PickerMode::BuyMid => cfg.points.middle_point = pt,
        PickerMode::BuyRight => cfg.points.right_point = pt,
        PickerMode::AreaBox => {}
    }
}

/// Ajusta una imagen `img_w × img_h` dentro de `container` preservando la relación
/// de aspecto (fit-with-letterboxing).
pub fn fit_rect_in_container(container: egui::Rect, img_w: u32, img_h: u32) -> egui::Rect {
    let cw = container.width().max(1.0);
    let ch = container.height().max(1.0);
    let iw = img_w.max(1) as f32;
    let ih = img_h.max(1) as f32;
    let img_aspect = iw / ih;
    let cont_aspect = cw / ch;

    let (w, h) = if cont_aspect > img_aspect {
        (ch * img_aspect, ch)
    } else {
        (cw, cw / img_aspect)
    };
    egui::Rect::from_center_size(container.center(), egui::vec2(w, h))
}

/// Convierte una posición en coordenadas del lienzo `egui` a [`NormPoint`] en `[0, 1]`.
/// Devuelve `None` si la posición cae fuera de `image_rect`.
pub fn canvas_to_norm(pos: egui::Pos2, image_rect: egui::Rect) -> Option<NormPoint> {
    let w = image_rect.width();
    let h = image_rect.height();
    if w <= f32::EPSILON || h <= f32::EPSILON {
        return None;
    }
    if !image_rect.contains(pos) {
        return None;
    }
    Some(NormPoint {
        x: ((pos.x - image_rect.min.x) / w).clamp(0.0, 1.0),
        y: ((pos.y - image_rect.min.y) / h).clamp(0.0, 1.0),
    })
}

/// Convierte un [`NormPoint`] en `[0, 1]` a coordenadas en el lienzo `egui`.
pub fn norm_to_canvas(pt: NormPoint, image_rect: egui::Rect) -> egui::Pos2 {
    egui::pos2(
        image_rect.min.x + pt.x.clamp(0.0, 1.0) * image_rect.width(),
        image_rect.min.y + pt.y.clamp(0.0, 1.0) * image_rect.height(),
    )
}

/// Construye un [`NormRect`] ordenado a partir de dos esquinas arrastradas.
/// Descarta rectángulos degenerados menores a `0.005` en ancho o alto.
pub fn norm_rect_from_drag(a: NormPoint, b: NormPoint) -> Option<NormRect> {
    let x1 = a.x.min(b.x).clamp(0.0, 1.0);
    let y1 = a.y.min(b.y).clamp(0.0, 1.0);
    let x2 = a.x.max(b.x).clamp(0.0, 1.0);
    let y2 = a.y.max(b.y).clamp(0.0, 1.0);
    if (x2 - x1) < 0.005 || (y2 - y1) < 0.005 {
        return None;
    }
    Some(NormRect { x1, y1, x2, y2 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_rect_preserves_aspect_with_letterbox() {
        let container = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
        let fitted = fit_rect_in_container(container, 1920, 1080);
        assert!((fitted.width() - 800.0).abs() < 0.5);
        assert!((fitted.height() - 450.0).abs() < 0.5);
        assert!((fitted.center().y - 300.0).abs() < 0.5);
    }

    #[test]
    fn canvas_and_norm_roundtrip_and_bounds() {
        let image_rect =
            egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(400.0, 200.0));
        assert!(canvas_to_norm(egui::pos2(10.0, 10.0), image_rect).is_none());

        let norm = canvas_to_norm(egui::pos2(300.0, 150.0), image_rect).unwrap();
        assert!((norm.x - 0.5).abs() < 1e-4);
        assert!((norm.y - 0.5).abs() < 1e-4);

        let back = norm_to_canvas(norm, image_rect);
        assert!((back.x - 300.0).abs() < 1e-3);
        assert!((back.y - 150.0).abs() < 1e-3);
    }

    #[test]
    fn drag_rect_normalizes_order_and_rejects_degenerate() {
        let a = NormPoint { x: 0.8, y: 0.7 };
        let b = NormPoint { x: 0.2, y: 0.3 };
        let r = norm_rect_from_drag(a, b).unwrap();
        assert_eq!(r.x1, 0.2);
        assert_eq!(r.y1, 0.3);
        assert_eq!(r.x2, 0.8);
        assert_eq!(r.y2, 0.7);

        let tiny = norm_rect_from_drag(
            NormPoint { x: 0.5, y: 0.5 },
            NormPoint { x: 0.501, y: 0.501 },
        );
        assert!(tiny.is_none());
    }
}
