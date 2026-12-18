//! Win32 desktop host (`Progman` / `WorkerW`) and per-monitor child `HWND`
//! management for Live Wallpapers.
//!
//! Supports both:
//! - Windows 11 24H2 / 25H2 / 26H2 ("Raised Desktop", where `SHELLDLL_DefView`
//!   is a direct child of `Progman`), and
//! - Classic Windows 10 / Windows 11 <= 23H2 (where `WorkerW` is a top-level
//!   sibling behind the `WorkerW` holding `SHELLDLL_DefView`).

use std::sync::Once;

use anyhow::{Context, Result, anyhow};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{
            EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, InvalidateRect, MONITORINFO,
            RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, EnumWindows, FindWindowExW,
            FindWindowW, GW_HWNDPREV, GetParent, GetWindow, GetWindowRect, HTTRANSPARENT,
            HWND_BOTTOM, IDC_ARROW, IsWindow, IsWindowVisible, LoadCursorW, MONITORINFOF_PRIMARY,
            RegisterClassW, SMTO_NORMAL, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOREDRAW, SWP_NOSIZE,
            SWP_SHOWWINDOW, SendMessageTimeoutW, SetParent, SetWindowPos, WM_ERASEBKGND,
            WM_NCHITTEST, WNDCLASSW, WS_CHILD, WS_CLIPSIBLINGS, WS_DISABLED, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_VISIBLE,
        },
    },
    core::{BOOL, PCWSTR, w},
};

const WM_SPAWN_WORKER: u32 = 0x052C;
const HOST_CLASS: PCWSTR = w!("SoupDockLiveWallpaperHost");
static REGISTER_CLASS: Once = Once::new();

/// Active display geometry in physical screen pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayInfo {
    pub hmonitor: isize,
    pub rect: RECT,
    pub is_primary: bool,
}

impl DisplayInfo {
    #[must_use]
    pub fn width(self) -> u32 {
        (self.rect.right - self.rect.left).max(1) as u32
    }

    #[must_use]
    pub fn height(self) -> u32 {
        (self.rect.bottom - self.rect.top).max(1) as u32
    }
}

/// Resolved Explorer desktop parent and optional Z-order anchor (`SHELLDLL_DefView`).
#[derive(Clone, Copy, Debug)]
pub struct DesktopHost {
    pub parent: HWND,
    /// When using Windows 11 24H2+ Raised Desktop (`parent == Progman`), placing
    /// our child window immediately after `defview` puts it behind desktop icons
    /// and above the static wallpaper `WorkerW`.
    pub insert_after: Option<HWND>,
    pub origin_x: i32,
    pub origin_y: i32,
}

/// Enumerates all active displays (physical monitors and virtual displays).
pub fn enumerate_displays(primary_only: bool) -> Vec<DisplayInfo> {
    let mut displays: Vec<DisplayInfo> = Vec::new();
    // SAFETY: `displays` outlives the synchronous `EnumDisplayMonitors` call.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_proc),
            LPARAM(&mut displays as *mut Vec<DisplayInfo> as isize),
        );
    }
    if primary_only {
        displays.retain(|d| d.is_primary);
    }
    displays
}

unsafe extern "system" fn enum_monitor_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `lparam` points to the live `Vec<DisplayInfo>` on the caller's stack.
    unsafe {
        if GetMonitorInfoW(hmonitor, &mut info).as_bool() {
            let list = &mut *(lparam.0 as *mut Vec<DisplayInfo>);
            list.push(DisplayInfo {
                hmonitor: hmonitor.0 as isize,
                rect: info.rcMonitor,
                is_primary: (info.dwFlags & MONITORINFOF_PRIMARY) != 0,
            });
        }
    }
    BOOL(1)
}

/// Locates (and spawns if needed) the Explorer desktop host window behind icons.
pub fn resolve_desktop_host() -> Result<DesktopHost> {
    // SAFETY: Standard Win32 shell window discovery.
    unsafe {
        let progman = FindWindowW(w!("Progman"), PCWSTR::null())
            .context("could not find Explorer Progman window")?;
        if progman.0.is_null() {
            return Err(anyhow!("Progman HWND is null"));
        }

        // Ask Progman to ensure its WorkerW wallpaper layer exists.
        // Passing (0xD, 0x1) works across Win10, Win11 23H2, and Win11 24H2-26H2.
        let mut _result = 0usize;
        let _ = SendMessageTimeoutW(
            progman,
            WM_SPAWN_WORKER,
            WPARAM(0x0D),
            LPARAM(0x01),
            SMTO_NORMAL,
            1000,
            Some(&mut _result),
        );

        // Branch 1: Windows 11 24H2 / 25H2 / 26H2 Raised Desktop.
        // `SHELLDLL_DefView` is a direct child of `Progman`.
        if let Ok(defview) =
            FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null())
            && !defview.0.is_null()
        {
            let mut rect = RECT::default();
            let _ = GetWindowRect(progman, &mut rect);
            return Ok(DesktopHost {
                parent: progman,
                insert_after: Some(defview),
                origin_x: rect.left,
                origin_y: rect.top,
            });
        }

        // Branch 2: Classic Windows 10 / Windows 11 <= 23H2.
        // Find the top-level window owning `SHELLDLL_DefView`, then grab the
        // `WorkerW` sibling right behind it.
        let mut workerw = HWND::default();
        let _ = EnumWindows(
            Some(find_classic_workerw_proc),
            LPARAM(&mut workerw as *mut HWND as isize),
        );
        if !workerw.0.is_null() {
            let mut rect = RECT::default();
            let _ = GetWindowRect(workerw, &mut rect);
            return Ok(DesktopHost {
                parent: workerw,
                insert_after: None,
                origin_x: rect.left,
                origin_y: rect.top,
            });
        }

        // Fallback: attach directly to Progman at bottom Z-order.
        let mut rect = RECT::default();
        let _ = GetWindowRect(progman, &mut rect);
        Ok(DesktopHost {
            parent: progman,
            insert_after: None,
            origin_x: rect.left,
            origin_y: rect.top,
        })
    }
}

unsafe extern "system" fn find_classic_workerw_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points to `HWND` on caller's stack.
    unsafe {
        if let Ok(defview) = FindWindowExW(Some(hwnd), None, w!("SHELLDLL_DefView"), PCWSTR::null())
            && !defview.0.is_null()
            && let Ok(worker) = FindWindowExW(None, Some(hwnd), w!("WorkerW"), PCWSTR::null())
            && !worker.0.is_null()
        {
            *(lparam.0 as *mut HWND) = worker;
            return BOOL(0);
        }
    }
    BOOL(1)
}

/// One click-through child window hosted inside Explorer's desktop layer for a
/// single monitor.
pub struct HostWindow {
    pub hwnd: HWND,
    parent: HWND,
    repaint_parent_on_drop: bool,
}

impl HostWindow {
    pub fn create(host: DesktopHost, display: DisplayInfo) -> Result<Self> {
        register_host_class();

        let local_x = display.rect.left - host.origin_x;
        let local_y = display.rect.top - host.origin_y;
        let width = display.width() as i32;
        let height = display.height() as i32;

        // SAFETY: Creates a non-activating, click-through child window parented
        // to the Explorer desktop host on the live wallpaper thread.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None)?;
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
                HOST_CLASS,
                w!("SoupDock Live Wallpaper"),
                WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_DISABLED,
                local_x,
                local_y,
                width,
                height,
                Some(host.parent),
                None,
                Some(instance.into()),
                None,
            )
            .context("failed to create live wallpaper host window")?;

            let _ = SetParent(hwnd, Some(host.parent));
            let z_anchor = host.insert_after.unwrap_or(HWND_BOTTOM);
            let _ = SetWindowPos(
                hwnd,
                Some(z_anchor),
                local_x,
                local_y,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            hwnd
        };

        Ok(Self {
            hwnd,
            parent: host.parent,
            repaint_parent_on_drop: true,
        })
    }

    /// Suppresses repainting the desktop parent when this window is dropped
    /// (used during seamless rebuilds where a new `HostWindow` already covers
    /// the desktop, preventing a 1-frame flash of the static wallpaper).
    pub fn suppress_drop_repaint(&mut self) {
        self.repaint_parent_on_drop = false;
    }

    /// Re-asserts Z-order right below desktop icons ONLY if our parent,
    /// visibility, or Z-order actually drifted (avoiding unconditional
    /// `SetWindowPos`, which triggers DWM recomposition flashes on Windows 11
    /// 24H2–26H2 Raised Desktop).
    ///
    /// Returns `false` if this host window or Explorer's desktop parent/anchor
    /// is no longer valid (e.g., after an Explorer restart), signaling the
    /// controller to rebuild the runtime.
    pub fn enforce_z_order(&self, host: DesktopHost, siblings: &[HostWindow]) -> bool {
        // SAFETY: Read-only validity and Z-order checks on our own child HWND
        // and Explorer's desktop host before mutating Z-order.
        unsafe {
            if !IsWindow(Some(self.hwnd)).as_bool() || !IsWindow(Some(host.parent)).as_bool() {
                return false;
            }
            if !IsWindowVisible(host.parent).as_bool() {
                return false;
            }
            if let Some(anchor) = host.insert_after
                && !IsWindow(Some(anchor)).as_bool()
            {
                return false;
            }

            let parent_ok = GetParent(self.hwnd).ok() == Some(host.parent);
            let visible_ok = IsWindowVisible(self.hwnd).as_bool();
            if parent_ok
                && visible_ok
                && is_immediately_below_anchor(self.hwnd, host.insert_after, siblings)
            {
                return true;
            }
            if !parent_ok {
                let _ = SetParent(self.hwnd, Some(host.parent));
            }
            let z_anchor = host.insert_after.unwrap_or(HWND_BOTTOM);
            let flags = if visible_ok {
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOREDRAW
            } else {
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW
            };
            let _ = SetWindowPos(self.hwnd, Some(z_anchor), 0, 0, 0, 0, flags);
            true
        }
    }
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        // SAFETY: Destroys our own child window and (when turning off) repaints
        // the desktop parent so the static Windows wallpaper returns cleanly
        // without black artifacts.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            if self.repaint_parent_on_drop {
                let _ = InvalidateRect(Some(self.parent), None, true);
                let _ = RedrawWindow(
                    Some(self.parent),
                    None,
                    None,
                    RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW,
                );
            }
        }
    }
}

fn register_host_class() {
    REGISTER_CLASS.call_once(|| {
        // SAFETY: Registers a minimal Win32 window class once per process.
        unsafe {
            if let Ok(instance) = GetModuleHandleW(None) {
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(host_wnd_proc),
                    hInstance: instance.into(),
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    lpszClassName: HOST_CLASS,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);
            }
        }
    });
}

/// Verifies that `hwnd` sits immediately below `anchor` (`SHELLDLL_DefView`),
/// allowing only our own sibling `HostWindow`s between them. If Explorer raises
/// its static/slideshow wallpaper `WorkerW` between `SHELLDLL_DefView` and
/// `hwnd`, this returns `false` so we re-assert Z-order above `WorkerW`.
unsafe fn is_immediately_below_anchor(
    hwnd: HWND,
    anchor: Option<HWND>,
    siblings: &[HostWindow],
) -> bool {
    let Some(anchor) = anchor else {
        return true;
    };
    let mut cur = hwnd;
    for _ in 0..32 {
        let Ok(prev) = (unsafe { GetWindow(cur, GW_HWNDPREV) }) else {
            break;
        };
        if prev.0.is_null() {
            break;
        }
        if prev == anchor {
            return true;
        }
        if !siblings.iter().any(|s| s.hwnd == prev) {
            return false;
        }
        cur = prev;
    }
    false
}

unsafe extern "system" fn host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_ERASEBKGND {
        // Prevent GDI from painting over our DXGI swapchain surface on parent invalidation.
        return LRESULT(1);
    }
    if msg == WM_NCHITTEST {
        // Always pass pointer hit-testing straight through to Explorer's desktop layer.
        return LRESULT(HTTRANSPARENT as isize);
    }
    // SAFETY: Standard default window procedure for our passive surface host.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
