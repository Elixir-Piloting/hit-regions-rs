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
| `cursor_position(window)` | `#[tauri::command]` — the current global cursor position on demand, as `CursorPosition { x, y }` in logical CSS pixels relative to the window's top-left. Not gated by click-through state. |
| `spawn_cursor_poll_thread(app)` | Background ~60 Hz cursor loop; emits the `cursor-moved` event (`{ x, y }`, same coordinate space as the command) from this thread when the position changes. |
| `spawn_watchdog(app)` | Failsafe thread (hide/exit on stale heartbeats). Requires `Arc<Watchdog>` managed. |
| `Watchdog` | Shared watchdog state (`default()`, `apply_env()`, `is_enabled()`, `set_enabled()`, `mark_ready()`, `heartbeat()`). |
| `show_window(app)` / `hide_window(app)` / `exit_app(app, code)` | Window control used by the watchdog (and your own event handlers). |
| `mark_non_rude(hwnd)` | Rude Window Manager exemption + shell poke. |
| `overlay_bounds()` / `virtual_desktop_bounds()` | Physical bounds the overlay window should cover. |
| `Rect` / `NamedRect` / `DisplaySize` / `CursorPosition` | Serializable types: region geometry (`focusable` metadata included), logical display size, and logical cursor position. |

## Wiring it into your app

```toml
[dependencies]
hit_regions = { package = "hit-regions-rs", git = "https://github.com/Elixir-Piloting/hit-regions-rs", tag = "v1.2.0" }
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
        hit_regions::cursor_position,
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

### Cursor position (command + event)

The engine exposes the global cursor position in **logical CSS pixels relative
to the window's top-left** — the exact space `getBoundingClientRect()` and the
hit-region rects use. Physical pixels are converted by subtracting the window's
physical origin and dividing by the scale factor, i.e. the inverse of the
rect→physical mapping the polling loop already performs.

Two ways to get it, same coordinate space and same value:

- **`cursor_position(window)` command** — on-demand, for one-shot reads (mount,
  click handlers, throttled polls).
- **`cursor-moved` event** — a continuous stream, emitted by the *existing*
  polling thread (~60 Hz tick) whenever the position changes. It rides the
  loop that already reads `GetCursorPos` for hit-testing, so it adds no second
  thread and no extra system calls; emitting only on change (not every tick)
  keeps the stream quiet while the cursor is still.

The value is always the true global cursor position — it is **not** gated by
click-through state, so it updates whether or not the cursor is inside a
registered hit region. On the frontend, `useCursorPosition` from
`hit-regions-web` subscribes to this event for you.

## Versioning

Pinned by consumers to git tags (`tag = "v1.2.0"`). Bump by committing changes
to this repo and creating a new tag; point the dependency at the new tag.

## License

MIT
