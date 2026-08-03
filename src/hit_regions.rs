//! Hit-region system — the reusable click-through/capture core of this template.
//!
//! The whole overlay window is click-through by default
//! (`set_ignore_cursor_events(true)`). There is no per-pixel hit testing on the
//! OS side; instead the frontend reports rectangles ("hit regions") that should
//! be interactive and a background thread polls the global cursor position and
//! flips click-through on/off for the *entire* window based on whether the
//! cursor is inside any reported rect.
//!
//! Important Windows caveat (this is why the loop exists): `set_ignore_cursor_events`
//! is a whole-window toggle. The webview cannot fire its own `mouseenter`/`mouseleave`
//! once cursor events are being ignored, so the intersection test must live here,
//! in native code. See the linked issues in `AGENTS.md` for background.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use windows::core::{w, BOOL};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetCursorPos, GetSystemMetrics, GetWindowLongPtrW, PostMessageW,
    RegisterWindowMessageW, SetPropW, SetWindowLongPtrW, GWL_EXSTYLE, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WS_EX_TOOLWINDOW,
};

/// A rectangle in CSS pixels, relative to the window's top-left corner — i.e. the
/// values `getBoundingClientRect()` produces on the frontend. Coordinates are
/// scaled by the window's device-pixel ratio when converting to physical screen
/// pixels in the polling loop.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// Metadata: whether this region may take keyboard focus. Carried along with
    /// the rect but **never** acted on by the polling loop — focus is granted
    /// click-driven from the frontend, never hover-driven from here.
    pub focusable: bool,
}

/// A single rect paired with its unique identifier, as sent by the frontend.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NamedRect {
    pub id: String,
    pub rect: Rect,
}

struct Inner {
    /// The full current region set. The frontend always replaces this wholesale
    /// (it sends the complete state, never a diff), so the map never drifts.
    regions: HashMap<String, Rect>,
    /// Window scale factor (physical pixels per CSS pixel). Read once at startup
    /// because the window covers the virtual desktop and never moves/resizes.
    scale_factor: f64,
    /// Physical screen position of the window's top-left corner.
    offset_x: f64,
    offset_y: f64,
    /// Hysteresis buffer, in physical pixels, applied to every edge of every rect
    /// so the click-through toggle doesn't flicker when the cursor rests on a
    /// boundary between a region and empty space.
    hysteresis: f64,
    /// Whether the cursor-poll thread is paused (debug window mode). While
    /// paused the thread stops re-asserting `WS_EX_TOOLWINDOW` and forces the
    /// window clickable; the engine owns both values until the pause is cleared.
    paused: bool,
}

/// Managed state shared between the IPC commands (frontend) and the polling
/// thread (cursor loop).
pub struct HitRegions {
    inner: Mutex<Inner>,
}

impl Default for HitRegions {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                regions: HashMap::new(),
                scale_factor: 1.0,
                offset_x: 0.0,
                offset_y: 0.0,
                hysteresis: 3.0,
                paused: false,
            }),
        }
    }
}

impl HitRegions {
    /// Replace the entire region map with what the frontend sent.
    fn replace(&self, regions: Vec<NamedRect>) {
        let mut inner = self.inner.lock().unwrap();
        inner.regions.clear();
        for named in regions {
            inner.regions.insert(named.id, named.rect);
        }
    }

    /// True if the physical cursor position falls inside any region, each rect
    /// expanded by the hysteresis buffer on every edge.
    fn cursor_is_inside(&self, cursor_x: f64, cursor_y: f64) -> bool {
        let inner = self.inner.lock().unwrap();
        if inner.regions.is_empty() {
            return false;
        }
        let h = inner.hysteresis;
        let sf = inner.scale_factor;
        let ox = inner.offset_x;
        let oy = inner.offset_y;
        inner.regions.values().any(|r| {
            let left = ox + r.x * sf - h;
            let top = oy + r.y * sf - h;
            let right = ox + (r.x + r.width) * sf + h;
            let bottom = oy + (r.y + r.height) * sf + h;
            cursor_x >= left && cursor_x <= right && cursor_y >= top && cursor_y <= bottom
        })
    }

    /// Convert a physical screen position to the logical (CSS-pixel) position
    /// relative to the window's top-left, using the scale factor and window
    /// offset this thread froze at startup — the same numbers the polling loop
    /// uses to map rects, so the event stream and rect intersection stay in one
    /// coordinate space.
    fn to_logical_position(&self, cursor_x: f64, cursor_y: f64) -> CursorPosition {
        let inner = self.inner.lock().unwrap();
        physical_to_logical(
            cursor_x,
            cursor_y,
            inner.offset_x,
            inner.offset_y,
            inner.scale_factor,
        )
    }

    /// Whether the cursor-poll thread is paused (debug window mode).
    pub fn is_paused(&self) -> bool {
        self.inner.lock().unwrap().paused
    }

    /// Pause or resume the cursor-poll thread. While paused, the thread does not
    /// re-assert `WS_EX_TOOLWINDOW` and forces `ignore_cursor_events(false)`, so
    /// the engine can turn the overlay into an ordinary window without the loop
    /// undoing the mutations every 16 ms.
    pub fn set_paused(&self, paused: bool) {
        self.inner.lock().unwrap().paused = paused;
    }
}

/// Replace the full hit-region map. The frontend always sends the complete set.
#[tauri::command]
pub fn update_hit_regions(state: State<'_, HitRegions>, regions: Vec<NamedRect>) {
    state.replace(regions);
}

/// Logical (CSS-pixel) size of a monitor — `physical_size / scale_factor`, the
/// same coordinate space `getBoundingClientRect()` reports on the frontend.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct DisplaySize {
    pub width: f64,
    pub height: f64,
}

/// Return the primary monitor's logical size, for sizing overlay UI (e.g. an
/// island that defaults to half the display width).
///
/// `overlay_bounds()`/`virtual_desktop_bounds()` only expose the union of all
/// monitors in physical pixels; this is the per-monitor, scale-aware answer the
/// frontend actually measures against. Read once — the overlay never moves
/// between monitors, so callers can cache the result.
#[tauri::command]
pub fn primary_display_size(app: tauri::AppHandle) -> Result<DisplaySize, String> {
    let monitor = app
        .primary_monitor()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no primary monitor found".to_string())?;
    let size = monitor.size();
    let scale = monitor.scale_factor();
    Ok(DisplaySize {
        width: size.width as f64 / scale,
        height: size.height as f64 / scale,
    })
}

/// The global cursor position in logical (CSS-pixel) coordinates, relative to
/// the overlay window's top-left corner — the same space `getBoundingClientRect()`
/// reports and rects are expressed in. This is the value the poll loop emits as
/// `cursor-moved`; the command returns it on demand.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct CursorPosition {
    pub x: f64,
    pub y: f64,
}

/// Return the current global cursor position in the crate's coordinate space:
/// logical CSS pixels relative to the window's top-left (physical pixels minus
/// the window origin, divided by the scale factor).
///
/// Unlike the `cursor-moved` event, this is on-demand — useful for one-shot
/// reads (e.g. on mount, or in a click handler). It always reports the real
/// global position; it is not gated by click-through state.
#[tauri::command]
pub fn cursor_position(window: WebviewWindow) -> Result<CursorPosition, String> {
    let (px, py) =
        cursor_position_physical().ok_or_else(|| "failed to read the global cursor".to_string())?;
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let origin = window.outer_position().map_err(|e| e.to_string())?;
    Ok(physical_to_logical(
        px,
        py,
        origin.x as f64,
        origin.y as f64,
        scale,
    ))
}

/// Grant (or release) keyboard focus for the overlay window.
///
/// The overlay is created `focusable: false` — tao adds `WS_EX_NOACTIVATE`, so
/// clicks on it never activate the window and a fullscreen app underneath keeps
/// focus and never tabs out or dims. To type into a focusable region we must
/// temporarily lift that: `set_focusable(true)` clears `WS_EX_NOACTIVATE` (via
/// tao's native style handling, which survives every style rewrite), then
/// `set_focus()` foregrounds the window so the webview receives the keyboard.
/// Releasing restores `WS_EX_NOACTIVATE` on the next poll tick.
///
/// This is invoked from the frontend only in response to a real click inside a
/// focusable region — never from the polling loop on hover/entry. Hover-triggered
/// focus would steal keyboard input from other apps just because the cursor
/// drifted over a region. On release, click-through turns back on and the OS
/// moves focus to whatever app actually received the click.
#[tauri::command]
pub fn set_overlay_focus(window: WebviewWindow, focused: bool) -> Result<(), String> {
    // Re-enabling focusability is what actually clears WS_EX_NOACTIVATE so the
    // subsequent set_focus() can foreground the window. Disabling it restores
    // click-without-activation on the next poll tick.
    window.set_focusable(focused).map_err(|e| e.to_string())?;
    if focused {
        window.set_focus().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Physical bounds of the combined virtual desktop (all monitors unioned).
/// `SM_XVIRTUALSCREEN`/`SM_YVIRTUALSCREEN` can be negative when a monitor sits
/// left/above the primary display.
pub fn virtual_desktop_bounds() -> (i32, i32, i32, i32) {
    // SAFETY: GetSystemMetrics is safe to call with these constant parameters.
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

/// Physical bounds the overlay window should cover: the virtual desktop minus
/// the primary monitor's taskbar strip.
///
/// An always-on-top window that covers the screen edge blocks an auto-hide
/// taskbar from revealing itself when the cursor reaches that edge, so the
/// overlay is inset by the taskbar zone. Only edges where the strip sits on an
/// outer edge of the virtual desktop are inset, keeping the window a single
/// rectangle. A taskbar on an *interior* monitor edge (primary monitor not at
/// the virtual-desktop boundary) is not subtracted — that arrangement would
/// require a non-rectangular window, which the size-once design doesn't support.
pub fn overlay_bounds() -> (i32, i32, i32, i32) {
    let (mut x, mut y, mut w, mut h) = virtual_desktop_bounds();

    // The primary monitor is always at (0, 0) in virtual-desktop coordinates.
    // SAFETY: MonitorFromPoint is safe to call; POINT(0,0) with
    // MONITOR_DEFAULTTOPRIMARY always yields the primary monitor.
    let primary = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: GetMonitorInfoW writes into a valid MONITORINFO with cbSize set;
    // the windows crate maps the OS error value into the returned BOOL.
    if unsafe { GetMonitorInfoW(primary, &mut info) }.as_bool() {
        let full = info.rcMonitor;
        let work = info.rcWork;

        // Taskbar zone = full minus work; inset only outer edges of the VD.
        if work.left > full.left && full.left <= x {
            let inset = work.left - full.left;
            x += inset;
            w -= inset;
        }
        if work.top > full.top && full.top <= y {
            let inset = work.top - full.top;
            y += inset;
            h -= inset;
        }
        if work.right < full.right && full.right >= x + w {
            w -= full.right - work.right;
        }
        if work.bottom < full.bottom && full.bottom >= y + h {
            h -= full.bottom - work.bottom;
        }
    }

    (x, y, w, h)
}

/// Keep the overlay out of Alt-Tab. `WS_EX_TOOLWINDOW` hides a window from the
/// taskbar AND from Alt-Tab, but tao's `apply_diff` replaces the entire extended
/// style on every flag change, so this is re-asserted on every poll tick.
/// Read-modify-write only fires when the bit is actually missing.
fn assert_toolwindow(hwnd: HWND) {
    // SAFETY: hwnd is a top-level window owned by this process.
    unsafe {
        let current = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if current != 0 && (current & WS_EX_TOOLWINDOW.0 as isize) == 0 {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, current | WS_EX_TOOLWINDOW.0 as isize);
        }
    }
}

/// Undocumented shell-hook code: a window left full-screen mode.
/// The kernel generates `0x35`/`0x36` ("fullscreen enter"/"fullscreen exit")
/// from window dimension changes; the Rude Window Manager consumes them.
const HSHELL_UNDOCUMENTED_FULLSCREEN_EXIT: u32 = 0x36;
/// `HSHELL_MONITORCHANGED` — processing this forces
/// `CGlobalRudeWindowManager::RecalculateRudeWindowState()` to re-run.
const HSHELL_MONITORCHANGED: u32 = 16;

/// Mark `hwnd` as exempt from the Rude Window Manager's full-screen detection.
///
/// A transparent, always-on-top window covering the whole desktop is classified
/// by the shell as a "full-screen" window (the same bug class as the NVIDIA
/// GeForce Experience overlay). That makes the monitor "rude": the taskbar drops
/// its always-on-top property and an auto-hide taskbar stops revealing at the
/// screen edge. Setting the undocumented `NonRudeHWND` window property (the same
/// one the Alt-Tab window carries) tells the Rude Window Manager to ignore this
/// window, then we poke it to recalculate immediately.
///
/// This is a per-window property, not an ex-style bit, so it survives tao's
/// style rewrites (`apply_diff`) untouched. Call it once after the window is
/// sized in `setup()` and again on every `show_window()` — the watchdog's
/// hide/show cycle re-enters the full-screen set, so the exit-message poke must
/// be re-sent.
pub fn mark_non_rude(hwnd: HWND) {
    // SAFETY: hwnd is a top-level window owned by this process.
    unsafe {
        let _ = SetPropW(hwnd, w!("NonRudeHWND"), Some(HANDLE(-1isize as *mut _)));

        let shellhook_msg = RegisterWindowMessageW(w!("SHELLHOOK"));
        if shellhook_msg == 0 {
            return;
        }

        broadcast_shellhook(shellhook_msg, HSHELL_UNDOCUMENTED_FULLSCREEN_EXIT, hwnd.0 as isize);
        broadcast_shellhook(shellhook_msg, HSHELL_MONITORCHANGED, 0);
    }
}

/// Emulate `BroadcastSystemMessage(BSF_POSTMESSAGE | BSF_IGNORECURRENTTASK)`,
/// which the `windows` crate does not expose, by posting the registered
/// `SHELLHOOK` message to every top-level window. The Rude Window Manager's
/// listener is a top-level window, so it receives the poke. This is the same
/// "shotgun" approach RudeWindowFixer takes.
fn broadcast_shellhook(msg: u32, wparam: u32, lparam: isize) {
    // SAFETY: `ctx` points at a `(u32, u32, isize)` tuple that lives on the stack
    // of `broadcast_shellhook` for the full (synchronous) duration of the
    // enumeration; `PostMessageW` copies the parameters out immediately.
    unsafe extern "system" fn enum_proc(hwnd: HWND, ctx: LPARAM) -> BOOL {
        let (msg, wparam, lparam) = *unsafe { &*(ctx.0 as *const (u32, u32, isize)) };
        let _ = unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wparam as usize), LPARAM(lparam)) };
        BOOL(1)
    }

    let payload = (msg, wparam, lparam);
    // SAFETY: payload is valid for the duration of EnumWindows.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&payload as *const _ as isize));
    }
}

fn cursor_position_physical() -> Option<(f64, f64)> {
    let mut pt = POINT::default();
    // SAFETY: GetCursorPos writes into a valid POINT; the windows crate maps the
    // OS error value into the returned Result.
    unsafe { GetCursorPos(&mut pt).ok()? };
    Some((pt.x as f64, pt.y as f64))
}

/// Convert a physical screen position to the crate's logical coordinate space:
/// CSS pixels relative to the window's top-left. `origin` is the window's
/// physical top-left; `scale` is the device-pixel ratio.
fn physical_to_logical(
    px: f64,
    py: f64,
    origin_x: f64,
    origin_y: f64,
    scale: f64,
) -> CursorPosition {
    CursorPosition {
        x: (px - origin_x) / scale,
        y: (py - origin_y) / scale,
    }
}

/// Pure decision helper for the poll loop. Returns `(skip_toolwindow, ignore_cursor_events)`.
/// While paused the thread must not re-assert `WS_EX_TOOLWINDOW` (it fights
/// `skip_taskbar(false)`) and must force the window clickable
/// (`ignore_cursor_events(false)`), so the engine's debug-window mutations are
/// never undone by the loop.
fn poll_decision(paused: bool, should_ignore: bool) -> (bool, bool) {
    if paused {
        (true, false)
    } else {
        (false, should_ignore)
    }
}

/// Spawn the background cursor-polling thread (~60 Hz).
///
/// Each tick: sample the global cursor, decide whether click-through should be
/// on (`true`) or off (`false`), and call `set_ignore_cursor_events` **only when
/// the state changes** — never on every tick. It only ever touches click-through
/// state, never focus.
pub fn spawn_cursor_poll_thread(app: AppHandle) {
    std::thread::spawn(move || {
        let Some(window) = app.get_webview_window("main") else {
            return;
        };
        let hwnd = window.hwnd().ok();

        // Freeze scale/offset once. The window is sized and positioned exactly
        // once at startup and never moves again, so these never need re-reading.
        {
            let state = app.state::<HitRegions>();
            let mut inner = state.inner.lock().unwrap();
            inner.scale_factor = window.scale_factor().unwrap_or(1.0);
            if let Ok(pos) = window.outer_position() {
                inner.offset_x = pos.x as f64;
                inner.offset_y = pos.y as f64;
            }
        }

        let mut last_ignore: Option<bool> = None;
        let mut last_cursor: Option<(f64, f64)> = None;
        loop {
            let paused = app.state::<HitRegions>().inner.lock().unwrap().paused;

            let should_ignore = match cursor_position_physical() {
                Some((x, y)) => {
                    // Expose the cursor to the frontend, in the same logical
                    // coordinate space as the rects. Reuses this thread's frozen
                    // scale/offset, and only emits when the position changed, so
                    // a resting cursor doesn't produce a 60 Hz event stream.
                    if last_cursor != Some((x, y)) {
                        last_cursor = Some((x, y));
                        let state = app.state::<HitRegions>();
                        if let Err(e) = window.emit("cursor-moved", state.to_logical_position(x, y)) {
                            log::error!("failed to emit cursor-moved: {e}");
                        }
                    }
                    let state = app.state::<HitRegions>();
                    !state.cursor_is_inside(x, y)
                }
                None => true,
            };

            let (skip_toolwindow, ignore_cursor) = poll_decision(paused, should_ignore);

            if !skip_toolwindow {
                if let Some(hwnd) = hwnd {
                    assert_toolwindow(hwnd);
                }
            }

            if last_ignore != Some(ignore_cursor) {
                if let Err(e) = window.set_ignore_cursor_events(ignore_cursor) {
                    log::error!("failed to set_ignore_cursor_events({ignore_cursor}): {e}");
                }
                last_ignore = Some(ignore_cursor);
            }

            std::thread::sleep(Duration::from_millis(16)); // ~60 Hz
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{physical_to_logical, HitRegions, poll_decision};

    #[test]
    fn converts_physical_to_logical_at_200_percent_dpi() {
        // 200% DPI: one CSS pixel = two physical pixels.
        let pos = physical_to_logical(200.0, 100.0, 0.0, 0.0, 2.0);
        assert_eq!(pos.x, 100.0);
        assert_eq!(pos.y, 50.0);
    }

    #[test]
    fn converts_with_a_nonzero_window_origin_and_noninteger_scale() {
        // Window's top-left at physical (1920, 0), 150% DPI.
        let pos = physical_to_logical(1920.0 + 300.0, 150.0, 1920.0, 0.0, 1.5);
        assert_eq!(pos.x, 200.0);
        assert_eq!(pos.y, 100.0);
    }

    #[test]
    fn converts_with_a_negative_virtual_desktop_origin() {
        // Secondary monitor left of the primary: the virtual desktop origin is
        // negative in physical screen space.
        let pos = physical_to_logical(-1920.0 + 80.0, -1080.0 + 40.0, -1920.0, -1080.0, 2.0);
        assert_eq!(pos.x, 40.0);
        assert_eq!(pos.y, 20.0);
    }

    #[test]
    fn converts_at_scale_one() {
        let pos = physical_to_logical(123.0, 456.0, 0.0, 0.0, 1.0);
        assert_eq!(pos.x, 123.0);
        assert_eq!(pos.y, 456.0);
    }

    #[test]
    fn paused_defaults_to_false() {
        assert!(!HitRegions::default().is_paused());
    }

    #[test]
    fn set_paused_is_paused_roundtrip() {
        let regions = HitRegions::default();
        regions.set_paused(true);
        assert!(regions.is_paused());
        regions.set_paused(false);
        assert!(!regions.is_paused());
    }

    #[test]
    fn poll_decision_forces_clickable_and_skips_toolwindow_when_paused() {
        assert_eq!(poll_decision(true, true), (true, false));
        assert_eq!(poll_decision(true, false), (true, false));
    }

    #[test]
    fn poll_decision_passes_through_when_not_paused() {
        assert_eq!(poll_decision(false, true), (false, true));
        assert_eq!(poll_decision(false, false), (false, false));
    }
}
