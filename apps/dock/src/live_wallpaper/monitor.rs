//! Independent per-monitor auto-pause detection (fullscreen, maximized,
//! battery / power saver, and locked desktop).

use std::mem::size_of;

use muelle_config::LiveWallpaperConfig;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, RECT},
        Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
        System::{
            Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS},
            StationsAndDesktops::{
                CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, OpenInputDesktop,
            },
            Threading::GetCurrentProcessId,
        },
        UI::WindowsAndMessaging::{
            EnumWindows, GWL_EXSTYLE, GetClassNameW, GetWindowLongW, GetWindowRect,
            GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed, WS_EX_TOOLWINDOW,
        },
    },
    core::BOOL,
};

use super::host::DisplayInfo;

const DESKTOP_READOBJECTS: u32 = 0x0001;

/// Per-monitor pause classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseState {
    /// Monitor is visible and should render at full target FPS.
    Active,
    /// Monitor is covered by a maximized desktop window. Video pauses, while
    /// lightweight procedural shaders can still drift at a low background cadence
    /// so minimizing the foreground window never reveals a stale, jumping scene.
    Occluded,
    /// Monitor is hard-paused (locked desktop, battery / Battery Saver, or
    /// fullscreen game / borderless video). Zero background GPU work.
    HardPaused,
}

impl PauseState {
    #[must_use]
    pub const fn is_paused(self) -> bool {
        !matches!(self, Self::Active)
    }
}

/// Evaluates the pause state for each monitor in `displays`, aligned 1:1.
/// `ignore_hwnd` (when non-zero) is treated as already minimized/un-occluding
/// so `EVENT_SYSTEM_MINIMIZESTART` can wake and pre-render the desktop before
/// the DWM minimize animation finishes.
pub fn evaluate_pause_states(
    displays: &[DisplayInfo],
    config: &LiveWallpaperConfig,
    ignore_hwnd: isize,
) -> Vec<PauseState> {
    if displays.is_empty() {
        return Vec::new();
    }

    // Global hard pauses: locked desktop or running on battery / Battery Saver.
    if is_desktop_locked() || (config.pause_on_battery && is_on_battery_or_saver()) {
        return vec![PauseState::HardPaused; displays.len()];
    }

    if !config.pause_on_fullscreen && !config.pause_on_maximized {
        return vec![PauseState::Active; displays.len()];
    }

    let mut ctx = PauseScanContext {
        own_pid: unsafe { GetCurrentProcessId() },
        ignore_hwnd,
        displays,
        pause_on_fullscreen: config.pause_on_fullscreen,
        pause_on_maximized: config.pause_on_maximized,
        states: vec![PauseState::Active; displays.len()],
    };

    // SAFETY: `ctx` lives for the entire synchronous `EnumWindows` call.
    unsafe {
        let _ = EnumWindows(
            Some(scan_window_proc),
            LPARAM(&mut ctx as *mut PauseScanContext<'_> as isize),
        );
    }

    ctx.states
}

fn is_desktop_locked() -> bool {
    // SAFETY: Probing whether the interactive input desktop is accessible.
    // On the Windows lock screen / UAC secure desktop, `OpenInputDesktop` fails.
    unsafe {
        match OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS),
        ) {
            Ok(desk) => {
                let _ = CloseDesktop(desk);
                false
            }
            Err(_) => true,
        }
    }
}

fn is_on_battery_or_saver() -> bool {
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: `status` is a valid out-pointer to `SYSTEM_POWER_STATUS`.
    unsafe {
        if GetSystemPowerStatus(&mut status).is_ok() {
            // ACLineStatus == 0 means offline (battery); SystemStatusFlag == 1 means Battery Saver.
            return status.ACLineStatus == 0 || status.SystemStatusFlag == 1;
        }
    }
    false
}

struct PauseScanContext<'a> {
    own_pid: u32,
    ignore_hwnd: isize,
    displays: &'a [DisplayInfo],
    pause_on_fullscreen: bool,
    pause_on_maximized: bool,
    states: Vec<PauseState>,
}

unsafe extern "system" fn scan_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points to the live `PauseScanContext` on the caller's stack.
    let ctx = unsafe { &mut *(lparam.0 as *mut PauseScanContext<'_>) };

    // Early out if every display is already hard-paused.
    if ctx.states.iter().all(|&s| s == PauseState::HardPaused) {
        return BOOL(0);
    }

    if ctx.ignore_hwnd != 0 && hwnd.0 as isize == ctx.ignore_hwnd {
        return BOOL(1);
    }

    // SAFETY: Read-only Win32 window queries.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }

        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == ctx.own_pid {
            return BOOL(1);
        }

        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return BOOL(1);
        }

        // Cheap user32 geometry/state pre-filter before any DWM IPC.
        // `GetWindowRect` is always a superset of `DWMWA_EXTENDED_FRAME_BOUNDS`
        // (it includes invisible drop-shadow borders), so rejecting windows that
        // cannot pause any unpaused display never produces false negatives.
        let mut rough_rect = RECT::default();
        if GetWindowRect(hwnd, &mut rough_rect).is_err()
            || rough_rect.right <= rough_rect.left
            || rough_rect.bottom <= rough_rect.top
        {
            return BOOL(1);
        }

        let zoomed = IsZoomed(hwnd).as_bool();
        let could_pause = ctx.displays.iter().enumerate().any(|(idx, display)| {
            let st = ctx.states[idx];
            (st != PauseState::HardPaused
                && ctx.pause_on_fullscreen
                && covers_display(rough_rect, display.rect))
                || (st == PauseState::Active
                    && ctx.pause_on_maximized
                    && zoomed
                    && overlaps_mostly(rough_rect, display.rect))
        });
        if !could_pause {
            return BOOL(1);
        }

        // Skip shell desktop & taskbar windows (cheap user32 class check).
        if is_shell_window(hwnd, rough_rect) {
            return BOOL(1);
        }

        // Skip DWM-cloaked windows (other virtual desktops, hidden UWP frames).
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return BOOL(1);
        }

        let rect = window_bounds(hwnd, rough_rect);
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return BOOL(1);
        }

        for (idx, display) in ctx.displays.iter().enumerate() {
            if ctx.states[idx] == PauseState::HardPaused {
                continue;
            }
            if ctx.pause_on_fullscreen && covers_display(rect, display.rect) {
                ctx.states[idx] = PauseState::HardPaused;
                continue;
            }
            if ctx.states[idx] == PauseState::Active
                && ctx.pause_on_maximized
                && zoomed
                && overlaps_mostly(rect, display.rect)
            {
                ctx.states[idx] = PauseState::Occluded;
            }
        }
    }

    BOOL(1)
}

unsafe fn is_shell_window(hwnd: HWND, rough_rect: RECT) -> bool {
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    if len == 0 {
        return false;
    }
    let name = String::from_utf16_lossy(&buf[..len]);
    matches!(
        name.as_str(),
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | "ApplicationFrameWindow"
    ) && !is_real_app_frame(rough_rect, &name)
}

fn is_real_app_frame(rect: RECT, class_name: &str) -> bool {
    // UWP apps (Settings, Store, etc.) use ApplicationFrameWindow; only treat
    // them as real windows if they aren't tiny/empty.
    class_name == "ApplicationFrameWindow"
        && (rect.right - rect.left) > 200
        && (rect.bottom - rect.top) > 200
}

unsafe fn window_bounds(hwnd: HWND, fallback: RECT) -> RECT {
    let mut rect = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        )
        .is_ok()
    };
    if ok { rect } else { fallback }
}

/// True if `win` completely covers `display` (fullscreen game / borderless video).
fn covers_display(win: RECT, display: RECT) -> bool {
    const TOL: i32 = 4;
    win.left <= display.left + TOL
        && win.top <= display.top + TOL
        && win.right >= display.right - TOL
        && win.bottom >= display.bottom - TOL
}

/// True if `win` covers at least 70% of `display` area (maximized window on that monitor).
fn overlaps_mostly(win: RECT, display: RECT) -> bool {
    let ix0 = win.left.max(display.left);
    let iy0 = win.top.max(display.top);
    let ix1 = win.right.min(display.right);
    let iy1 = win.bottom.min(display.bottom);
    if ix1 <= ix0 || iy1 <= iy0 {
        return false;
    }
    let inter = i64::from(ix1 - ix0) * i64::from(iy1 - iy0);
    let area = i64::from((display.right - display.left).max(1))
        * i64::from((display.bottom - display.top).max(1));
    inter * 100 >= area * 70
}
