//! Punto de entrada de la biblioteca `gpo-platform`.
//!
//! **Propósito:** Abstraer los backends específicos del sistema operativo
//! (Windows Win32/GDI, macOS ScreenCaptureKit/CGEvent vía `xcap` + `enigo`,
//! Linux X11/Wayland y un backend `mock` multiplataforma para pruebas y `--dry-run`).
//!
//! **Quién lo llama:** El hilo worker de `gpo-gui` al iniciar la sesión de pesca
//! o al ejecutar una comprobación previa de permisos.
//!
//! **Traits de `gpo-core` implementados:** [`CaptureBackend`], [`InputBackend`],
//! [`HotkeyBackend`] y [`Clock`].
//!
//! **Permisos del SO:** Utiliza únicamente APIs externas legítimas con permisos
//! otorgados por el usuario (portal XDG ScreenCast en Wayland, Grabación de pantalla
//! y Accesibilidad en macOS, DPI/GDI/SendInput estándar en Windows). Sin inyección,
//! sin lectura/escritura de memoria del juego y sin evasión anti-cheat.

pub mod mock;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

use std::fmt;

use gpo_core::config::Config;
use gpo_core::{CaptureBackend, Clock, HotkeyBackend, InputBackend, SystemClock};

/// Error devuelto al inicializar los backends de la plataforma actual.
#[derive(Debug)]
pub struct PlatformError(pub String);

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for PlatformError {}

/// Conjunto completo de backends de E/S y temporización entregados a `gpo-gui`.
pub struct PlatformBundle {
    pub capture: Box<dyn CaptureBackend + Send>,
    pub input: Box<dyn InputBackend + Send>,
    pub hotkeys: Box<dyn HotkeyBackend + Send>,
    pub clock: Box<dyn Clock + Send>,
    pub backend_name: &'static str,
    pub warnings: Vec<String>,
    /// Nuevo token de restauración Wayland si el portal devolvió uno en esta sesión.
    pub restore_token: Option<String>,
}

/// Convierte coordenadas en píxeles físicos a coordenadas lógicas usando `scale_factor`.
///
/// Invariante: en pantallas Retina/HiDPI (p. ej. `scale_factor = 2.0`), la captura
/// entrega píxeles físicos, mientras que `CGEvent`/`enigo` en macOS espera puntos lógicos.
/// Valores no finitos o `<= 0.0` se tratan como `1.0` para evitar divisiones por cero.
#[inline]
pub fn phys_to_logical(x: i32, y: i32, scale_factor: f32) -> (i32, i32) {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    (
        (x as f32 / scale).round() as i32,
        (y as f32 / scale).round() as i32,
    )
}

/// Crea un bundle simulado (`mock`) apto para pruebas unitarias y ejecución `--dry-run`.
pub fn create_mock_backends(screen_w: u32, screen_h: u32) -> PlatformBundle {
    let sw = screen_w.max(1);
    let sh = screen_h.max(1);
    PlatformBundle {
        capture: Box::new(mock::MockCapture::new(sw, sh)),
        input: Box::new(mock::MockInput::default()),
        hotkeys: Box::new(mock::MockHotkey::default()),
        clock: Box::new(SystemClock),
        backend_name: "mock",
        warnings: Vec::new(),
        restore_token: None,
    }
}

/// Comprueba de forma no intrusiva si faltan permisos o requisitos en el SO actual.
pub fn check_platform_permissions() -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        windows::check_permissions()
    }
    #[cfg(target_os = "macos")]
    {
        macos::check_permissions()
    }
    #[cfg(target_os = "linux")]
    {
        linux::check_permissions()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        vec!["Sistema operativo sin backend nativo; use el modo mock.".to_string()]
    }
}

/// Inicializa el mejor conjunto de backends disponible para el sistema operativo actual.
pub fn create_platform_backends(cfg: &Config) -> Result<PlatformBundle, PlatformError> {
    #[cfg(target_os = "windows")]
    {
        windows::create_backends(cfg)
    }
    #[cfg(target_os = "macos")]
    {
        macos::create_backends(cfg)
    }
    #[cfg(target_os = "linux")]
    {
        linux::create_backends(cfg)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = cfg;
        Err(PlatformError(
            "Sistema operativo no soportado para captura/entrada nativa.".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpo_core::frame::{FrameBuffer, Rect};
    use gpo_core::{Key, MouseButton};

    #[test]
    fn phys_to_logical_scales_and_guards_invalid_factor() {
        assert_eq!(phys_to_logical(1000, 500, 1.0), (1000, 500));
        assert_eq!(phys_to_logical(1000, 500, 2.0), (500, 250));
        assert_eq!(phys_to_logical(300, 150, 1.5), (200, 100));
        assert_eq!(phys_to_logical(420, 240, 0.0), (420, 240));
        assert_eq!(phys_to_logical(420, 240, f32::NAN), (420, 240));
        assert_eq!(phys_to_logical(420, 240, -2.0), (420, 240));
    }

    #[test]
    fn mock_bundle_supports_all_traits() {
        let mut bundle = create_mock_backends(1280, 720);
        assert_eq!(bundle.backend_name, "mock");
        assert!(bundle.restore_token.is_none());

        let mut frame = FrameBuffer::new_empty();
        let info = bundle.capture.info();
        assert_eq!(info.screen_w, 1280);
        assert_eq!(info.screen_h, 720);

        bundle
            .capture
            .capture_roi(
                Rect {
                    x: 10,
                    y: 20,
                    w: 100,
                    h: 200,
                },
                &mut frame,
            )
            .expect("capture_roi mock");
        assert_eq!(frame.width, 100);
        assert_eq!(frame.height, 200);

        bundle
            .capture
            .capture_full(&mut frame)
            .expect("capture_full mock");
        assert_eq!(frame.width, 1280);
        assert_eq!(frame.height, 720);

        bundle.input.move_mouse(50, 60).expect("move_mouse mock");
        bundle
            .input
            .mouse_down(MouseButton::Left)
            .expect("mouse_down mock");
        bundle
            .input
            .mouse_up(MouseButton::Left)
            .expect("mouse_up mock");
        bundle.input.key_tap(Key::Digit1).expect("key_tap mock");
        assert!(bundle
            .input
            .focus_target_window("Roblox")
            .expect("focus mock"));
        assert_eq!(bundle.hotkeys.poll_action(), None);
        let _ = bundle.clock.now();
    }
}
