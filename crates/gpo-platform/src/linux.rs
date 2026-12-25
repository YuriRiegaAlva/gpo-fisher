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
    let (capture, mut warnings) = X11Capture::new(cfg.platform.monitor_index)?;
    let input = X11Input::new(capture.origin_x, capture.origin_y)?;
    let (hotkeys, hk_warnings) = LinuxHotkeys::new_or_noop(cfg);
    warnings.extend(hk_warnings);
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

    // Primero intentar sesión combinada `RemoteDesktop + ScreenCast`: un solo diálogo,
    // un solo `restore_token` y entrada nativa sobre ventanas Wayland (p. ej. Roblox/Sober).
    if let Ok(rd_bundle) = try_create_wayland_remote_desktop_bundle(cfg, stored_token) {
        return Ok(rd_bundle);
    }

    // Fallback 1: solo `ScreenCast` + `X11Input` (útil si el compositor no expone RemoteDesktop).
    let portal_res = request_wayland_screencast(stored_token);

    let (capture, restore_token, backend_name, origin): (
        Box<dyn CaptureBackend + Send>,
        Option<String>,
        &'static str,
        (i32, i32),
    ) = match portal_res {
        Ok((node_id, width, height, position, pw_fd, new_token)) => {
            // Invariante multi-monitor: `gpo-core` convierte NormPoint usando solo el
            // tamaño del monitor capturado; sumamos el origen del stream a `X11Input`
            // para que los clics caigan en la pantalla elegida en el portal.
            let origin = if let Some((ox, oy)) = position {
                (ox, oy)
            } else {
                let fallback = query_randr_origin_fallback(cfg.platform.monitor_index);
                warnings.push(format!(
                    "El compositor Wayland no reportó posición del monitor en ScreenCast; usando offset RandR fallback ({}, {}). Si los clics caen en otra pantalla, ajusta monitor_index.",
                    fallback.0, fallback.1
                ));
                fallback
            };
            warnings.push(
                "Portal RemoteDesktop no disponible o rechazado; usando ScreenCast + XWayland (las ventanas Wayland nativas como Sober requieren permiso RemoteDesktop para recibir clics)."
                    .to_string(),
            );
            (
                Box::new(WaylandPortalCapture::new(node_id, width, height, pw_fd)),
                new_token,
                "linux-wayland-xwayland-input",
                origin,
            )
        }
        Err(portal_err) => {
            // Fallback 2: XWayland/X11 completo si el portal no está disponible o se canceló.
            match X11Capture::new(cfg.platform.monitor_index) {
                Ok((x11_cap, x11_warnings)) => {
                    let origin = (x11_cap.origin_x, x11_cap.origin_y);
                    warnings.extend(x11_warnings);
                    warnings.push(format!(
                        "Portal Wayland no disponible ({portal_err}); usando fallback XWayland."
                    ));
                    (Box::new(x11_cap), None, "linux-xwayland-fallback", origin)
                }
                Err(_) => {
                    return Err(PlatformError(format!(
                        "No se pudo inicializar captura Wayland ({portal_err}) ni fallback XWayland."
                    )));
                }
            }
        }
    };

    let input = X11Input::new(origin.0, origin.1).map_err(|e| {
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

/// Abre una sesión combinada `RemoteDesktop + ScreenCast` usando `ashpd 0.11.1`.
///
/// Un único diálogo solicita permiso de captura + ratón/teclado y devuelve un solo
/// `restore_token`. La sesión se mantiene viva en el hilo `gpo-wayland-input`, y
/// `PlatformBundle` destruye `capture` (PipeWire) antes que `input` (sesión portal).
#[cfg(feature = "linux-wayland")]
fn try_create_wayland_remote_desktop_bundle(
    cfg: &Config,
    restore_token: Option<&str>,
) -> Result<PlatformBundle, String> {
    use ashpd::desktop::remote_desktop::{DeviceType, RemoteDesktop};
    use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
    use ashpd::desktop::PersistMode;

    enum PortalInputCmd {
        MoveMouse {
            x: f64,
            y: f64,
            reply: std::sync::mpsc::SyncSender<Result<(), String>>,
        },
        MouseButton {
            button: i32,
            pressed: bool,
            reply: std::sync::mpsc::SyncSender<Result<(), String>>,
        },
        KeySym {
            keysym: i32,
            pressed: bool,
            reply: std::sync::mpsc::SyncSender<Result<(), String>>,
        },
        Shutdown,
    }

    struct WaylandPortalInput {
        cmd_tx: Option<std::sync::mpsc::Sender<PortalInputCmd>>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl WaylandPortalInput {
        fn send<F>(&mut self, build: F) -> Result<(), InputError>
        where
            F: FnOnce(std::sync::mpsc::SyncSender<Result<(), String>>) -> PortalInputCmd,
        {
            let Some(tx) = self.cmd_tx.as_ref() else {
                return Err(InputError::Backend(
                    "Sesión RemoteDesktop Wayland cerrada.".to_string(),
                ));
            };
            let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
            tx.send(build(reply_tx)).map_err(|_| {
                InputError::Backend("Hilo RemoteDesktop Wayland desconectado.".to_string())
            })?;
            match reply_rx.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(Ok(())) => Ok(()),
                Ok(Err(msg)) => Err(InputError::Backend(msg)),
                Err(_) => Err(InputError::Backend(
                    "Tiempo de espera agotado enviando evento a RemoteDesktop Wayland.".to_string(),
                )),
            }
        }
    }

    impl Drop for WaylandPortalInput {
        fn drop(&mut self) {
            if let Some(tx) = self.cmd_tx.take() {
                let _ = tx.send(PortalInputCmd::Shutdown);
            }
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
        }
    }

    impl InputBackend for WaylandPortalInput {
        fn move_mouse(&mut self, x: i32, y: i32) -> Result<(), InputError> {
            // `NotifyPointerMotionAbsolute` recibe coordenadas locales del stream elegido.
            self.send(|reply| PortalInputCmd::MoveMouse {
                x: x.max(0) as f64,
                y: y.max(0) as f64,
                reply,
            })
        }

        fn mouse_down(&mut self, button: MouseButton) -> Result<(), InputError> {
            let code = mouse_button_to_evdev(button);
            self.send(|reply| PortalInputCmd::MouseButton {
                button: code,
                pressed: true,
                reply,
            })
        }

        fn mouse_up(&mut self, button: MouseButton) -> Result<(), InputError> {
            let code = mouse_button_to_evdev(button);
            self.send(|reply| PortalInputCmd::MouseButton {
                button: code,
                pressed: false,
                reply,
            })
        }

        fn key_tap(&mut self, key: Key) -> Result<(), InputError> {
            self.key_down(key)?;
            self.key_up(key)
        }

        fn key_down(&mut self, key: Key) -> Result<(), InputError> {
            let keysym = key_to_x11_keysym(key)?;
            self.send(|reply| PortalInputCmd::KeySym {
                keysym,
                pressed: true,
                reply,
            })
        }

        fn key_up(&mut self, key: Key) -> Result<(), InputError> {
            let keysym = key_to_x11_keysym(key)?;
            self.send(|reply| PortalInputCmd::KeySym {
                keysym,
                pressed: false,
                reply,
            })
        }

        fn focus_target_window(&mut self, _title_hint: &str) -> Result<bool, InputError> {
            // Wayland prohíbe robar foco entre ventanas desde clientes externos.
            Ok(false)
        }
    }

    let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<
        Result<(u32, u32, u32, std::os::fd::OwnedFd, Option<String>, bool), String>,
    >(1);
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<PortalInputCmd>();
    let token_owned = restore_token.map(ToOwned::to_owned);

    let worker = std::thread::Builder::new()
        .name("gpo-wayland-input".to_string())
        .spawn(move || {
            futures_lite::future::block_on(async move {
                let init_res = async {
                    let rd = RemoteDesktop::new()
                        .await
                        .map_err(|e| format!("RemoteDesktop::new falló: {e}"))?;
                    let sc = Screencast::new()
                        .await
                        .map_err(|e| format!("Screencast::new falló: {e}"))?;
                    let session = rd
                        .create_session()
                        .await
                        .map_err(|e| format!("create_session falló: {e}"))?;

                    rd.select_devices(
                        &session,
                        DeviceType::Keyboard | DeviceType::Pointer,
                        token_owned.as_deref(),
                        PersistMode::Application,
                    )
                    .await
                    .map_err(|e| format!("select_devices falló: {e}"))?;

                    sc.select_sources(
                        &session,
                        CursorMode::Hidden,
                        SourceType::Monitor.into(),
                        false,
                        None,
                        PersistMode::Application,
                    )
                    .await
                    .map_err(|e| format!("select_sources falló: {e}"))?;

                    let resp = rd
                        .start(&session, None)
                        .await
                        .map_err(|e| format!("start RemoteDesktop falló: {e}"))?
                        .response()
                        .map_err(|e| format!("permiso RemoteDesktop rechazado: {e}"))?;

                    let devices = resp.devices();
                    if !devices.contains(DeviceType::Pointer) {
                        return Err(
                            "el usuario no autorizó control de puntero en RemoteDesktop".to_string(),
                        );
                    }
                    let has_keyboard = devices.contains(DeviceType::Keyboard);
                    let stream = resp
                        .streams()
                        .and_then(|s| s.first())
                        .ok_or_else(|| "el portal combinado no devolvió stream de video".to_string())?;
                    let (w, h) = stream.size().unwrap_or((1920, 1080));
                    let node_id = stream.pipe_wire_node_id();
                    let new_token = resp.restore_token().map(ToOwned::to_owned);
                    let pw_fd = sc
                        .open_pipe_wire_remote(&session)
                        .await
                        .map_err(|e| format!("open_pipe_wire_remote falló: {e}"))?;

                    Ok((
                        rd,
                        session,
                        node_id,
                        w.max(1) as u32,
                        h.max(1) as u32,
                        pw_fd,
                        new_token,
                        has_keyboard,
                    ))
                }
                .await;

                let (rd, session, node_id, w, h, pw_fd, new_token, has_keyboard) = match init_res {
                    Ok(ok) => ok,
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };

                if init_tx
                    .send(Ok((node_id, w, h, pw_fd, new_token, has_keyboard)))
                    .is_err()
                {
                    let _ = session.close().await;
                    return;
                }

                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        PortalInputCmd::MoveMouse { x, y, reply } => {
                            let res = rd
                                .notify_pointer_motion_absolute(&session, node_id, x, y)
                                .await
                                .map_err(|e| format!("notify_pointer_motion_absolute falló: {e}"));
                            let _ = reply.send(res);
                        }
                        PortalInputCmd::MouseButton {
                            button,
                            pressed,
                            reply,
                        } => {
                            let state = if pressed {
                                ashpd::desktop::remote_desktop::KeyState::Pressed
                            } else {
                                ashpd::desktop::remote_desktop::KeyState::Released
                            };
                            let res = rd
                                .notify_pointer_button(&session, button, state)
                                .await
                                .map_err(|e| format!("notify_pointer_button falló: {e}"));
                            let _ = reply.send(res);
                        }
                        PortalInputCmd::KeySym {
                            keysym,
                            pressed,
                            reply,
                        } => {
                            let state = if pressed {
                                ashpd::desktop::remote_desktop::KeyState::Pressed
                            } else {
                                ashpd::desktop::remote_desktop::KeyState::Released
                            };
                            let res = rd
                                .notify_keyboard_keysym(&session, keysym, state)
                                .await
                                .map_err(|e| format!("notify_keyboard_keysym falló: {e}"));
                            let _ = reply.send(res);
                        }
                        PortalInputCmd::Shutdown => break,
                    }
                }

                let _ = session.close().await;
            });
        })
        .map_err(|e| format!("no se pudo crear hilo gpo-wayland-input: {e}"))?;

    let (node_id, width, height, pw_fd, new_token, has_keyboard) = init_rx
        .recv()
        .map_err(|_| "hilo gpo-wayland-input terminó inesperadamente.".to_string())??;

    let capture = WaylandPortalCapture::new(node_id, width, height, pw_fd);
    let input = WaylandPortalInput {
        cmd_tx: Some(cmd_tx),
        worker: Some(worker),
    };
    let (hotkeys, mut warnings) = LinuxHotkeys::new_or_noop(cfg);
    warnings.push(
        "Portal combinado RemoteDesktop + ScreenCast activo (entrada nativa Wayland + PipeWire)."
            .to_string(),
    );
    if !has_keyboard {
        warnings.push(
            "RemoteDesktop autorizó puntero pero no teclado; atajos de caña/tienda pueden fallar."
                .to_string(),
        );
    }
    warnings.push(
        "En Wayland los atajos globales y el enfoque de ventana dependen del compositor; use los controles de la GUI si un atajo no responde."
            .to_string(),
    );

    Ok(PlatformBundle {
        capture: Box::new(capture),
        input: Box::new(input),
        hotkeys: Box::new(hotkeys),
        clock: Box::new(SystemClock),
        backend_name: "linux-wayland-remotedesktop",
        warnings,
        restore_token: new_token,
    })
}

#[cfg(feature = "linux-wayland")]
fn mouse_button_to_evdev(button: MouseButton) -> i32 {
    match button {
        MouseButton::Left => 0x110,   // BTN_LEFT
        MouseButton::Right => 0x111,  // BTN_RIGHT
        MouseButton::Middle => 0x112, // BTN_MIDDLE
    }
}

#[cfg(feature = "linux-wayland")]
fn key_to_x11_keysym(key: Key) -> Result<i32, InputError> {
    match key {
        Key::Digit0 => Ok(0x0030),
        Key::Digit1 => Ok(0x0031),
        Key::Digit2 => Ok(0x0032),
        Key::Digit3 => Ok(0x0033),
        Key::Digit4 => Ok(0x0034),
        Key::Digit5 => Ok(0x0035),
        Key::Digit6 => Ok(0x0036),
        Key::Digit7 => Ok(0x0037),
        Key::Digit8 => Ok(0x0038),
        Key::Digit9 => Ok(0x0039),
        Key::Shift => Ok(0xffe1),     // XK_Shift_L
        Key::Backspace => Ok(0xff08), // XK_BackSpace
        Key::Space => Ok(0x0020),     // XK_space
        Key::Escape => Ok(0xff1b),    // XK_Escape
        Key::Enter => Ok(0xff0d),     // XK_Return
        Key::Tab => Ok(0xff09),       // XK_Tab
        Key::F1 => Ok(0xffbe),        // XK_F1
        Key::F2 => Ok(0xffbf),        // XK_F2
        Key::F3 => Ok(0xffc0),        // XK_F3
        Key::Char(c) if (' '..='~').contains(&c) => Ok(c as i32),
        Key::Char(c) => Err(InputError::Backend(format!(
            "Tecla no soportada en Wayland RemoteDesktop: '{c}'"
        ))),
    }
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

/// Solicita autorización al portal XDG `ScreenCast` y devuelve `(node_id, w, h, pos, fd, restore_token)`.
#[cfg(feature = "linux-wayland")]
#[allow(clippy::type_complexity)]
fn request_wayland_screencast(
    restore_token: Option<&str>,
) -> Result<(u32, u32, u32, Option<(i32, i32)>, std::os::fd::OwnedFd, Option<String>), String> {
    use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
    use ashpd::desktop::PersistMode;

    futures_lite::future::block_on(async move {
        let proxy = Screencast::new()
            .await
            .map_err(|e| format!("no se pudo conectar al portal ScreenCast: {e}"))?;
        let session = proxy
            .create_session()
            .await
            .map_err(|e| format!("no se pudo crear sesión ScreenCast: {e}"))?;

        proxy
            .select_sources(
                &session,
                CursorMode::Hidden,
                SourceType::Monitor.into(),
                false,
                restore_token,
                PersistMode::Application,
            )
            .await
            .map_err(|e| format!("falló select_sources: {e}"))?;

        let response = proxy
            .start(&session, None)
            .await
            .map_err(|e| format!("falló start ScreenCast: {e}"))?
            .response()
            .map_err(|e| format!("usuario rechazó o falló permiso ScreenCast: {e}"))?;

        let stream = response
            .streams()
            .first()
            .ok_or_else(|| "el portal ScreenCast no devolvió ningún stream de video".to_string())?;
        let (w, h) = stream.size().unwrap_or((1920, 1080));
        let position = stream.position();
        let node_id = stream.pipe_wire_node_id();
        let new_token = response.restore_token().map(ToOwned::to_owned);
        let pw_fd = proxy
            .open_pipe_wire_remote(&session)
            .await
            .map_err(|e| format!("falló open_pipe_wire_remote: {e}"))?;

        Ok((
            node_id,
            w.max(1) as u32,
            h.max(1) as u32,
            position,
            pw_fd,
            new_token,
        ))
    })
}

/// Captura Wayland en tiempo real sobre un stream PipeWire autorizado por el portal `ScreenCast`.
///
/// Mantiene un hilo dedicado ejecutando `MainLoopRc` que copia el último frame en formato
/// BGRA dentro de un `Arc<Mutex<Option<FrameBuffer>>>` compartido, permitiendo recortar
/// cualquier ROI en `capture_roi` sin volver a abrir diálogos del portal.
#[cfg(feature = "linux-wayland")]
struct WaylandPortalCapture {
    info: CaptureInfo,
    latest_frame: std::sync::Arc<std::sync::Mutex<Option<FrameBuffer>>>,
    last_error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    quit_tx: Option<pipewire::channel::Sender<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(feature = "linux-wayland")]
impl WaylandPortalCapture {
    fn new(
        node_id: u32,
        screen_w: u32,
        screen_h: u32,
        pw_fd: std::os::fd::OwnedFd,
    ) -> Self {
        let info = CaptureInfo {
            screen_w: screen_w.max(1),
            screen_h: screen_h.max(1),
            scale_factor: 1.0,
        };
        let latest_frame = std::sync::Arc::new(std::sync::Mutex::new(None));
        let last_error = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (quit_tx, quit_rx) = pipewire::channel::channel::<()>();

        let frame_dst = std::sync::Arc::clone(&latest_frame);
        let err_dst = std::sync::Arc::clone(&last_error);
        let worker = std::thread::Builder::new()
            .name("gpo-pipewire".to_string())
            .spawn(move || {
                if let Err(msg) = run_pipewire_loop(node_id, pw_fd, frame_dst, err_dst.clone(), quit_rx) {
                    if let Ok(mut guard) = err_dst.lock() {
                        *guard = Some(msg);
                    }
                }
            })
            .ok();

        Self {
            info,
            latest_frame,
            last_error,
            quit_tx: Some(quit_tx),
            worker,
        }
    }

    fn wait_for_frame(&self) -> Result<(), CaptureError> {
        // Espera breve inicial mientras PipeWire negocia formato y entrega el primer buffer.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if let Ok(guard) = self.latest_frame.lock() {
                if guard.is_some() {
                    return Ok(());
                }
            }
            if let Ok(err) = self.last_error.lock() {
                if let Some(msg) = err.as_ref() {
                    return Err(CaptureError::Backend(msg.clone()));
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err(CaptureError::Timeout);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

#[cfg(feature = "linux-wayland")]
impl Drop for WaylandPortalCapture {
    fn drop(&mut self) {
        if let Some(tx) = self.quit_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(feature = "linux-wayland")]
impl CaptureBackend for WaylandPortalCapture {
    fn capture_roi(&mut self, roi: Rect, out: &mut FrameBuffer) -> Result<(), CaptureError> {
        if roi.w == 0 || roi.h == 0 {
            return Err(CaptureError::InvalidRoi("ROI vacía en Wayland".to_string()));
        }
        self.wait_for_frame()?;
        let guard = self
            .latest_frame
            .lock()
            .map_err(|_| CaptureError::Backend("Mutex de frame PipeWire envenenado.".to_string()))?;
        let Some(frame) = guard.as_ref() else {
            return Err(CaptureError::Timeout);
        };
        frame.crop_into(roi, out);
        Ok(())
    }

    fn capture_full(&mut self, out: &mut FrameBuffer) -> Result<(), CaptureError> {
        self.wait_for_frame()?;
        let guard = self
            .latest_frame
            .lock()
            .map_err(|_| CaptureError::Backend("Mutex de frame PipeWire envenenado.".to_string()))?;
        let Some(frame) = guard.as_ref() else {
            return Err(CaptureError::Timeout);
        };
        out.resize_for(frame.width, frame.height);
        out.bgra.copy_from_slice(&frame.bgra);
        Ok(())
    }

    fn info(&self) -> CaptureInfo {
        if let Ok(guard) = self.latest_frame.lock() {
            if let Some(frame) = guard.as_ref() {
                return CaptureInfo {
                    screen_w: frame.width.max(1),
                    screen_h: frame.height.max(1),
                    scale_factor: self.info.scale_factor,
                };
            }
        }
        self.info
    }
}

#[cfg(feature = "linux-wayland")]
struct PwStreamState {
    format: pipewire::spa::param::video::VideoInfoRaw,
    configured: bool,
    latest_frame: std::sync::Arc<std::sync::Mutex<Option<FrameBuffer>>>,
    last_error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

#[cfg(feature = "linux-wayland")]
fn run_pipewire_loop(
    node_id: u32,
    pw_fd: std::os::fd::OwnedFd,
    latest_frame: std::sync::Arc<std::sync::Mutex<Option<FrameBuffer>>>,
    last_error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    quit_rx: pipewire::channel::Receiver<()>,
) -> Result<(), String> {
    use pipewire::context::ContextRc;
    use pipewire::main_loop::MainLoopRc;
    use pipewire::properties::properties;
    use pipewire::spa;
    use pipewire::spa::param::video::{VideoFormat, VideoInfoRaw};
    use pipewire::spa::pod::serialize::PodSerializer;
    use pipewire::spa::pod::Pod;
    use pipewire::spa::utils::Direction as SpaDirection;
    use pipewire::stream::{StreamBox, StreamFlags};
    use std::io::Cursor;

    pipewire::init();

    let mainloop = MainLoopRc::new(None)
        .map_err(|e| format!("no se pudo crear MainLoop PipeWire: {e}"))?;
    let context = ContextRc::new(&mainloop, None)
        .map_err(|e| format!("no se pudo crear Context PipeWire: {e}"))?;
    let core = context
        .connect_fd_rc(pw_fd, None)
        .map_err(|e| format!("no se pudo conectar al FD de PipeWire: {e}"))?;

    let _quit_listener = quit_rx.attach(mainloop.loop_(), {
        let ml = mainloop.clone();
        move |_| ml.quit()
    });

    let stream = StreamBox::new(
        &core,
        "gpo-fisher-screencast",
        properties! {
            *pipewire::keys::MEDIA_TYPE => "Video",
            *pipewire::keys::MEDIA_CATEGORY => "Capture",
            *pipewire::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|e| format!("no se pudo crear stream PipeWire: {e}"))?;

    let state = PwStreamState {
        format: VideoInfoRaw::default(),
        configured: false,
        latest_frame,
        last_error: last_error.clone(),
    };

    let ml_err = mainloop.clone();
    let _listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, st, _old, new| {
            if let pipewire::stream::StreamState::Error(msg) = new {
                if let Ok(mut guard) = st.last_error.lock() {
                    *guard = Some(format!("Stream PipeWire en error: {msg}"));
                }
                ml_err.quit();
            }
        })
        .param_changed(|_, st, id, param| {
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Some(param) = param else {
                return;
            };
            let Ok((media_type, media_subtype)) =
                spa::param::format_utils::parse_format(param)
            else {
                return;
            };
            if media_type != spa::param::format::MediaType::Video
                || media_subtype != spa::param::format::MediaSubtype::Raw
            {
                return;
            }
            if st.format.parse(param).is_ok() {
                st.configured = true;
            }
        })
        .process(|stream, st| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            if !st.configured {
                return;
            }
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let (size, offset, chunk_stride) = {
                let chunk = data.chunk();
                (
                    chunk.size() as usize,
                    chunk.offset() as usize,
                    chunk.stride(),
                )
            };
            let Some(raw) = data.data() else {
                // Algunos compositores pueden entregar DMA-BUF puro si no se negocia MemPtr/MemFd.
                return;
            };
            if size == 0 || offset.saturating_add(size) > raw.len() {
                return;
            }

            let w = st.format.size().width;
            let h = st.format.size().height;
            if w == 0 || h == 0 {
                return;
            }
            let row_bytes = (w as usize) * 4;
            let stride = if chunk_stride > 0 {
                chunk_stride as usize
            } else {
                row_bytes
            };
            let needed = stride.saturating_mul(h.saturating_sub(1) as usize).saturating_add(row_bytes);
            if offset.saturating_add(needed) > raw.len() {
                return;
            }

            let fmt = st.format.format();
            let swap_rb = matches!(fmt, VideoFormat::RGBx | VideoFormat::RGBA);
            let is_bgra = matches!(fmt, VideoFormat::BGRx | VideoFormat::BGRA);
            if !is_bgra && !swap_rb {
                return;
            }

            let src_slice = &raw[offset..];
            if let Ok(mut guard) = st.latest_frame.lock() {
                let frame = guard.get_or_insert_with(FrameBuffer::new_empty);
                frame.resize_for(w, h);
                for row in 0..h as usize {
                    let s_start = row * stride;
                    let d_start = row * row_bytes;
                    let s_row = &src_slice[s_start..s_start + row_bytes];
                    let d_row = &mut frame.bgra[d_start..d_start + row_bytes];
                    if is_bgra {
                        d_row.copy_from_slice(s_row);
                    } else {
                        for (dst_px, src_px) in
                            d_row.as_chunks_mut::<4>().0.iter_mut().zip(s_row.as_chunks::<4>().0)
                        {
                            dst_px[0] = src_px[2]; // B
                            dst_px[1] = src_px[1]; // G
                            dst_px[2] = src_px[0]; // R
                            dst_px[3] = 255;       // A
                        }
                    }
                }
            }
        })
        .register()
        .map_err(|e| format!("no se pudo registrar listener PipeWire: {e}"))?;

    // Negociar formatos lineales de 32 bits compatibles con `FrameBuffer` BGRA.
    let obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::Property {
            key: spa::param::format::FormatProperties::VideoFormat.as_raw(),
            flags: spa::pod::PropertyFlags::empty(),
            value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Id(
                spa::utils::Choice::<spa::utils::Id>(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Enum {
                        default: spa::utils::Id(VideoFormat::BGRx.as_raw()),
                        alternatives: vec![
                            spa::utils::Id(VideoFormat::BGRx.as_raw()),
                            spa::utils::Id(VideoFormat::BGRA.as_raw()),
                            spa::utils::Id(VideoFormat::RGBx.as_raw()),
                            spa::utils::Id(VideoFormat::RGBA.as_raw()),
                        ],
                    },
                ),
            )),
        },
        spa::pod::Property {
            key: spa::param::format::FormatProperties::VideoSize.as_raw(),
            flags: spa::pod::PropertyFlags::empty(),
            value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Rectangle(
                spa::utils::Choice::<spa::utils::Rectangle>(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range {
                        default: spa::utils::Rectangle {
                            width: 1920,
                            height: 1080,
                        },
                        min: spa::utils::Rectangle {
                            width: 1,
                            height: 1,
                        },
                        max: spa::utils::Rectangle {
                            width: 8192,
                            height: 8192,
                        },
                    },
                ),
            )),
        },
    );

    let values: Vec<u8> = PodSerializer::serialize(Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
        .map_err(|e| format!("no se pudo serializar formato SPA PipeWire: {e}"))?
        .0
        .into_inner();
    let Some(pod) = Pod::from_bytes(&values) else {
        return Err("no se pudo construir Pod SPA PipeWire.".to_string());
    };
    let mut params = [pod];

    stream
        .connect(
            SpaDirection::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|e| format!("no se pudo conectar stream PipeWire (node_id={node_id}): {e}"))?;

    mainloop.run();
    Ok(())
}

type MonitorBounds = (i32, i32, u32, u32);

/// Consulta monitores activos vía RandR para obtener `(origin_x, origin_y, w, h)`.
fn query_randr_monitor(
    conn: &RustConnection,
    root: Window,
    monitor_index: u32,
) -> (Option<MonitorBounds>, Option<String>) {
    let reply = match x11rb::protocol::randr::get_monitors(conn, root, true)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    {
        Some(r) if !r.monitors.is_empty() => r,
        _ => return (None, None),
    };

    let idx = monitor_index as usize;
    let (chosen, warning) = if idx < reply.monitors.len() {
        (&reply.monitors[idx], None)
    } else {
        (
            &reply.monitors[0],
            Some(format!(
                "monitor_index={monitor_index} fuera de rango ({} monitor(es) RandR); usando monitor 0.",
                reply.monitors.len()
            )),
        )
    };
    (
        Some((
            i32::from(chosen.x),
            i32::from(chosen.y),
            u32::from(chosen.width).max(1),
            u32::from(chosen.height).max(1),
        )),
        warning,
    )
}

#[cfg(feature = "linux-wayland")]
fn query_randr_origin_fallback(monitor_index: u32) -> (i32, i32) {
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return (0, 0);
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        return (0, 0);
    };
    match query_randr_monitor(&conn, screen.root, monitor_index).0 {
        Some((ox, oy, _, _)) => (ox, oy),
        None => (0, 0),
    }
}

/// Captura de pantalla en X11 mediante `x11rb` (`GetImage` en formato `Z_PIXMAP`).
struct X11Capture {
    conn: RustConnection,
    root: Window,
    origin_x: i32,
    origin_y: i32,
    info: CaptureInfo,
}

impl X11Capture {
    fn new(monitor_index: u32) -> Result<(Self, Vec<String>), PlatformError> {
        let (conn, screen_num) = RustConnection::connect(None)
            .map_err(|e| PlatformError(format!("No se pudo conectar al servidor X11: {e}")))?;
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| PlatformError("Pantalla X11 no encontrada.".to_string()))?;
        let root = screen.root;
        let root_w = u32::from(screen.width_in_pixels).max(1);
        let root_h = u32::from(screen.height_in_pixels).max(1);

        let mut warnings = Vec::new();
        let (selected, warn) = query_randr_monitor(&conn, root, monitor_index);
        if let Some(w) = warn {
            warnings.push(w);
        }
        let (origin_x, origin_y, screen_w, screen_h) = selected.unwrap_or((0, 0, root_w, root_h));

        let info = CaptureInfo {
            screen_w,
            screen_h,
            scale_factor: 1.0,
        };
        Ok((
            Self {
                conn,
                root,
                origin_x,
                origin_y,
                info,
            },
            warnings,
        ))
    }
}

impl CaptureBackend for X11Capture {
    fn capture_roi(&mut self, roi: Rect, out: &mut FrameBuffer) -> Result<(), CaptureError> {
        if roi.w == 0 || roi.h == 0 {
            return Err(CaptureError::InvalidRoi("ROI vacía en X11".to_string()));
        }
        let max_w = self.info.screen_w as i32;
        let max_h = self.info.screen_h as i32;
        let rel_x = roi.x.clamp(0, max_w.saturating_sub(1));
        let rel_y = roi.y.clamp(0, max_h.saturating_sub(1));
        let x = self.origin_x.saturating_add(rel_x) as i16;
        let y = self.origin_y.saturating_add(rel_y) as i16;
        let w = (roi.w as i32).min(max_w - rel_x).max(1) as u16;
        let h = (roi.h as i32).min(max_h - rel_y).max(1) as u16;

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
    origin_x: i32,
    origin_y: i32,
}

impl X11Input {
    fn new(origin_x: i32, origin_y: i32) -> Result<Self, PlatformError> {
        let settings = Settings {
            linux_delay: 0,
            ..Settings::default()
        };
        let enigo = Enigo::new(&settings)
            .map_err(|e| PlatformError(format!("No se pudo inicializar enigo/X11: {e}")))?;
        Ok(Self {
            enigo,
            origin_x,
            origin_y,
        })
    }
}

impl InputBackend for X11Input {
    fn move_mouse(&mut self, x: i32, y: i32) -> Result<(), InputError> {
        let abs_x = self.origin_x.saturating_add(x);
        let abs_y = self.origin_y.saturating_add(y);
        self.enigo
            .move_mouse(abs_x, abs_y, Coordinate::Abs)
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
