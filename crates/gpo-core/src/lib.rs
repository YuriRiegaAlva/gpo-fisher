//! Punto de entrada de la biblioteca `gpo-core`.
//!
//! **Propósito:** Definir la lógica pura (sin dependencias externas ni acceso al SO)
//! para automatizar externamente el minijuego de pesca de GPO: tipos de frame,
//! configuración INI, visión HSV en una sola pasada, controlador PD con clamp y
//! máquina de estados de sesión.
//!
//! **Conexiones:**
//! - `gpo-platform` implementa los traits [`CaptureBackend`], [`InputBackend`],
//!   [`HotkeyBackend`] y [`Clock`].
//! - `gpo-gui` consume `Config`, `FishingSession`, `FrameBuffer`, `analyze_frame` y
//!   los tipos de eventos/estadísticas para mostrar telemetría y calibración.
//!
//! **Tipos principales expuestos:** `CaptureBackend`, `InputBackend`,
//! `HotkeyBackend`, `Clock`, `MouseButton`, `Key`, `HotkeyAction`, `CaptureError`,
//! `InputError`, además de las reexportaciones de los módulos `config`, `controller`,
//! `frame`, `state` y `vision`.

pub mod config;
pub mod controller;
pub mod frame;
pub mod state;
pub mod vision;

use std::fmt;
use std::time::{Duration, Instant};

use frame::{CaptureInfo, FrameBuffer, Rect};

/// Botón del ratón soportado por el backend de entrada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Teclas lógicas emitidas por la máquina de estados hacia `gpo-platform`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Digit0,
    Shift,
    Backspace,
    Space,
    Escape,
    Enter,
    Tab,
    Char(char),
    F1,
    F2,
    F3,
}

impl Key {
    /// Convierte un dígito en carácter (`'0'..='9'`) o tecla alfabética simple a [`Key`].
    pub fn from_hotkey_char(c: char) -> Option<Self> {
        match c {
            '0' => Some(Key::Digit0),
            '1' => Some(Key::Digit1),
            '2' => Some(Key::Digit2),
            '3' => Some(Key::Digit3),
            '4' => Some(Key::Digit4),
            '5' => Some(Key::Digit5),
            '6' => Some(Key::Digit6),
            '7' => Some(Key::Digit7),
            '8' => Some(Key::Digit8),
            '9' => Some(Key::Digit9),
            ' ' => Some(Key::Space),
            c if c.is_ascii_alphanumeric() => Some(Key::Char(c.to_ascii_lowercase())),
            _ => None,
        }
    }

    /// Parsea un nombre de tecla simple (por ejemplo `"1"`, `"e"`, `"f1"`, `"space"`).
    pub fn from_name(name: &str) -> Option<Self> {
        let trimmed = name.trim();
        if trimmed.len() == 1 {
            return trimmed.chars().next().and_then(Self::from_hotkey_char);
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "f1" => Some(Key::F1),
            "f2" => Some(Key::F2),
            "f3" => Some(Key::F3),
            "shift" => Some(Key::Shift),
            "backspace" => Some(Key::Backspace),
            "space" => Some(Key::Space),
            "escape" | "esc" => Some(Key::Escape),
            "enter" | "return" => Some(Key::Enter),
            "tab" => Some(Key::Tab),
            _ => None,
        }
    }
}

/// Acciones globales disparadas por atajos de teclado del sistema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    ToggleRun,
    CaptureSnapshot,
    Exit,
}

/// Errores posibles al capturar la pantalla desde `gpo-platform`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureError {
    PermissionDenied(String),
    DeviceLost(String),
    InvalidRoi(String),
    Timeout,
    Backend(String),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaptureError::PermissionDenied(msg) => write!(f, "Permiso de captura denegado: {msg}"),
            CaptureError::DeviceLost(msg) => write!(f, "Fuente de captura perdida: {msg}"),
            CaptureError::InvalidRoi(msg) => write!(f, "ROI inválida: {msg}"),
            CaptureError::Timeout => write!(f, "Tiempo de espera agotado al capturar"),
            CaptureError::Backend(msg) => write!(f, "Error de captura: {msg}"),
        }
    }
}

impl std::error::Error for CaptureError {}

/// Errores posibles al emitir eventos de ratón/teclado desde `gpo-platform`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputError {
    PermissionDenied(String),
    WindowNotFound(String),
    Backend(String),
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InputError::PermissionDenied(msg) => write!(f, "Permiso de entrada denegado: {msg}"),
            InputError::WindowNotFound(msg) => write!(f, "Ventana objetivo no encontrada: {msg}"),
            InputError::Backend(msg) => write!(f, "Error de entrada: {msg}"),
        }
    }
}

impl std::error::Error for InputError {}

/// Contrato de captura de pantalla implementado por `gpo-platform`.
pub trait CaptureBackend {
    /// Captura únicamente la región `roi` (en píxeles de pantalla) escribiendo en `out`.
    fn capture_roi(&mut self, roi: Rect, out: &mut FrameBuffer) -> Result<(), CaptureError>;

    /// Captura la pantalla completa escribiendo en `out` (útil para el Snapshot Picker).
    fn capture_full(&mut self, out: &mut FrameBuffer) -> Result<(), CaptureError>;

    /// Devuelve dimensiones lógicas/físicas y factor de escala del monitor activo.
    fn info(&self) -> CaptureInfo;
}

/// Contrato de entrada externa de ratón/teclado implementado por `gpo-platform`.
pub trait InputBackend {
    /// Mueve el cursor a la posición absoluta `(x, y)` en píxeles.
    fn move_mouse(&mut self, x: i32, y: i32) -> Result<(), InputError>;

    /// Mantiene presionado un botón del ratón.
    fn mouse_down(&mut self, button: MouseButton) -> Result<(), InputError>;

    /// Suelta un botón del ratón.
    fn mouse_up(&mut self, button: MouseButton) -> Result<(), InputError>;

    /// Pulsación completa (presionar y soltar) de una tecla.
    fn key_tap(&mut self, key: Key) -> Result<(), InputError>;

    /// Mantiene presionada una tecla.
    fn key_down(&mut self, key: Key) -> Result<(), InputError>;

    /// Suelta una tecla.
    fn key_up(&mut self, key: Key) -> Result<(), InputError>;

    /// Escribe una cadena literal (por ejemplo, cantidad de cebo a comprar).
    fn type_text(&mut self, text: &str) -> Result<(), InputError> {
        for ch in text.chars() {
            if let Some(key) = Key::from_hotkey_char(ch) {
                self.key_tap(key)?;
            }
        }
        Ok(())
    }

    /// Intenta enfocar la ventana objetivo cuyo título contenga `title_hint`.
    /// Devuelve `true` si se logró enfocar una ventana coincidente.
    fn focus_target_window(&mut self, title_hint: &str) -> Result<bool, InputError>;
}

/// Contrato para sondear atajos globales desde `gpo-platform`.
pub trait HotkeyBackend {
    /// Devuelve la siguiente acción de atajo pendiente, si existe.
    fn poll_action(&mut self) -> Option<HotkeyAction>;
}

/// Abstracción de reloj monotónico para permitir pruebas deterministas en `gpo-core`.
pub trait Clock {
    /// Instante monotónico actual.
    fn now(&self) -> Instant;

    /// Duerme hasta el instante `deadline` (si ya pasó, retorna inmediatamente).
    fn sleep_until(&self, deadline: Instant);
}

/// Implementación real de [`Clock`] respaldada por `std::time::Instant`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep_until(&self, deadline: Instant) {
        let now = Instant::now();
        if deadline > now {
            std::thread::sleep(deadline.duration_since(now));
        }
    }
}

/// Helper para construir duraciones en segundos evitando pánicos por valores negativos o NaN.
#[inline]
pub(crate) fn duration_from_secs_clamped(secs: f32) -> Duration {
    if !secs.is_finite() || secs <= 0.0 {
        Duration::ZERO
    } else {
        Duration::from_secs_f32(secs)
    }
}
