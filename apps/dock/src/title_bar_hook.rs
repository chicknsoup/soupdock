//! Low-level mouse hook (`WH_MOUSE_LL`) for title-bar minimize clicks.
//!
//! When the user presses the left mouse button over a window's minimize button,
//! a background worker immediately captures that window (`PrintWindow` with
//! `PW_RENDERFULLCONTENT`, falling back to `BitBlt`). By the time the user
//! releases the button (~80-150 ms later), the snapshot is already ready:
//!
//! - For standard caption buttons (`WM_NCHITTEST == HTMINBUTTON`), the hook
//!   synchronously notifies the dock (`PREPARE_MINIMIZE`) before passing
//!   `WM_LBUTTONUP` to the app, so the DirectComposition genie overlay goes up
//!   at `t = 0` with zero flicker and no Windhawk mod required.
//! - For custom-drawn title bars (Electron, WinUI, Terminal) that return
//!   `HTCLIENT`, the hook recognizes the usual minimize slot (`in_min_slot`)
//!   and keeps the pre-captured snapshot ready so `EVENT_SYSTEM_MINIMIZESTART`
//!   can launch the genie immediately without waiting 30-80 ms for GDI capture.

use std::{
    mem::size_of,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use muelle_shell::{icons::IconImage, screen};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
    System::Threading::{GetCurrentProcessId, GetCurrentThreadId},
    UI::{
        HiDpi::GetDpiForWindow,
        WindowsAndMessaging::{
            CallNextHookEx, GA_ROOT, GWL_EXSTYLE, GetAncestor, GetMessageW, GetWindowLongW,
            GetWindowThreadProcessId, HC_ACTION, IsIconic, IsWindowVisible, MSG, MSLLHOOKSTRUCT,
            PostThreadMessageW, SMTO_ABORTIFHUNG, SMTO_NORMAL, SendMessageTimeoutW,
            SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_LBUTTONUP,
            WM_NCHITTEST, WM_QUIT, WS_EX_TOOLWINDOW, WindowFromPoint,
        },
    },
};

/// `WM_NCHITTEST` return value for a window's minimize button.
const HTMINBUTTON: usize = 8;
/// Maximum age of a pre-captured snapshot before it is discarded as stale.
const SNAPSHOT_TTL: Duration = Duration::from_secs(3);
/// Maximum time the UI thread waits if a pre-capture worker is still finishing.
const SNAPSHOT_WAIT: Duration = Duration::from_millis(80);
/// Synchronous `PREPARE_MINIMIZE` timeout (well under Windows' 300 ms LL hook timeout).
const PREPARE_TIMEOUT_MS: u32 = 150;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MinButton {
    /// The window explicitly reported `HTMINBUTTON`.
    Reported,
    /// The window draws its own title bar (`HTCLIENT`), and the press landed in
    /// the standard top-right minimize slot.
    Slot,
}

struct Prepared {
    hwnd: isize,
    started: Instant,
    cell: Arc<OnceLock<Option<IconImage>>>,
}

static FULLSCREEN: AtomicBool = AtomicBool::new(false);
static DOCK_HWND: AtomicIsize = AtomicIsize::new(0);
static PREPARE_MSG: AtomicU32 = AtomicU32::new(0);
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static HOOK_THREAD_HANDLE: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static PRESSED: Mutex<Option<(isize, MinButton)>> = Mutex::new(None);
static PREPARED: Mutex<Option<Prepared>> = Mutex::new(None);

/// Updates whether a fullscreen app is currently covering the dock.
pub fn set_fullscreen(fullscreen: bool) {
    FULLSCREEN.store(fullscreen, Ordering::Relaxed);
}

/// Starts the dedicated `WH_MOUSE_LL` thread if not already running.
pub fn start(dock_hwnd: isize, prepare_msg: u32) {
    DOCK_HWND.store(dock_hwnd, Ordering::Release);
    PREPARE_MSG.store(prepare_msg, Ordering::Release);
    let Ok(mut guard) = HOOK_THREAD_HANDLE.lock() else {
        return;
    };
    if guard.is_some() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<u32>(1);
    if let Ok(handle) = std::thread::Builder::new()
        .name("soupdock-min-hook".into())
        .spawn(move || {
            // SAFETY: Standard Win32 thread ID query and `WH_MOUSE_LL` loop.
            unsafe {
                let tid = GetCurrentThreadId();
                HOOK_THREAD_ID.store(tid, Ordering::Release);
                let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(low_level_mouse_proc), None, 0);
                let _ = tx.send(tid);
                if let Ok(hook) = hook {
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
                    let _ = UnhookWindowsHookEx(hook);
                }
                HOOK_THREAD_ID.store(0, Ordering::Release);
            }
        })
    {
        let _ = rx.recv_timeout(Duration::from_millis(500));
        *guard = Some(handle);
    }
}

/// Stops the `WH_MOUSE_LL` thread and clears any pending press/snapshot state.
pub fn stop() {
    let tid = HOOK_THREAD_ID.swap(0, Ordering::AcqRel);
    if tid != 0 {
        // SAFETY: Signals the dedicated hook thread's `GetMessageW` loop to exit.
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
    if let Ok(mut guard) = HOOK_THREAD_HANDLE.lock()
        && let Some(handle) = guard.take()
    {
        let _ = handle.join();
    }
    if let Ok(mut pressed) = PRESSED.lock() {
        *pressed = None;
    }
    if let Ok(mut prepared) = PREPARED.lock() {
        *prepared = None;
    }
}

/// Consumes a fresh pre-captured snapshot for `hwnd` if its dimensions match
/// `expected` pixel-for-pixel. Waits briefly if the capture worker is still running.
pub fn take_prepared(hwnd: isize, expected: RECT) -> Option<IconImage> {
    let cell = {
        let mut guard = PREPARED.lock().ok()?;
        let matches = guard
            .as_ref()
            .is_some_and(|p| p.hwnd == hwnd && p.started.elapsed() < SNAPSHOT_TTL);
        if matches {
            guard.take().map(|p| p.cell)
        } else {
            None
        }
    }?;
    let deadline = Instant::now() + SNAPSHOT_WAIT;
    while cell.get().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let image = cell.get()?.as_ref()?;
    let exp_w = (expected.right - expected.left).max(0) as u32;
    let exp_h = (expected.bottom - expected.top).max(0) as u32;
    if image.width == exp_w && image.height == exp_h {
        Some(IconImage {
            width: image.width,
            height: image.height,
            bgra: image.bgra.clone(),
        })
    } else {
        None
    }
}

/// Starts capturing `hwnd` on a background thread on mouse-down so the image is
/// ready by the time the user releases the mouse button.
pub fn prepare_snapshot(hwnd: isize, frame: RECT) {
    let rect = muelle_shell::tracker::rect_before_minimize(hwnd, None).map_or(frame, |(_, f)| f);
    let is_fg = muelle_shell::tracker::foreground_window() == hwnd;
    let cell = Arc::new(OnceLock::new());
    if let Ok(mut guard) = PREPARED.lock() {
        *guard = Some(Prepared {
            hwnd,
            started: Instant::now(),
            cell: cell.clone(),
        });
    }
    let _ = std::thread::Builder::new()
        .name("soupdock-precap".into())
        .spawn(move || {
            // Use `BitBlt` only for the foreground window (keeps Windows 11
            // rounded corners 1:1). For a background/occluded window, use
            // `PrintWindow` so windows in front of it are not captured with it.
            let shot = if is_fg {
                screen::capture(rect).or_else(|| screen::capture_window(hwnd, rect))
            } else {
                screen::capture_window(hwnd, rect).or_else(|| screen::capture(rect))
            };
            let _ = cell.set(shot);
        });
}

/// Returns `true` when `(x, y)` falls in the typical top-right minimize button
/// region of a custom-drawn title bar (top 40 px, right 4×46 px group, excluding
/// the outermost 24 px close button), scaled by `scale`.
fn in_min_slot(frame: RECT, x: i32, y: i32, scale: f32) -> bool {
    let px = |v: f32| (v * scale).round() as i32;
    y >= frame.top
        && y < frame.top + px(40.0)
        && x >= frame.right - px(4.0 * 46.0)
        && x < frame.right - px(24.0)
}

/// Checks if `pt` is over the minimize button of a visible, non-tool, external
/// top-level window. Returns `(root_hwnd, frame, button_kind)`.
fn min_button_under(pt: POINT) -> Option<(isize, RECT, MinButton)> {
    if FULLSCREEN.load(Ordering::Relaxed) {
        return None;
    }
    // SAFETY: Read-only Win32 queries with bounded `SendMessageTimeoutW`.
    unsafe {
        let under = WindowFromPoint(pt);
        if under.0.is_null() {
            return None;
        }
        let root = GetAncestor(under, GA_ROOT);
        if root.0.is_null()
            || !IsWindowVisible(root).as_bool()
            || IsIconic(root).as_bool()
            || (GetWindowLongW(root, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0) != 0
        {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(root, Some(&mut pid));
        if pid == GetCurrentProcessId() {
            return None;
        }
        let mut frame = RECT::default();
        DwmGetWindowAttribute(
            root,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            std::ptr::from_mut(&mut frame).cast(),
            size_of::<RECT>() as u32,
        )
        .ok()?;
        // Fast reject: caption buttons live in the top-right corner.
        if pt.y < frame.top
            || pt.y - frame.top > 96
            || pt.x > frame.right
            || frame.right - pt.x > 480
        {
            return None;
        }
        let xy = (((pt.y as u16) as u32) << 16 | ((pt.x as u16) as u32)) as isize;
        let hit = |h: HWND| {
            let mut out = 0usize;
            let sent = SendMessageTimeoutW(
                h,
                WM_NCHITTEST,
                WPARAM(0),
                LPARAM(xy),
                SMTO_ABORTIFHUNG,
                25,
                Some(&mut out),
            );
            sent.0 != 0 && out == HTMINBUTTON
        };
        if (under != root && hit(under)) || hit(root) {
            return Some((root.0 as isize, frame, MinButton::Reported));
        }
        let scale = GetDpiForWindow(root).max(96) as f32 / 96.0;
        in_min_slot(frame, pt.x, pt.y, scale).then_some((root.0 as isize, frame, MinButton::Slot))
    }
}

unsafe extern "system" fn low_level_mouse_proc(
    code: i32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    if code == HC_ACTION as i32 {
        let msg = w_param.0 as u32;
        if msg == WM_LBUTTONDOWN || msg == WM_LBUTTONUP {
            // SAFETY: `l_param` points to `MSLLHOOKSTRUCT` for `WH_MOUSE_LL`.
            let pt = unsafe { (*(l_param.0 as *const MSLLHOOKSTRUCT)).pt };
            if msg == WM_LBUTTONDOWN {
                let target = min_button_under(pt);
                if let Ok(mut pressed) = PRESSED.try_lock() {
                    *pressed = target.map(|(h, _, kind)| (h, kind));
                }
                if let Some((hwnd, frame, _)) = target {
                    prepare_snapshot(hwnd, frame);
                }
            } else {
                let pressed = PRESSED.try_lock().ok().and_then(|mut g| g.take());
                if let Some((pressed_hwnd, pressed_kind)) = pressed
                    && let Some((hwnd, frame, kind)) = min_button_under(pt)
                    && hwnd == pressed_hwnd
                {
                    let reported =
                        pressed_kind == MinButton::Reported || kind == MinButton::Reported;
                    // For custom title bars (`Slot`), arm a click-through `t = 0`
                    // overlay only when the release is strictly left of Close and
                    // Maximize (`right - 80px` at 100% DPI).
                    let slot_arm = if reported {
                        false
                    } else {
                        // SAFETY: Read-only DPI query on the live target window.
                        let scale =
                            unsafe { GetDpiForWindow(HWND(hwnd as *mut _)) }.max(96) as f32 / 96.0;
                        pt.x < frame.right - (80.0 * scale).round() as i32
                    };
                    if reported || slot_arm {
                        let dock = DOCK_HWND.load(Ordering::Acquire);
                        let prepare_msg = PREPARE_MSG.load(Ordering::Acquire);
                        if dock != 0 && prepare_msg != 0 {
                            let mut result = 0usize;
                            // SAFETY: Bounded synchronous notification to our own dock window.
                            unsafe {
                                let _ = SendMessageTimeoutW(
                                    HWND(dock as *mut _),
                                    prepare_msg,
                                    WPARAM(hwnd as usize),
                                    LPARAM(isize::from(!reported)),
                                    SMTO_ABORTIFHUNG | SMTO_NORMAL,
                                    PREPARE_TIMEOUT_MS,
                                    Some(&mut result),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    // SAFETY: Always chain to the next hook without swallowing any mouse input.
    unsafe { CallNextHookEx(None, code, w_param, l_param) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_min_slot_covers_caption_buttons_except_close() {
        let frame = RECT {
            left: 100,
            top: 50,
            right: 1100,
            bottom: 800,
        };
        // 100% DPI: top 40px, right 916..1076.
        assert!(in_min_slot(frame, 980, 60, 1.0)); // standard Windows minimize
        assert!(in_min_slot(frame, 1029, 54, 1.0)); // compact custom minimize (e.g. Riot/Electron)
        assert!(!in_min_slot(frame, 1090, 60, 1.0)); // close button excluded
        assert!(!in_min_slot(frame, 900, 60, 1.0)); // left of button group
        assert!(!in_min_slot(frame, 980, 95, 1.0)); // below title bar
        // 150% DPI: top 60px, right 824..1064.
        assert!(in_min_slot(frame, 900, 100, 1.5));
        assert!(!in_min_slot(frame, 1070, 60, 1.5)); // close button at 150%
        assert!(!in_min_slot(frame, 900, 111, 1.5)); // below title bar at 150%
    }
}
