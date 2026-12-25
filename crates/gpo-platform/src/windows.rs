//! Backend nativo de Windows (Win32 DPI Per-Monitor v2, GDI `BitBlt`, `SendInput`, `GetAsyncKeyState`).
//!
//! **Propósito:** Maximizar la precisión temporal (1 ms vía `timeBeginPeriod(1)` con RAII)
//! y minimizar asignaciones por frame reutilizando un compatible DC y un DIB section GDI.
//!
//! **Quién lo llama:** [`crate::create_platform_backends`] y
//! [`crate::check_platform_permissions`] desde el hilo worker de `gpo-gui`.
//!
//! **Traits de `gpo-core` implementados:** [`CaptureBackend`], [`InputBackend`],
//! [`HotkeyBackend`] y [`Clock`].
//!
//! **Permisos del SO:** APIs Win32 externas legítimas; si la ventana objetivo se
//! ejecuta con privilegios de administrador (UIPI), el macro debe ejecutarse al
//! mismo nivel o sin elevación en el juego.

use std::mem::size_of;
use std::ptr::null_mut;
use std::time::Instant;

use gpo_core::config::Config;
use gpo_core::frame::{CaptureInfo, FrameBuffer, Rect};
use gpo_core::{
    CaptureBackend, CaptureError, Clock, HotkeyAction, HotkeyBackend, InputBackend, InputError,
    Key, MouseButton,
};
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors,
    GetDC, GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, HMONITOR, SRCCOPY,
};
use windows_sys::Win32::Media::Multimedia::{timeBeginPeriod, timeEndPeriod};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_KEYUP, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, VK_0, VK_1, VK_2, VK_3, VK_4, VK_5,
    VK_6, VK_7, VK_8, VK_9, VK_BACK, VK_ESCAPE, VK_F1, VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7,
    VK_F8, VK_F9, VK_F10, VK_F11, VK_F12, VK_RETURN, VK_SHIFT, VK_SPACE, VK_TAB,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetSystemMetrics, GetWindowTextW, IsWindowVisible, SetForegroundWindow,
    ShowWindow, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_RESTORE,
};

use crate::{PlatformBundle, PlatformError};

/// Avisos generales en Windows (p. ej. UIPI si Roblox se ejecuta como administrador).
pub fn check_permissions() -> Vec<String> {
    Vec::new()
}

/// Activa DPI `PER_MONITOR_AWARE_V2` para evitar desfases de coordenadas en escalado 125%/150%.
fn ensure_per_monitor_dpi_v2() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Construye el bundle completo para Windows.
pub fn create_backends(cfg: &Config) -> Result<PlatformBundle, PlatformError> {
    ensure_per_monitor_dpi_v2();
    let (capture, warnings) = GdiCapture::new(cfg.platform.monitor_index)?;
    let input = Win32Input {
        origin_x: capture.origin_x,
        origin_y: capture.origin_y,
    };
    let hotkeys = Win32Hotkeys::new(cfg);
    let clock = Win32Clock::new();

    Ok(PlatformBundle {
        capture: Box::new(capture),
        input: Box::new(input),
        hotkeys: Box::new(hotkeys),
        clock: Box::new(clock),
        backend_name: "windows-gdi-sendinput",
        warnings,
        restore_token: None,
    })
}

/// Enumera monitores mediante `EnumDisplayMonitors` y devuelve `(origin_x, origin_y, w, h)`.
fn select_win32_monitor(monitor_index: u32) -> ((i32, i32, u32, u32), Option<String>) {
    unsafe extern "system" fn enum_monitor_cb(
        _hmon: HMONITOR,
        _hdc: HDC,
        rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        if !rect.is_null() {
            let list = &mut *(lparam as *mut Vec<(i32, i32, u32, u32)>);
            let r = &*rect;
            let w = (r.right - r.left).max(1) as u32;
            let h = (r.bottom - r.top).max(1) as u32;
            list.push((r.left, r.top, w, h));
        }
        1
    }

    let mut monitors: Vec<(i32, i32, u32, u32)> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null_mut(),
            Some(enum_monitor_cb),
            (&mut monitors as *mut Vec<(i32, i32, u32, u32)>) as LPARAM,
        );
    }

    if monitors.is_empty() {
        let w = unsafe { GetSystemMetrics(SM_CXSCREEN).max(1) as u32 };
        let h = unsafe { GetSystemMetrics(SM_CYSCREEN).max(1) as u32 };
        return ((0, 0, w, h), None);
    }

    let idx = monitor_index as usize;
    if idx < monitors.len() {
        (monitors[idx], None)
    } else {
        (
            monitors[0],
            Some(format!(
                "monitor_index={monitor_index} fuera de rango ({} monitor(es)); usando monitor 0.",
                monitors.len()
            )),
        )
    }
}

/// Guardia RAII para elevar la resolución del temporizador de Windows a 1 ms.
///
/// Invariante: cada `timeBeginPeriod(1)` debe emparejarse con `timeEndPeriod(1)` al
/// salir (incluso en pánicos) para no degradar el consumo energético del sistema.
struct TimerPeriodGuard {
    active: bool,
}

impl TimerPeriodGuard {
    fn acquire_1ms() -> Self {
        let ok = unsafe { timeBeginPeriod(1) == 0 };
        Self { active: ok }
    }
}

impl Drop for TimerPeriodGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

/// Reloj Win32 que mantiene resolución de 1 ms mientras el worker esté activo.
struct Win32Clock {
    _timer_guard: TimerPeriodGuard,
}

impl Win32Clock {
    fn new() -> Self {
        Self {
            _timer_guard: TimerPeriodGuard::acquire_1ms(),
        }
    }
}

impl Clock for Win32Clock {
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

/// Captura GDI que reutiliza un compatible DC y un DIB section BGRA de 32 bits.
struct GdiCapture {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    dib_w: u32,
    dib_h: u32,
    origin_x: i32,
    origin_y: i32,
    info: CaptureInfo,
}

// Los handles GDI se poseen exclusivamente por esta instancia y solo se acceden con `&mut self`.
unsafe impl Send for GdiCapture {}

impl GdiCapture {
    fn new(monitor_index: u32) -> Result<(Self, Vec<String>), PlatformError> {
        let ((origin_x, origin_y, screen_w, screen_h), warn) = select_win32_monitor(monitor_index);
        let mut warnings = Vec::new();
        if let Some(w) = warn {
            warnings.push(w);
        }
        let screen_dc = unsafe { GetDC(null_mut()) };
        if screen_dc.is_null() {
            return Err(PlatformError("GetDC(NULL) devolvió nulo.".to_string()));
        }
        let mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
        unsafe {
            ReleaseDC(null_mut(), screen_dc);
        }
        if mem_dc.is_null() {
            return Err(PlatformError(
                "CreateCompatibleDC devolvió nulo.".to_string(),
            ));
        }

        Ok((
            Self {
                mem_dc,
                bitmap: null_mut(),
                old_obj: null_mut(),
                dib_w: 0,
                dib_h: 0,
                origin_x,
                origin_y,
                info: CaptureInfo {
                    screen_w,
                    screen_h,
                    scale_factor: 1.0,
                },
            },
            warnings,
        ))
    }

    fn ensure_dib(&mut self, w: u32, h: u32) -> Result<(), CaptureError> {
        if self.dib_w == w && self.dib_h == h && !self.bitmap.is_null() {
            return Ok(());
        }

        if !self.bitmap.is_null() {
            unsafe {
                SelectObject(self.mem_dc, self.old_obj);
                DeleteObject(self.bitmap);
            }
            self.bitmap = null_mut();
            self.old_obj = null_mut();
        }

        // `biHeight` negativo crea un DIB top-down para coincidir con el orden de filas de `FrameBuffer`.
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [unsafe { std::mem::zeroed() }],
        };

        let mut bits: *mut std::ffi::c_void = null_mut();
        let bitmap =
            unsafe { CreateDIBSection(self.mem_dc, &mut bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
        if bitmap.is_null() {
            return Err(CaptureError::Backend(
                "CreateDIBSection devolvió nulo.".to_string(),
            ));
        }

        self.old_obj = unsafe { SelectObject(self.mem_dc, bitmap) };
        self.bitmap = bitmap;
        self.dib_w = w;
        self.dib_h = h;
        Ok(())
    }
}

impl Drop for GdiCapture {
    fn drop(&mut self) {
        unsafe {
            if !self.bitmap.is_null() {
                SelectObject(self.mem_dc, self.old_obj);
                DeleteObject(self.bitmap);
            }
            if !self.mem_dc.is_null() {
                DeleteDC(self.mem_dc);
            }
        }
    }
}

impl CaptureBackend for GdiCapture {
    fn capture_roi(&mut self, roi: Rect, out: &mut FrameBuffer) -> Result<(), CaptureError> {
        if roi.w == 0 || roi.h == 0 {
            return Err(CaptureError::InvalidRoi("ROI vacía en Windows".to_string()));
        }
        self.ensure_dib(roi.w, roi.h)?;

        let screen_dc = unsafe { GetDC(null_mut()) };
        if screen_dc.is_null() {
            return Err(CaptureError::DeviceLost(
                "GetDC(NULL) devolvió nulo durante capture_roi.".to_string(),
            ));
        }
        let blt_ok = unsafe {
            BitBlt(
                self.mem_dc,
                0,
                0,
                roi.w as i32,
                roi.h as i32,
                screen_dc,
                self.origin_x.saturating_add(roi.x),
                self.origin_y.saturating_add(roi.y),
                SRCCOPY,
            )
        };
        unsafe {
            ReleaseDC(null_mut(), screen_dc);
        }
        if blt_ok == 0 {
            return Err(CaptureError::Backend("BitBlt falló.".to_string()));
        }

        out.resize_for(roi.w, roi.h);
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: roi.w as i32,
                biHeight: -(roi.h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [unsafe { std::mem::zeroed() }],
        };

        // MS docs recomiendan deseleccionar el bitmap del DC antes de llamar a `GetDIBits`.
        let lines = unsafe {
            SelectObject(self.mem_dc, self.old_obj);
            let res = GetDIBits(
                self.mem_dc,
                self.bitmap,
                0,
                roi.h,
                out.bgra.as_mut_ptr().cast(),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            SelectObject(self.mem_dc, self.bitmap);
            res
        };
        if lines == 0 {
            return Err(CaptureError::Backend("GetDIBits devolvió 0 líneas.".to_string()));
        }
        Ok(())
    }

    fn capture_full(&mut self, out: &mut FrameBuffer) -> Result<(), CaptureError> {
        self.capture_roi(
            Rect {
                x: 0,
                y: 0,
                w: self.info.screen_w,
                h: self.info.screen_h,
            },
            out,
        )
    }

    fn info(&self) -> CaptureInfo {
        self.info
    }
}

/// Entrada externa en Windows mediante `SendInput` (sin hooks ni inyección).
struct Win32Input {
    origin_x: i32,
    origin_y: i32,
}

impl Win32Input {
    fn send_inputs(inputs: &[INPUT]) -> Result<(), InputError> {
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<INPUT>() as i32,
            )
        };
        if sent as usize != inputs.len() {
            return Err(InputError::Backend(format!(
                "SendInput envió {sent}/{} eventos (verifique UIPI/privilegios).",
                inputs.len()
            )));
        }
        Ok(())
    }

    fn send_mouse_flags(flags: u32) -> Result<(), InputError> {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send_inputs(&[input])
    }

    fn send_key(vk: u16, key_up: bool) -> Result<(), InputError> {
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if key_up { KEYEVENTF_KEYUP } else { 0 },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send_inputs(&[input])
    }
}

impl InputBackend for Win32Input {
    fn move_mouse(&mut self, x: i32, y: i32) -> Result<(), InputError> {
        // Desplazar por el origen del monitor seleccionado y normalizar al espacio virtual
        // [0..=65535] requerido por `MOUSEEVENTF_ABSOLUTE | VIRTUALDESK`.
        let abs_x = self.origin_x.saturating_add(x);
        let abs_y = self.origin_y.saturating_add(y);
        let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2) };
        let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2) };

        let nx =
            (((abs_x - vx) as f64 / (vw - 1) as f64).clamp(0.0, 1.0) * 65535.0).round() as i32;
        let ny =
            (((abs_y - vy) as f64 / (vh - 1) as f64).clamp(0.0, 1.0) * 65535.0).round() as i32;

        // Segundo evento relativo mínimo `(0, 1)` para que clientes como Roblox detecten hover.
        let abs_move = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: nx,
                    dy: ny,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let nudge = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 1,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send_inputs(&[abs_move, nudge])
    }

    fn mouse_down(&mut self, button: MouseButton) -> Result<(), InputError> {
        let flag = match button {
            MouseButton::Left => MOUSEEVENTF_LEFTDOWN,
            MouseButton::Right => MOUSEEVENTF_RIGHTDOWN,
            MouseButton::Middle => MOUSEEVENTF_MIDDLEDOWN,
        };
        Self::send_mouse_flags(flag)
    }

    fn mouse_up(&mut self, button: MouseButton) -> Result<(), InputError> {
        let flag = match button {
            MouseButton::Left => MOUSEEVENTF_LEFTUP,
            MouseButton::Right => MOUSEEVENTF_RIGHTUP,
            MouseButton::Middle => MOUSEEVENTF_MIDDLEUP,
        };
        Self::send_mouse_flags(flag)
    }

    fn key_tap(&mut self, key: Key) -> Result<(), InputError> {
        let vk = key_to_vk(key)?;
        Self::send_key(vk, false)?;
        Self::send_key(vk, true)
    }

    fn key_down(&mut self, key: Key) -> Result<(), InputError> {
        Self::send_key(key_to_vk(key)?, false)
    }

    fn key_up(&mut self, key: Key) -> Result<(), InputError> {
        Self::send_key(key_to_vk(key)?, true)
    }

    fn focus_target_window(&mut self, title_hint: &str) -> Result<bool, InputError> {
        struct SearchState {
            needle_lower: String,
            found: HWND,
        }

        unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let state = &mut *(lparam as *mut SearchState);
            let mut buf = [0u16; 256];
            let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
            if len > 0 {
                let title = String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase();
                if title.contains(&state.needle_lower) {
                    state.found = hwnd;
                    return 0; // detener enumeración
                }
            }
            1
        }

        let needle = title_hint.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Ok(false);
        }
        let mut state = SearchState {
            needle_lower: needle,
            found: null_mut(),
        };
        unsafe {
            EnumWindows(Some(enum_cb), (&mut state as *mut SearchState) as LPARAM);
            if !state.found.is_null() {
                ShowWindow(state.found, SW_RESTORE);
                return Ok(SetForegroundWindow(state.found) != 0);
            }
        }
        Ok(false)
    }
}

/// Detector de flanco de subida (`pressed && !prev`) mediante `GetAsyncKeyState`.
struct Win32Hotkeys {
    bindings: Vec<(i32, HotkeyAction, bool)>,
}

impl Win32Hotkeys {
    fn new(cfg: &Config) -> Self {
        let mut bindings = Vec::new();
        for (name, action) in [
            (&cfg.hotkeys.toggle_run, HotkeyAction::ToggleRun),
            (&cfg.hotkeys.capture_snapshot, HotkeyAction::CaptureSnapshot),
            (&cfg.hotkeys.exit, HotkeyAction::Exit),
        ] {
            if let Some(vk) = parse_hotkey_vk(name) {
                bindings.push((i32::from(vk), action, false));
            }
        }
        Self { bindings }
    }
}

impl HotkeyBackend for Win32Hotkeys {
    fn poll_action(&mut self) -> Option<HotkeyAction> {
        let mut triggered = None;
        for (vk, action, prev_down) in &mut self.bindings {
            // El bit más significativo (0x8000) indica que la tecla está presionada ahora mismo.
            let down = unsafe { (GetAsyncKeyState(*vk) as u16 & 0x8000) != 0 };
            if down && !*prev_down && triggered.is_none() {
                triggered = Some(*action);
            }
            *prev_down = down;
        }
        triggered
    }
}

fn key_to_vk(key: Key) -> Result<u16, InputError> {
    let vk = match key {
        Key::Digit0 => VK_0,
        Key::Digit1 => VK_1,
        Key::Digit2 => VK_2,
        Key::Digit3 => VK_3,
        Key::Digit4 => VK_4,
        Key::Digit5 => VK_5,
        Key::Digit6 => VK_6,
        Key::Digit7 => VK_7,
        Key::Digit8 => VK_8,
        Key::Digit9 => VK_9,
        Key::Shift => VK_SHIFT,
        Key::Backspace => VK_BACK,
        Key::Space => VK_SPACE,
        Key::Escape => VK_ESCAPE,
        Key::Enter => VK_RETURN,
        Key::Tab => VK_TAB,
        Key::F1 => VK_F1,
        Key::F2 => VK_F2,
        Key::F3 => VK_F3,
        Key::Char(c) => {
            let up = c.to_ascii_uppercase();
            if up.is_ascii_alphanumeric() {
                u16::from(up as u8)
            } else {
                return Err(InputError::Backend(format!(
                    "Tecla no soportada en Win32Input: '{c}'"
                )));
            }
        }
    };
    Ok(vk)
}

fn parse_hotkey_vk(name: &str) -> Option<u16> {
    match name.trim().to_ascii_uppercase().as_str() {
        "F1" => Some(VK_F1),
        "F2" => Some(VK_F2),
        "F3" => Some(VK_F3),
        "F4" => Some(VK_F4),
        "F5" => Some(VK_F5),
        "F6" => Some(VK_F6),
        "F7" => Some(VK_F7),
        "F8" => Some(VK_F8),
        "F9" => Some(VK_F9),
        "F10" => Some(VK_F10),
        "F11" => Some(VK_F11),
        "F12" => Some(VK_F12),
        _ => None,
    }
}
