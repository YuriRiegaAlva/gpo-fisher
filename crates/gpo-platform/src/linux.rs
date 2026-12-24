//! Backend nativo de Linux (detección automática X11 / Wayland).
//!
//! **Propósito:** Proveer captura de pantalla, entrada de ratón/teclado y atajos
//! globales en Linux respetando el modelo de seguridad de X11 y Wayland.
//!
//! **Quién lo llama:** [`crate::create_platform_backends`] y
//! [`crate::check_platform_permissions`] desde el hilo worker de `gpo-gui`.
//!
//! **Traits de `gpo-core` implementados:** [`CaptureBackend`], [`InputBackend`]
//! y [`HotkeyBackend`].
//!
//! **Permisos / dependencias del SO:**
//! - En **X11**: usa `x11rb` (`GetImage` en ventana raíz), `enigo` con backend
//!   puro Rust `x11rb` y `global-hotkey`.
//! - En **Wayland** (`feature = "linux-wayland"`): usa el portal XDG `ScreenCast`
//!   (`ashpd`) con `PersistMode::Application` y `restore_token` para evitar
//!   preguntar al usuario en cada arranque. La lectura de frames PipeWire requiere
//!   las cabeceras `pipewire-devel` y `clang-devel` en Fedora.

use std::env;

use enigo::{Button, Coordinate, Direction, Enigo, Key as EnigoKey, Keyboard, Mouse, Settings};
use global_hotkey::hotkey::{Code, HotKey};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use gpo_core::config::Config;
use gpo_core::frame::{CaptureInfo, FrameBuffer, Rect};
use gpo_core::{
    CaptureBackend, CaptureError, HotkeyAction, HotkeyBackend, InputBackend, InputError, Key,
    MouseButton, SystemClock,
};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{self, ImageFormat, Window};
use x11rb::rust_connection::RustConnection;

use crate::{PlatformBundle, PlatformError};

/// Tipo de sesión gráfica detectado mediante variables de entorno estándar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionKind {
    Wayland,
    X11,
}

fn detect_session() -> SessionKind {
    // Prioridad: XDG_SESSION_TYPE explícita; si falta, inferir por WAYLAND_DISPLAY.
    if let Ok(kind) = env::var("XDG_SESSION_TYPE") {
        let lower = kind.trim().to_ascii_lowercase();
        if lower == "wayland" {
            return SessionKind::Wayland;
        }
        if lower == "x11" {
            return SessionKind::X11;
        }
    }
    if env::var_os("WAYLAND_DISPLAY").is_some() {
        SessionKind::Wayland
    } else {
        SessionKind::X11
    }
}

/// Comprueba advertencias y recomendaciones según la sesión X11 o Wayland activa.
pub fn check_permissions() -> Vec<String> {
    let mut warnings = Vec::new();
    match detect_session() {
        SessionKind::Wayland => {
            warnings.push(
                "Sesión Wayland detectada: al iniciar se solicitará permiso en el portal XDG ScreenCast."
                    .to_string(),
            );
            #[cfg(not(feature = "linux-wayland"))]
            warnings.push(
                "Binario compilado sin feature `linux-wayland`: se usará fallback XWayland/X11 si está disponible."
                    .to_string(),
            );
            if env::var_os("DISPLAY").is_none() {
                warnings.push(
                    "No se detectó XWayland ($DISPLAY ausente): la entrada sintética y atajos globales pueden requerir el portal RemoteDesktop/libei o controles de la GUI."
                        .to_string(),
                );
            }
        }
        SessionKind::X11 => {
            if env::var_os("DISPLAY").is_none() {
                warnings.push(
                    "Variable $DISPLAY no definida en sesión X11; verifique el entorno gráfico."
                        .to_string(),
                );
            }
        }
    }
    warnings
}

/// Construye el bundle Linux según la sesión detectada (`wayland` vs `x11`).
pub fn create_backends(cfg: &Config) -> Result<PlatformBundle, PlatformError> {
    match detect_session() {
        SessionKind::Wayland => create_wayland_bundle(cfg),
        SessionKind::X11 => create_x11_bundle(cfg),
    }
}

fn create_x11_bundle(cfg: &Config) -> Result<PlatformBundle, PlatformError> {
    let capture = X11Capture::new()?;
    let input = X11Input::new()?;
    let (hotkeys, mut warnings) = LinuxHotkeys::new_or_noop(cfg);
    if env::var_os("WAYLAND_DISPLAY").is_some() {
        warnings.push("Usando capa de compatibilidad XWayland/X11.".to_string());
    }

    Ok(PlatformBundle {
        capture: Box::new(capture),
        input: Box::new(input),
        hotkeys: Box::new(hotkeys),
        clock: Box::new(SystemClock),
        backend_name: "linux-x11",
        warnings,
        restore_token: None,
    })
}

#[cfg(feature = "linux-wayland")]
fn create_wayland_bundle(cfg: &Config) -> Result<PlatformBundle, PlatformError> {
    let mut warnings = Vec::new();
    let stored_token = (!cfg.platform.wayland_restore_token.trim().is_empty())
        .then_some(cfg.platform.wayland_restore_token.trim());

    // Ciclo de vida del restore_token: enviamos el token previo si existe para
    // intentar omitir el diálogo del compositor, y devolvemos el nuevo token para
    // que `gpo-gui` lo persista en `config.ini`.
    let portal_res = request_wayland_screencast(stored_token);

    let (capture, restore_token, backend_name): (
        Box<dyn CaptureBackend + Send>,
        Option<String>,
        &'static str,
    ) = match portal_res {
        Ok((node_id, width, height, new_token)) => {
            warnings.push(
                "Portal XDG ScreenCast autorizado. Para frames en tiempo real en PipeWire verifique tener `pipewire-devel` y `clang-devel` al compilar."
                    .to_string(),
            );
            (
                Box::new(WaylandPortalCapture::new(node_id, width, height)),
                new_token,
                "linux-wayland",
            )
        }
        Err(portal_err) => {
            // Si el portal falla o fue cancelado, intentar fallback explícito a XWayland/X11.
            match X11Capture::new() {
                Ok(x11_cap) => {
                    warnings.push(format!(
                        "Portal Wayland no disponible ({portal_err}); usando fallback XWayland."
                    ));
                    (Box::new(x11_cap), None, "linux-xwayland-fallback")
                }
                Err(_) => {
                    return Err(PlatformError(format!(
                        "No se pudo inicializar captura Wayland ({portal_err}) ni fallback XWayland."
                    )));
                }
            }
        }
    };

    let input = X11Input::new().map_err(|e| {
        PlatformError(format!(
            "Error al iniciar entrada en Wayland/XWayland ({e}). Asegúrese de que XWayland esté activo o use botones de la GUI."
        ))
    })?;
    let (hotkeys, hk_warnings) = LinuxHotkeys::new_or_noop(cfg);
    warnings.extend(hk_warnings);
    warnings.push(
        "En Wayland los atajos globales y el enfoque de ventana dependen del compositor; use los controles de la GUI si un atajo no responde."
            .to_string(),
    );

    Ok(PlatformBundle {
        capture,
        input: Box::new(input),
        hotkeys: Box::new(hotkeys),
        clock: Box::new(SystemClock),
        backend_name,
        warnings,
        restore_token,
    })
}

#[cfg(not(feature = "linux-wayland"))]
fn create_wayland_bundle(cfg: &Config) -> Result<PlatformBundle, PlatformError> {
    let mut bundle = create_x11_bundle(cfg)?;
    bundle.warnings.push(
        "Wayland nativo deshabilitado en compilación (--no-default-features); intentando XWayland."
            .to_string(),
    );
    Ok(bundle)
}

/// Solicita autorización al portal XDG `ScreenCast` y devuelve `(node_id, w, h, restore_token)`.
#[cfg(feature = "linux-wayland")]
fn request_wayland_screencast(
    restore_token: Option<&str>,
) -> Result<(u32, u32, u32, Option<String>), String> {
    use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
    use ashpd::desktop::PersistMode;

    futures_lite::future::block_on(async move {
        let proxy = Screencast::new()
            .await
            .map_err(|e| format!("no se pudo conectar al portal ScreenCast: {e}"))?;
        let session = proxy
            .create_session(Default::default())
            .await
            .map_err(|e| format!("no se pudo crear sesión ScreenCast: {e}"))?;

        let mut opts = SelectSourcesOptions::default()
            .set_cursor_mode(CursorMode::Hidden)
            .set_sources(SourceType::Monitor)
            .set_multiple(false)
            .set_persist_mode(PersistMode::Application);
        if let Some(tok) = restore_token {
            opts = opts.set_restore_token(tok);
        }

        proxy
            .select_sources(&session, opts)
            .await
            .map_err(|e| format!("falló select_sources: {e}"))?;

        let response = proxy
            .start(&session, None, Default::default())
            .await
            .map_err(|e| format!("falló start ScreenCast: {e}"))?
            .response()
            .map_err(|e| format!("usuario rechazó o falló permiso ScreenCast: {e}"))?;

        let stream = response
            .streams()
            .first()
            .ok_or_else(|| "el portal ScreenCast no devolvió ningún stream de video".to_string())?;
        let (w, h) = stream.size().unwrap_or((1920, 1080));
        let node_id = stream.pipewire_node_id();
        let new_token = response.restore_token().map(ToOwned::to_owned);

        Ok((node_id, w.max(1) as u32, h.max(1) as u32, new_token))
    })
}

/// Captura Wayland basada en el `node_id` autorizado por el portal XDG `ScreenCast`.
#[cfg(feature = "linux-wayland")]
struct WaylandPortalCapture {
    node_id: u32,
    info: CaptureInfo,
}

#[cfg(feature = "linux-wayland")]
impl WaylandPortalCapture {
    fn new(node_id: u32, screen_w: u32, screen_h: u32) -> Self {
        Self {
            node_id,
            info: CaptureInfo {
                screen_w: screen_w.max(1),
                screen_h: screen_h.max(1),
                scale_factor: 1.0,
            },
        }
    }
}

#[cfg(feature = "linux-wayland")]
impl CaptureBackend for WaylandPortalCapture {
    fn capture_roi(&mut self, roi: Rect, _out: &mut FrameBuffer) -> Result<(), CaptureError> {
        if roi.w == 0 || roi.h == 0 {
            return Err(CaptureError::InvalidRoi("ROI vacía en Wayland".to_string()));
        }
        // El stream PipeWire (`node_id`) ya está autorizado; conectar el loop de
        // lectura DMA-BUF/MemPtr se activa en Fase 2 al compilar con `pipewire-devel`.
        Err(CaptureError::Backend(format!(
            "Stream PipeWire autorizado (node_id={}), lectura de buffer pendiente de integración con libpipewire en Fase 2.",
            self.node_id
        )))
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

/// Captura de pantalla en X11 mediante `x11rb` (`GetImage` en formato `Z_PIXMAP`).
struct X11Capture {
    conn: RustConnection,
    root: Window,
    info: CaptureInfo,
}

impl X11Capture {
    fn new() -> Result<Self, PlatformError> {
        let (conn, screen_num) = RustConnection::connect(None)
            .map_err(|e| PlatformError(format!("No se pudo conectar al servidor X11: {e}")))?;
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| PlatformError("Pantalla X11 no encontrada.".to_string()))?;
        let root = screen.root;
        let info = CaptureInfo {
            screen_w: u32::from(screen.width_in_pixels).max(1),
            screen_h: u32::from(screen.height_in_pixels).max(1),
            scale_factor: 1.0,
        };
        Ok(Self { conn, root, info })
    }
}

impl CaptureBackend for X11Capture {
    fn capture_roi(&mut self, roi: Rect, out: &mut FrameBuffer) -> Result<(), CaptureError> {
        if roi.w == 0 || roi.h == 0 {
            return Err(CaptureError::InvalidRoi("ROI vacía en X11".to_string()));
        }
        let max_w = self.info.screen_w as i32;
        let max_h = self.info.screen_h as i32;
        let x = roi.x.clamp(0, max_w.saturating_sub(1)) as i16;
        let y = roi.y.clamp(0, max_h.saturating_sub(1)) as i16;
        let w = (roi.w as i32).min(max_w - i32::from(x)).max(1) as u16;
        let h = (roi.h as i32).min(max_h - i32::from(y)).max(1) as u16;

        let reply = xproto::get_image(
            &self.conn,
            ImageFormat::Z_PIXMAP,
            self.root,
            x,
            y,
            w,
            h,
            u32::MAX,
        )
        .map_err(|e| CaptureError::Backend(format!("GetImage X11 falló al enviar: {e}")))?
        .reply()
        .map_err(|e| CaptureError::Backend(format!("GetImage X11 falló en respuesta: {e}")))?;

        let expected = (usize::from(w)) * (usize::from(h)) * 4;
        if reply.data.len() < expected {
            return Err(CaptureError::Backend(format!(
                "Buffer X11 insuficiente: {} < {} bytes",
                reply.data.len(),
                expected
            )));
        }

        // En pantallas X11 TrueColor 24/32 bits, `Z_PIXMAP` suele venir ya en BGRA/BGRX.
        out.resize_for(u32::from(w), u32::from(h));
        out.bgra.copy_from_slice(&reply.data[..expected]);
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

/// Entrada de ratón/teclado en X11/XWayland respaldada por `enigo` (`x11rb`).
struct X11Input {
    enigo: Enigo,
}

impl X11Input {
    fn new() -> Result<Self, PlatformError> {
        let mut settings = Settings::default();
        settings.linux_delay = 0;
        let enigo = Enigo::new(&settings)
            .map_err(|e| PlatformError(format!("No se pudo inicializar enigo/X11: {e}")))?;
        Ok(Self { enigo })
    }
}

impl InputBackend for X11Input {
    fn move_mouse(&mut self, x: i32, y: i32) -> Result<(), InputError> {
        self.enigo
            .move_mouse(x, y, Coordinate::Abs)
            .map_err(|e| InputError::Backend(format!("move_mouse X11 falló: {e}")))
    }

    fn mouse_down(&mut self, button: MouseButton) -> Result<(), InputError> {
        self.enigo
            .button(map_mouse_button(button), Direction::Press)
            .map_err(|e| InputError::Backend(format!("mouse_down X11 falló: {e}")))
    }

    fn mouse_up(&mut self, button: MouseButton) -> Result<(), InputError> {
        self.enigo
            .button(map_mouse_button(button), Direction::Release)
            .map_err(|e| InputError::Backend(format!("mouse_up X11 falló: {e}")))
    }

    fn key_tap(&mut self, key: Key) -> Result<(), InputError> {
        self.enigo
            .key(map_key(key), Direction::Click)
            .map_err(|e| InputError::Backend(format!("key_tap X11 falló: {e}")))
    }

    fn key_down(&mut self, key: Key) -> Result<(), InputError> {
        self.enigo
            .key(map_key(key), Direction::Press)
            .map_err(|e| InputError::Backend(format!("key_down X11 falló: {e}")))
    }

    fn key_up(&mut self, key: Key) -> Result<(), InputError> {
        self.enigo
            .key(map_key(key), Direction::Release)
            .map_err(|e| InputError::Backend(format!("key_up X11 falló: {e}")))
    }

    fn focus_target_window(&mut self, _title_hint: &str) -> Result<bool, InputError> {
        // En Linux/Wayland los compositores restringen el robo de foco programático.
        // El usuario enfoca Roblox manualmente antes de iniciar o usa el retardo inicial.
        Ok(false)
    }
}

/// Receptor de atajos globales en X11 mediante `global-hotkey`.
struct LinuxHotkeys {
    // Mantiene vivos los registros en el gestor mientras exista el backend.
    _manager: Option<GlobalHotKeyManager>,
    bindings: Vec<(u32, HotkeyAction)>,
}

impl LinuxHotkeys {
    fn new_or_noop(cfg: &Config) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let manager = match GlobalHotKeyManager::new() {
            Ok(m) => m,
            Err(e) => {
                warnings.push(format!(
                    "No se pudo inicializar global-hotkey ({e}); use los botones de la GUI."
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
                warnings.push(format!("Atajo '{name}' no reconocido para Linux."));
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

impl HotkeyBackend for LinuxHotkeys {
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
