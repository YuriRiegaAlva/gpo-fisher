//! Controlador PD con amortiguamiento asimétrico y clamp seguro de `dt`.
//!
//! **Propósito:** Convertir el error vertical `(target_y - bar_y)` en una decisión
//! binaria `should_hold` (mantener o soltar clic izquierdo) para seguir la zona
//! objetivo blanca evitando sobreoscilaciones.
//!
//! **Conexiones:**
//! - Consumido por `state::FishingSession` durante la fase `Reeling`.
//! - Parámetros construidos desde `config::ControllerConfig`.
//!
//! **Tipos principales expuestos:** `PdParams`, `PdController`.

use crate::config::ControllerConfig;

/// Parámetros numéricos del controlador PD.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PdParams {
    pub kp: f32,
    pub kd: f32,
    pub clamp: f32,
    pub approaching_damping: f32,
    pub chasing_damping: f32,
    pub target_hz: u32,
    pub min_dt_s: f32,
    pub max_dt_s: f32,
}

impl From<&ControllerConfig> for PdParams {
    fn from(c: &ControllerConfig) -> Self {
        Self {
            kp: c.kp,
            kd: c.kd,
            clamp: c.clamp,
            approaching_damping: c.approaching_damping,
            chasing_damping: c.chasing_damping,
            target_hz: c.target_hz,
            min_dt_s: c.min_dt_s,
            max_dt_s: c.max_dt_s,
        }
    }
}

/// Estado interno del controlador PD para el sistema sin fricción del minijuego.
#[derive(Debug, Clone)]
pub struct PdController {
    params: PdParams,
    last_error: Option<f32>,
    last_bar_y: Option<f32>,
    pub last_control_signal: f32,
}

impl PdController {
    /// Crea un controlador PD reiniciado con `params`.
    pub fn new(params: PdParams) -> Self {
        Self {
            params,
            last_error: None,
            last_bar_y: None,
            last_control_signal: 0.0,
        }
    }

    /// Actualiza parámetros en caliente sin perder el estado de seguimiento.
    pub fn set_params(&mut self, params: PdParams) {
        self.params = params;
    }

    /// Limpia historial derivativo (usar al iniciar o salir de la fase `Reeling`).
    pub fn reset(&mut self) {
        self.last_error = None;
        self.last_bar_y = None;
        self.last_control_signal = 0.0;
    }

    /// Calcula la decisión de clic (`true` = mantener presionado, `false` = soltar).
    ///
    /// Convención de signos (idéntica a `GPOfishmacro8.py`):
    /// - `error = target_y - bar_y`:
    ///   - positivo -> el objetivo blanco está DEBAJO de la barra gris.
    ///   - negativo -> el objetivo blanco está ENCIMA de la barra gris.
    /// - `control_signal = clamp(p_term + d_term, -clamp, clamp)`.
    /// - `should_hold = control_signal <= 0.0`.
    pub fn update(&mut self, target_y: f32, bar_y: f32, dt_s: f32) -> bool {
        if !target_y.is_finite() || !bar_y.is_finite() {
            return false;
        }

        // Clamp seguro de `dt_s`: evita divisiones por cero, picos por NaN o stalls largos.
        let min_dt = self.params.min_dt_s.max(1e-4);
        let max_dt = self.params.max_dt_s.max(min_dt);
        let safe_dt = if dt_s.is_finite() {
            dt_s.clamp(min_dt, max_dt)
        } else {
            let nominal = 1.0 / self.params.target_hz.max(1) as f32;
            nominal.clamp(min_dt, max_dt)
        };

        let error = target_y - bar_y;
        let p_term = self.params.kp * error;

        let mut d_term = 0.0;
        if let (Some(prev_error), Some(prev_bar_y)) = (self.last_error, self.last_bar_y) {
            let velocity = (bar_y - prev_bar_y) / safe_dt;
            let error_shrinking = error.abs() < prev_error.abs();
            let moving_toward_target =
                (velocity > 0.0 && error > 0.0) || (velocity < 0.0 && error < 0.0);

            // Amortiguamiento asimétrico: fuerte al acercarse para frenar sobrepaso,
            // ligero al perseguir para mantener respuesta rápida.
            let damping = if error_shrinking && moving_toward_target {
                self.params.approaching_damping
            } else {
                self.params.chasing_damping
            };
            d_term = -self.params.kd * damping * velocity;
        }

        let limit = self.params.clamp.abs().max(1e-4);
        let control = (p_term + d_term).clamp(-limit, limit);

        self.last_error = Some(error);
        self.last_bar_y = Some(bar_y);
        self.last_control_signal = control;

        control <= 0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn default_pd() -> PdController {
        let cfg = Config::optimized_defaults();
        PdController::new(PdParams::from(&cfg.controller))
    }

    #[test]
    fn handles_degenerate_dt_without_nan_or_panic() {
        let mut pd = default_pd();
        for dt in [0.0f32, 0.0001, 0.5, f32::NAN, f32::INFINITY, -1.0] {
            let _ = pd.update(100.0, 120.0, dt);
            assert!(pd.last_control_signal.is_finite(), "signal no finita para dt={dt}");
            assert!(pd.last_control_signal.abs() <= 1.0 + 1e-6);
        }
    }

    #[test]
    fn asymmetric_damping_stronger_when_approaching() {
        let cfg = Config::optimized_defaults();
        let mut params = PdParams::from(&cfg.controller);
        params.clamp = 100.0; // sin saturar para comparar magnitud exacta

        // Caso 1: acercándose (error baja de 20 a 15, velocidad > 0 hacia target)
        let mut approaching = PdController::new(params);
        approaching.update(100.0, 80.0, 0.05);
        approaching.update(100.0, 85.0, 0.05);

        // Caso 2: alejándose/persiguiendo (error sube de 20 a 25, velocidad < 0)
        let mut chasing = PdController::new(params);
        chasing.update(100.0, 80.0, 0.05);
        chasing.update(100.0, 75.0, 0.05);

        // approaching debe tener término derivativo 4x mayor (2.0 / 0.5)
        let p_app = params.kp * 15.0;
        let d_app = approaching.last_control_signal - p_app;
        let p_ch = params.kp * 25.0;
        let d_ch = chasing.last_control_signal - p_ch;
        assert!((d_app.abs() / d_ch.abs() - 4.0).abs() < 0.05);
    }

    #[test]
    fn simulation_converges_toward_target() {
        let mut pd = default_pd();
        let target_y = 100.0f32;
        let mut bar_y = 140.0f32;
        let mut vel = 0.0f32;
        let dt = 1.0 / 60.0;

        for _ in 0..300 {
            let hold = pd.update(target_y, bar_y, dt);
            // Modelo simple coherente con la convención de signos:
            // hold (control <= 0) acelera hacia arriba (y disminuye).
            let accel = if hold { -400.0 } else { 400.0 };
            vel = (vel + accel * dt) * 0.92;
            bar_y += vel * dt;
        }

        assert!(
            (bar_y - target_y).abs() < 8.0,
            "No convergió: bar_y={bar_y}, target_y={target_y}"
        );
    }
}
