# hit-regions-rs

Selective click-through hit-region engine for **Tauri v2 overlay windows on
Windows**. The Rust half of the hit-region system (see also
[`hit-regions-web`](https://github.com/Elixir-Piloting/hit-regions-web), the
frontend package).

## What does it do?

A Tauri overlay window is made click-through for its **entire** surface with
`set_ignore_cursor_events(true)`. Windows has no per-pixel hit testing, and —
critically — once the webview is ignoring cursor events it stops firing
`mouseenter`/`mouseleave`, so a DOM-only solution cannot work. This crate
implements the standard workaround:

1. The frontend reports rectangles ("hit regions") that should be interactive
   (via the `update_hit_regions` command).
2. A background thread polls the global cursor at ~60 Hz and checks it against
   those rects, applying a hysteresis buffer so the toggle doesn't flicker on a
   boundary.
3. The thread flips `set_ignore_cursor_events` on/off for the **whole window**
   — only on state changes, never every tick.

The engine also ships the two failsafes that make a full-desktop overlay safe
to run at all:

- **Crash lockout / stale frontend watchdog.** The overlay window is
  transparent, always-on-top, full-virtual-desktop, and hidden from the
  taskbar, so a broken frontend can occlude the entire desktop with no obvious
  way to stop it. The watchdog only shows the window after the frontend emits
  `overlay-ready`, hides it (and in release builds exits the app) when
  heartbeats stop, and re-shows it when they resume.
- **Rude Window Manager fix.** Windows' shell classifies a transparent,
  always-on-top window covering the whole monitor as a "full-screen" window
  (the same bug class as the NVIDIA GeForce overlay), which pins the taskbar's
  always-on-top property off and blocks an auto-hide taskbar from revealing at
  the screen edge. `mark_non_rude()` sets the undocumented `NonRudeHWND` window
  property and pokes the shell to recalculate, restoring the taskbar.

## Why not a Tauri plugin?

Deliberately out of scope for now. The public API is plain functions and
`#[tauri::command]` handlers that a consuming app registers itself — no
permissions manifest, no `tauri-plugin-` prefix, nothing to configure beyond a
few calls in `setup()`.

## Public API

| Item | Purpose |
| --- | --- |
| `HitRegions` | Managed state; `app.manage(HitRegions::default())`. |
| `update_hit_regions(state, regions)` | `#[tauri::command]` — replace the whole region map. |
| `set_overlay_focus(window, focused)` | `#[tauri::command]` — grant/release keyboard focus (click-driven only). |
| `primary_display_size(app)` | `#[tauri::command]` — logical (CSS-pixel) size of the primary monitor, for sizing overlay UI against the display. Returns `DisplaySize { width, height }` (physical ÷ scale factor). |
| `spawn_cursor_poll_thread(app)` | Background ~60 Hz cursor loop. |
| `spawn_watchdog(app)` | Failsafe thread (hide/exit on stale heartbeats). Requires `Arc<Watchdog>` managed. |
| `Watchdog` | Shared watchdog state (`default()`, `apply_env()`, `is_enabled()`, `set_enabled()`, `mark_ready()`, `heartbeat()`). |
| `show_window(app)` / `hide_window(app)` / `exit_app(app, code)` | Window control used by the watchdog (and your own event handlers). |
| `mark_non_rude(hwnd)` | Rude Window Manager exemption + shell poke. |
| `overlay_bounds()` / `virtual_desktop_bounds()` | Physical bounds the overlay window should cover. |
| `Rect` / `NamedRect` / `DisplaySize` | Serializable types: region geometry (`focusable` metadata included) and logical display size. |

## Wiring it into your app

```toml
[dependencies]
hit_regions = { package = "hit-regions-rs", git = "https://github.com/Elixir-Piloting/hit-regions-rs", tag = "v1.1.0" }
```

```rust
use std::sync::Arc;
use hit_regions::{HitRegions, Watchdog, /* ... */};

tauri::Builder::default()
    .manage(HitRegions::default())
    .manage(Arc::new(Watchdog::default()))
    .invoke_handler(tauri::generate_handler![
        hit_regions::update_hit_regions,
        hit_regions::set_overlay_focus,
        hit_regions::primary_display_size,
    ])
    .setup(|app| {
        let window = app.get_webview_window("main").unwrap();

        // 1. Size the window to cover the desktop (excludes a visible taskbar strip).
        let (x, y, w, h) = hit_regions::overlay_bounds();
        window.set_position(Position::Physical(PhysicalPosition::new(x, y)))?;
        window.set_size(Size::Physical(PhysicalSize::new(w as u32, h as u32)))?;

        // 2. Exempt it from the shell's Rude Window Manager (taskbar reveal fix).
        if let Ok(hwnd) = window.hwnd() {
            hit_regions::mark_non_rude(hwnd);
        }

        // 3. Click-through by default; the polling loop manages it from here.
        window.set_ignore_cursor_events(true)?;

        // 4. Spawn the engine threads.
        hit_regions::spawn_watchdog(app.handle().clone());
        hit_regions::spawn_cursor_poll_thread(app.handle().clone());
        Ok(())
    })
```

### Frontend contract

The frontend half of the system is
[`hit-regions-web`](https://github.com/Elixir-Piloting/hit-regions-web). It
sends regions via `update_hit_regions`, drives focus via `set_overlay_focus`,
and — via its `useOverlayLifecycle` hook — feeds the watchdog the events below.
If you hand-roll the frontend instead of using the hook, it must emit:
- `overlay-ready` — emitted once when the page has rendered. The window is
  created hidden and only shown after this.
- `overlay-heartbeat` — emitted every ~2 s. Missing for ~10 s ⇒ hide (and in
  release, exit).
- `overlay-fatal` — emitted on a JS error / unhandled rejection. In release the
  app exits immediately; in dev it is ignored (see `Watchdog::apply_env` and
  `TAURI_OVERLAY_WATCHDOG`).

The window should be created `visible: false`, `focusable: false`,
`transparent: true`, `decorations: false`, `alwaysOnTop: true`,
`skipTaskbar: true`, `resizable: false`.

To size overlay UI against the display, hit-regions-web's `useDisplaySize` hook
calls the `primary_display_size` command above. The overlay never moves between
monitors, so the result can be fetched once and cached.

## Versioning

Pinned by consumers to git tags (`tag = "v1.1.0"`). Bump by committing changes
to this repo and creating a new tag; point the dependency at the new tag.

## License

MIT
