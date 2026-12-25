//! Configuración tipada y parser/serializador INI sin dependencias externas.
//!
//! **Propósito:** Cargar, validar, generar automáticamente con valores óptimos y
//! guardar `config.ini` conservando valores por defecto para claves ausentes.
//!
//! **Conexiones:**
//! - Consumido por `vision`, `controller` y `state` en `gpo-core`.
//! - Usado por `gpo-gui` para edición en vivo y persistencia de calibración.
//! - Usado por `gpo-platform` para leer `wayland_restore_token` y atajos.
//!
//! **Tipos principales expuestos:** `Config`, `ConfigError`, `RoiConfig`,
//! `PointsConfig`, `VisionConfig`, `ControllerConfig`, `TimingsConfig`,
//! `AutomationConfig`, `HotkeysConfig`, `PlatformConfig`, `WebhookConfig`.

use std::fmt;
use std::fs;
use std::path::Path;

use crate::frame::{HsvRange, NormPoint, NormRect};

/// Error al parsear, validar o acceder al archivo `config.ini`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Parse { line: usize, message: String },
    Validation(String),
    Io(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Parse { line, message } => {
                write!(f, "Error INI en línea {line}: {message}")
            }
            ConfigError::Validation(msg) => write!(f, "Configuración inválida: {msg}"),
            ConfigError::Io(msg) => write!(f, "Error de E/S en configuración: {msg}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Región de interés (ROI) normalizada donde aparece el minijuego.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoiConfig {
    pub area: NormRect,
}

/// Puntos de clic normalizados para lanzar, tienda de cebo, fruta y selección de cebo.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointsConfig {
    pub water_point: NormPoint,
    pub left_point: NormPoint,
    pub middle_point: NormPoint,
    pub right_point: NormPoint,
    pub store_fruit_point: NormPoint,
    pub bait_point: NormPoint,
}

/// Parámetros de detección HSV y umbral anti-macro en `vision.rs`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VisionConfig {
    pub blue: HsvRange,
    pub white: HsvRange,
    pub dark_gray: HsvRange,
    pub black_v_max: f32,
    pub black_screen_threshold: f32,
    pub band_width_px: u32,
    pub gap_tolerance_mult: f32,
    /// Límite superior de píxeles recortados como borde estático en cada extremo.
    pub max_border_px: u32,
    /// Frames no activos consecutivos necesarios para salir de `Reeling`.
    pub reeling_miss_frames: u32,
}

/// Parámetros del controlador PD y frecuencia objetivo del bucle de pesca.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControllerConfig {
    pub kp: f32,
    pub kd: f32,
    pub clamp: f32,
    pub approaching_damping: f32,
    pub chasing_damping: f32,
    pub target_hz: u32,
    pub min_dt_s: f32,
    pub max_dt_s: f32,
    pub state_resend_interval_s: f32,
}

/// Tiempos de espera en segundos para las distintas fases del ciclo.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimingsConfig {
    pub cast_hold_s: f32,
    pub recast_timeout_s: f32,
    pub post_fish_delay_s: f32,
    /// Duración mínima en `Reeling` para contar una captura real (evita falsos positivos por ruido).
    pub min_catch_duration_s: f32,
    pub scan_loop_delay_s: f32,
    pub rod_select_delay_s: f32,
    pub cursor_move_delay_s: f32,
    pub roblox_focus_delay_s: f32,
    pub roblox_post_focus_delay_s: f32,
    pub pre_cast_e_delay_s: f32,
    pub pre_cast_click_delay_s: f32,
    pub pre_cast_type_delay_s: f32,
    pub store_fruit_hotkey_delay_s: f32,
    pub store_fruit_click_delay_s: f32,
    pub store_fruit_shift_delay_s: f32,
    pub store_fruit_backspace_delay_s: f32,
    pub auto_select_bait_delay_s: f32,
}

/// Opciones de automatización opcionales y protección anti-AFK / anti-macro.
#[derive(Debug, Clone, PartialEq)]
pub struct AutomationConfig {
    pub rod_hotkey: String,
    pub anything_else_hotkey: String,
    pub devil_fruit_hotkey: String,
    pub auto_select_top_bait: bool,
    pub auto_buy_common_bait: bool,
    pub loops_per_purchase: u32,
    pub auto_store_devil_fruit: bool,
    /// Número de capturas confirmadas entre intentos de guardar fruta del diablo (>= 1).
    pub store_fruit_every_n_catches: u32,
    pub anti_afk_enabled: bool,
    pub anti_afk_interval_s: f32,
    pub anti_macro_enabled: bool,
    pub anti_macro_interval_s: f32,
    pub focus_roblox_on_start: bool,
}

/// Atajos de teclado globales.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeysConfig {
    pub toggle_run: String,
    pub capture_snapshot: String,
    pub exit: String,
}

/// Opciones específicas de plataforma (por ejemplo, monitor y token persistente de Wayland).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformConfig {
    /// Índice del monitor objetivo (0 = primario). En Wayland se elige mediante el portal.
    pub monitor_index: u32,
    pub wayland_restore_token: String,
}

/// Notificación opcional por webhook (deshabilitada por defecto).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookConfig {
    pub enabled: bool,
    pub url: String,
}

/// Perfiles rápidos de temporización y respuesta del controlador.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigPreset {
    Default,
    Fast,
    Safe,
}

impl ConfigPreset {
    /// Etiqueta en español para botones/selectores de la GUI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Predeterminado",
            Self::Fast => "Rápido (riesgo lag)",
            Self::Safe => "Seguro (anti-lag)",
        }
    }

    /// Descripción breve con el intercambio velocidad/estabilidad.
    pub fn description(self) -> &'static str {
        match self {
            Self::Default => "Valores equilibrados y probados para latencia normal.",
            Self::Fast => "Delays cortos entre acciones; si hay lag o caída de FPS puede perder algún clic.",
            Self::Safe => "Delays más amplios y mayor antirrebote para equipos lentos o con lag.",
        }
    }
}

/// Configuración completa de `gpo-fisher`.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub roi: RoiConfig,
    pub points: PointsConfig,
    pub vision: VisionConfig,
    pub controller: ControllerConfig,
    pub timings: TimingsConfig,
    pub automation: AutomationConfig,
    pub hotkeys: HotkeysConfig,
    pub platform: PlatformConfig,
    pub webhook: WebhookConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self::optimized_defaults()
    }
}

impl Config {
    /// Valores óptimos por defecto calibrados a partir de `GPOfishmacro8.py`.
    pub fn optimized_defaults() -> Self {
        Self {
            roi: RoiConfig {
                area: NormRect {
                    x1: 0.52461,
                    y1: 0.29167,
                    x2: 0.68477,
                    y2: 0.79097,
                },
            },
            points: PointsConfig {
                water_point: NormPoint {
                    x: 0.42070,
                    y: 0.15347,
                },
                left_point: NormPoint {
                    x: 0.41133,
                    y: 0.90694,
                },
                middle_point: NormPoint {
                    x: 0.50078,
                    y: 0.90556,
                },
                right_point: NormPoint {
                    x: 0.59023,
                    y: 0.90486,
                },
                store_fruit_point: NormPoint {
                    x: 0.50195,
                    y: 0.80139,
                },
                bait_point: NormPoint {
                    x: 0.50078,
                    y: 0.74028,
                },
            },
            vision: VisionConfig {
                // Azul indicador RGB(85, 170, 255) -> H=210, S=0.67, V=1.0
                // s_max=0.78 rechaza el agua saturada del océano (S=0.92..1.00)
                blue: HsvRange {
                    h_min: 198.0,
                    h_max: 222.0,
                    s_min: 0.45,
                    s_max: 0.78,
                    v_min: 0.55,
                    v_max: 1.0,
                },
                // Blanco objetivo RGB(255, 255, 255); s_max=0.28 tolera tinte cian JPEG/AA
                white: HsvRange {
                    h_min: 0.0,
                    h_max: 360.0,
                    s_min: 0.0,
                    s_max: 0.28,
                    v_min: 0.85,
                    v_max: 1.0,
                },
                // Gris oscuro RGB(25, 25, 25) con margen ±25 RGB
                dark_gray: HsvRange {
                    h_min: 0.0,
                    h_max: 360.0,
                    s_min: 0.0,
                    s_max: 0.25,
                    v_min: 0.005,
                    v_max: 0.25,
                },
                black_v_max: 0.04,
                black_screen_threshold: 0.50,
                band_width_px: 3,
                gap_tolerance_mult: 2.0,
                max_border_px: 6,
                reeling_miss_frames: 5,
            },
            controller: ControllerConfig {
                kp: 0.90,
                kd: 0.30,
                clamp: 1.0,
                approaching_damping: 2.0,
                chasing_damping: 0.5,
                target_hz: 60,
                min_dt_s: 0.001,
                max_dt_s: 0.050,
                state_resend_interval_s: 0.50,
            },
            timings: TimingsConfig {
                cast_hold_s: 1.0,
                recast_timeout_s: 30.0,
                post_fish_delay_s: 2.0,
                min_catch_duration_s: 0.50,
                scan_loop_delay_s: 0.05,
                rod_select_delay_s: 0.5,
                cursor_move_delay_s: 0.05,
                roblox_focus_delay_s: 0.2,
                roblox_post_focus_delay_s: 1.0,
                pre_cast_e_delay_s: 3.0,
                pre_cast_click_delay_s: 3.0,
                pre_cast_type_delay_s: 3.0,
                store_fruit_hotkey_delay_s: 1.0,
                store_fruit_click_delay_s: 2.0,
                store_fruit_shift_delay_s: 0.5,
                store_fruit_backspace_delay_s: 1.5,
                auto_select_bait_delay_s: 0.5,
            },
            automation: AutomationConfig {
                rod_hotkey: "1".to_string(),
                anything_else_hotkey: "2".to_string(),
                devil_fruit_hotkey: "3".to_string(),
                auto_select_top_bait: true,
                auto_buy_common_bait: false,
                loops_per_purchase: 100,
                auto_store_devil_fruit: false,
                store_fruit_every_n_catches: 10,
                anti_afk_enabled: true,
                anti_afk_interval_s: 240.0,
                anti_macro_enabled: true,
                anti_macro_interval_s: 0.25,
                focus_roblox_on_start: true,
            },
            hotkeys: HotkeysConfig {
                toggle_run: "F1".to_string(),
                capture_snapshot: "F2".to_string(),
                exit: "F3".to_string(),
            },
            platform: PlatformConfig {
                monitor_index: 0,
                wayland_restore_token: String::new(),
            },
            webhook: WebhookConfig {
                enabled: false,
                url: String::new(),
            },
        }
    }

    /// Parsea un archivo INI manteniendo valores por defecto para claves ausentes.
    pub fn parse(src: &str) -> Result<Self, ConfigError> {
        let mut cfg = Self::optimized_defaults();
        let mut section = String::new();

        for (idx, raw_line) in src.lines().enumerate() {
            let line_no = idx + 1;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }

            if trimmed.starts_with('[') {
                if !trimmed.ends_with(']') {
                    return Err(ConfigError::Parse {
                        line: line_no,
                        message: "sección sin corchete de cierre ']'".to_string(),
                    });
                }
                section = trimmed[1..trimmed.len() - 1].trim().to_ascii_lowercase();
                if section.is_empty() {
                    return Err(ConfigError::Parse {
                        line: line_no,
                        message: "nombre de sección vacío".to_string(),
                    });
                }
                continue;
            }

            let Some((raw_key, raw_val)) = trimmed.split_once('=') else {
                return Err(ConfigError::Parse {
                    line: line_no,
                    message: format!("línea mal formada (falta '='): '{trimmed}'"),
                });
            };
            let key = raw_key.trim().to_ascii_lowercase();
            let val = strip_inline_comment(raw_val.trim());

            if key.is_empty() {
                return Err(ConfigError::Parse {
                    line: line_no,
                    message: "clave vacía".to_string(),
                });
            }

            cfg.apply_entry(&section, &key, &val, line_no)?;
        }

        cfg.validate()?;
        Ok(cfg)
    }

    fn apply_entry(
        &mut self,
        section: &str,
        key: &str,
        val: &str,
        line: usize,
    ) -> Result<(), ConfigError> {
        match (section, key) {
            ("roi", "x1") => self.roi.area.x1 = parse_f32(val, line)?,
            ("roi", "y1") => self.roi.area.y1 = parse_f32(val, line)?,
            ("roi", "x2") => self.roi.area.x2 = parse_f32(val, line)?,
            ("roi", "y2") => self.roi.area.y2 = parse_f32(val, line)?,

            ("points", "water_x") => self.points.water_point.x = parse_f32(val, line)?,
            ("points", "water_y") => self.points.water_point.y = parse_f32(val, line)?,
            ("points", "left_x") => self.points.left_point.x = parse_f32(val, line)?,
            ("points", "left_y") => self.points.left_point.y = parse_f32(val, line)?,
            ("points", "middle_x") => self.points.middle_point.x = parse_f32(val, line)?,
            ("points", "middle_y") => self.points.middle_point.y = parse_f32(val, line)?,
            ("points", "right_x") => self.points.right_point.x = parse_f32(val, line)?,
            ("points", "right_y") => self.points.right_point.y = parse_f32(val, line)?,
            ("points", "store_fruit_x") => self.points.store_fruit_point.x = parse_f32(val, line)?,
            ("points", "store_fruit_y") => self.points.store_fruit_point.y = parse_f32(val, line)?,
            ("points", "bait_x") => self.points.bait_point.x = parse_f32(val, line)?,
            ("points", "bait_y") => self.points.bait_point.y = parse_f32(val, line)?,

            ("vision", "blue_h_min") => self.vision.blue.h_min = parse_f32(val, line)?,
            ("vision", "blue_h_max") => self.vision.blue.h_max = parse_f32(val, line)?,
            ("vision", "blue_s_min") => self.vision.blue.s_min = parse_f32(val, line)?,
            ("vision", "blue_s_max") => self.vision.blue.s_max = parse_f32(val, line)?,
            ("vision", "blue_v_min") => self.vision.blue.v_min = parse_f32(val, line)?,
            ("vision", "blue_v_max") => self.vision.blue.v_max = parse_f32(val, line)?,
            ("vision", "white_h_min") => self.vision.white.h_min = parse_f32(val, line)?,
            ("vision", "white_h_max") => self.vision.white.h_max = parse_f32(val, line)?,
            ("vision", "white_s_min") => self.vision.white.s_min = parse_f32(val, line)?,
            ("vision", "white_s_max") => self.vision.white.s_max = parse_f32(val, line)?,
            ("vision", "white_v_min") => self.vision.white.v_min = parse_f32(val, line)?,
            ("vision", "white_v_max") => self.vision.white.v_max = parse_f32(val, line)?,
            ("vision", "dark_gray_h_min") => self.vision.dark_gray.h_min = parse_f32(val, line)?,
            ("vision", "dark_gray_h_max") => self.vision.dark_gray.h_max = parse_f32(val, line)?,
            ("vision", "dark_gray_s_min") => self.vision.dark_gray.s_min = parse_f32(val, line)?,
            ("vision", "dark_gray_s_max") => self.vision.dark_gray.s_max = parse_f32(val, line)?,
            ("vision", "dark_gray_v_min") => self.vision.dark_gray.v_min = parse_f32(val, line)?,
            ("vision", "dark_gray_v_max") => self.vision.dark_gray.v_max = parse_f32(val, line)?,
            ("vision", "black_v_max") => self.vision.black_v_max = parse_f32(val, line)?,
            ("vision", "black_screen_threshold") => {
                self.vision.black_screen_threshold = parse_f32(val, line)?
            }
            ("vision", "band_width_px") => self.vision.band_width_px = parse_u32(val, line)?,
            ("vision", "gap_tolerance_mult") => {
                self.vision.gap_tolerance_mult = parse_f32(val, line)?
            }
            ("vision", "max_border_px") => self.vision.max_border_px = parse_u32(val, line)?,
            ("vision", "reeling_miss_frames") => {
                self.vision.reeling_miss_frames = parse_u32(val, line)?
            }

            ("controller", "kp") => self.controller.kp = parse_f32(val, line)?,
            ("controller", "kd") => self.controller.kd = parse_f32(val, line)?,
            ("controller", "clamp") => self.controller.clamp = parse_f32(val, line)?,
            ("controller", "approaching_damping") => {
                self.controller.approaching_damping = parse_f32(val, line)?
            }
            ("controller", "chasing_damping") => {
                self.controller.chasing_damping = parse_f32(val, line)?
            }
            ("controller", "target_hz") => self.controller.target_hz = parse_u32(val, line)?,
            ("controller", "min_dt_s") => self.controller.min_dt_s = parse_f32(val, line)?,
            ("controller", "max_dt_s") => self.controller.max_dt_s = parse_f32(val, line)?,
            ("controller", "state_resend_interval_s") => {
                self.controller.state_resend_interval_s = parse_f32(val, line)?
            }

            ("timings", "cast_hold_s") => self.timings.cast_hold_s = parse_f32(val, line)?,
            ("timings", "recast_timeout_s") => self.timings.recast_timeout_s = parse_f32(val, line)?,
            ("timings", "post_fish_delay_s") => {
                self.timings.post_fish_delay_s = parse_f32(val, line)?
            }
            ("timings", "min_catch_duration_s") => {
                self.timings.min_catch_duration_s = parse_f32(val, line)?
            }
            ("timings", "scan_loop_delay_s") => {
                self.timings.scan_loop_delay_s = parse_f32(val, line)?
            }
            ("timings", "rod_select_delay_s") => {
                self.timings.rod_select_delay_s = parse_f32(val, line)?
            }
            ("timings", "cursor_move_delay_s") => {
                self.timings.cursor_move_delay_s = parse_f32(val, line)?
            }
            ("timings", "roblox_focus_delay_s") => {
                self.timings.roblox_focus_delay_s = parse_f32(val, line)?
            }
            ("timings", "roblox_post_focus_delay_s") => {
                self.timings.roblox_post_focus_delay_s = parse_f32(val, line)?
            }
            ("timings", "pre_cast_e_delay_s") => {
                self.timings.pre_cast_e_delay_s = parse_f32(val, line)?
            }
            ("timings", "pre_cast_click_delay_s") => {
                self.timings.pre_cast_click_delay_s = parse_f32(val, line)?
            }
            ("timings", "pre_cast_type_delay_s") => {
                self.timings.pre_cast_type_delay_s = parse_f32(val, line)?
            }
            ("timings", "store_fruit_hotkey_delay_s") => {
                self.timings.store_fruit_hotkey_delay_s = parse_f32(val, line)?
            }
            ("timings", "store_fruit_click_delay_s") => {
                self.timings.store_fruit_click_delay_s = parse_f32(val, line)?
            }
            ("timings", "store_fruit_shift_delay_s") => {
                self.timings.store_fruit_shift_delay_s = parse_f32(val, line)?
            }
            ("timings", "store_fruit_backspace_delay_s") => {
                self.timings.store_fruit_backspace_delay_s = parse_f32(val, line)?
            }
            ("timings", "auto_select_bait_delay_s") => {
                self.timings.auto_select_bait_delay_s = parse_f32(val, line)?
            }

            ("automation", "rod_hotkey") => self.automation.rod_hotkey = unquote(val),
            ("automation", "anything_else_hotkey") => {
                self.automation.anything_else_hotkey = unquote(val)
            }
            ("automation", "devil_fruit_hotkey") => {
                self.automation.devil_fruit_hotkey = unquote(val)
            }
            ("automation", "auto_select_top_bait") => {
                self.automation.auto_select_top_bait = parse_bool(val, line)?
            }
            ("automation", "auto_buy_common_bait") => {
                self.automation.auto_buy_common_bait = parse_bool(val, line)?
            }
            ("automation", "loops_per_purchase") => {
                self.automation.loops_per_purchase = parse_u32(val, line)?
            }
            ("automation", "auto_store_devil_fruit") => {
                self.automation.auto_store_devil_fruit = parse_bool(val, line)?
            }
            ("automation", "store_fruit_every_n_catches") => {
                self.automation.store_fruit_every_n_catches = parse_u32(val, line)?
            }
            ("automation", "anti_afk_enabled") => {
                self.automation.anti_afk_enabled = parse_bool(val, line)?
            }
            ("automation", "anti_afk_interval_s") => {
                self.automation.anti_afk_interval_s = parse_f32(val, line)?
            }
            ("automation", "anti_macro_enabled") => {
                self.automation.anti_macro_enabled = parse_bool(val, line)?
            }
            ("automation", "anti_macro_interval_s") => {
                self.automation.anti_macro_interval_s = parse_f32(val, line)?
            }
            ("automation", "focus_roblox_on_start") => {
                self.automation.focus_roblox_on_start = parse_bool(val, line)?
            }

            ("hotkeys", "toggle_run") => self.hotkeys.toggle_run = unquote(val),
            ("hotkeys", "capture_snapshot") => self.hotkeys.capture_snapshot = unquote(val),
            ("hotkeys", "exit") => self.hotkeys.exit = unquote(val),

            ("platform", "monitor_index") => {
                self.platform.monitor_index = parse_u32(val, line)?
            }
            ("platform", "wayland_restore_token") => {
                self.platform.wayland_restore_token = unquote(val)
            }

            ("webhook", "enabled") => self.webhook.enabled = parse_bool(val, line)?,
            ("webhook", "url") => self.webhook.url = unquote(val),

            _ => {
                // Clave o sección desconocida: ignorar para compatibilidad hacia adelante.
            }
        }
        Ok(())
    }

    /// Valida invariantes de rangos, coordenadas y tiempos antes de ejecutar el macro.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !self.roi.area.is_valid() {
            return Err(ConfigError::Validation(
                "ROI inválida: x1/y1/x2/y2 deben estar en [0, 1] con x1 < x2 y y1 < y2".to_string(),
            ));
        }

        let pts = [
            ("water_point", self.points.water_point),
            ("left_point", self.points.left_point),
            ("middle_point", self.points.middle_point),
            ("right_point", self.points.right_point),
            ("store_fruit_point", self.points.store_fruit_point),
            ("bait_point", self.points.bait_point),
        ];
        for (name, pt) in pts {
            if !pt.is_valid() {
                return Err(ConfigError::Validation(format!(
                    "Punto '{name}' fuera de [0.0, 1.0]: ({}, {})",
                    pt.x, pt.y
                )));
            }
        }

        for (name, range) in [
            ("blue", self.vision.blue),
            ("white", self.vision.white),
            ("dark_gray", self.vision.dark_gray),
        ] {
            if !range.is_valid() {
                return Err(ConfigError::Validation(format!(
                    "Rango HSV '{name}' inválido"
                )));
            }
        }

        if !self.vision.black_v_max.is_finite()
            || !(0.0..=1.0).contains(&self.vision.black_v_max)
        {
            return Err(ConfigError::Validation(
                "black_v_max debe estar en [0.0, 1.0]".to_string(),
            ));
        }
        if !self.vision.black_screen_threshold.is_finite()
            || !(0.0..=1.0).contains(&self.vision.black_screen_threshold)
        {
            return Err(ConfigError::Validation(
                "black_screen_threshold debe estar en [0.0, 1.0]".to_string(),
            ));
        }
        if self.vision.band_width_px == 0 {
            return Err(ConfigError::Validation(
                "band_width_px debe ser >= 1".to_string(),
            ));
        }
        if !self.vision.gap_tolerance_mult.is_finite() || self.vision.gap_tolerance_mult < 0.0 {
            return Err(ConfigError::Validation(
                "gap_tolerance_mult debe ser >= 0.0".to_string(),
            ));
        }
        if self.vision.max_border_px > 32 {
            return Err(ConfigError::Validation(
                "max_border_px debe estar en 0..=32".to_string(),
            ));
        }
        if self.vision.reeling_miss_frames == 0 {
            return Err(ConfigError::Validation(
                "reeling_miss_frames debe ser >= 1".to_string(),
            ));
        }

        let c = &self.controller;
        if !c.kp.is_finite() || c.kp < 0.0 {
            return Err(ConfigError::Validation("kp debe ser >= 0.0".to_string()));
        }
        if !c.kd.is_finite() || c.kd < 0.0 {
            return Err(ConfigError::Validation("kd debe ser >= 0.0".to_string()));
        }
        if !c.clamp.is_finite() || c.clamp <= 0.0 {
            return Err(ConfigError::Validation("clamp debe ser > 0.0".to_string()));
        }
        if !c.approaching_damping.is_finite() || c.approaching_damping < 0.0 {
            return Err(ConfigError::Validation(
                "approaching_damping debe ser >= 0.0".to_string(),
            ));
        }
        if !c.chasing_damping.is_finite() || c.chasing_damping < 0.0 {
            return Err(ConfigError::Validation(
                "chasing_damping debe ser >= 0.0".to_string(),
            ));
        }
        if c.target_hz == 0 {
            return Err(ConfigError::Validation(
                "target_hz debe ser >= 1".to_string(),
            ));
        }
        if !c.min_dt_s.is_finite()
            || !c.max_dt_s.is_finite()
            || c.min_dt_s <= 0.0
            || c.max_dt_s < c.min_dt_s
        {
            return Err(ConfigError::Validation(
                "min_dt_s/max_dt_s inválidos (0 < min_dt_s <= max_dt_s)".to_string(),
            ));
        }
        if !c.state_resend_interval_s.is_finite() || c.state_resend_interval_s <= 0.0 {
            return Err(ConfigError::Validation(
                "state_resend_interval_s debe ser > 0.0".to_string(),
            ));
        }

        let t = &self.timings;
        let non_neg_times = [
            ("cast_hold_s", t.cast_hold_s),
            ("recast_timeout_s", t.recast_timeout_s),
            ("post_fish_delay_s", t.post_fish_delay_s),
            ("min_catch_duration_s", t.min_catch_duration_s),
            ("scan_loop_delay_s", t.scan_loop_delay_s),
            ("rod_select_delay_s", t.rod_select_delay_s),
            ("cursor_move_delay_s", t.cursor_move_delay_s),
            ("roblox_focus_delay_s", t.roblox_focus_delay_s),
            ("roblox_post_focus_delay_s", t.roblox_post_focus_delay_s),
            ("pre_cast_e_delay_s", t.pre_cast_e_delay_s),
            ("pre_cast_click_delay_s", t.pre_cast_click_delay_s),
            ("pre_cast_type_delay_s", t.pre_cast_type_delay_s),
            ("store_fruit_hotkey_delay_s", t.store_fruit_hotkey_delay_s),
            ("store_fruit_click_delay_s", t.store_fruit_click_delay_s),
            ("store_fruit_shift_delay_s", t.store_fruit_shift_delay_s),
            (
                "store_fruit_backspace_delay_s",
                t.store_fruit_backspace_delay_s,
            ),
            ("auto_select_bait_delay_s", t.auto_select_bait_delay_s),
            ("anti_afk_interval_s", self.automation.anti_afk_interval_s),
            (
                "anti_macro_interval_s",
                self.automation.anti_macro_interval_s,
            ),
        ];
        for (name, val) in non_neg_times {
            if !val.is_finite() || val < 0.0 {
                return Err(ConfigError::Validation(format!(
                    "Tiempo '{name}' no puede ser negativo ni NaN"
                )));
            }
        }
        if self.automation.loops_per_purchase == 0 {
            return Err(ConfigError::Validation(
                "loops_per_purchase debe ser >= 1".to_string(),
            ));
        }
        if self.automation.store_fruit_every_n_catches == 0 {
            return Err(ConfigError::Validation(
                "store_fruit_every_n_catches debe ser >= 1".to_string(),
            ));
        }

        Ok(())
    }

    /// Aplica un preset de velocidad/estabilidad preservando calibración (`roi`, `points`),
    /// plataforma (`monitor_index`, `wayland_restore_token`), atajos, webhook, rangos HSV,
    /// `recast_timeout_s` y toggles/teclas de automatización.
    pub fn apply_preset(&mut self, preset: ConfigPreset) {
        let t = &mut self.timings;
        match preset {
            ConfigPreset::Default => {
                t.rod_select_delay_s = 0.50;
                t.auto_select_bait_delay_s = 0.50;
                t.cursor_move_delay_s = 0.05;
                t.cast_hold_s = 1.00;
                t.post_fish_delay_s = 2.00;
                t.scan_loop_delay_s = 0.05;
                t.min_catch_duration_s = 0.50;
                t.pre_cast_e_delay_s = 3.00;
                t.pre_cast_click_delay_s = 3.00;
                t.pre_cast_type_delay_s = 3.00;
                t.store_fruit_hotkey_delay_s = 1.00;
                t.store_fruit_click_delay_s = 2.00;
                t.store_fruit_shift_delay_s = 0.50;
                t.store_fruit_backspace_delay_s = 1.50;
                t.roblox_focus_delay_s = 0.20;
                t.roblox_post_focus_delay_s = 1.00;
                self.controller.target_hz = 60;
                self.controller.state_resend_interval_s = 0.50;
                self.vision.reeling_miss_frames = 5;
            }
            ConfigPreset::Fast => {
                t.rod_select_delay_s = 0.18;
                t.auto_select_bait_delay_s = 0.18;
                t.cursor_move_delay_s = 0.02;
                t.cast_hold_s = 0.85;
                t.post_fish_delay_s = 0.70;
                t.scan_loop_delay_s = 0.025;
                t.min_catch_duration_s = 0.35;
                t.pre_cast_e_delay_s = 1.20;
                t.pre_cast_click_delay_s = 1.20;
                t.pre_cast_type_delay_s = 1.20;
                t.store_fruit_hotkey_delay_s = 0.45;
                t.store_fruit_click_delay_s = 0.85;
                t.store_fruit_shift_delay_s = 0.22;
                t.store_fruit_backspace_delay_s = 0.65;
                t.roblox_focus_delay_s = 0.10;
                t.roblox_post_focus_delay_s = 0.45;
                self.controller.target_hz = 90;
                self.controller.state_resend_interval_s = 0.35;
                self.vision.reeling_miss_frames = 4;
            }
            ConfigPreset::Safe => {
                t.rod_select_delay_s = 0.75;
                t.auto_select_bait_delay_s = 0.75;
                t.cursor_move_delay_s = 0.09;
                t.cast_hold_s = 1.10;
                t.post_fish_delay_s = 2.80;
                t.scan_loop_delay_s = 0.08;
                t.min_catch_duration_s = 0.65;
                t.pre_cast_e_delay_s = 4.00;
                t.pre_cast_click_delay_s = 4.00;
                t.pre_cast_type_delay_s = 4.00;
                t.store_fruit_hotkey_delay_s = 1.40;
                t.store_fruit_click_delay_s = 2.60;
                t.store_fruit_shift_delay_s = 0.70;
                t.store_fruit_backspace_delay_s = 2.00;
                t.roblox_focus_delay_s = 0.35;
                t.roblox_post_focus_delay_s = 1.50;
                self.controller.target_hz = 45;
                self.controller.state_resend_interval_s = 0.60;
                self.vision.reeling_miss_frames = 8;
            }
        }
    }

    /// Serializa la configuración a formato INI legible con comentarios.
    pub fn to_ini(&self) -> String {
        format!(
            "\
# Configuración generada por gpo-fisher
# Coordenadas normalizadas en [0.0, 1.0].

[roi]
x1 = {:.5}
y1 = {:.5}
x2 = {:.5}
y2 = {:.5}

[points]
water_x = {:.5}
water_y = {:.5}
left_x = {:.5}
left_y = {:.5}
middle_x = {:.5}
middle_y = {:.5}
right_x = {:.5}
right_y = {:.5}
store_fruit_x = {:.5}
store_fruit_y = {:.5}
bait_x = {:.5}
bait_y = {:.5}

[vision]
blue_h_min = {:.2}
blue_h_max = {:.2}
blue_s_min = {:.3}
blue_s_max = {:.3}
blue_v_min = {:.3}
blue_v_max = {:.3}
white_h_min = {:.2}
white_h_max = {:.2}
white_s_min = {:.3}
white_s_max = {:.3}
white_v_min = {:.3}
white_v_max = {:.3}
dark_gray_h_min = {:.2}
dark_gray_h_max = {:.2}
dark_gray_s_min = {:.3}
dark_gray_s_max = {:.3}
dark_gray_v_min = {:.3}
dark_gray_v_max = {:.3}
black_v_max = {:.3}
black_screen_threshold = {:.3}
band_width_px = {}
gap_tolerance_mult = {:.2}
max_border_px = {}
reeling_miss_frames = {}

[controller]
kp = {:.2}
kd = {:.2}
clamp = {:.2}
approaching_damping = {:.2}
chasing_damping = {:.2}
target_hz = {}
min_dt_s = {:.4}
max_dt_s = {:.4}
state_resend_interval_s = {:.2}

[timings]
cast_hold_s = {:.2}
recast_timeout_s = {:.2}
post_fish_delay_s = {:.2}
min_catch_duration_s = {:.2}
scan_loop_delay_s = {:.3}
rod_select_delay_s = {:.2}
cursor_move_delay_s = {:.2}
roblox_focus_delay_s = {:.2}
roblox_post_focus_delay_s = {:.2}
pre_cast_e_delay_s = {:.2}
pre_cast_click_delay_s = {:.2}
pre_cast_type_delay_s = {:.2}
store_fruit_hotkey_delay_s = {:.2}
store_fruit_click_delay_s = {:.2}
store_fruit_shift_delay_s = {:.2}
store_fruit_backspace_delay_s = {:.2}
auto_select_bait_delay_s = {:.2}

[automation]
rod_hotkey = {}
anything_else_hotkey = {}
devil_fruit_hotkey = {}
auto_select_top_bait = {}
auto_buy_common_bait = {}
loops_per_purchase = {}
auto_store_devil_fruit = {}
store_fruit_every_n_catches = {}
anti_afk_enabled = {}
anti_afk_interval_s = {:.1}
anti_macro_enabled = {}
anti_macro_interval_s = {:.2}
focus_roblox_on_start = {}

[hotkeys]
toggle_run = {}
capture_snapshot = {}
exit = {}

[platform]
monitor_index = {}
wayland_restore_token = \"{}\"

[webhook]
enabled = {}
url = \"{}\"
",
            self.roi.area.x1,
            self.roi.area.y1,
            self.roi.area.x2,
            self.roi.area.y2,
            self.points.water_point.x,
            self.points.water_point.y,
            self.points.left_point.x,
            self.points.left_point.y,
            self.points.middle_point.x,
            self.points.middle_point.y,
            self.points.right_point.x,
            self.points.right_point.y,
            self.points.store_fruit_point.x,
            self.points.store_fruit_point.y,
            self.points.bait_point.x,
            self.points.bait_point.y,
            self.vision.blue.h_min,
            self.vision.blue.h_max,
            self.vision.blue.s_min,
            self.vision.blue.s_max,
            self.vision.blue.v_min,
            self.vision.blue.v_max,
            self.vision.white.h_min,
            self.vision.white.h_max,
            self.vision.white.s_min,
            self.vision.white.s_max,
            self.vision.white.v_min,
            self.vision.white.v_max,
            self.vision.dark_gray.h_min,
            self.vision.dark_gray.h_max,
            self.vision.dark_gray.s_min,
            self.vision.dark_gray.s_max,
            self.vision.dark_gray.v_min,
            self.vision.dark_gray.v_max,
            self.vision.black_v_max,
            self.vision.black_screen_threshold,
            self.vision.band_width_px,
            self.vision.gap_tolerance_mult,
            self.vision.max_border_px,
            self.vision.reeling_miss_frames,
            self.controller.kp,
            self.controller.kd,
            self.controller.clamp,
            self.controller.approaching_damping,
            self.controller.chasing_damping,
            self.controller.target_hz,
            self.controller.min_dt_s,
            self.controller.max_dt_s,
            self.controller.state_resend_interval_s,
            self.timings.cast_hold_s,
            self.timings.recast_timeout_s,
            self.timings.post_fish_delay_s,
            self.timings.min_catch_duration_s,
            self.timings.scan_loop_delay_s,
            self.timings.rod_select_delay_s,
            self.timings.cursor_move_delay_s,
            self.timings.roblox_focus_delay_s,
            self.timings.roblox_post_focus_delay_s,
            self.timings.pre_cast_e_delay_s,
            self.timings.pre_cast_click_delay_s,
            self.timings.pre_cast_type_delay_s,
            self.timings.store_fruit_hotkey_delay_s,
            self.timings.store_fruit_click_delay_s,
            self.timings.store_fruit_shift_delay_s,
            self.timings.store_fruit_backspace_delay_s,
            self.timings.auto_select_bait_delay_s,
            self.automation.rod_hotkey,
            self.automation.anything_else_hotkey,
            self.automation.devil_fruit_hotkey,
            self.automation.auto_select_top_bait,
            self.automation.auto_buy_common_bait,
            self.automation.loops_per_purchase,
            self.automation.auto_store_devil_fruit,
            self.automation.store_fruit_every_n_catches,
            self.automation.anti_afk_enabled,
            self.automation.anti_afk_interval_s,
            self.automation.anti_macro_enabled,
            self.automation.anti_macro_interval_s,
            self.automation.focus_roblox_on_start,
            self.hotkeys.toggle_run,
            self.hotkeys.capture_snapshot,
            self.hotkeys.exit,
            self.platform.monitor_index,
            self.platform.wayland_restore_token,
            self.webhook.enabled,
            self.webhook.url,
        )
    }

    /// Carga `path` si existe; si no existe, crea el archivo con los valores óptimos
    /// por defecto y devuelve `(config, true)`.
    pub fn load_or_create(path: &Path) -> Result<(Self, bool), ConfigError> {
        if path.exists() {
            let content = fs::read_to_string(path).map_err(|e| ConfigError::Io(e.to_string()))?;
            let cfg = Self::parse(&content)?;
            return Ok((cfg, false));
        }

        let cfg = Self::optimized_defaults();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| ConfigError::Io(e.to_string()))?;
            }
        }
        fs::write(path, cfg.to_ini()).map_err(|e| ConfigError::Io(e.to_string()))?;
        Ok((cfg, true))
    }

    /// Persiste la configuración actual en `path`.
    pub fn save_to(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| ConfigError::Io(e.to_string()))?;
            }
        }
        fs::write(path, self.to_ini()).map_err(|e| ConfigError::Io(e.to_string()))
    }
}

fn strip_inline_comment(val: &str) -> String {
    let mut in_quotes = false;
    for (idx, ch) in val.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' | ';' if !in_quotes => return val[..idx].trim().to_string(),
            _ => {}
        }
    }
    val.to_string()
}

fn unquote(val: &str) -> String {
    let t = val.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn parse_f32(val: &str, line: usize) -> Result<f32, ConfigError> {
    val.parse::<f32>().map_err(|_| ConfigError::Parse {
        line,
        message: format!("número decimal inválido: '{val}'"),
    })
}

fn parse_u32(val: &str, line: usize) -> Result<u32, ConfigError> {
    val.parse::<u32>().map_err(|_| ConfigError::Parse {
        line,
        message: format!("entero positivo inválido: '{val}'"),
    })
}

fn parse_bool(val: &str, line: usize) -> Result<bool, ConfigError> {
    match val.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "si" | "sí" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(ConfigError::Parse {
            line,
            message: format!("booleano inválido: '{val}'"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_auto_select_top_bait_persistence() {
        let mut cfg = Config::optimized_defaults();
        cfg.automation.auto_select_top_bait = false;
        cfg.points.bait_point = NormPoint {
            x: 0.33333,
            y: 0.66667,
        };
        let ini = cfg.to_ini();
        let parsed = Config::parse(&ini).expect("parse roundtrip");
        assert!(!parsed.automation.auto_select_top_bait);
        assert!((parsed.points.bait_point.x - 0.33333).abs() < 1e-4);
        assert!((parsed.points.bait_point.y - 0.66667).abs() < 1e-4);
    }

    #[test]
    fn partial_config_keeps_optimized_defaults() {
        let partial = "[controller]\nkp = 1.25\n# comentario\n";
        let cfg = Config::parse(partial).expect("partial ini");
        assert!((cfg.controller.kp - 1.25).abs() < 1e-4);
        assert!(cfg.automation.auto_select_top_bait);
        assert_eq!(cfg.vision.band_width_px, 3);
        assert!((cfg.points.bait_point.x - 0.50078).abs() < 1e-4);
    }

    #[test]
    fn rejects_corrupt_and_out_of_range_values() {
        assert!(Config::parse("[roi]\nlinea_sin_igual\n").is_err());
        assert!(Config::parse("[roi]\nx1 = 1.5\n").is_err());
        assert!(Config::parse("[controller]\nkp = -0.2\n").is_err());
        assert!(Config::parse("[vision]\nband_width_px = 0\n").is_err());
    }

    #[test]
    fn load_or_create_generates_default_file() {
        let mut path = std::env::temp_dir();
        let unique = format!(
            "gpo_fisher_cfg_test_{}_{}.ini",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        path.push(unique);

        let (cfg, created) = Config::load_or_create(&path).expect("create config");
        assert!(created);
        assert!(path.exists());
        assert!(cfg.automation.auto_select_top_bait);

        let (cfg2, created2) = Config::load_or_create(&path).expect("reload config");
        assert!(!created2);
        assert_eq!(cfg.controller.kp, cfg2.controller.kp);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn monitor_index_default_parse_and_roundtrip() {
        let defaults = Config::optimized_defaults();
        assert_eq!(defaults.platform.monitor_index, 0);

        // Retrocompatibilidad: clave ausente mantiene default 0.
        let legacy = "[platform]\nwayland_restore_token = \"abc\"\n";
        let parsed_legacy = Config::parse(legacy).expect("parse legacy platform");
        assert_eq!(parsed_legacy.platform.monitor_index, 0);
        assert_eq!(parsed_legacy.platform.wayland_restore_token, "abc");

        // Parse explícito y roundtrip.
        let explicit = "[platform]\nmonitor_index = 1\n";
        let mut parsed = Config::parse(explicit).expect("parse monitor_index");
        assert_eq!(parsed.platform.monitor_index, 1);
        let reparsed = Config::parse(&parsed.to_ini()).expect("roundtrip monitor_index");
        assert_eq!(reparsed.platform.monitor_index, 1);

        // Valor no válido rechazado.
        assert!(Config::parse("[platform]\nmonitor_index = -1\n").is_err());
        assert!(Config::parse("[platform]\nmonitor_index = dos\n").is_err());

        parsed.platform.monitor_index = 2;
        assert!(parsed.to_ini().contains("monitor_index = 2"));
    }

    #[test]
    fn detection_tuning_fields_defaults_compat_and_validation() {
        let defaults = Config::optimized_defaults();
        assert_eq!(defaults.vision.max_border_px, 6);
        assert_eq!(defaults.vision.reeling_miss_frames, 5);
        assert!((defaults.timings.min_catch_duration_s - 0.50).abs() < 1e-4);

        // Retrocompatibilidad si faltan claves nuevas.
        let legacy = "[vision]\nband_width_px = 3\n[timings]\ncast_hold_s = 1.0\n";
        let parsed = Config::parse(legacy).expect("parse legacy tuning");
        assert_eq!(parsed.vision.max_border_px, 6);
        assert_eq!(parsed.vision.reeling_miss_frames, 5);
        assert!((parsed.timings.min_catch_duration_s - 0.50).abs() < 1e-4);

        // Roundtrip.
        let custom = Config::parse(
            "[vision]\nmax_border_px = 4\nreeling_miss_frames = 7\n[timings]\nmin_catch_duration_s = 0.80\n",
        )
        .expect("parse custom tuning");
        let reparsed = Config::parse(&custom.to_ini()).expect("roundtrip tuning");
        assert_eq!(reparsed.vision.max_border_px, 4);
        assert_eq!(reparsed.vision.reeling_miss_frames, 7);
        assert!((reparsed.timings.min_catch_duration_s - 0.80).abs() < 1e-4);

        // Validación de límites.
        assert!(Config::parse("[vision]\nmax_border_px = 33\n").is_err());
        assert!(Config::parse("[vision]\nreeling_miss_frames = 0\n").is_err());
        assert!(Config::parse("[timings]\nmin_catch_duration_s = -0.1\n").is_err());
    }

    #[test]
    fn store_fruit_every_n_catches_compat_and_validation() {
        let defaults = Config::optimized_defaults();
        assert_eq!(defaults.automation.store_fruit_every_n_catches, 10);

        // Retrocompatibilidad: clave ausente mantiene default 10.
        let legacy = "[automation]\nauto_store_devil_fruit = true\n";
        let parsed = Config::parse(legacy).expect("parse legacy store interval");
        assert_eq!(parsed.automation.store_fruit_every_n_catches, 10);

        // Roundtrip.
        let custom = Config::parse("[automation]\nstore_fruit_every_n_catches = 5\n")
            .expect("parse custom store interval");
        let reparsed = Config::parse(&custom.to_ini()).expect("roundtrip store interval");
        assert_eq!(reparsed.automation.store_fruit_every_n_catches, 5);

        // Rechaza 0.
        assert!(Config::parse("[automation]\nstore_fruit_every_n_catches = 0\n").is_err());
    }

    #[test]
    fn apply_preset_changes_speed_and_preserves_calibration() {
        let mut cfg = Config::optimized_defaults();
        cfg.roi.area = NormRect {
            x1: 0.1,
            y1: 0.2,
            x2: 0.3,
            y2: 0.8,
        };
        cfg.points.water_point = NormPoint { x: 0.42, y: 0.21 };
        cfg.platform.monitor_index = 1;
        cfg.platform.wayland_restore_token = "tok-xyz".to_string();
        cfg.automation.auto_store_devil_fruit = true;
        cfg.automation.store_fruit_every_n_catches = 7;
        cfg.timings.recast_timeout_s = 45.0;
        cfg.vision.blue.s_max = 0.72;
        cfg.hotkeys.toggle_run = "F4".to_string();
        cfg.webhook.enabled = true;
        cfg.webhook.url = "https://example.invalid/hook".to_string();

        cfg.apply_preset(ConfigPreset::Fast);
        assert_eq!(cfg.controller.target_hz, 90);
        assert!((cfg.timings.rod_select_delay_s - 0.18).abs() < 1e-4);
        assert_eq!(cfg.vision.reeling_miss_frames, 4);

        // Preservación estricta de calibración y ajustes del usuario.
        assert!((cfg.roi.area.x1 - 0.1).abs() < 1e-5);
        assert!((cfg.points.water_point.x - 0.42).abs() < 1e-5);
        assert_eq!(cfg.platform.monitor_index, 1);
        assert_eq!(cfg.platform.wayland_restore_token, "tok-xyz");
        assert!(cfg.automation.auto_store_devil_fruit);
        assert_eq!(cfg.automation.store_fruit_every_n_catches, 7);
        assert!((cfg.timings.recast_timeout_s - 45.0).abs() < 1e-4);
        assert!((cfg.vision.blue.s_max - 0.72).abs() < 1e-4);
        assert_eq!(cfg.hotkeys.toggle_run, "F4");
        assert!(cfg.webhook.enabled);

        cfg.apply_preset(ConfigPreset::Safe);
        assert_eq!(cfg.controller.target_hz, 45);
        assert_eq!(cfg.vision.reeling_miss_frames, 8);
        assert!((cfg.timings.post_fish_delay_s - 2.80).abs() < 1e-4);

        cfg.apply_preset(ConfigPreset::Default);
        assert_eq!(cfg.controller.target_hz, 60);
        assert_eq!(cfg.vision.reeling_miss_frames, 5);
        assert!((cfg.timings.post_fish_delay_s - 2.00).abs() < 1e-4);
    }
}
