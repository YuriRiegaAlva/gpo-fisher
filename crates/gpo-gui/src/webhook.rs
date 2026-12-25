//! Notificaciones opcionales por webhook HTTP/HTTPS (Discord u otros).
//!
//! **Propósito:** Enviar alertas discretas (capturas, anti-macro, errores) sin
//! bloquear jamás el bucle PD de tiempo real en `FishingWorker`.
//!
//! **Conexiones:**
//! - Consumido por `main.rs` (`FishingWorker` y botón de prueba en la pestaña
//!   *Ajustes & Permisos*).
//! - Compilación condicional mediante la feature Cargo `webhook` (`--features webhook`).
//!
//! **Elementos principales expuestos:** `WEBHOOK_COMPILED`, `escape_json`,
//! `build_payload`, `send_async`.

/// Indica si el binario fue compilado con soporte real de webhook (`--features webhook`).
#[cfg(feature = "webhook")]
pub const WEBHOOK_COMPILED: bool = true;

/// Indica si el binario fue compilado con soporte real de webhook (`--features webhook`).
#[cfg(not(feature = "webhook"))]
pub const WEBHOOK_COMPILED: bool = false;

/// Escapa caracteres especiales para incrustar una cadena dentro de JSON válido
/// sin añadir dependencia de `serde_json`.
#[cfg(any(feature = "webhook", test))]
pub fn escape_json(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                // Caracteres de control ASCII en formato \u00XX
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Construye un cuerpo JSON compatible con webhooks de Discord (`{"content": "..."}`).
#[cfg(any(feature = "webhook", test))]
pub fn build_payload(event_name: &str, details: &str) -> String {
    let text = if details.trim().is_empty() {
        format!("[gpo-fisher] {event_name}")
    } else {
        format!("[gpo-fisher] {event_name}: {details}")
    };
    format!("{{\"content\":\"{}\"}}", escape_json(&text))
}

/// Envía una notificación webhook en un hilo secundario para no frenar el controlador PD.
///
/// Cuando el crate se compila sin `--features webhook`, actúa como stub no-op
/// devolviendo un error descriptivo.
#[cfg(feature = "webhook")]
pub fn send_async(url: String, event_name: String, details: String) -> Result<(), String> {
    let trimmed = url.trim().to_string();
    if trimmed.is_empty() {
        return Err("La URL del webhook está vacía.".to_string());
    }
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err("La URL del webhook debe iniciar con https:// o http://.".to_string());
    }

    let payload = build_payload(&event_name, &details);
    // Invariante: la petición de red se ejecuta en hilo desacoplado con timeout corto
    // para que un fallo de red jamás bloquee `FishingSession::step`.
    std::thread::Builder::new()
        .name("gpo-webhook".to_string())
        .spawn(move || {
            let agent = ureq::AgentBuilder::new()
                .timeout_connect(std::time::Duration::from_secs(3))
                .timeout_read(std::time::Duration::from_secs(5))
                .timeout_write(std::time::Duration::from_secs(5))
                .build();
            let res = agent
                .post(&trimmed)
                .set("Content-Type", "application/json")
                .send_string(&payload);
            if let Err(err) = res {
                eprintln!("[webhook] Error al enviar notificación: {err}");
            }
        })
        .map_err(|e| format!("No se pudo lanzar el hilo de webhook: {e}"))?;

    Ok(())
}

/// Stub cuando `gpo-gui` se compila sin `--features webhook`.
#[cfg(not(feature = "webhook"))]
pub fn send_async(_url: String, _event_name: String, _details: String) -> Result<(), String> {
    Err("Soporte webhook deshabilitado (compila con --features webhook).".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_json_handles_special_chars() {
        let raw = "linea 1\n\"comillas\" \\ barra\t\x07";
        let escaped = escape_json(raw);
        assert_eq!(escaped, "linea 1\\n\\\"comillas\\\" \\\\ barra\\t\\u0007");
    }

    #[test]
    fn build_payload_formats_discord_content() {
        let payload = build_payload("Captura", "total=\"5\"");
        assert_eq!(payload, "{\"content\":\"[gpo-fisher] Captura: total=\\\"5\\\"\"}");
    }
}
