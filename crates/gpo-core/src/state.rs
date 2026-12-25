//! Máquina de estados completa para la sesión de pesca automática.
//!
//! **Propósito:** Coordinar las fases (`Idle`, `PreCast`, `Casting`, `WaitingBite`,
//! `Reeling`, `AntiMacroRecovery`, `PostFishDelay`) reutilizando un único
//! `FrameBuffer`, aplicando antirrebote al salir de `Reeling` y garantizando la
//! liberación segura del botón izquierdo (`safe_release`).
//!
//! **Conexiones:**
//! - Recibe implementaciones de `CaptureBackend`, `InputBackend` y `Clock` desde
//!   `gpo-platform` (o mocks en tests unitarios).
//! - Emite `SessionEvent` y expone `SessionStats` / `last_observation()` hacia `gpo-gui`.
//!
//! **Tipos principales expuestos:** `MacroPhase`, `SessionStats`, `SessionEvent`,
//! `StepOutcome`, `MacroError`, `FishingSession`.

use std::fmt;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::controller::{PdController, PdParams};
use crate::frame::FrameBuffer;
use crate::vision::{analyze_frame, FrameObservation, RejectReason};
use crate::{
    duration_from_secs_clamped, CaptureBackend, CaptureError, Clock, InputBackend, InputError, Key,
    MouseButton,
};

/// Fases de la máquina de estados del macro.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacroPhase {
    Idle,
    PreCast,
    Casting,
    WaitingBite,
    Reeling,
    AntiMacroRecovery,
    PostFishDelay,
}

/// Métricas acumuladas durante la sesión.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionStats {
    pub casts: u64,
    pub catches: u64,
    pub timeouts: u64,
    pub bait_purchases: u64,
    pub fruit_stores: u64,
    pub anti_macro_recoveries: u64,
    pub anti_afk_actions: u64,
}

/// Eventos discretos emitidos para telemetría, logs y GUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    PhaseChanged(MacroPhase),
    CatchCompleted { total: u64 },
    AntiMacroTriggered,
    BaitPurchased { count: u32 },
    FruitStored,
    Error(String),
}

/// Resultado de ejecutar un único paso [`FishingSession::step`].
#[derive(Debug, Clone, PartialEq)]
pub struct StepOutcome {
    pub phase: MacroPhase,
    pub events: Vec<SessionEvent>,
    pub holding_click: bool,
    pub last_target_y: Option<f32>,
    pub last_bar_y: Option<f32>,
    pub last_control_signal: f32,
}

/// Error propagado por [`FishingSession::step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacroError {
    Capture(CaptureError),
    Input(InputError),
    Config(String),
}

impl fmt::Display for MacroError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MacroError::Capture(e) => write!(f, "{e}"),
            MacroError::Input(e) => write!(f, "{e}"),
            MacroError::Config(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for MacroError {}

impl From<CaptureError> for MacroError {
    fn from(e: CaptureError) -> Self {
        MacroError::Capture(e)
    }
}

impl From<InputError> for MacroError {
    fn from(e: InputError) -> Self {
        MacroError::Input(e)
    }
}

/// Duración mínima real (wall-clock) sin detectar el minijuego antes de salir de `Reeling`.
/// Evita falsas capturas si PipeWire, Roblox o el compositor se congelan brevemente (~83 ms).
const MIN_REELING_MISS_DURATION: Duration = Duration::from_millis(350);

/// Frames `Active` consecutivos requeridos en `WaitingBite` antes de entrar en `Reeling`.
/// Filtra destellos cian de un solo frame (caña/avatar) al lanzar.
const BITE_CONFIRM_REQUIRED: u32 = 2;

/// Sesión de pesca autocontenida con buffer reutilizable y liberación segura de clic.
pub struct FishingSession {
    cfg: Config,
    pd: PdController,
    frame_buf: FrameBuffer,
    phase: MacroPhase,
    running: bool,
    is_holding_click: bool,
    has_focused_roblox: bool,
    bait_loop_counter: u32,
    catches_since_fruit_store: u32,
    bite_confirm_frames: u32,
    wait_started_at: Option<Instant>,
    post_fish_deadline: Option<Instant>,
    reeling_started_at: Option<Instant>,
    reeling_miss_since: Option<Instant>,
    reeling_miss_frames: u32,
    last_reel_time: Option<Instant>,
    last_input_resend: Option<Instant>,
    last_anti_afk_time: Option<Instant>,
    last_observation: Option<FrameObservation>,
    stats: SessionStats,
    last_target_y: Option<f32>,
    last_bar_y: Option<f32>,
}

impl FishingSession {
    /// Construye una sesión en estado `Idle` con la configuración dada.
    pub fn new(cfg: Config) -> Self {
        let pd = PdController::new(PdParams::from(&cfg.controller));
        Self {
            cfg,
            pd,
            frame_buf: FrameBuffer::new_empty(),
            phase: MacroPhase::Idle,
            running: false,
            is_holding_click: false,
            has_focused_roblox: false,
            bait_loop_counter: 0,
            catches_since_fruit_store: 0,
            bite_confirm_frames: 0,
            wait_started_at: None,
            post_fish_deadline: None,
            reeling_started_at: None,
            reeling_miss_since: None,
            reeling_miss_frames: 0,
            last_reel_time: None,
            last_input_resend: None,
            last_anti_afk_time: None,
            last_observation: None,
            stats: SessionStats::default(),
            last_target_y: None,
            last_bar_y: None,
        }
    }

    /// Inicia (o reanuda) la sesión desde la fase `PreCast`.
    pub fn start(&mut self) {
        self.running = true;
        self.has_focused_roblox = false;
        self.catches_since_fruit_store = 0;
        self.bite_confirm_frames = 0;
        self.wait_started_at = None;
        self.post_fish_deadline = None;
        self.reeling_started_at = None;
        self.reeling_miss_since = None;
        self.reeling_miss_frames = 0;
        self.last_reel_time = None;
        self.last_input_resend = None;
        self.pd.reset();
        self.phase = MacroPhase::PreCast;
    }

    /// Pausa la sesión garantizando que el clic izquierdo quede liberado.
    pub fn pause(&mut self, inp: &mut dyn InputBackend) -> Result<(), InputError> {
        self.running = false;
        self.phase = MacroPhase::Idle;
        self.pd.reset();
        self.bite_confirm_frames = 0;
        self.wait_started_at = None;
        self.post_fish_deadline = None;
        self.reeling_started_at = None;
        self.reeling_miss_since = None;
        self.reeling_miss_frames = 0;
        self.last_reel_time = None;
        self.safe_release(inp)
    }

    /// Garantiza la liberación del clic izquierdo si está activo (`safe_release`).
    ///
    /// Invariante de seguridad: debe invocarse al pausar, salir, perder el indicador
    /// azul o alcanzar timeout para evitar que el ratón del usuario quede pegado.
    pub fn safe_release(&mut self, inp: &mut dyn InputBackend) -> Result<(), InputError> {
        if self.is_holding_click {
            inp.mouse_up(MouseButton::Left)?;
            self.is_holding_click = false;
        }
        Ok(())
    }

    /// Actualiza la configuración en caliente.
    pub fn update_config(&mut self, cfg: Config) {
        self.pd.set_params(PdParams::from(&cfg.controller));
        self.cfg = cfg;
    }

    /// Fase actual de la máquina de estados.
    pub fn phase(&self) -> MacroPhase {
        self.phase
    }

    /// Indica si la sesión está activa.
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Indica si el macro mantiene actualmente pulsado el clic izquierdo.
    pub fn is_holding_click(&self) -> bool {
        self.is_holding_click
    }

    /// Devuelve la última observación producida por `analyze_frame`.
    pub fn last_observation(&self) -> Option<FrameObservation> {
        self.last_observation
    }

    /// Devuelve referencia a las métricas acumuladas.
    pub fn stats(&self) -> &SessionStats {
        &self.stats
    }

    /// Ejecuta un único tick no bloqueante de la fase actual.
    pub fn step(
        &mut self,
        cap: &mut dyn CaptureBackend,
        inp: &mut dyn InputBackend,
        clk: &dyn Clock,
    ) -> Result<StepOutcome, MacroError> {
        let mut events = Vec::new();
        if !self.running {
            return Ok(self.build_outcome(events));
        }

        match self.phase {
            MacroPhase::Idle => {}

            MacroPhase::PreCast => {
                let info = cap.info();
                // Enfoque opcional de Roblox una sola vez por inicio de sesión.
                if self.cfg.automation.focus_roblox_on_start && !self.has_focused_roblox {
                    let _ = inp.focus_target_window("Roblox");
                    self.sleep_secs(clk, self.cfg.timings.roblox_focus_delay_s);
                    self.sleep_secs(clk, self.cfg.timings.roblox_post_focus_delay_s);
                    self.has_focused_roblox = true;
                }

                // Compra automática de cebo común cada `loops_per_purchase`.
                if self.cfg.automation.auto_buy_common_bait {
                    self.bait_loop_counter = self.bait_loop_counter.saturating_add(1);
                    if self.bait_loop_counter >= self.cfg.automation.loops_per_purchase {
                        self.run_auto_buy_bait(inp, clk, info.screen_w, info.screen_h)?;
                        self.bait_loop_counter = 0;
                        self.stats.bait_purchases += 1;
                        events.push(SessionEvent::BaitPurchased {
                            count: self.cfg.automation.loops_per_purchase,
                        });
                    }
                }

                // Almacenamiento automático de fruta del diablo cada N capturas confirmadas.
                if self.cfg.automation.auto_store_devil_fruit
                    && self.catches_since_fruit_store
                        >= self.cfg.automation.store_fruit_every_n_catches.max(1)
                {
                    self.run_auto_store_fruit(inp, clk, info.screen_w, info.screen_h)?;
                    self.catches_since_fruit_store = 0;
                    self.stats.fruit_stores += 1;
                    events.push(SessionEvent::FruitStored);
                }

                self.transition(MacroPhase::Casting, &mut events);
            }

            MacroPhase::Casting => {
                let info = cap.info();
                // Selección de caña (cambiar a otro slot y volver a la caña).
                if let Some(other_key) = Key::from_name(&self.cfg.automation.anything_else_hotkey) {
                    inp.key_tap(other_key)?;
                    self.sleep_secs(clk, self.cfg.timings.rod_select_delay_s);
                }
                if let Some(rod_key) = Key::from_name(&self.cfg.automation.rod_hotkey) {
                    inp.key_tap(rod_key)?;
                    self.sleep_secs(clk, self.cfg.timings.rod_select_delay_s);
                }

                // Selección opcional del cebo superior.
                if self.cfg.automation.auto_select_top_bait {
                    let (bx, by) = self
                        .cfg
                        .points
                        .bait_point
                        .to_px(info.screen_w, info.screen_h);
                    self.click_at(inp, clk, bx, by)?;
                    self.sleep_secs(clk, self.cfg.timings.auto_select_bait_delay_s);
                }

                // Lanzamiento hacia `water_point`.
                let (wx, wy) = self
                    .cfg
                    .points
                    .water_point
                    .to_px(info.screen_w, info.screen_h);
                inp.move_mouse(wx, wy)?;
                self.sleep_secs(clk, self.cfg.timings.cursor_move_delay_s);
                inp.mouse_down(MouseButton::Left)?;
                self.is_holding_click = true;
                self.sleep_secs(clk, self.cfg.timings.cast_hold_s);
                self.safe_release(inp)?;

                self.stats.casts += 1;
                let now = clk.now();
                self.wait_started_at = Some(now);
                if self.last_anti_afk_time.is_none() {
                    self.last_anti_afk_time = Some(now);
                }
                self.transition(MacroPhase::WaitingBite, &mut events);
            }

            MacroPhase::WaitingBite => {
                let now = clk.now();
                let started = *self.wait_started_at.get_or_insert(now);
                if now.duration_since(started).as_secs_f32() >= self.cfg.timings.recast_timeout_s {
                    self.stats.timeouts += 1;
                    self.safe_release(inp)?;
                    self.transition(MacroPhase::PreCast, &mut events);
                    return Ok(self.build_outcome(events));
                }

                // Anti-AFK periódico durante la espera.
                if self.cfg.automation.anti_afk_enabled {
                    let last = *self.last_anti_afk_time.get_or_insert(now);
                    if now.duration_since(last).as_secs_f32()
                        >= self.cfg.automation.anti_afk_interval_s
                    {
                        inp.key_tap(Key::Space)?;
                        self.stats.anti_afk_actions += 1;
                        self.last_anti_afk_time = Some(now);
                    }
                }

                // Captura única: analiza anti-macro y presencia del minijuego en 1 lectura.
                let info = cap.info();
                let roi = self.cfg.roi.area.to_px(info.screen_w, info.screen_h);
                cap.capture_roi(roi, &mut self.frame_buf)?;

                let obs = analyze_frame(&self.frame_buf, &self.cfg.vision);
                self.last_observation = Some(obs);
                match obs {
                    FrameObservation::AntiMacro { .. } if self.cfg.automation.anti_macro_enabled => {
                        self.safe_release(inp)?;
                        self.bite_confirm_frames = 0;
                        self.stats.anti_macro_recoveries += 1;
                        events.push(SessionEvent::AntiMacroTriggered);
                        self.transition(MacroPhase::AntiMacroRecovery, &mut events);
                    }
                    FrameObservation::Active(det) => {
                        self.bite_confirm_frames = self.bite_confirm_frames.saturating_add(1);
                        self.last_target_y = Some(det.target_y);
                        self.last_bar_y = Some(det.bar_y);
                        if self.bite_confirm_frames >= BITE_CONFIRM_REQUIRED {
                            self.bite_confirm_frames = 0;
                            self.pd.reset();
                            self.reeling_miss_frames = 0;
                            self.reeling_miss_since = None;
                            self.reeling_started_at = Some(now);
                            self.last_reel_time = Some(now);
                            self.last_input_resend = Some(now);
                            self.transition(MacroPhase::Reeling, &mut events);
                        }
                    }
                    _ => {
                        self.bite_confirm_frames = 0;
                        self.sleep_secs(clk, self.cfg.timings.scan_loop_delay_s);
                    }
                }
            }

            MacroPhase::Reeling => {
                let info = cap.info();
                let roi = self.cfg.roi.area.to_px(info.screen_w, info.screen_h);
                cap.capture_roi(roi, &mut self.frame_buf)?;
                let now = clk.now();

                let obs = analyze_frame(&self.frame_buf, &self.cfg.vision);
                self.last_observation = Some(obs);
                match obs {
                    FrameObservation::Active(det) => {
                        self.reeling_miss_frames = 0;
                        self.reeling_miss_since = None;
                        self.last_target_y = Some(det.target_y);
                        self.last_bar_y = Some(det.bar_y);

                        let dt_s = self
                            .last_reel_time
                            .map(|t| now.duration_since(t).as_secs_f32())
                            .unwrap_or(1.0 / self.cfg.controller.target_hz.max(1) as f32);
                        let should_hold = self.pd.update(det.target_y, det.bar_y, dt_s);
                        self.last_reel_time = Some(now);

                        let resend_due = self
                            .last_input_resend
                            .map(|t| {
                                now.duration_since(t).as_secs_f32()
                                    >= self.cfg.controller.state_resend_interval_s
                            })
                            .unwrap_or(true);

                        if should_hold != self.is_holding_click || resend_due {
                            if should_hold {
                                inp.mouse_down(MouseButton::Left)?;
                                self.is_holding_click = true;
                            } else {
                                inp.mouse_up(MouseButton::Left)?;
                                self.is_holding_click = false;
                            }
                            self.last_input_resend = Some(now);
                        }
                    }
                    FrameObservation::AntiMacro { .. } if self.cfg.automation.anti_macro_enabled => {
                        self.safe_release(inp)?;
                        self.reeling_miss_frames = 0;
                        self.reeling_miss_since = None;
                        self.reeling_started_at = None;
                        self.stats.anti_macro_recoveries += 1;
                        events.push(SessionEvent::AntiMacroTriggered);
                        self.transition(MacroPhase::AntiMacroRecovery, &mut events);
                    }
                    FrameObservation::Idle {
                        reason: RejectReason::NoBlue,
                        ..
                    } => {
                        // Solo salir de `Reeling` cuando la barra azul realmente desaparece,
                        // exigiendo además `reeling_miss_frames` y `MIN_REELING_MISS_DURATION`.
                        let miss_since = *self.reeling_miss_since.get_or_insert(now);
                        self.reeling_miss_frames = self.reeling_miss_frames.saturating_add(1);
                        let miss_elapsed = now.saturating_duration_since(miss_since);
                        if self.reeling_miss_frames >= self.cfg.vision.reeling_miss_frames.max(1)
                            && miss_elapsed >= MIN_REELING_MISS_DURATION
                        {
                            self.safe_release(inp)?;
                            self.pd.reset();
                            let elapsed = self
                                .reeling_started_at
                                .take()
                                .map(|t| now.duration_since(t).as_secs_f32())
                                .unwrap_or(0.0);
                            self.reeling_miss_frames = 0;
                            self.reeling_miss_since = None;

                            if elapsed >= self.cfg.timings.min_catch_duration_s {
                                self.stats.catches += 1;
                                self.catches_since_fruit_store =
                                    self.catches_since_fruit_store.saturating_add(1);
                                events.push(SessionEvent::CatchCompleted {
                                    total: self.stats.catches,
                                });
                            }
                            self.post_fish_deadline =
                                Some(now + duration_from_secs_clamped(self.cfg.timings.post_fish_delay_s));
                            self.transition(MacroPhase::PostFishDelay, &mut events);
                        }
                    }
                    FrameObservation::Idle {
                        reason: RejectReason::NoWhite | RejectReason::NoBar | RejectReason::NoTrack,
                        ..
                    }
                    | FrameObservation::AntiMacro { .. } => {
                        // La barra azul sigue presente (p.ej. texto amarillo `HOLD CLICK` tapando
                        // la línea blanca): NO abortar ni contar captura falsa; mantener estado previo.
                        self.reeling_miss_frames = 0;
                        self.reeling_miss_since = None;
                    }
                }
            }

            MacroPhase::AntiMacroRecovery => {
                let info = cap.info();
                let roi = self.cfg.roi.area.to_px(info.screen_w, info.screen_h);
                cap.capture_roi(roi, &mut self.frame_buf)?;

                let obs = analyze_frame(&self.frame_buf, &self.cfg.vision);
                self.last_observation = Some(obs);
                match obs {
                    FrameObservation::AntiMacro { .. } => {
                        if let Some(key) = Key::from_name(&self.cfg.automation.anything_else_hotkey)
                        {
                            inp.key_tap(key)?;
                        }
                        self.sleep_secs(clk, self.cfg.automation.anti_macro_interval_s);
                    }
                    _ => {
                        self.transition(MacroPhase::PreCast, &mut events);
                    }
                }
            }

            MacroPhase::PostFishDelay => {
                // Espera no bloqueante: mantiene vivo el worker para `Preview`, `Status` y `Pause`.
                let now = clk.now();
                let deadline = *self.post_fish_deadline.get_or_insert_with(|| {
                    now + duration_from_secs_clamped(self.cfg.timings.post_fish_delay_s)
                });
                if now >= deadline {
                    self.post_fish_deadline = None;
                    self.transition(MacroPhase::PreCast, &mut events);
                }
            }
        }

        Ok(self.build_outcome(events))
    }

    fn run_auto_buy_bait(
        &self,
        inp: &mut dyn InputBackend,
        clk: &dyn Clock,
        w: u32,
        h: u32,
    ) -> Result<(), InputError> {
        inp.key_tap(Key::Char('e'))?;
        self.sleep_secs(clk, self.cfg.timings.pre_cast_e_delay_s);

        let (mx, my) = self.cfg.points.middle_point.to_px(w, h);
        self.click_at(inp, clk, mx, my)?;
        self.sleep_secs(clk, self.cfg.timings.pre_cast_click_delay_s);

        inp.type_text(&self.cfg.automation.loops_per_purchase.to_string())?;
        self.sleep_secs(clk, self.cfg.timings.pre_cast_type_delay_s);

        let (lx, ly) = self.cfg.points.left_point.to_px(w, h);
        self.click_at(inp, clk, lx, ly)?;
        self.sleep_secs(clk, self.cfg.timings.pre_cast_click_delay_s);

        let (rx, ry) = self.cfg.points.right_point.to_px(w, h);
        self.click_at(inp, clk, rx, ry)?;
        self.sleep_secs(clk, self.cfg.timings.pre_cast_click_delay_s);

        self.click_at(inp, clk, mx, my)?;
        self.sleep_secs(clk, self.cfg.timings.pre_cast_click_delay_s);
        Ok(())
    }

    fn run_auto_store_fruit(
        &self,
        inp: &mut dyn InputBackend,
        clk: &dyn Clock,
        w: u32,
        h: u32,
    ) -> Result<(), InputError> {
        if let Some(key) = Key::from_name(&self.cfg.automation.devil_fruit_hotkey) {
            inp.key_tap(key)?;
        }
        self.sleep_secs(clk, self.cfg.timings.store_fruit_hotkey_delay_s);

        let (sx, sy) = self.cfg.points.store_fruit_point.to_px(w, h);
        self.click_at(inp, clk, sx, sy)?;
        self.sleep_secs(clk, self.cfg.timings.store_fruit_click_delay_s);

        inp.key_tap(Key::Shift)?;
        self.sleep_secs(clk, self.cfg.timings.store_fruit_shift_delay_s);
        inp.key_tap(Key::Backspace)?;
        self.sleep_secs(clk, self.cfg.timings.store_fruit_backspace_delay_s);
        inp.key_tap(Key::Shift)?;
        Ok(())
    }

    fn click_at(
        &self,
        inp: &mut dyn InputBackend,
        clk: &dyn Clock,
        x: i32,
        y: i32,
    ) -> Result<(), InputError> {
        inp.move_mouse(x, y)?;
        self.sleep_secs(clk, self.cfg.timings.cursor_move_delay_s);
        inp.mouse_down(MouseButton::Left)?;
        inp.mouse_up(MouseButton::Left)?;
        Ok(())
    }

    fn sleep_secs(&self, clk: &dyn Clock, secs: f32) {
        let dur = duration_from_secs_clamped(secs);
        if !dur.is_zero() {
            clk.sleep_until(clk.now() + dur);
        }
    }

    fn transition(&mut self, next: MacroPhase, events: &mut Vec<SessionEvent>) {
        if self.phase != next {
            self.phase = next;
            events.push(SessionEvent::PhaseChanged(next));
        }
    }

    fn build_outcome(&self, events: Vec<SessionEvent>) -> StepOutcome {
        StepOutcome {
            phase: self.phase,
            events,
            holding_click: self.is_holding_click,
            last_target_y: self.last_target_y,
            last_bar_y: self.last_bar_y,
            last_control_signal: self.pd.last_control_signal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{CaptureInfo, Rect};
    use std::cell::Cell;
    use std::time::Duration;

    struct FakeClock {
        now: Cell<Instant>,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                now: Cell::new(Instant::now()),
            }
        }
        fn advance(&self, secs: f32) {
            self.now
                .set(self.now.get() + Duration::from_secs_f32(secs));
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            self.now.get()
        }
        fn sleep_until(&self, deadline: Instant) {
            if deadline > self.now.get() {
                self.now.set(deadline);
            }
        }
    }

    enum MockFrame {
        Idle,
        Black,
        ActiveNoWhite,
        Active { target_y: u32, bar_y: u32 },
    }

    struct MockCapture {
        mode: MockFrame,
    }

    impl MockCapture {
        fn paint(&self, out: &mut FrameBuffer, w: u32, h: u32) {
            out.resize_for(w, h);
            let bg = match self.mode {
                MockFrame::Black => (0u8, 0u8, 0u8),
                _ => (100, 120, 140),
            };
            for y in 0..h {
                for x in 0..w {
                    out.set_rgba(x, y, bg.0, bg.1, bg.2, 255);
                }
            }
            if let MockFrame::ActiveNoWhite = self.mode {
                for y in 10..=189 {
                    out.set_rgba(35, y, 25, 25, 25, 255);
                    out.set_rgba(45, y, 25, 25, 25, 255);
                    for x in 38..=42 {
                        out.set_rgba(x, y, 85, 170, 255, 255);
                    }
                }
                for x in 36..=44 {
                    for y in 10..14 {
                        out.set_rgba(x, y, 25, 25, 25, 255);
                    }
                    for y in 185..189 {
                        out.set_rgba(x, y, 25, 25, 25, 255);
                    }
                    for y in 110..120 {
                        out.set_rgba(x, y, 25, 25, 25, 255);
                    }
                }
            }
            if let MockFrame::Active { target_y, bar_y } = self.mode {
                for y in 10..=189 {
                    out.set_rgba(35, y, 25, 25, 25, 255);
                    out.set_rgba(45, y, 25, 25, 25, 255);
                    for x in 38..=42 {
                        out.set_rgba(x, y, 85, 170, 255, 255);
                    }
                }
                for x in 36..=44 {
                    for y in 10..14 {
                        out.set_rgba(x, y, 25, 25, 25, 255);
                    }
                    for y in 185..189 {
                        out.set_rgba(x, y, 25, 25, 25, 255);
                    }
                    for y in target_y..target_y + 8 {
                        out.set_rgba(x, y, 255, 255, 255, 255);
                    }
                    for y in bar_y..bar_y + 10 {
                        out.set_rgba(x, y, 25, 25, 25, 255);
                    }
                }
            }
        }
    }

    impl CaptureBackend for MockCapture {
        fn capture_roi(&mut self, roi: Rect, out: &mut FrameBuffer) -> Result<(), CaptureError> {
            self.paint(out, roi.w.max(80), roi.h.max(200));
            Ok(())
        }
        fn capture_full(&mut self, out: &mut FrameBuffer) -> Result<(), CaptureError> {
            self.paint(out, 1920, 1080);
            Ok(())
        }
        fn info(&self) -> CaptureInfo {
            CaptureInfo {
                screen_w: 1920,
                screen_h: 1080,
                scale_factor: 1.0,
            }
        }
    }

    #[derive(Default)]
    struct MockInput {
        mouse_downs: u32,
        mouse_ups: u32,
        taps: Vec<Key>,
        typed: Vec<String>,
        focused: Vec<String>,
    }

    impl InputBackend for MockInput {
        fn move_mouse(&mut self, _x: i32, _y: i32) -> Result<(), InputError> {
            Ok(())
        }
        fn mouse_down(&mut self, _button: MouseButton) -> Result<(), InputError> {
            self.mouse_downs += 1;
            Ok(())
        }
        fn mouse_up(&mut self, _button: MouseButton) -> Result<(), InputError> {
            self.mouse_ups += 1;
            Ok(())
        }
        fn key_tap(&mut self, key: Key) -> Result<(), InputError> {
            self.taps.push(key);
            Ok(())
        }
        fn key_down(&mut self, _key: Key) -> Result<(), InputError> {
            Ok(())
        }
        fn key_up(&mut self, _key: Key) -> Result<(), InputError> {
            Ok(())
        }
        fn type_text(&mut self, text: &str) -> Result<(), InputError> {
            self.typed.push(text.to_string());
            Ok(())
        }
        fn focus_target_window(&mut self, title_hint: &str) -> Result<bool, InputError> {
            self.focused.push(title_hint.to_string());
            Ok(true)
        }
    }

    fn fast_config() -> Config {
        let mut cfg = Config::optimized_defaults();
        cfg.timings.cast_hold_s = 0.0;
        cfg.timings.post_fish_delay_s = 0.0;
        cfg.timings.scan_loop_delay_s = 0.0;
        cfg.timings.rod_select_delay_s = 0.0;
        cfg.timings.cursor_move_delay_s = 0.0;
        cfg.timings.roblox_focus_delay_s = 0.0;
        cfg.timings.roblox_post_focus_delay_s = 0.0;
        cfg.timings.pre_cast_e_delay_s = 0.0;
        cfg.timings.pre_cast_click_delay_s = 0.0;
        cfg.timings.pre_cast_type_delay_s = 0.0;
        cfg.timings.store_fruit_hotkey_delay_s = 0.0;
        cfg.timings.store_fruit_click_delay_s = 0.0;
        cfg.timings.store_fruit_shift_delay_s = 0.0;
        cfg.timings.store_fruit_backspace_delay_s = 0.0;
        cfg.timings.auto_select_bait_delay_s = 0.0;
        cfg
    }

    #[test]
    fn full_cycle_auto_buy_store_afk_anti_macro_and_safe_release() {
        let mut cfg = fast_config();
        cfg.automation.auto_buy_common_bait = true;
        cfg.automation.loops_per_purchase = 1;
        cfg.automation.auto_store_devil_fruit = true;
        cfg.automation.anti_afk_enabled = true;
        cfg.automation.anti_afk_interval_s = 5.0;
        cfg.controller.state_resend_interval_s = 0.5;
        cfg.vision.reeling_miss_frames = 3;
        cfg.timings.min_catch_duration_s = 0.5;

        let mut session = FishingSession::new(cfg);
        let mut cap = MockCapture {
            mode: MockFrame::Idle,
        };
        let mut inp = MockInput::default();
        let clk = FakeClock::new();

        session.start();

        // PreCast -> Casting (enfoca Roblox, compra cebo; NO guarda fruta al iniciar)
        let out = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out.phase, MacroPhase::Casting);
        assert_eq!(inp.focused, vec!["Roblox"]);
        assert_eq!(inp.typed, vec!["1"]);
        assert_eq!(session.stats().fruit_stores, 0);

        // Casting -> WaitingBite
        let out = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out.phase, MacroPhase::WaitingBite);
        assert!(!out.holding_click);

        // WaitingBite: anti-AFK dispara tras 5s
        clk.advance(6.0);
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert!(inp.taps.contains(&Key::Space));
        assert_eq!(session.stats().anti_afk_actions, 1);

        // WaitingBite: exige 2 frames Active consecutivos -> Reeling
        cap.mode = MockFrame::Active {
            target_y: 60,
            bar_y: 120,
        };
        let out = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out.phase, MacroPhase::WaitingBite);
        let out = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out.phase, MacroPhase::Reeling);

        // Reeling: envía mouse_down (target_y < bar_y -> control <= 0 -> hold)
        let out = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert!(out.holding_click);
        let downs_before = inp.mouse_downs;

        // Reeling: reenvía estado tras `state_resend_interval_s`
        clk.advance(0.6);
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert!(inp.mouse_downs > downs_before);

        // Reeling: pérdida sostenida (3 frames y >= 350 ms) -> safe_release() y PostFishDelay
        cap.mode = MockFrame::Idle;
        let ups_before = inp.mouse_ups;
        let out1 = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out1.phase, MacroPhase::Reeling);
        clk.advance(0.15);
        let out2 = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out2.phase, MacroPhase::Reeling);
        clk.advance(0.25);
        let out3 = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out3.phase, MacroPhase::PostFishDelay);
        assert!(!out3.holding_click);
        assert_eq!(inp.mouse_ups, ups_before + 1);
        assert_eq!(session.stats().catches, 1);

        // Anti-macro en WaitingBite
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // PostFish -> PreCast
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // PreCast -> Casting
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Casting -> WaitingBite
        cap.mode = MockFrame::Black;
        let out = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out.phase, MacroPhase::AntiMacroRecovery);
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // spams anything_else_hotkey
        cap.mode = MockFrame::Idle;
        let out = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out.phase, MacroPhase::PreCast);
        assert_eq!(session.stats().anti_macro_recoveries, 1);
    }

    #[test]
    fn reeling_survives_transient_idle_frames() {
        let mut cfg = fast_config();
        cfg.vision.reeling_miss_frames = 5;

        let mut session = FishingSession::new(cfg);
        let mut cap = MockCapture {
            mode: MockFrame::Active {
                target_y: 60,
                bar_y: 120,
            },
        };
        let mut inp = MockInput::default();
        let clk = FakeClock::new();

        session.start();
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // PreCast
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Casting
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting (1/2)
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting -> Reeling (2/2)
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Active

        // 4 frames Idle consecutivos no deben sacar al macro de Reeling.
        cap.mode = MockFrame::Idle;
        for _ in 0..4 {
            let out = session.step(&mut cap, &mut inp, &clk).unwrap();
            assert_eq!(out.phase, MacroPhase::Reeling);
        }

        // Al recuperar un frame Active, el contador se reinicia.
        cap.mode = MockFrame::Active {
            target_y: 60,
            bar_y: 120,
        };
        let out = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out.phase, MacroPhase::Reeling);

        // Otros 4 Idle consecutivos tampoco lo sacan.
        cap.mode = MockFrame::Idle;
        for _ in 0..4 {
            let out = session.step(&mut cap, &mut inp, &clk).unwrap();
            assert_eq!(out.phase, MacroPhase::Reeling);
        }
    }

    #[test]
    fn short_noise_spike_does_not_count_as_catch() {
        let mut cfg = fast_config();
        cfg.vision.reeling_miss_frames = 2;
        cfg.timings.min_catch_duration_s = 0.50;

        let mut session = FishingSession::new(cfg);
        let mut cap = MockCapture {
            mode: MockFrame::Active {
                target_y: 60,
                bar_y: 120,
            },
        };
        let mut inp = MockInput::default();
        let clk = FakeClock::new();

        session.start();
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // PreCast
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Casting
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting (1/2)
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting -> Reeling (2/2)

        // Se pierde tras >= 350 ms pero en < 0.50s de duración total de Reeling.
        cap.mode = MockFrame::Idle;
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap();
        clk.advance(0.40);
        let out = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out.phase, MacroPhase::PostFishDelay);
        assert_eq!(session.stats().catches, 0);
        assert!(!out.events.iter().any(|e| matches!(e, SessionEvent::CatchCompleted { .. })));
    }

    #[test]
    fn pause_always_calls_safe_release() {
        let mut cfg = fast_config();
        let mut session = FishingSession::new(cfg.clone());
        cfg.automation.auto_buy_common_bait = false;
        session.update_config(cfg);
        let mut cap = MockCapture {
            mode: MockFrame::Active {
                target_y: 60,
                bar_y: 120,
            },
        };
        let mut inp = MockInput::default();
        let clk = FakeClock::new();

        session.start();
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // PreCast
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Casting
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting (1/2)
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting -> Reeling (2/2)
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Reeling -> holding
        assert!(session.is_holding_click());

        let ups_before = inp.mouse_ups;
        session.pause(&mut inp).unwrap();
        assert!(!session.is_holding_click());
        assert_eq!(session.phase(), MacroPhase::Idle);
        assert_eq!(inp.mouse_ups, ups_before + 1);
    }

    #[test]
    fn auto_store_does_not_run_on_first_precast_or_before_n_catches() {
        let mut cfg = fast_config();
        cfg.automation.auto_store_devil_fruit = true;
        cfg.automation.store_fruit_every_n_catches = 3;
        cfg.vision.reeling_miss_frames = 1;
        cfg.timings.min_catch_duration_s = 0.0;

        let mut session = FishingSession::new(cfg);
        let mut cap = MockCapture {
            mode: MockFrame::Idle,
        };
        let mut inp = MockInput::default();
        let clk = FakeClock::new();

        session.start();

        // Ciclo 1..3: antes de llegar a 3 capturas confirmadas NO debe guardar fruta.
        for expected_catches in 1..=3u64 {
            let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // PreCast -> Casting
            assert_eq!(session.stats().fruit_stores, 0);
            let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Casting -> WaitingBite

            cap.mode = MockFrame::Active {
                target_y: 60,
                bar_y: 120,
            };
            let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // WaitingBite (1/2)
            let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // WaitingBite -> Reeling (2/2)
            cap.mode = MockFrame::Idle;
            clk.advance(0.0);
            let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // marca miss_since
            clk.advance(0.40);
            let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Reeling -> PostFishDelay
            assert_eq!(session.stats().catches, expected_catches);
            let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // PostFishDelay -> PreCast
        }

        // En el siguiente PreCast (tras 3 capturas) SÍ guarda fruta y reinicia el contador.
        let out = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(session.stats().fruit_stores, 1);
        assert!(out.events.contains(&SessionEvent::FruitStored));
        assert!(inp.taps.contains(&Key::Shift));
        assert!(inp.taps.contains(&Key::Backspace));

        // El siguiente PreCast sin nuevas capturas vuelve a omitirlo.
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Casting
        cap.mode = MockFrame::Active {
            target_y: 60,
            bar_y: 120,
        };
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting (1/2)
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting -> Reeling (2/2)
        cap.mode = MockFrame::Idle;
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // marca miss_since
        clk.advance(0.40);
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Reeling -> PostFish
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // PostFish -> PreCast
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // PreCast -> Casting (solo 1 captura desde store)
        assert_eq!(session.stats().fruit_stores, 1);
    }

    #[test]
    fn reeling_survives_fast_5frame_stutter_under_350ms() {
        let mut cfg = fast_config();
        cfg.vision.reeling_miss_frames = 5;

        let mut session = FishingSession::new(cfg);
        let mut cap = MockCapture {
            mode: MockFrame::Active {
                target_y: 60,
                bar_y: 120,
            },
        };
        let mut inp = MockInput::default();
        let clk = FakeClock::new();

        session.start();
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // PreCast
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Casting
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting (1/2)
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting -> Reeling (2/2)
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Active

        // 5 frames Idle repartidos en 100 ms (< 350 ms) NO deben salir de Reeling.
        cap.mode = MockFrame::Idle;
        for _ in 0..5 {
            clk.advance(0.02);
            let out = session.step(&mut cap, &mut inp, &clk).unwrap();
            assert_eq!(out.phase, MacroPhase::Reeling);
        }

        // Al superar 350 ms reales sin recuperar la barra, sí sale de Reeling.
        clk.advance(0.30);
        let out = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out.phase, MacroPhase::PostFishDelay);
    }

    #[test]
    fn post_fish_delay_is_non_blocking_until_deadline() {
        let mut cfg = fast_config();
        cfg.timings.post_fish_delay_s = 2.0;
        cfg.vision.reeling_miss_frames = 1;

        let mut session = FishingSession::new(cfg);
        let mut cap = MockCapture {
            mode: MockFrame::Active {
                target_y: 60,
                bar_y: 120,
            },
        };
        let mut inp = MockInput::default();
        let clk = FakeClock::new();

        session.start();
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // PreCast
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Casting
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting (1/2)
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting -> Reeling (2/2)

        cap.mode = MockFrame::Idle;
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // marca miss_since
        clk.advance(0.40);
        let entered = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(entered.phase, MacroPhase::PostFishDelay);

        let before = clk.now();
        let waiting = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(waiting.phase, MacroPhase::PostFishDelay);
        // No debe haber dormido/avanzado el reloj de forma bloqueante.
        assert_eq!(clk.now(), before);

        clk.advance(1.99);
        let still_waiting = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(still_waiting.phase, MacroPhase::PostFishDelay);

        clk.advance(0.02);
        let done = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(done.phase, MacroPhase::PreCast);
    }

    #[test]
    fn waiting_bite_requires_two_consecutive_active_frames() {
        let cfg = fast_config();
        let mut session = FishingSession::new(cfg);
        let mut cap = MockCapture {
            mode: MockFrame::Idle,
        };
        let mut inp = MockInput::default();
        let clk = FakeClock::new();

        session.start();
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // PreCast
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Casting

        // 1 frame Active seguido de Idle no debe disparar Reeling.
        cap.mode = MockFrame::Active {
            target_y: 60,
            bar_y: 120,
        };
        let out = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out.phase, MacroPhase::WaitingBite);
        cap.mode = MockFrame::Idle;
        let out = session.step(&mut cap, &mut inp, &clk).unwrap();
        assert_eq!(out.phase, MacroPhase::WaitingBite);

        // 2 frames Active consecutivos sí entran en Reeling.
        cap.mode = MockFrame::Active {
            target_y: 60,
            bar_y: 120,
        };
        assert_eq!(
            session.step(&mut cap, &mut inp, &clk).unwrap().phase,
            MacroPhase::WaitingBite
        );
        assert_eq!(
            session.step(&mut cap, &mut inp, &clk).unwrap().phase,
            MacroPhase::Reeling
        );
    }

    #[test]
    fn reeling_does_not_abort_when_blue_bar_present_but_white_hidden() {
        let mut cfg = fast_config();
        cfg.vision.reeling_miss_frames = 3;
        cfg.timings.min_catch_duration_s = 0.0;

        let mut session = FishingSession::new(cfg);
        let mut cap = MockCapture {
            mode: MockFrame::Active {
                target_y: 60,
                bar_y: 120,
            },
        };
        let mut inp = MockInput::default();
        let clk = FakeClock::new();

        session.start();
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // PreCast
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Casting
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting (1/2)
        let _ = session.step(&mut cap, &mut inp, &clk).unwrap(); // Waiting -> Reeling (2/2)

        // 10 frames SIN BLANCO repartidos en 600 ms con la barra azul todavía visible:
        // NO debe abortar ni registrar capturas falsas.
        cap.mode = MockFrame::ActiveNoWhite;
        for _ in 0..10 {
            clk.advance(0.06);
            let out = session.step(&mut cap, &mut inp, &clk).unwrap();
            assert_eq!(out.phase, MacroPhase::Reeling);
        }
        assert_eq!(session.stats().catches, 0);
    }
}
