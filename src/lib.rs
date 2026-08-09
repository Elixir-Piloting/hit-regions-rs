//! # hit-regions-rs
//!
//! Selective click-through hit-region engine for Tauri v2 overlay windows on
//! Windows.
//!
//! A Tauri overlay window is made click-through for its *entire* surface with
//! `set_ignore_cursor_events(true)`. Windows has no per-pixel hit testing, and
//! once the webview is ignoring cursor events it stops firing
//! `mouseenter`/`mouseleave`, so a DOM-only solution cannot work. This crate
//! implements the standard workaround: the frontend reports rectangles ("hit
//! regions") that should be interactive, a background thread polls the global
//! cursor at ~60 Hz, and flips click-through on/off for the whole window based
//! on whether the cursor is inside any reported rect.
//!
//! This crate also ships the overlay **failsafes**: a watchdog that hides (and
//! in release builds exits) the app when the frontend stops heartbeating, and
//! the `NonRudeHWND` fix that stops Windows from treating a full-desktop
//! transparent overlay as a "full-screen" window (which breaks the taskbar).
//!
//! ## What a consuming app must do
//!
//! 1. Add the dependency (`hit_regions = { package = "hit-regions-rs", git = "...", tag = "v1.2.3" }`).
//! 2. Manage the state: `app.manage(HitRegions::default())` and
//!    `app.manage(Arc::new(Watchdog::default()))` on the `Builder`.
//! 3. Register the commands in `invoke_handler!`:
//!    `generate_handler![hit_regions::update_hit_regions, hit_regions::set_overlay_focus, hit_regions::primary_display_size, hit_regions::cursor_position]`.
//! 4. In `setup()`: size the window to `overlay_bounds()`, call
//!    `mark_non_rude(hwnd)`, `spawn_cursor_poll_thread(app.handle().clone())`,
//!    and `spawn_watchdog(app.handle().clone())`.
//! 5. The frontend shows the window via the `overlay-ready` / `overlay-heartbeat`
//!    Tauri events the watchdog listens for (see the watchdog module docs).

pub mod hit_regions;
pub mod overlay_watchdog;

pub use hit_regions::{
    assert_click_through, cursor_position, mark_non_rude, overlay_bounds, primary_display_size,
    set_force_click_through, set_overlay_focus, spawn_cursor_poll_thread, update_hit_regions,
    virtual_desktop_bounds, CursorPosition, DisplaySize, HitRegions, NamedRect, Rect,
};
pub use overlay_watchdog::{exit_app, hide_window, show_window, spawn_watchdog, Watchdog};
