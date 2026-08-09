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
use std::sync::atomic::{AtomicBool, Ordering};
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
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT,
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
}

/// Managed state shared between the IPC commands (frontend) and the polling
/// thread (cursor loop).
pub struct HitRegions {
    inner: Mutex<Inner>,
    /// Hard override: while set, the window is forced fully click-through
    /// regardless of cursor position, region set, tao's cached flag, or the
    /// `os_ignore` value on the HWND. Engaged by the app during post-drag
    /// repair / ready-to-interact handoffs, exactly when region-based logic
    /// proves unreliable (leftover rects, stale capture, hide/show races).
    force_click_through: AtomicBool,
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
            }),
            force_click_through: AtomicBool::new(false),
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

    /// True if the window must be click-through no matter what the regions or
    /// cursor say.
    pub fn is_forced(&self) -> bool {
        self.force_click_through.load(Ordering::SeqCst)
    }

    /// Lock the window to click-through (true) or restore region-based control
    /// (false). While forced, the poll thread and [`assert_click_through`] both
    /// act as if `should_ignore == true` unconditionally.
    pub fn set_forced(&self, forced: bool) {
        self.force_click_through.store(forced, Ordering::SeqCst);
    }
}

/// Replace the full hit-region map. The frontend always sends the complete set.
#[tauri::command]
pub fn update_hit_regions(state: State<'_, HitRegions>, regions: Vec<NamedRect>) {
    state.replace(regions);
}

/// Lock the whole overlay to click-through (true) or restore region-based
/// control (false). The app calls this right after a hide/show cycle (e.g. an
/// OLE file drag) to guarantee the window can never eat clicks until the
/// frontend explicitly re-opens an interactive region.
#[tauri::command]
pub fn set_force_click_through(state: State<'_, HitRegions>, forced: bool) {
    state.set_forced(forced);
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

/// Synchronously force the window's click-through state to match what the
/// cursor poll would decide, **right now** — no waiting for the next ~60 Hz
/// tick.
///
/// The OLE file-drag `hide()`/`show()` cycle can leave the real
/// `WS_EX_TRANSPARENT` bit out of sync with tao's internal
/// `IGNORE_CURSOR_EVENT` flag. When tao's flag is already `true`, a repeated
/// `set_ignore_cursor_events(true)` is a **no-op** — tao's `apply_diff` returns
/// early on an unchanged flag (window_state.rs `apply_diff` early-returns on an
/// empty diff), so the OS style is never rewritten and the overlay can eat
/// clicks for up to one poll tick (~16 ms), or forever if the tick is starved.
///
/// This fixes it deterministically: it re-sends through tao (so tao's internal
/// flag stays consistent), force-writes the raw extended-style bits directly
/// via `SetWindowLongPtr`, independent of tao's flag cache, and releases any
/// leftover mouse capture an OLE `DoDragDrop` may have latched onto the window
/// (a capture owner swallows every mouse message, bypassing `WS_EX_TRANSPARENT`
/// entirely).
///
/// Call this on the event-loop thread (e.g. inside a `run_on_main_thread`
/// closure) after any hide/show cycle that could have clobbered the style.
pub fn assert_click_through(app: &AppHandle, window: &WebviewWindow) -> Result<(), String> {
    let state = app.state::<HitRegions>();
    let forced = state.is_forced();
    let should_ignore = if forced {
        true
    } else {
        match cursor_position_physical() {
            Some((x, y)) => !state.cursor_is_inside(x, y),
            None => true,
        }
    };

    // Keep tao's internal flag in sync; its own style rewrite fires only when
    // the flag actually changes, which is precisely the case we must not rely on.
    window
        .set_ignore_cursor_events(should_ignore)
        .map_err(|e| e.to_string())?;

    // Force the raw bits regardless of tao's cache.
    let hwnd = window.hwnd().map_err(|e| e.to_string())?;

    // OLE's DoDragDrop runs its own modal loop and calls SetCapture on the
    // source window for the whole drag. Hiding that window mid-loop doesn't
    // reliably release the capture, so after the re-show the HWND can still
    // own mouse capture — and while any window owns capture, WM_NCHITTEST /
    // WS_EX_TRANSPARENT are bypassed entirely and every click is routed to
    // this window, no matter what the style bits say. Release it explicitly.
    // GetCapture is thread-local (the calling thread's message queue), so this
    // must run on the event-loop thread — which the caller guarantees.
    unsafe {
        let capture = windows::Win32::UI::Input::KeyboardAndMouse::GetCapture();
        if capture == hwnd {
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
        }
    }

    // SAFETY: hwnd is a top-level window owned by this process.
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let bits = WS_EX_TRANSPARENT.0 as isize | WS_EX_LAYERED.0 as isize;
        let next = if should_ignore { ex | bits } else { ex & !bits };
        if next != ex {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
        }
    }
    Ok(())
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

/// Spawn the background cursor-polling thread (~60 Hz).
///
/// Enforce the click-through styles on the HWND directly, bypassing tao.
///
/// `set_ignore_cursor_events` re-runs tao's `apply_diff`, which early-returns when
/// tao's *cached* `IGNORE_CURSOR_EVENT` flag is unchanged — even when the real OS
/// `WS_EX_TRANSPARENT` / `WS_EX_LAYERED` bits were cleared underneath it (e.g. by
/// an OLE drag's hide/show cycle). Until that cache flips, every re-send is a no-op
/// and the overlay eats clicks. Writing the bits straight to the HWND here closes
/// that gap: read-modify-write, skipped only when already correct, safe from any
/// thread.
fn raw_assert_click_through(hwnd: HWND, should_ignore: bool) {
    // SAFETY: hwnd is a top-level window owned by this process.
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let bits = WS_EX_TRANSPARENT.0 as isize | WS_EX_LAYERED.0 as isize;
        let next = if should_ignore { ex | bits } else { ex & !bits };
        if next != ex {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
        }
    }
}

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
        let mut last_forced: Option<bool> = None;
        loop {
            if let Some(hwnd) = hwnd {
                assert_toolwindow(hwnd);
            }

            let state = app.state::<HitRegions>();
            let forced = state.is_forced();

            let should_ignore = if forced {
                true
            } else {
                match cursor_position_physical() {
                    Some((x, y)) => {
                        // Expose the cursor to the frontend, in the same logical
                        // coordinate space as the rects. Reuses this thread's frozen
                        // scale/offset, and only emits when the position changed, so
                        // a resting cursor doesn't produce a 60 Hz event stream.
                        if last_cursor != Some((x, y)) {
                            last_cursor = Some((x, y));
                            if let Err(e) = window.emit("cursor-moved", state.to_logical_position(x, y)) {
                                log::error!("failed to emit cursor-moved: {e}");
                            }
                        }
                        !state.cursor_is_inside(x, y)
                    }
                    None => true,
                }
            };

            // Read what Windows *actually* has on the window right now, rather
            // than trusting our cached decision. The hide/show cycle used by the
            // OLE file drag can leave the real WS_EX_TRANSPARENT bit out of sync
            // with the cache; without this, the loop sees "already there" and
            // never re-asserts, so the overlay keeps eating every click.
            let os_ignore = hwnd.map(|h| {
                // SAFETY: hwnd is a top-level window owned by this process.
                let ex = unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) };
                (ex & (WS_EX_TRANSPARENT.0 as isize)) != 0
            });

            // Re-assert whenever the desired state differs from what we last
            // decided OR from what the OS currently has. Both axes matter: the
            // cache tracks our last *send*, the OS bit tracks our last *effect*,
            // and they can diverge after a hide/show without a send.
            // The tao re-send is unreliable: it early-returns on an unchanged
            // cached flag even when the OS bit was cleared underneath. Always
            // write the raw bits too — cheap read-modify-write, skipped when
            // already correct. The condition below covers the cursor/region
            // axes; the raw write covers the OS-vs-cache divergence either way.
            if let Some(h) = hwnd {
                raw_assert_click_through(h, should_ignore);
            }

            if last_ignore != Some(should_ignore) || os_ignore != Some(should_ignore) || last_forced != Some(forced) {
                if cfg!(debug_assertions) {
                    let n = state.inner.lock().unwrap().regions.len();
                    let visible = window.is_visible().unwrap_or(false);
                    let inside = !should_ignore;
                    let pos = if let Some((x, y)) = last_cursor {
                        state.to_logical_position(x, y)
                    } else {
                        CursorPosition { x: 0.0, y: 0.0 }
                    };
                    println!(
                        "[clippy-dbg] regions={n} cursor=({:.0},{:.0}) visible={visible} inside={inside} -> should_ignore={} cache={:?} OS_WS_EX_TRANSPARENT={:?} forced={} (reassert)",
                        pos.x, pos.y, should_ignore, last_ignore, os_ignore, forced
                    );
                }
                if let Err(e) = window.set_ignore_cursor_events(should_ignore) {
                    log::error!("failed to set_ignore_cursor_events({should_ignore}): {e}");
                }
                last_ignore = Some(should_ignore);
                last_forced = Some(forced);
            }

            std::thread::sleep(Duration::from_millis(16)); // ~60 Hz
        }
    });
}

#[cfg(test)]
mod tests {
    use super::physical_to_logical;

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
}
