//! Backend nativo de macOS (captura con `xcap`, entrada con `enigo`/`CGEvent` y `global-hotkey`).
//!
//! **Propósito:** Permitir captura de pantalla y automatización de entrada externa
//! en macOS gestionando correctamente el escalado Retina (`phys_to_logical`).
//!
//! **Quién lo llama:** [`crate::create_platform_backends`] y
//! [`crate::check_platform_permissions`] desde el hilo worker de `gpo-gui`.
//!
//! **Traits de `gpo-core` implementados:** [`CaptureBackend`], [`InputBackend`]
//! y [`HotkeyBackend`].
//!
//! **Permisos del SO requeridos:**
//! - **Grabación de pantalla** (`Configuración del Sistema -> Privacidad y seguridad`)
//!   para que `xcap` obtenga píxeles del escritorio.
//! - **Accesibilidad** (`Configuración del Sistema -> Privacidad y seguridad`)
//!   para que `enigo`/`CGEvent` mueva el ratón y envíe teclas.

use std::process::Command;

use enigo::{Button, Coordinate, Direction, Enigo, Key as EnigoKey, Keyboard, Mouse, Settings};
use global_hotkey::hotkey::{Code, HotKey};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use gpo_core::config::Config;
use gpo_core::frame::{CaptureInfo, FrameBuffer, Rect};
use gpo_core::{
    CaptureBackend, CaptureError, HotkeyAction, HotkeyBackend, InputBackend, InputError, Key,
    MouseButton, SystemClock,
};
use xcap::Monitor;

use crate::{phys_to_logical, PlatformBundle, PlatformError};

/// Devuelve avisos accionables sobre permisos obligatorios en macOS.
pub fn check_permissions() -> Vec<String> {
    vec![
        "macOS requiere permisos de 'Grabación de pantalla' y 'Accesibilidad' en Configuración del Sistema -> Privacidad y seguridad."
            .to_string(),
    ]
}

/// Construye el bundle completo para macOS.
pub fn create_backends(cfg: &Config) -> Result<PlatformBundle, PlatformError> {
    let (capture, mut warnings) = XcapCapture::new(cfg.platform.monitor_index)?;
    let scale = capture.info().scale_factor;
    let input = MacosInput::new(scale, capture.origin_x, capture.origin_y)?;
    let (hotkeys, hk_warnings) = MacosHotkeys::new_or_noop(cfg);
    warnings.extend(hk_warnings);
    warnings.extend(check_permissions());

    Ok(PlatformBundle {
        capture: Box::new(capture),
        input: Box::new(input),
        hotkeys: Box::new(hotkeys),
        clock: Box::new(SystemClock),
        backend_name: "macos-xcap-cgevent",
        warnings,
        restore_token: None,
    })
}

/// Captura de pantalla basada en `xcap::Monitor` con conversión RGBA -> BGRA reutilizando buffer.
struct XcapCapture {
    monitor: Monitor,
    origin_x: i32,
    origin_y: i32,
    info: CaptureInfo,
    scratch: FrameBuffer,
}

impl XcapCapture {
    fn new(monitor_index: u32) -> Result<(Self, Vec<String>), PlatformError> {
        let mut monitors = Monitor::all()
            .map_err(|e| PlatformError(format!("No se pudieron enumerar monitores macOS: {e}")))?;
        if monitors.is_empty() {
            return Err(PlatformError(
                "No se encontró ningún monitor en macOS.".to_string(),
            ));
        }

        let mut warnings = Vec::new();
        let idx = monitor_index as usize;
        let monitor = if idx < monitors.len() {
            monitors.swap_remove(idx)
        } else {
            warnings.push(format!(
                "monitor_index={monitor_index} fuera de rango ({} monitor(es)); usando monitor primario.",
                monitors.len()
            ));
            let primary_idx = monitors
                .iter()
                .position(|m| m.is_primary().unwrap_or(false))
                .unwrap_or(0);
            monitors.swap_remove(primary_idx)
        };

        let origin_x = monitor.x().unwrap_or(0);
        let origin_y = monitor.y().unwrap_or(0);
        let width = monitor
            .width()
            .map_err(|e| PlatformError(format!("Error al leer ancho del monitor: {e}")))?;
        let height = monitor
            .height()
            .map_err(|e| PlatformError(format!("Error al leer alto del monitor: {e}")))?;
        let scale_factor = monitor.scale_factor().unwrap_or(1.0);

        Ok((
            Self {
                monitor,
                origin_x,
                origin_y,
                info: CaptureInfo {
                    screen_w: width.max(1),
                    screen_h: height.max(1),
                    scale_factor,
                },
                scratch: FrameBuffer::new_empty(),
            },
            warnings,
        ))
    }

    fn capture_into_scratch(&mut self) -> Result<(), CaptureError> {
        let image = self
            .monitor
            .capture_image()
            .map_err(|e| CaptureError::PermissionDenied(format!("xcap falló: {e}")))?;
        let (w, h) = image.dimensions();
        self.scratch.resize_for(w, h);
        // xcap devuelve RGBA; gpo-core espera BGRA.
        let src = image.as_raw();
        for (dst_px, src_px) in self
            .scratch
            .bgra
            .chunks_exact_mut(4)
            .zip(src.chunks_exact(4))
        {
            dst_px[0] = src_px[2]; // B
            dst_px[1] = src_px[1]; // G
            dst_px[2] = src_px[0]; // R
            dst_px[3] = src_px[3]; // A
        }
        Ok(())
    }
}

impl CaptureBackend for XcapCapture {
    fn capture_roi(&mut self, roi: Rect, out: &mut FrameBuffer) -> Result<(), CaptureError> {
        if roi.w == 0 || roi.h == 0 {
            return Err(CaptureError::InvalidRoi("ROI vacía en macOS".to_string()));
        }
        self.capture_into_scratch()?;
        self.scratch.crop_into(roi, out);
        Ok(())
    }

    fn capture_full(&mut self, out: &mut FrameBuffer) -> Result<(), CaptureError> {
        self.capture_into_scratch()?;
        out.resize_for(self.scratch.width, self.scratch.height);
        out.bgra.copy_from_slice(&self.scratch.bgra);
        Ok(())
    }

    fn info(&self) -> CaptureInfo {
        self.info
    }
}

/// Entrada externa en macOS (`enigo` / `CGEvent`) con escalado Retina automático.
struct MacosInput {
    enigo: Enigo,
    scale_factor: f32,
    origin_x: i32,
    origin_y: i32,
}

impl MacosInput {
    fn new(scale_factor: f32, origin_x: i32, origin_y: i32) -> Result<Self, PlatformError> {
        let enigo = Enigo::new(&Settings::default())
            .map_err(|e| PlatformError(format!("No se pudo inicializar enigo/CGEvent: {e}")))?;
        Ok(Self {
            enigo,
            scale_factor,
            origin_x,
            origin_y,
        })
    }
}

impl InputBackend for MacosInput {
    fn move_mouse(&mut self, x: i32, y: i32) -> Result<(), InputError> {
        // Invariante Retina + multi-monitor: primero desplazamos por el origen
        // del monitor seleccionado y luego convertimos píxeles físicos a puntos lógicos.
        let abs_x = self.origin_x.saturating_add(x);
        let abs_y = self.origin_y.saturating_add(y);
        let (lx, ly) = phys_to_logical(abs_x, abs_y, self.scale_factor);
        self.enigo
            .move_mouse(lx, ly, Coordinate::Abs)
            .map_err(|e| InputError::Backend(format!("move_mouse macOS falló: {e}")))
    }

    fn mouse_down(&mut self, button: MouseButton) -> Result<(), InputError> {
        self.enigo
            .button(map_mouse_button(button), Direction::Press)
            .map_err(|e| InputError::Backend(format!("mouse_down macOS falló: {e}")))
    }

    fn mouse_up(&mut self, button: MouseButton) -> Result<(), InputError> {
        self.enigo
            .button(map_mouse_button(button), Direction::Release)
            .map_err(|e| InputError::Backend(format!("mouse_up macOS falló: {e}")))
    }

    fn key_tap(&mut self, key: Key) -> Result<(), InputError> {
        self.enigo
            .key(map_key(key), Direction::Click)
            .map_err(|e| InputError::Backend(format!("key_tap macOS falló: {e}")))
    }

    fn key_down(&mut self, key: Key) -> Result<(), InputError> {
        self.enigo
            .key(map_key(key), Direction::Press)
            .map_err(|e| InputError::Backend(format!("key_down macOS falló: {e}")))
    }

    fn key_up(&mut self, key: Key) -> Result<(), InputError> {
        self.enigo
            .key(map_key(key), Direction::Release)
            .map_err(|e| InputError::Backend(format!("key_up macOS falló: {e}")))
    }

    fn focus_target_window(&mut self, title_hint: &str) -> Result<bool, InputError> {
        let app_name = title_hint.trim();
        if app_name.is_empty() {
            return Ok(false);
        }
        // Mejor esfuerzo vía `osascript` para activar la aplicación objetivo (p. ej. "Roblox").
        let script = format!(
            "tell application \"System Events\" to set frontmost of first process whose name contains \"{}\" to true",
            app_name.replace('"', "")
        );
        let status = Command::new("osascript").arg("-e").arg(script).status();
        Ok(matches!(status, Ok(s) if s.success()))
    }
}

/// Atajos globales en macOS mediante `global-hotkey`.
struct MacosHotkeys {
    _manager: Option<GlobalHotKeyManager>,
    bindings: Vec<(u32, HotkeyAction)>,
}

impl MacosHotkeys {
    fn new_or_noop(cfg: &Config) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let manager = match GlobalHotKeyManager::new() {
            Ok(m) => m,
            Err(e) => {
                warnings.push(format!(
                    "No se pudo inicializar global-hotkey en macOS ({e}); use los botones de la GUI."
                ));
                return (
                    Self {
                        _manager: None,
                        bindings: Vec::new(),
                    },
                    warnings,
                );
            }
        };

        let mut bindings = Vec::new();
        for (name, action) in [
            (&cfg.hotkeys.toggle_run, HotkeyAction::ToggleRun),
            (&cfg.hotkeys.capture_snapshot, HotkeyAction::CaptureSnapshot),
            (&cfg.hotkeys.exit, HotkeyAction::Exit),
        ] {
            if let Some(code) = parse_hotkey_code(name) {
                let hk = HotKey::new(None, code);
                if let Err(e) = manager.register(hk) {
                    warnings.push(format!("No se pudo registrar atajo '{name}': {e}"));
                } else {
                    bindings.push((hk.id(), action));
                }
            } else {
                warnings.push(format!("Atajo '{name}' no reconocido para macOS."));
            }
        }

        (
            Self {
                _manager: Some(manager),
                bindings,
            },
            warnings,
        )
    }
}

impl HotkeyBackend for MacosHotkeys {
    fn poll_action(&mut self) -> Option<HotkeyAction> {
        if self.bindings.is_empty() {
            return None;
        }
        while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
            if event.state == HotKeyState::Pressed {
                if let Some((_, action)) = self.bindings.iter().find(|(id, _)| *id == event.id) {
                    return Some(*action);
                }
            }
        }
        None
    }
}

fn map_mouse_button(btn: MouseButton) -> Button {
    match btn {
        MouseButton::Left => Button::Left,
        MouseButton::Right => Button::Right,
        MouseButton::Middle => Button::Middle,
    }
}

fn map_key(key: Key) -> EnigoKey {
    match key {
        Key::Digit0 => EnigoKey::Unicode('0'),
        Key::Digit1 => EnigoKey::Unicode('1'),
        Key::Digit2 => EnigoKey::Unicode('2'),
        Key::Digit3 => EnigoKey::Unicode('3'),
        Key::Digit4 => EnigoKey::Unicode('4'),
        Key::Digit5 => EnigoKey::Unicode('5'),
        Key::Digit6 => EnigoKey::Unicode('6'),
        Key::Digit7 => EnigoKey::Unicode('7'),
        Key::Digit8 => EnigoKey::Unicode('8'),
        Key::Digit9 => EnigoKey::Unicode('9'),
        Key::Shift => EnigoKey::Shift,
        Key::Backspace => EnigoKey::Backspace,
        Key::Space => EnigoKey::Space,
        Key::Escape => EnigoKey::Escape,
        Key::Enter => EnigoKey::Return,
        Key::Tab => EnigoKey::Tab,
        Key::Char(c) => EnigoKey::Unicode(c),
        Key::F1 => EnigoKey::F1,
        Key::F2 => EnigoKey::F2,
        Key::F3 => EnigoKey::F3,
    }
}

fn parse_hotkey_code(name: &str) -> Option<Code> {
    match name.trim().to_ascii_uppercase().as_str() {
        "F1" => Some(Code::F1),
        "F2" => Some(Code::F2),
        "F3" => Some(Code::F3),
        "F4" => Some(Code::F4),
        "F5" => Some(Code::F5),
        "F6" => Some(Code::F6),
        "F7" => Some(Code::F7),
        "F8" => Some(Code::F8),
        "F9" => Some(Code::F9),
        "F10" => Some(Code::F10),
        "F11" => Some(Code::F11),
        "F12" => Some(Code::F12),
        _ => None,
    }
}
