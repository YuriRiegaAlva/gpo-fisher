//! Implementaciones simuladas (`mock`) de los traits de `gpo-core`.
//!
//! **Propósito:** Proveer backends deterministas y seguros entre hilos (`Send`)
//! para pruebas unitarias, CI sin servidor gráfico y el modo `--dry-run` de `gpo-gui`.
//!
//! **Quién lo llama:** [`crate::create_mock_backends`] y tests de integración.
//!
//! **Traits de `gpo-core` implementados:** [`CaptureBackend`], [`InputBackend`],
//! [`HotkeyBackend`] y [`Clock`].
//!
//! **Permisos del SO:** Ninguno; no interactúa con el sistema operativo.

use std::collections::VecDeque;
use std::time::Instant;

use gpo_core::frame::{CaptureInfo, FrameBuffer, Rect};
use gpo_core::{
    CaptureBackend, CaptureError, Clock, HotkeyAction, HotkeyBackend, InputBackend, InputError,
    Key, MouseButton,
};

/// Captura sintética que rellena el buffer BGRA con un fondo gris oscuro neutro.
pub struct MockCapture {
    info: CaptureInfo,
}

impl MockCapture {
    /// Crea una captura simulada con resolución `screen_w × screen_h` y escala `1.0`.
    pub fn new(screen_w: u32, screen_h: u32) -> Self {
        Self {
            info: CaptureInfo {
                screen_w: screen_w.max(1),
                screen_h: screen_h.max(1),
                scale_factor: 1.0,
            },
        }
    }

    fn fill_neutral(buf: &mut FrameBuffer, w: u32, h: u32) {
        buf.resize_for(w, h);
        // Fondo gris medio-oscuro opaco (BGRA: 32, 32, 32, 255) para evitar disparar anti-macro negro.
        for px in buf.bgra.as_chunks_mut::<4>().0 {
            px[0] = 32;
            px[1] = 32;
            px[2] = 32;
            px[3] = 255;
        }
    }
}

impl CaptureBackend for MockCapture {
    fn capture_roi(&mut self, roi: Rect, out: &mut FrameBuffer) -> Result<(), CaptureError> {
        if roi.w == 0 || roi.h == 0 {
            return Err(CaptureError::InvalidRoi(
                "ROI vacía (ancho o alto igual a 0)".to_string(),
            ));
        }
        Self::fill_neutral(out, roi.w, roi.h);
        Ok(())
    }

    fn capture_full(&mut self, out: &mut FrameBuffer) -> Result<(), CaptureError> {
        Self::fill_neutral(out, self.info.screen_w, self.info.screen_h);
        Ok(())
    }

    fn info(&self) -> CaptureInfo {
        self.info
    }
}

/// Entrada simulada que registra el último estado del cursor y botones sin emitir eventos al SO.
#[derive(Debug, Default)]
pub struct MockInput {
    pub cursor_x: i32,
    pub cursor_y: i32,
    pub mouse_held: Vec<MouseButton>,
    pub keys_held: Vec<Key>,
}

impl InputBackend for MockInput {
    fn move_mouse(&mut self, x: i32, y: i32) -> Result<(), InputError> {
        self.cursor_x = x;
        self.cursor_y = y;
        Ok(())
    }

    fn mouse_down(&mut self, button: MouseButton) -> Result<(), InputError> {
        if !self.mouse_held.contains(&button) {
            self.mouse_held.push(button);
        }
        Ok(())
    }

    fn mouse_up(&mut self, button: MouseButton) -> Result<(), InputError> {
        self.mouse_held.retain(|b| *b != button);
        Ok(())
    }

    fn key_tap(&mut self, _key: Key) -> Result<(), InputError> {
        Ok(())
    }

    fn key_down(&mut self, key: Key) -> Result<(), InputError> {
        if !self.keys_held.contains(&key) {
            self.keys_held.push(key);
        }
        Ok(())
    }

    fn key_up(&mut self, key: Key) -> Result<(), InputError> {
        self.keys_held.retain(|k| *k != key);
        Ok(())
    }

    fn focus_target_window(&mut self, _title_hint: &str) -> Result<bool, InputError> {
        Ok(true)
    }
}

/// Cola simulada de atajos globales para pruebas deterministas.
#[derive(Debug, Default)]
pub struct MockHotkey {
    queue: VecDeque<HotkeyAction>,
}

impl MockHotkey {
    /// Encola una acción que será entregada por la próxima llamada a [`poll_action`].
    pub fn push(&mut self, action: HotkeyAction) {
        self.queue.push_back(action);
    }
}

impl HotkeyBackend for MockHotkey {
    fn poll_action(&mut self) -> Option<HotkeyAction> {
        self.queue.pop_front()
    }
}

/// Reloj simulado con tiempo monotónico real sin bloqueo largo para pruebas.
#[derive(Debug, Default, Clone, Copy)]
pub struct MockClock;

impl Clock for MockClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep_until(&self, _deadline: Instant) {}
}
