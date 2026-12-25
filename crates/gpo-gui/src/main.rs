//! Punto de entrada de la interfaz gráfica ligera `gpo-gui` (`eframe`/`egui` + `glow`).
//!
//! **Propósito:** Proveer un panel en español de 5 pestañas (*Control*, *Calibración*,
//! *Fishing & PD*, *Pre-Cast*, *Ajustes & Permisos*) desacoplado del hilo de pesca
//! para que el renderizado jamás bloquee ni degrade la frecuencia del controlador PD.
//!
//! **Conexiones:**
//! - `gpo-core`: `Config`, `FishingSession`, `FrameBuffer`, `analyze_frame`,
//!   `HotkeyAction`, `MacroPhase`, `SessionEvent`, `SessionStats`.
//! - `gpo-platform`: `create_platform_backends`, `create_mock_backends`,
//!   `check_platform_permissions`, `PlatformBundle`.
//! - Comunicación UI <-> `FishingWorker` mediante canales `std::sync::mpsc`:
//!   `WorkerCommand` (UI -> worker) y `UiUpdate` (worker -> UI).
//!
//! **Estructuras principales:** `WorkerCommand`, `UiUpdate`, `StatusSnapshot`,
//! `PreviewSnapshot`, `WorkerState`, `GpoApp`.

mod picker;
mod webhook;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui;
use gpo_core::config::{Config, ConfigPreset};
use gpo_core::frame::{FrameBuffer, HsvRange};
use gpo_core::state::{FishingSession, MacroPhase, SessionEvent, SessionStats};
use gpo_core::vision::{analyze_frame, FrameObservation};
use gpo_core::{HotkeyAction, MouseButton};
use gpo_platform::{
    check_platform_permissions, create_mock_backends, create_platform_backends, PlatformBundle,
};

use picker::{PickerAction, SnapshotPicker};

/// Comandos enviados desde la interfaz gráfica hacia el hilo `FishingWorker`.
enum WorkerCommand {
    Start,
    Pause,
    ReloadConfig(Box<Config>),
    ResetBackend(Box<Config>),
    CaptureSnapshot,
    TestClick,
    Shutdown,
}

/// Snapshot de métricas y estado operativo enviado desde el worker a la UI.
struct StatusSnapshot {
    running: bool,
    phase: MacroPhase,
    stats: SessionStats,
    holding_click: bool,
    loop_dt_ms: f32,
    backend_name: &'static str,
    screen_w: u32,
    screen_h: u32,
}

/// Frame recortado de la ROI con resultados de detección para vista previa en vivo.
struct PreviewSnapshot {
    image: egui::ColorImage,
    target_y: Option<f32>,
    bar_y: Option<f32>,
    track_top_y: Option<u32>,
    track_bottom_y: Option<u32>,
    blue_x: Option<u32>,
    status_label: &'static str,
    holding_click: bool,
    phase: MacroPhase,
    loop_dt_ms: f32,
}

/// Actualizaciones asíncronas enviadas desde `FishingWorker` hacia la UI.
enum UiUpdate {
    Status(StatusSnapshot),
    Preview(PreviewSnapshot),
    Snapshot(egui::ColorImage),
    Event(String),
    Error(String),
    RestoreToken(String),
    PermissionWarnings(Vec<String>),
}

/// Estado propietario del worker que garantiza `session.safe_release()` al hacer `Drop`
/// y permite reemplazar el backend en caliente (`ResetBackend`) sin reiniciar la GUI.
struct WorkerState {
    bundle: gpo_platform::PlatformBundle,
    session: FishingSession,
}

impl Drop for WorkerState {
    fn drop(&mut self) {
        let _ = self.session.safe_release(self.bundle.input.as_mut());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Control,
    Calibracion,
    FishingPd,
    PreCast,
    Ajustes,
}

struct CliArgs {
    dry_run: bool,
    config_path: PathBuf,
}

fn parse_cli_args() -> CliArgs {
    let mut dry_run = false;
    let mut config_path = PathBuf::from("config.ini");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dry-run" | "--mock" => dry_run = true,
            "--config" => {
                if let Some(p) = args.next() {
                    config_path = PathBuf::from(p);
                }
            }
            _ => {}
        }
    }
    CliArgs {
        dry_run,
        config_path,
    }
}

fn main() -> eframe::Result<()> {
    let cli = parse_cli_args();

    let native_options = eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1040.0, 720.0])
            .with_min_inner_size([820.0, 560.0])
            .with_title("gpo-fisher (Rust)"),
        ..Default::default()
    };

    eframe::run_native(
        "gpo-fisher",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(GpoApp::new(
                cc,
                cli.config_path.clone(),
                cli.dry_run,
            )))
        }),
    )
}

/// Convierte un [`FrameBuffer`] en orden BGRA a [`egui::ColorImage`] RGBA8.
fn bgra_to_color_image(buf: &FrameBuffer) -> egui::ColorImage {
    let w = buf.width as usize;
    let h = buf.height as usize;
    let pixel_count = w.saturating_mul(h);
    let mut rgba = Vec::with_capacity(pixel_count.saturating_mul(4));
    for chunk in buf.bgra.as_chunks::<4>().0.iter().take(pixel_count) {
        rgba.push(chunk[2]); // R
        rgba.push(chunk[1]); // G
        rgba.push(chunk[0]); // B
        rgba.push(255); // A opaco para evitar artefactos en preview
    }
    egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba)
}

fn phase_label(phase: MacroPhase) -> (&'static str, egui::Color32) {
    match phase {
        MacroPhase::Idle => ("INACTIVO", egui::Color32::from_rgb(150, 158, 170)),
        MacroPhase::PreCast => ("PRE-CAST", egui::Color32::from_rgb(130, 190, 255)),
        MacroPhase::Casting => ("LANZANDO", egui::Color32::from_rgb(90, 210, 240)),
        MacroPhase::WaitingBite => ("ESPERANDO PICADA", egui::Color32::from_rgb(245, 200, 90)),
        MacroPhase::Reeling => ("PESCANDO (PD)", egui::Color32::from_rgb(90, 230, 130)),
        MacroPhase::AntiMacroRecovery => ("ANTI-MACRO", egui::Color32::from_rgb(255, 110, 95)),
        MacroPhase::PostFishDelay => ("PAUSA POST-PEZ", egui::Color32::from_rgb(190, 165, 255)),
    }
}

/// Inicializa el bundle de plataforma (o mock en `--dry-run`), reporta permisos
/// y emite `wayland_restore_token` si el portal entregó uno nuevo.
fn init_bundle(cfg: &Config, dry_run: bool, ui_tx: &Sender<UiUpdate>) -> PlatformBundle {
    let mut bundle = if dry_run {
        let mut mock = create_mock_backends(1920, 1080);
        mock.warnings
            .push("Modo simulación (--dry-run): captura y entrada simuladas.".to_string());
        mock
    } else {
        match create_platform_backends(cfg) {
            Ok(b) => b,
            Err(err) => {
                let _ = ui_tx.send(UiUpdate::Error(format!(
                    "No se pudo inicializar el backend nativo ({}). Usando modo simulación.",
                    err.0
                )));
                create_mock_backends(1920, 1080)
            }
        }
    };

    let mut perm_warnings = check_platform_permissions();
    perm_warnings.append(&mut bundle.warnings);
    let _ = ui_tx.send(UiUpdate::PermissionWarnings(perm_warnings));

    if let Some(token) = bundle.restore_token.take() {
        if !token.is_empty() && token != cfg.platform.wayland_restore_token {
            let _ = ui_tx.send(UiUpdate::RestoreToken(token));
        }
    }

    bundle
}

/// Lanza el hilo dedicado `FishingWorker` con pacing preciso a `cfg.controller.target_hz`.
fn spawn_worker(
    initial_cfg: Config,
    dry_run: bool,
    cmd_rx: Receiver<WorkerCommand>,
    ui_tx: Sender<UiUpdate>,
    repaint_ctx: egui::Context,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("gpo-fishing-worker".to_string())
        .spawn(move || {
            let bundle = init_bundle(&initial_cfg, dry_run, &ui_tx);
            let mut cfg = initial_cfg;
            let mut state = WorkerState {
                session: FishingSession::new(cfg.clone()),
                bundle,
            };

            let mut snapshot_buf = FrameBuffer::new_empty();
            let mut preview_buf = FrameBuffer::new_empty();
            let mut last_preview_sent = Instant::now() - Duration::from_secs(1);
            let mut last_status_sent = Instant::now() - Duration::from_secs(1);
            let mut last_tick = state.bundle.clock.now();
            let mut loop_dt_ms;
            let mut should_exit = false;

            let info0 = state.bundle.capture.info();
            let _ = ui_tx.send(UiUpdate::Event(format!(
                "Worker iniciado con backend: {} ({}×{})",
                state.bundle.backend_name, info0.screen_w, info0.screen_h
            )));

            while !should_exit {
                let tick_start = state.bundle.clock.now();

                // 1) Procesar comandos procedentes de la UI.
                loop {
                    match cmd_rx.try_recv() {
                        Ok(WorkerCommand::Start) => {
                            state.session.start();
                            let _ = ui_tx.send(UiUpdate::Event("Sesión iniciada.".to_string()));
                        }
                        Ok(WorkerCommand::Pause) => {
                            if let Err(err) = state.session.pause(state.bundle.input.as_mut()) {
                                let _ = ui_tx.send(UiUpdate::Error(format!(
                                    "Error al pausar/liberar clic: {err}"
                                )));
                            } else {
                                let _ = ui_tx.send(UiUpdate::Event("Sesión pausada.".to_string()));
                            }
                        }
                        Ok(WorkerCommand::ReloadConfig(new_cfg)) => {
                            cfg = *new_cfg;
                            state.session.update_config(cfg.clone());
                            let _ =
                                ui_tx.send(UiUpdate::Event("Configuración recargada.".to_string()));
                        }
                        Ok(WorkerCommand::ResetBackend(new_cfg)) => {
                            // Invariante: liberar clic izquierdo y detener el backend previo
                            // (incluido el hilo PipeWire en Wayland) antes de reabrir el portal.
                            let _ = state.session.pause(state.bundle.input.as_mut());
                            cfg = *new_cfg;
                            // Reemplazar primero con un mock ligero libera el bundle anterior
                            // antes de abrir el nuevo portal/stream PipeWire.
                            state.bundle = create_mock_backends(1920, 1080);
                            state.bundle = init_bundle(&cfg, dry_run, &ui_tx);
                            state.session = FishingSession::new(cfg.clone());
                            let info = state.bundle.capture.info();
                            last_tick = state.bundle.clock.now();
                            last_preview_sent = Instant::now() - Duration::from_secs(1);
                            last_status_sent = Instant::now() - Duration::from_secs(1);
                            let _ = ui_tx.send(UiUpdate::Event(format!(
                                "Backend reinicializado: {} ({}×{}).",
                                state.bundle.backend_name, info.screen_w, info.screen_h
                            )));
                            repaint_ctx.request_repaint();
                        }
                        Ok(WorkerCommand::CaptureSnapshot) => {
                            match state.bundle.capture.capture_full(&mut snapshot_buf) {
                                Ok(()) => {
                                    let img = bgra_to_color_image(&snapshot_buf);
                                    let _ = ui_tx.send(UiUpdate::Snapshot(img));
                                    let _ = ui_tx.send(UiUpdate::Event(format!(
                                        "Snapshot capturado ({}×{}).",
                                        snapshot_buf.width, snapshot_buf.height
                                    )));
                                    repaint_ctx.request_repaint();
                                }
                                Err(err) => {
                                    let _ = ui_tx.send(UiUpdate::Error(format!(
                                        "Error al capturar snapshot: {err}"
                                    )));
                                }
                            }
                        }
                        Ok(WorkerCommand::TestClick) => {
                            if state.session.is_running() {
                                let _ = ui_tx.send(UiUpdate::Event(
                                    "Pausa el macro antes de usar «Probar clic».".to_string(),
                                ));
                            } else {
                                let info = state.bundle.capture.info();
                                let (wx, wy) =
                                    cfg.points.water_point.to_px(info.screen_w, info.screen_h);
                                let move_res = state.bundle.input.move_mouse(wx, wy);
                                let down_res = match move_res {
                                    Ok(()) => state.bundle.input.mouse_down(MouseButton::Left),
                                    Err(e) => Err(e),
                                };
                                match down_res {
                                    Ok(()) => {
                                        let until =
                                            state.bundle.clock.now() + Duration::from_millis(60);
                                        state.bundle.clock.sleep_until(until);
                                        // Invariante: soltar siempre el botón izquierdo.
                                        let up_res =
                                            state.bundle.input.mouse_up(MouseButton::Left);
                                        match up_res {
                                            Ok(()) => {
                                                let _ = ui_tx.send(UiUpdate::Event(format!(
                                                    "Clic de prueba enviado a ({wx}, {wy}) vía {}.",
                                                    state.bundle.backend_name
                                                )));
                                            }
                                            Err(err) => {
                                                let _ = ui_tx.send(UiUpdate::Error(format!(
                                                    "Error al soltar clic de prueba ({wx}, {wy}) en {}: {err}",
                                                    state.bundle.backend_name
                                                )));
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        let _ = state.bundle.input.mouse_up(MouseButton::Left);
                                        let _ = ui_tx.send(UiUpdate::Error(format!(
                                            "Error en clic de prueba ({wx}, {wy}) vía {}: {err}",
                                            state.bundle.backend_name
                                        )));
                                    }
                                }
                                repaint_ctx.request_repaint();
                            }
                        }
                        Ok(WorkerCommand::Shutdown) => {
                            let _ = state.session.pause(state.bundle.input.as_mut());
                            should_exit = true;
                            break;
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            let _ = state.session.pause(state.bundle.input.as_mut());
                            should_exit = true;
                            break;
                        }
                    }
                }

                if should_exit {
                    break;
                }

                // 2) Sondear atajos globales (`F1` / `F2` / `F3`).
                while let Some(action) = state.bundle.hotkeys.poll_action() {
                    match action {
                        HotkeyAction::ToggleRun => {
                            if state.session.is_running() {
                                let _ = state.session.pause(state.bundle.input.as_mut());
                                let _ = ui_tx.send(UiUpdate::Event(
                                    "Pausado por atajo global.".to_string(),
                                ));
                            } else {
                                state.session.start();
                                let _ = ui_tx.send(UiUpdate::Event(
                                    "Iniciado por atajo global.".to_string(),
                                ));
                            }
                        }
                        HotkeyAction::CaptureSnapshot => {
                            if state.bundle.capture.capture_full(&mut snapshot_buf).is_ok() {
                                let _ = ui_tx.send(UiUpdate::Snapshot(bgra_to_color_image(
                                    &snapshot_buf,
                                )));
                                repaint_ctx.request_repaint();
                            }
                        }
                        HotkeyAction::Exit => {
                            let _ = state.session.pause(state.bundle.input.as_mut());
                            let _ = ui_tx.send(UiUpdate::Event(
                                "Salida solicitada por atajo global.".to_string(),
                            ));
                            should_exit = true;
                            break;
                        }
                    }
                }

                if should_exit {
                    break;
                }

                // 3) Ejecutar un tick de la máquina de estados si está activa.
                let now = state.bundle.clock.now();
                loop_dt_ms = now.duration_since(last_tick).as_secs_f32() * 1000.0;
                last_tick = now;

                let mut force_preview = false;
                if state.session.is_running() {
                    let prev_phase = state.session.phase();
                    match state.session.step(
                        state.bundle.capture.as_mut(),
                        state.bundle.input.as_mut(),
                        state.bundle.clock.as_ref(),
                    ) {
                        Ok(outcome) => {
                            if outcome.phase != prev_phase {
                                force_preview = true;
                            }
                            if !outcome.events.is_empty() {
                                for ev in outcome.events {
                                    dispatch_session_event(&ev, &cfg, &ui_tx);
                                }
                                repaint_ctx.request_repaint();
                            }
                        }
                        Err(err) => {
                            let msg = format!("Error en sesión (pausa segura activada): {err}");
                            let _ = state.session.pause(state.bundle.input.as_mut());
                            force_preview = true;
                            let _ = ui_tx.send(UiUpdate::Error(msg.clone()));
                            repaint_ctx.request_repaint();
                            if cfg.webhook.enabled && !cfg.webhook.url.trim().is_empty() {
                                let _ = webhook::send_async(
                                    cfg.webhook.url.clone(),
                                    "Error".to_string(),
                                    msg,
                                );
                            }
                        }
                    }
                }

                // 4) Actualizar vista previa de ROI limitada a ~12-15 Hz (o al cambiar de fase).
                let preview_due =
                    force_preview || last_preview_sent.elapsed() >= Duration::from_millis(75);
                if preview_due {
                    let info = state.bundle.capture.info();
                    let roi = cfg.roi.area.to_px(info.screen_w, info.screen_h);
                    if state.bundle.capture.capture_roi(roi, &mut preview_buf).is_ok()
                        && preview_buf.width > 0
                        && preview_buf.height > 0
                    {
                        let obs = analyze_frame(&preview_buf, &cfg.vision);
                        let (target_y, bar_y, track_top_y, track_bottom_y, blue_x, status_label) =
                            match obs {
                                FrameObservation::Active(det) => (
                                    Some(det.target_y),
                                    Some(det.bar_y),
                                    Some(det.track_top_y),
                                    Some(det.track_bottom_y),
                                    Some(det.blue_x),
                                    "ACTIVO",
                                ),
                                FrameObservation::Idle { blue_x, reason, .. } => {
                                    (None, None, None, None, blue_x, reason.as_label())
                                }
                                FrameObservation::AntiMacro { .. } => {
                                    (None, None, None, None, None, "ANTI-MACRO")
                                }
                            };
                        let _ = ui_tx.send(UiUpdate::Preview(PreviewSnapshot {
                            image: bgra_to_color_image(&preview_buf),
                            target_y,
                            bar_y,
                            track_top_y,
                            track_bottom_y,
                            blue_x,
                            status_label,
                            holding_click: state.session.is_holding_click(),
                            phase: state.session.phase(),
                            loop_dt_ms,
                        }));
                        last_preview_sent = Instant::now();
                        repaint_ctx.request_repaint();
                    }
                }

                // 5) Enviar métricas periódicas a la UI (~10 Hz).
                if last_status_sent.elapsed() >= Duration::from_millis(100) {
                    let info = state.bundle.capture.info();
                    let _ = ui_tx.send(UiUpdate::Status(StatusSnapshot {
                        running: state.session.is_running(),
                        phase: state.session.phase(),
                        stats: state.session.stats().clone(),
                        holding_click: state.session.is_holding_click(),
                        loop_dt_ms,
                        backend_name: state.bundle.backend_name,
                        screen_w: info.screen_w,
                        screen_h: info.screen_h,
                    }));
                    last_status_sent = Instant::now();
                    repaint_ctx.request_repaint();
                }

                // 6) Pacing del bucle objetivo (`target_hz`).
                let hz = if state.session.is_running() {
                    cfg.controller.target_hz.clamp(10, 240)
                } else {
                    15
                };
                let period = Duration::from_secs_f32(1.0 / hz as f32);
                let next_tick = tick_start + period;
                state.bundle.clock.sleep_until(next_tick);
            }

            // `state` libera el clic izquierdo automáticamente al hacer Drop.
        })
        .expect("No se pudo iniciar el hilo FishingWorker")
}

fn dispatch_session_event(ev: &SessionEvent, cfg: &Config, ui_tx: &Sender<UiUpdate>) {
    match ev {
        SessionEvent::PhaseChanged(phase) => {
            let (label, _) = phase_label(*phase);
            let _ = ui_tx.send(UiUpdate::Event(format!("Fase -> {label}")));
        }
        SessionEvent::CatchCompleted { total } => {
            let msg = format!("Pez capturado (total: {total})");
            let _ = ui_tx.send(UiUpdate::Event(msg.clone()));
            if cfg.webhook.enabled && !cfg.webhook.url.trim().is_empty() {
                let _ = webhook::send_async(cfg.webhook.url.clone(), "Captura".to_string(), msg);
            }
        }
        SessionEvent::AntiMacroTriggered => {
            let msg = "Pantalla negra detectada: recuperación anti-macro".to_string();
            let _ = ui_tx.send(UiUpdate::Event(msg.clone()));
            if cfg.webhook.enabled && !cfg.webhook.url.trim().is_empty() {
                let _ = webhook::send_async(cfg.webhook.url.clone(), "Anti-Macro".to_string(), msg);
            }
        }
        SessionEvent::BaitPurchased { count } => {
            let _ = ui_tx.send(UiUpdate::Event(format!(
                "Compra automática de cebo ejecutada ({count})."
            )));
        }
        SessionEvent::FruitStored => {
            let _ = ui_tx.send(UiUpdate::Event(format!(
                "Intento de guardado de fruta ejecutado (cada {} capturas).",
                cfg.automation.store_fruit_every_n_catches
            )));
        }
        SessionEvent::Error(err) => {
            let _ = ui_tx.send(UiUpdate::Error(err.clone()));
        }
    }
}

/// Estado principal de la aplicación `eframe`.
struct GpoApp {
    tab: Tab,
    cfg: Config,
    config_path: PathBuf,
    dirty_config: bool,
    status_banner: Option<(String, bool)>, // (mensaje, es_error)
    dry_run: bool,

    // Comunicación con worker
    cmd_tx: Sender<WorkerCommand>,
    ui_rx: Receiver<UiUpdate>,
    worker: Option<JoinHandle<()>>,

    // Telemetría recibida
    running: bool,
    phase: MacroPhase,
    stats: SessionStats,
    holding_click: bool,
    loop_dt_ms: f32,
    backend_name: &'static str,
    screen_w: u32,
    screen_h: u32,
    permission_warnings: Vec<String>,
    logs: VecDeque<String>,
    app_started_at: Instant,
    last_event_at: Option<Instant>,
    last_preset: Option<ConfigPreset>,

    // Vista previa ROI
    preview_tex: Option<egui::TextureHandle>,
    preview_size: [usize; 2],
    preview_target_y: Option<f32>,
    preview_bar_y: Option<f32>,
    preview_track_top: Option<u32>,
    preview_track_bottom: Option<u32>,
    preview_blue_x: Option<u32>,
    preview_status_label: &'static str,

    // Calibración
    picker: SnapshotPicker,
}

impl GpoApp {
    fn new(cc: &eframe::CreationContext<'_>, config_path: PathBuf, dry_run: bool) -> Self {
        let mut status_banner = None;
        let cfg = match Config::load_or_create(&config_path) {
            Ok((loaded, created)) => {
                if created {
                    status_banner = Some((
                        format!(
                            "Se generó automáticamente '{}' con valores óptimos por defecto.",
                            config_path.display()
                        ),
                        false,
                    ));
                }
                loaded
            }
            Err(err) => {
                status_banner = Some((
                    format!(
                        "Error al cargar '{}': {err}. Usando defaults optimizados en memoria.",
                        config_path.display()
                    ),
                    true,
                ));
                Config::optimized_defaults()
            }
        };

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ui_tx, ui_rx) = mpsc::channel();
        let worker = spawn_worker(cfg.clone(), dry_run, cmd_rx, ui_tx, cc.egui_ctx.clone());

        Self {
            tab: Tab::Control,
            cfg,
            config_path,
            dirty_config: false,
            status_banner,
            dry_run,
            cmd_tx,
            ui_rx,
            worker: Some(worker),
            running: false,
            phase: MacroPhase::Idle,
            stats: SessionStats::default(),
            holding_click: false,
            loop_dt_ms: 0.0,
            backend_name: if dry_run { "mock" } else { "iniciando..." },
            screen_w: 0,
            screen_h: 0,
            permission_warnings: Vec::new(),
            logs: VecDeque::with_capacity(MAX_LOG_ENTRIES),
            app_started_at: Instant::now(),
            last_event_at: None,
            last_preset: None,
            preview_tex: None,
            preview_size: [0, 0],
            preview_target_y: None,
            preview_bar_y: None,
            preview_track_top: None,
            preview_track_bottom: None,
            preview_blue_x: None,
            preview_status_label: "SIN AZUL",
            picker: SnapshotPicker::default(),
        }
    }

    fn push_log(&mut self, msg: String) {
        let now = Instant::now();
        let elapsed = format_elapsed(now.duration_since(self.app_started_at));
        let line = match self.last_event_at {
            Some(prev) => {
                let delta = format_delta(now.duration_since(prev));
                format!("[{elapsed} {delta}] {msg}")
            }
            None => format!("[{elapsed}] {msg}"),
        };
        self.last_event_at = Some(now);
        if self.logs.len() >= MAX_LOG_ENTRIES {
            self.logs.pop_front();
        }
        self.logs.push_back(line);
    }

    fn apply_preset_with_feedback(&mut self, preset: ConfigPreset) {
        self.cfg.apply_preset(preset);
        self.last_preset = Some(preset);
        self.dirty_config = true;
        let _ = self
            .cmd_tx
            .send(WorkerCommand::ReloadConfig(Box::new(self.cfg.clone())));
        match preset {
            ConfigPreset::Fast => {
                let msg = "⚠ Preset Rápido aplicado: menos delay entre acciones. Si hay lag, ping alto o caídas de FPS puede perder un clic o fallar al equipar/guardar.";
                self.status_banner = Some((msg.to_string(), true));
                self.push_log(msg.to_string());
            }
            ConfigPreset::Default | ConfigPreset::Safe => {
                let msg = format!(
                    "Preset {} aplicado. Pulsa «Guardar config.ini» para conservarlo.",
                    preset.label()
                );
                self.status_banner = Some((msg.clone(), false));
                self.push_log(msg);
            }
        }
    }

    fn show_preset_bar(&mut self, ui: &mut egui::Ui) {
        ui.group(|ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("Presets:").strong());
                for preset in [
                    ConfigPreset::Default,
                    ConfigPreset::Fast,
                    ConfigPreset::Safe,
                ] {
                    let selected = self.last_preset == Some(preset);
                    if ui
                        .selectable_label(selected, preset.label())
                        .on_hover_text(preset.description())
                        .clicked()
                    {
                        self.apply_preset_with_feedback(preset);
                    }
                }
            });
            if self.last_preset == Some(ConfigPreset::Fast) {
                ui.label(
                    egui::RichText::new(
                        "⚠ Preset Rápido activo: si hay lag, ping alto o caídas de FPS puede perder un clic o fallar al equipar/guardar.",
                    )
                    .small()
                    .color(egui::Color32::from_rgb(255, 195, 70)),
                );
            }
        });
    }

    fn save_config(&mut self, silent_if_ok: bool) {
        match self.cfg.save_to(&self.config_path) {
            Ok(()) => {
                self.dirty_config = false;
                let _ = self
                    .cmd_tx
                    .send(WorkerCommand::ReloadConfig(Box::new(self.cfg.clone())));
                if !silent_if_ok {
                    self.status_banner = Some((
                        format!("Configuración guardada en '{}'.", self.config_path.display()),
                        false,
                    ));
                }
                self.push_log("config.ini guardado y enviado al worker.".to_string());
            }
            Err(err) => {
                self.status_banner = Some((format!("Error al guardar: {err}"), true));
            }
        }
    }

    fn reload_config_from_disk(&mut self) {
        match Config::load_or_create(&self.config_path) {
            Ok((loaded, created)) => {
                self.cfg = loaded;
                self.dirty_config = false;
                let _ = self
                    .cmd_tx
                    .send(WorkerCommand::ReloadConfig(Box::new(self.cfg.clone())));
                let msg = if created {
                    "config.ini no existía: regenerado con defaults optimizados."
                } else {
                    "Configuración recargada desde disco."
                };
                self.status_banner = Some((msg.to_string(), false));
                self.push_log(msg.to_string());
            }
            Err(err) => {
                self.status_banner = Some((format!("Error al recargar: {err}"), true));
            }
        }
    }

    fn drain_worker_updates(&mut self, ctx: &egui::Context) {
        while let Ok(update) = self.ui_rx.try_recv() {
            match update {
                UiUpdate::Status(st) => {
                    self.running = st.running;
                    self.phase = st.phase;
                    self.stats = st.stats;
                    self.holding_click = st.holding_click;
                    self.loop_dt_ms = st.loop_dt_ms;
                    self.backend_name = st.backend_name;
                    self.screen_w = st.screen_w;
                    self.screen_h = st.screen_h;
                }
                UiUpdate::Preview(prev) => {
                    self.preview_size = prev.image.size;
                    match &mut self.preview_tex {
                        Some(tex) => tex.set(prev.image, egui::TextureOptions::LINEAR),
                        None => {
                            self.preview_tex = Some(ctx.load_texture(
                                "gpo_roi_preview",
                                prev.image,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                    }
                    self.preview_target_y = prev.target_y;
                    self.preview_bar_y = prev.bar_y;
                    self.preview_track_top = prev.track_top_y;
                    self.preview_track_bottom = prev.track_bottom_y;
                    self.preview_blue_x = prev.blue_x;
                    self.preview_status_label = prev.status_label;
                    self.holding_click = prev.holding_click;
                    self.phase = prev.phase;
                    self.loop_dt_ms = prev.loop_dt_ms;
                }
                UiUpdate::Snapshot(img) => {
                    self.picker.set_snapshot(ctx, img);
                }
                UiUpdate::Event(msg) => {
                    self.push_log(msg);
                }
                UiUpdate::Error(err) => {
                    self.push_log(format!("[ERROR] {err}"));
                    self.status_banner = Some((err, true));
                }
                UiUpdate::RestoreToken(token) => {
                    // Persiste automáticamente el token del portal Wayland para evitar
                    // pedir confirmación de captura en cada arranque.
                    self.cfg.platform.wayland_restore_token = token;
                    self.save_config(true);
                    self.push_log("Token de restauración Wayland guardado automáticamente.".to_string());
                }
                UiUpdate::PermissionWarnings(warnings) => {
                    self.permission_warnings = warnings;
                }
            }
        }
    }

    /// Limpia `wayland_restore_token`, guarda `config.ini` y reinicia el backend
    /// en caliente para volver a elegir pantalla sin cerrar la aplicación.
    fn change_screen(&mut self) {
        self.cfg.platform.wayland_restore_token.clear();
        self.save_config(true);
        let _ = self
            .cmd_tx
            .send(WorkerCommand::ResetBackend(Box::new(self.cfg.clone())));
        self.status_banner = Some((
            "Reiniciando captura de pantalla. En Wayland elige el monitor en el diálogo del sistema."
                .to_string(),
            false,
        ));
        self.push_log("Token de pantalla limpiado; reinicializando backend.".to_string());
    }

    /// Guarda `monitor_index` en `config.ini` y reinicia el backend para aplicarlo.
    fn apply_monitor_index(&mut self) {
        let idx = self.cfg.platform.monitor_index;
        self.save_config(true);
        let _ = self
            .cmd_tx
            .send(WorkerCommand::ResetBackend(Box::new(self.cfg.clone())));
        self.status_banner = Some((
            format!("Monitor índice {idx} aplicado; reinicializando backend."),
            false,
        ));
        self.push_log(format!("Monitor cambiado a índice {idx}."));
    }

    fn show_control_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (phase_text, phase_color) = phase_label(self.phase);

        ui.horizontal_wrapped(|ui| {
            let start_enabled = !self.running;
            if ui
                .add_enabled(start_enabled, egui::Button::new("▶ Iniciar"))
                .clicked()
            {
                let _ = self.cmd_tx.send(WorkerCommand::Start);
            }
            if ui
                .add_enabled(self.running, egui::Button::new("⏸ Pausar"))
                .clicked()
            {
                let _ = self.cmd_tx.send(WorkerCommand::Pause);
            }
            if ui.button("🖥 Cambiar pantalla").clicked() {
                self.change_screen();
            }
            if ui
                .add_enabled(!self.running, egui::Button::new("🖱 Probar clic"))
                .on_hover_text("Mueve al punto de agua y hace un clic izquierdo breve (60 ms).")
                .clicked()
            {
                let _ = self.cmd_tx.send(WorkerCommand::TestClick);
            }
            if ui.button("✖ Salir").clicked() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            ui.separator();
            ui.label("Fase:");
            ui.label(egui::RichText::new(phase_text).strong().color(phase_color));
            ui.separator();
            let (hold_txt, hold_col) = if self.holding_click {
                ("HOLD", egui::Color32::from_rgb(90, 230, 130))
            } else {
                ("RELEASE", egui::Color32::from_rgb(180, 185, 195))
            };
            ui.label(egui::RichText::new(hold_txt).monospace().strong().color(hold_col));
            ui.separator();
            ui.label(
                egui::RichText::new(format!("dt: {:.1} ms", self.loop_dt_ms))
                    .monospace()
                    .weak(),
            );
        });

        ui.add_space(10.0);

        ui.columns(2, |cols| {
            // Columna izquierda: estadísticas y log reciente.
            cols[0].group(|ui| {
                ui.heading("Estadísticas de sesión");
                egui::Grid::new("stats_grid")
                    .num_columns(2)
                    .spacing([24.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Lanzamientos:");
                        ui.strong(self.stats.casts.to_string());
                        ui.end_row();
                        ui.label("Capturas:");
                        ui.strong(self.stats.catches.to_string());
                        ui.end_row();
                        ui.label("Timeouts:");
                        ui.strong(self.stats.timeouts.to_string());
                        ui.end_row();
                        ui.label("Compras de cebo:");
                        ui.strong(self.stats.bait_purchases.to_string());
                        ui.end_row();
                        ui.label("Intentos guardar fruta:");
                        ui.strong(self.stats.fruit_stores.to_string());
                        ui.end_row();
                        ui.label("Recuperaciones anti-macro:");
                        ui.strong(self.stats.anti_macro_recoveries.to_string());
                        ui.end_row();
                        ui.label("Acciones anti-AFK:");
                        ui.strong(self.stats.anti_afk_actions.to_string());
                        ui.end_row();
                    });
            });

            cols[0].add_space(8.0);
            cols[0].group(|ui| {
                ui.horizontal(|ui| {
                    ui.heading("Eventos recientes");
                    if ui.small_button("Limpiar").clicked() {
                        self.logs.clear();
                    }
                });
                egui::ScrollArea::vertical()
                    .max_height(260.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        if self.logs.is_empty() {
                            ui.label(egui::RichText::new("Sin eventos todavía.").weak());
                        }
                        for line in &self.logs {
                            let mut text = egui::RichText::new(line).monospace().small();
                            if let Some(color) = log_line_color(line) {
                                text = text.color(color);
                            }
                            ui.label(text);
                        }
                    });
            });

            // Columna derecha: vista previa en vivo de la ROI con overlay de detección.
            cols[1].group(|ui| {
                ui.heading("Vista previa ROI en vivo");
                let avail = ui.available_size();
                let box_h = (avail.y - 36.0).clamp(260.0, 460.0);
                let (container, _) =
                    ui.allocate_exact_size(egui::vec2(avail.x.max(220.0), box_h), egui::Sense::hover());
                let painter = ui.painter_at(container);
                painter.rect_filled(container, 4.0, egui::Color32::from_rgb(18, 20, 26));

                if let Some(tex) = &self.preview_tex {
                    let img_rect = picker::fit_rect_in_container(
                        container,
                        self.preview_size[0] as u32,
                        self.preview_size[1] as u32,
                    );
                    painter.image(
                        tex.id(),
                        img_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );

                    let w = self.preview_size[0].max(1) as f32;
                    let h = self.preview_size[1].max(1) as f32;
                    let x_to_canvas = |px: f32| img_rect.min.x + (px / w) * img_rect.width();
                    let y_to_canvas = |py: f32| img_rect.min.y + (py / h) * img_rect.height();

                    if let Some(blue_x) = self.preview_blue_x {
                        let x = x_to_canvas(blue_x as f32);
                        painter.line_segment(
                            [egui::pos2(x, img_rect.min.y), egui::pos2(x, img_rect.max.y)],
                            egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(0, 225, 255)),
                        );
                    }
                    if let Some(top) = self.preview_track_top {
                        let y = y_to_canvas(top as f32);
                        painter.line_segment(
                            [egui::pos2(img_rect.min.x, y), egui::pos2(img_rect.max.x, y)],
                            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(150, 150, 150)),
                        );
                    }
                    if let Some(bot) = self.preview_track_bottom {
                        let y = y_to_canvas(bot as f32);
                        painter.line_segment(
                            [egui::pos2(img_rect.min.x, y), egui::pos2(img_rect.max.x, y)],
                            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(150, 150, 150)),
                        );
                    }
                    if let Some(target_y) = self.preview_target_y {
                        let y = y_to_canvas(target_y);
                        painter.line_segment(
                            [egui::pos2(img_rect.min.x, y), egui::pos2(img_rect.max.x, y)],
                            egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(80, 255, 140)),
                        );
                    }
                    if let Some(bar_y) = self.preview_bar_y {
                        let y = y_to_canvas(bar_y);
                        painter.line_segment(
                            [egui::pos2(img_rect.min.x, y), egui::pos2(img_rect.max.x, y)],
                            egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(255, 190, 60)),
                        );
                    }

                    let badge = if self.holding_click { "HOLD" } else { "RELEASE" };
                    let badge_col = if self.holding_click {
                        egui::Color32::from_rgb(80, 240, 130)
                    } else {
                        egui::Color32::from_rgb(220, 220, 230)
                    };
                    painter.text(
                        egui::pos2(img_rect.min.x + 6.0, img_rect.min.y + 6.0),
                        egui::Align2::LEFT_TOP,
                        badge,
                        egui::FontId::monospace(12.0),
                        badge_col,
                    );
                    let status_col = match self.preview_status_label {
                        "ACTIVO" => egui::Color32::from_rgb(80, 255, 140),
                        "SIN PISTA" | "SIN BLANCO" | "SIN BARRA" => {
                            egui::Color32::from_rgb(255, 195, 70)
                        }
                        "ANTI-MACRO" => egui::Color32::from_rgb(255, 100, 90),
                        _ => egui::Color32::from_rgb(190, 195, 205),
                    };
                    painter.text(
                        egui::pos2(img_rect.max.x - 6.0, img_rect.min.y + 6.0),
                        egui::Align2::RIGHT_TOP,
                        self.preview_status_label,
                        egui::FontId::monospace(11.0),
                        status_col,
                    );
                } else {
                    painter.text(
                        container.center(),
                        egui::Align2::CENTER_CENTER,
                        "Esperando frames de la ROI...",
                        egui::FontId::proportional(13.0),
                        egui::Color32::GRAY,
                    );
                }
                ui.label(
                    egui::RichText::new(
                        "Cian: blue_x | Verde: objetivo blanco | Ámbar: barra gris | Gris: bordes de pista",
                    )
                    .weak()
                    .small(),
                );
            });
        });
    }

    fn show_calibracion_tab(&mut self, ui: &mut egui::Ui) {
        match self.picker.show(ui, &mut self.cfg) {
            PickerAction::RequestCapture => {
                let _ = self.cmd_tx.send(WorkerCommand::CaptureSnapshot);
            }
            PickerAction::ConfigChanged => {
                self.dirty_config = true;
            }
            PickerAction::None => {}
        }
    }

    fn show_fishing_pd_tab(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        egui::ScrollArea::vertical().show(ui, |ui| {
            self.show_preset_bar(ui);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Restaurar defaults optimizados").clicked() {
                    let defaults = Config::optimized_defaults();
                    self.cfg.controller = defaults.controller;
                    self.cfg.vision = defaults.vision;
                    self.last_preset = Some(ConfigPreset::Default);
                    changed = true;
                }
                ui.label(egui::RichText::new("Aplica los valores óptimos calibrados en gpo-core.").weak().small());
            });
            ui.add_space(8.0);

            ui.group(|ui| {
                ui.heading("Controlador PD y pacing");
                let c = &mut self.cfg.controller;
                egui::Grid::new("pd_grid").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                    ui.label("Frecuencia objetivo (target_hz):");
                    changed |= ui.add(egui::Slider::new(&mut c.target_hz, 15..=240)).changed();
                    ui.end_row();
                    ui.label("kp:");
                    changed |= ui.add(egui::DragValue::new(&mut c.kp).speed(0.01).range(0.0..=5.0)).changed();
                    ui.end_row();
                    ui.label("kd:");
                    changed |= ui.add(egui::DragValue::new(&mut c.kd).speed(0.01).range(0.0..=5.0)).changed();
                    ui.end_row();
                    ui.label("clamp:");
                    changed |= ui.add(egui::DragValue::new(&mut c.clamp).speed(0.05).range(0.05..=10.0)).changed();
                    ui.end_row();
                    ui.label("approaching_damping:");
                    changed |= ui.add(egui::DragValue::new(&mut c.approaching_damping).speed(0.05).range(0.0..=10.0)).changed();
                    ui.end_row();
                    ui.label("chasing_damping:");
                    changed |= ui.add(egui::DragValue::new(&mut c.chasing_damping).speed(0.05).range(0.0..=10.0)).changed();
                    ui.end_row();
                    ui.label("min_dt_s:");
                    changed |= ui.add(egui::DragValue::new(&mut c.min_dt_s).speed(0.0005).range(0.0001..=0.1)).changed();
                    ui.end_row();
                    ui.label("max_dt_s:");
                    changed |= ui.add(egui::DragValue::new(&mut c.max_dt_s).speed(0.005).range(0.001..=1.0)).changed();
                    ui.end_row();
                    ui.label("state_resend_interval_s:");
                    changed |= ui.add(egui::DragValue::new(&mut c.state_resend_interval_s).speed(0.02).range(0.05..=5.0)).changed();
                    ui.end_row();
                });
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.heading("Visión HSV y anti-macro");
                let v = &mut self.cfg.vision;
                egui::Grid::new("vision_misc_grid").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                    ui.label("band_width_px:");
                    changed |= ui.add(egui::Slider::new(&mut v.band_width_px, 1..=15)).changed();
                    ui.end_row();
                    ui.label("black_screen_threshold:");
                    changed |= ui.add(egui::Slider::new(&mut v.black_screen_threshold, 0.05..=0.98)).changed();
                    ui.end_row();
                    ui.label("black_v_max:");
                    changed |= ui.add(egui::Slider::new(&mut v.black_v_max, 0.0..=0.25)).changed();
                    ui.end_row();
                    ui.label("gap_tolerance_mult:");
                    changed |= ui.add(egui::DragValue::new(&mut v.gap_tolerance_mult).speed(0.05).range(0.0..=10.0)).changed();
                    ui.end_row();
                    ui.label("blue.s_max:");
                    changed |= ui
                        .add(egui::Slider::new(&mut v.blue.s_max, 0.50..=1.00))
                        .on_hover_text("Filtra el agua azul saturada; barra ~0.55–0.70, agua ~0.92–1.00.")
                        .changed();
                    ui.end_row();
                    ui.label("white.s_max:");
                    changed |= ui
                        .add(egui::Slider::new(&mut v.white.s_max, 0.05..=0.50))
                        .on_hover_text("Tolera tinte cian en el centro de la línea blanca objetivo.")
                        .changed();
                    ui.end_row();
                    ui.label("max_border_px:");
                    changed |= ui
                        .add(egui::Slider::new(&mut v.max_border_px, 0..=32))
                        .on_hover_text("Límite de px recortados arriba/abajo para no borrar la barra en el borde.")
                        .changed();
                    ui.end_row();
                    ui.label("reeling_miss_frames:");
                    changed |= ui
                        .add(egui::Slider::new(&mut v.reeling_miss_frames, 1..=30))
                        .on_hover_text("Frames perdidos seguidos antes de salir de PESCANDO.")
                        .changed();
                    ui.end_row();
                    ui.label("min_catch_duration_s:");
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut self.cfg.timings.min_catch_duration_s)
                                .speed(0.05)
                                .range(0.0..=5.0),
                        )
                        .on_hover_text("Duración mínima en PESCANDO para contar captura.")
                        .changed();
                    ui.end_row();
                });
                ui.add_space(6.0);
                changed |= edit_hsv_range(ui, "Indicador Azul", &mut v.blue);
                changed |= edit_hsv_range(ui, "Objetivo Blanco", &mut v.white);
                changed |= edit_hsv_range(ui, "Barra Gris Oscuro", &mut v.dark_gray);
            });
        });
        if changed {
            self.dirty_config = true;
        }
    }

    fn show_pre_cast_tab(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        egui::ScrollArea::vertical().show(ui, |ui| {
            self.show_preset_bar(ui);
            ui.add_space(8.0);
            ui.group(|ui| {
                ui.heading("Teclas y automatización");
                let a = &mut self.cfg.automation;
                egui::Grid::new("auto_grid").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                    ui.label("rod_hotkey:");
                    changed |= ui.text_edit_singleline(&mut a.rod_hotkey).changed();
                    ui.end_row();
                    ui.label("alt_hotkey (anything_else_hotkey):");
                    changed |= ui.text_edit_singleline(&mut a.anything_else_hotkey).changed();
                    ui.end_row();
                    ui.label("devil_fruit_hotkey:");
                    changed |= ui.text_edit_singleline(&mut a.devil_fruit_hotkey).changed();
                    ui.end_row();
                    ui.label("loops_per_purchase:");
                    changed |= ui.add(egui::DragValue::new(&mut a.loops_per_purchase).range(1..=10000)).changed();
                    ui.end_row();
                    ui.label("anti_afk_interval_s:");
                    changed |= ui.add(egui::DragValue::new(&mut a.anti_afk_interval_s).speed(5.0).range(1.0..=3600.0)).changed();
                    ui.end_row();
                    ui.label("anti_macro_interval_s:");
                    changed |= ui.add(egui::DragValue::new(&mut a.anti_macro_interval_s).speed(0.05).range(0.05..=10.0)).changed();
                    ui.end_row();
                });
                ui.add_space(4.0);
                changed |= ui.checkbox(&mut a.auto_select_top_bait, "Seleccionar cebo superior automáticamente").changed();
                changed |= ui.checkbox(&mut a.auto_buy_common_bait, "Comprar cebo común automáticamente").changed();
                ui.horizontal_wrapped(|ui| {
                    changed |= ui
                        .checkbox(
                            &mut a.auto_store_devil_fruit,
                            "Guardar fruta del diablo automáticamente",
                        )
                        .changed();
                    ui.label("Guardar cada N capturas:");
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut a.store_fruit_every_n_catches)
                                .range(1..=100),
                        )
                        .on_hover_text("No se ejecuta al iniciar; solo tras N capturas reales.")
                        .changed();
                });
                changed |= ui.checkbox(&mut a.anti_afk_enabled, "Anti-AFK activo").changed();
                changed |= ui.checkbox(&mut a.anti_macro_enabled, "Recuperación anti-macro (pantalla negra) activa").changed();
                changed |= ui.checkbox(&mut a.focus_roblox_on_start, "Enfocar ventana de Roblox al iniciar").changed();
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.heading("Tiempos de lanzamiento y pre-cast (s)");
                let t = &mut self.cfg.timings;
                egui::Grid::new("timings_grid").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                    changed |= drag_time(ui, "cast_hold_s:", &mut t.cast_hold_s);
                    changed |= drag_time(ui, "recast_timeout_s:", &mut t.recast_timeout_s);
                    changed |= drag_time(ui, "post_fish_delay_s:", &mut t.post_fish_delay_s);
                    changed |= drag_time(ui, "scan_loop_delay_s:", &mut t.scan_loop_delay_s);
                    changed |= drag_time(ui, "rod_select_delay_s:", &mut t.rod_select_delay_s);
                    changed |= drag_time(ui, "cursor_move_delay_s:", &mut t.cursor_move_delay_s);
                    changed |= drag_time(ui, "roblox_focus_delay_s:", &mut t.roblox_focus_delay_s);
                    changed |= drag_time(ui, "roblox_post_focus_delay_s:", &mut t.roblox_post_focus_delay_s);
                    changed |= drag_time(ui, "pre_cast_e_delay_s:", &mut t.pre_cast_e_delay_s);
                    changed |= drag_time(ui, "pre_cast_click_delay_s:", &mut t.pre_cast_click_delay_s);
                    changed |= drag_time(ui, "pre_cast_type_delay_s:", &mut t.pre_cast_type_delay_s);
                    changed |= drag_time(ui, "store_fruit_hotkey_delay_s:", &mut t.store_fruit_hotkey_delay_s);
                    changed |= drag_time(ui, "store_fruit_click_delay_s:", &mut t.store_fruit_click_delay_s);
                    changed |= drag_time(ui, "store_fruit_shift_delay_s:", &mut t.store_fruit_shift_delay_s);
                    changed |= drag_time(ui, "store_fruit_backspace_delay_s:", &mut t.store_fruit_backspace_delay_s);
                    changed |= drag_time(ui, "auto_select_bait_delay_s:", &mut t.auto_select_bait_delay_s);
                });
            });
        });
        if changed {
            self.dirty_config = true;
        }
    }

    fn show_ajustes_tab(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.group(|ui| {
                ui.heading("Backend y permisos del sistema operativo");
                ui.horizontal(|ui| {
                    ui.label("Backend activo:");
                    if self.screen_w > 0 && self.screen_h > 0 {
                        ui.strong(format!(
                            "{} ({}×{})",
                            self.backend_name, self.screen_w, self.screen_h
                        ));
                    } else {
                        ui.strong(self.backend_name);
                    }
                    if self.dry_run {
                        ui.label(egui::RichText::new("(--dry-run)").color(egui::Color32::YELLOW));
                    }
                });
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Monitor (índice):");
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut self.cfg.platform.monitor_index)
                                .range(0..=15),
                        )
                        .changed();
                    if ui.button("Aplicar monitor").clicked() {
                        self.apply_monitor_index();
                    }
                    if ui.button("Cambiar pantalla").clicked() {
                        self.change_screen();
                    }
                });
                ui.label(
                    egui::RichText::new(
                        "En GNOME Wayland la pantalla se elige en el diálogo del sistema; usa \
                         'Cambiar pantalla' para volver a elegir. En X11/macOS/Windows usa el \
                         índice de monitor (0, 1, ...).",
                    )
                    .weak()
                    .small(),
                );
                if self.permission_warnings.is_empty() {
                    ui.label(
                        egui::RichText::new("No se detectaron advertencias de permisos.")
                            .color(egui::Color32::from_rgb(100, 225, 130)),
                    );
                } else {
                    for warn in &self.permission_warnings {
                        ui.label(
                            egui::RichText::new(format!("⚠ {warn}"))
                                .color(egui::Color32::from_rgb(255, 195, 90)),
                        );
                    }
                }
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.heading("Atajos globales");
                ui.label(format!(
                    "Iniciar/Pausar: {}  |  Snapshot: {}  |  Salir: {}",
                    self.cfg.hotkeys.toggle_run,
                    self.cfg.hotkeys.capture_snapshot,
                    self.cfg.hotkeys.exit
                ));
                ui.label(
                    egui::RichText::new(
                        "Nota Wayland: algunos compositores restringen la captura global de teclas; \
                         puedes usar siempre los botones Iniciar/Pausar/Salir de la GUI o configurar \
                         atajos del sistema.",
                    )
                    .weak()
                    .small(),
                );
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.heading("Archivo de configuración");
                ui.label(format!("Ruta: {}", self.config_path.display()));
                ui.horizontal(|ui| {
                    if ui.button("Guardar config.ini").clicked() {
                        self.save_config(false);
                    }
                    if ui.button("Recargar desde disco").clicked() {
                        self.reload_config_from_disk();
                    }
                });
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.heading("Discord Webhook (opcional)");
                if webhook::WEBHOOK_COMPILED {
                    ui.label(
                        egui::RichText::new("Compilado con soporte --features webhook.")
                            .color(egui::Color32::from_rgb(100, 225, 130)),
                    );
                } else {
                    ui.label(
                        egui::RichText::new(
                            "Deshabilitado en esta compilación. Para activarlo compila con: cargo build --release -p gpo-gui --features webhook",
                        )
                        .color(egui::Color32::from_rgb(245, 195, 90)),
                    );
                }
                changed |= ui
                    .checkbox(&mut self.cfg.webhook.enabled, "Habilitar notificaciones webhook")
                    .changed();
                ui.horizontal(|ui| {
                    ui.label("URL:");
                    changed |= ui
                        .add(egui::TextEdit::singleline(&mut self.cfg.webhook.url).desired_width(420.0))
                        .changed();
                });
                if ui.button("Enviar prueba").clicked() {
                    match webhook::send_async(
                        self.cfg.webhook.url.clone(),
                        "Prueba".to_string(),
                        "Mensaje enviado desde gpo-gui".to_string(),
                    ) {
                        Ok(()) => self.status_banner = Some(("Webhook de prueba lanzado.".to_string(), false)),
                        Err(err) => self.status_banner = Some((err, true)),
                    }
                }
            });
        });
        if changed {
            self.dirty_config = true;
        }
    }
}

impl eframe::App for GpoApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_worker_updates(ctx);

        egui::TopBottomPanel::top("gpo_top_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Control, "Control");
                ui.selectable_value(&mut self.tab, Tab::Calibracion, "Calibración");
                ui.selectable_value(&mut self.tab, Tab::FishingPd, "Fishing & PD");
                ui.selectable_value(&mut self.tab, Tab::PreCast, "Pre-Cast");
                ui.selectable_value(&mut self.tab, Tab::Ajustes, "Ajustes & Permisos");

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Guardar config.ini").clicked() {
                        self.save_config(false);
                    }
                    if self.dirty_config {
                        ui.label(
                            egui::RichText::new("Cambios sin guardar")
                                .small()
                                .color(egui::Color32::from_rgb(255, 200, 80)),
                        );
                    }
                });
            });

            // Evita mostrar simultáneamente "Configuración guardada" y "Cambios sin guardar".
            if self.dirty_config {
                if let Some((msg, false)) = &self.status_banner {
                    if msg.starts_with("Configuración guardada") {
                        self.status_banner = None;
                    }
                }
            }

            if let Some((msg, is_err)) = self.status_banner.clone() {
                ui.separator();
                ui.horizontal(|ui| {
                    let color = if is_err {
                        egui::Color32::from_rgb(255, 115, 100)
                    } else {
                        egui::Color32::from_rgb(120, 220, 150)
                    };
                    ui.label(egui::RichText::new(msg).small().color(color));
                    if ui.small_button("Cerrar").clicked() {
                        self.status_banner = None;
                    }
                });
            }
        });

        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Control => self.show_control_tab(ui, ctx),
            Tab::Calibracion => self.show_calibracion_tab(ui),
            Tab::FishingPd => self.show_fishing_pd_tab(ui),
            Tab::PreCast => self.show_pre_cast_tab(ui),
            Tab::Ajustes => self.show_ajustes_tab(ui),
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Cierre ordenado: solicita Shutdown y espera al hilo para garantizar safe_release().
        let _ = self.cmd_tx.send(WorkerCommand::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn drag_time(ui: &mut egui::Ui, label: &str, val: &mut f32) -> bool {
    ui.label(label);
    let changed = ui
        .add(egui::DragValue::new(val).speed(0.05).range(0.0..=3600.0))
        .changed();
    ui.end_row();
    changed
}

fn edit_hsv_range(ui: &mut egui::Ui, title: &str, range: &mut HsvRange) -> bool {
    let mut changed = false;
    ui.collapsing(title, |ui| {
        egui::Grid::new(format!("hsv_{title}"))
            .num_columns(4)
            .spacing([10.0, 4.0])
            .show(ui, |ui| {
                ui.label("H min:");
                changed |= ui.add(egui::DragValue::new(&mut range.h_min).range(0.0..=360.0)).changed();
                ui.label("H max:");
                changed |= ui.add(egui::DragValue::new(&mut range.h_max).range(0.0..=360.0)).changed();
                ui.end_row();
                ui.label("S min:");
                changed |= ui.add(egui::DragValue::new(&mut range.s_min).speed(0.01).range(0.0..=1.0)).changed();
                ui.label("S max:");
                changed |= ui.add(egui::DragValue::new(&mut range.s_max).speed(0.01).range(0.0..=1.0)).changed();
                ui.end_row();
                ui.label("V min:");
                changed |= ui.add(egui::DragValue::new(&mut range.v_min).speed(0.01).range(0.0..=1.0)).changed();
                ui.label("V max:");
                changed |= ui.add(egui::DragValue::new(&mut range.v_max).speed(0.01).range(0.0..=1.0)).changed();
                ui.end_row();
            });
    });
    changed
}

const MAX_LOG_ENTRIES: usize = 200;

/// Formatea una duración acumulada desde el arranque como `+HH:MM:SS`.
fn format_elapsed(d: Duration) -> String {
    let total_s = d.as_secs();
    let hours = total_s / 3600;
    let mins = (total_s % 3600) / 60;
    let secs = total_s % 60;
    format!("+{hours:02}:{mins:02}:{secs:02}")
}

/// Formatea el tiempo transcurrido desde el evento previo como `ΔX.Ys`.
fn format_delta(d: Duration) -> String {
    format!("Δ{:.1}s", d.as_secs_f32())
}

/// Devuelve un color suave según la severidad del texto en el log de eventos.
fn log_line_color(line: &str) -> Option<egui::Color32> {
    if line.contains("[ERROR]")
        || line.contains("Error")
        || line.contains("ANTI-MACRO")
        || line.contains("falló")
    {
        Some(egui::Color32::from_rgb(255, 125, 115))
    } else if line.contains("Timeout")
        || line.contains("AVISO")
        || line.contains("riesgo")
        || line.contains("Advertencia")
        || line.contains('⚠')
    {
        Some(egui::Color32::from_rgb(255, 200, 95))
    } else if line.contains("Pez capturado") || line.contains("ACTIVO") {
        Some(egui::Color32::from_rgb(105, 235, 145))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_elapsed_formats_hms() {
        assert_eq!(format_elapsed(Duration::from_secs(0)), "+00:00:00");
        assert_eq!(format_elapsed(Duration::from_secs(65)), "+00:01:05");
        assert_eq!(format_elapsed(Duration::from_secs(3661)), "+01:01:01");
    }

    #[test]
    fn format_delta_formats_tenths() {
        assert_eq!(format_delta(Duration::from_secs_f32(0.05)), "Δ0.1s");
        assert_eq!(format_delta(Duration::from_secs_f32(6.12)), "Δ6.1s");
        assert_eq!(format_delta(Duration::from_secs_f32(30.0)), "Δ30.0s");
    }
}
