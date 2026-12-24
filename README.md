# gpo-fisher

Automatización externa de escritorio en Rust para el minijuego de pesca de **Grand Piece Online (Roblox)**, diseñada para Linux (Fedora 45 Wayland), macOS y Windows.

> [!WARNING]
> **Aviso importante / Disclaimer:** `gpo-fisher` es una herramienta estrictamente externa a nivel de sistema operativo (captura de pantalla + eventos de ratón/teclado del SO). **No inyecta código, no lee memoria de procesos y no incluye técnicas de evasión o anti-cheat.** Aun así, el uso de macros en GPO se encuentra en una zona gris de las reglas del juego: úsalo bajo tu propia responsabilidad.

## Arquitectura

El workspace está dividido en tres crates con responsabilidades desacopladas:

```text
+-------------------------------------------------------------------+
|                           gpo-gui                                 |
|  Interfaz gráfica (eframe/egui), calibración (Snapshot Picker),   |
|  gráfica PD en vivo, log y control de sesión                      |
+------------------------------+------------------------------------+
                               |
               +---------------+---------------+
               v                               v
+------------------------------+ +----------------------------------+
|          gpo-core            | |          gpo-platform            |
| Lógica pura (0 deps):        | | Implementaciones OS:             |
| - Config INI + validaciones  | | - Captura (PipeWire/Portal,      |
| - FrameBuffer reutilizable   | |   CoreGraphics/SCK, DXGI/GDI)    |
| - Visión HSV (1 sola pasada) | | - Input (uinput/X11/enigo)       |
| - Controlador PD con clamp   | | - Hotkeys globales               |
| - Máquina de estados         | | - Foco de ventana Roblox         |
+------------------------------+ +----------------------------------+
```

| Crate | Rol | Dependencias externas |
| --- | --- | --- |
| `gpo-core` | Núcleo puro: configuración, visión HSV, controlador PD, máquina de estados y traits | **Ninguna (0 deps)** |
| `gpo-platform` | Captura de pantalla, entrada de ratón/teclado, hotkeys globales y foco de ventana por SO | Solo crates del SO |
| `gpo-gui` | Interfaz de escritorio, Snapshot Picker, vista en vivo y edición de `config.ini` | `eframe`/`egui` + crates internos |

## Requisitos por plataforma

### Linux — Fedora 45 (Wayland)

```bash
sudo dnf install wayland-devel libxkbcommon-devel libxcb-devel \
  mesa-libGL-devel mesa-libEGL-devel pipewire-devel clang
```

- La primera vez que captures pantalla bajo Wayland se abrirá el diálogo de **xdg-desktop-portal**.
- El `wayland_restore_token` se guarda en `config.ini` para evitar aprobar el permiso en cada arranque.
- Para inyección de entrada externa en Wayland asegúrate de tener permisos sobre `/dev/uinput` o usar el backend XWayland/portal configurado.

### macOS

Concede permisos al binario en **Ajustes del Sistema → Privacidad y seguridad**:
1. **Grabación de pantalla** (Screen Recording).
2. **Accesibilidad** (Accessibility).

### Windows

No requiere dependencias extra de sistema. Ejecuta la aplicación con el mismo nivel de privilegios que el cliente de Roblox (normalmente sin administrador).

## Compilación y pruebas

```bash
# Ejecutar pruebas del núcleo
cargo test -p gpo-core

# Verificar warnings y estilo con Clippy
cargo clippy -p gpo-core --all-targets

# Ejecutar todo el workspace (una vez integrados todos los crates)
cargo test --workspace

# Compilar versión optimizada
cargo build --release
```

## Guía rápida de calibración (Snapshot Picker)

1. Copia `config.example.ini` a `config.ini` (o deja que la aplicación genere `config.ini` automáticamente al iniciar).
2. Abre Roblox con la interfaz de pesca visible.
3. Usa el **Snapshot Picker** de la GUI (o el atajo `F2`) para capturar una imagen fija y seleccionar:
   - **ROI (`[roi]`):** rectángulo que encierra el minijuego vertical de pesca.
   - **`water_point`:** punto sobre el agua donde se lanzará la caña.
   - **Puntos opcionales de tienda/cebo/fruta:** `left_point`, `middle_point`, `right_point`, `store_fruit_point`, `bait_point`.
4. Todas las coordenadas se guardan **normalizadas en `[0.0, 1.0]`**, por lo que siguen funcionando si cambias de resolución o monitor.
5. Ajusta los rangos HSV en `[vision]` solo si tu tema/iluminación impide detectar la barra azul, la zona blanca o la barra gris oscura.

## Atajos por defecto

| Acción | Tecla |
| --- | --- |
| Iniciar / Pausar | `F1` |
| Capturar Snapshot / Calibrar | `F2` |
| Salir (con `safe_release`) | `F3` |
