//! Desktop-pinned widgets (Clock, Calendar, System Monitor, Media, Notes) with
//! direct drag, grid snap, right-click menu, and a global hotkey overlay mode.

use std::{
    mem::size_of,
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::Result;
use muelle_config::{Hotkey, WidgetItem, WidgetKind, WidgetSize, WidgetsConfig};
use muelle_shell::{
    monitor::{Reading, Sampler},
    system::{accent_color, monitor_at, monitor_rects, primary_monitor},
};
use windows::{
    UI::{
        Color,
        Composition::{
            CompositionStretch, ContainerVisual, Desktop::DesktopWindowTarget, VisualCollection,
        },
    },
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DwmSetWindowAttribute},
            Gdi::{
                BLACK_BRUSH, BeginPaint, EndPaint, FillRect, GetStockObject, HBRUSH, PAINTSTRUCT,
            },
        },
        System::{
            LibraryLoader::GetModuleHandleW, SystemInformation::GetLocalTime,
            WinRT::Composition::ICompositorDesktopInterop,
        },
        UI::{
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, HOT_KEY_MODIFIERS, RegisterHotKey, ReleaseCapture, SetCapture,
                UnregisterHotKey, VK_ESCAPE,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
                DestroyWindow, FindWindowExW, FindWindowW, GWLP_HWNDPARENT, GetCursorPos,
                HWND_BOTTOM, HWND_TOPMOST, IDC_ARROW, KillTimer, LWA_ALPHA, LoadCursorW,
                MA_NOACTIVATE, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, RegisterClassW,
                SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetLayeredWindowAttributes,
                SetTimer, SetWindowLongPtrW, SetWindowPos, TPM_LEFTALIGN, TPM_RETURNCMD,
                TPM_RIGHTBUTTON, TrackPopupMenuEx, WINDOWPOS, WM_LBUTTONDOWN, WM_LBUTTONUP,
                WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP, WM_WINDOWPOSCHANGING,
                WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::{BOOL, Interface, PCWSTR, w},
};
use windows_numerics::Vector2;

use crate::{
    app, appearance,
    gfx::{Gfx, Ink},
    media,
    menubar::{add_visual, retained_rounded_box, rgba},
    scene::Theme,
};

const CORNER: f32 = 22.0;
const GRID_STEP: i32 = 12;
const DRAG_THRESHOLD_PX: i32 = 4;

const CMD_SMALL: u32 = 101;
const CMD_MEDIUM: u32 = 102;
const CMD_LARGE: u32 = 103;
const CMD_LOCK: u32 = 104;
const CMD_REMOVE: u32 = 105;
const CMD_SETTINGS: u32 = 106;

static OVERLAY_ACTIVE: AtomicBool = AtomicBool::new(false);

struct DragState {
    widget_id: String,
    start_cursor: POINT,
    start_origin: (i32, i32),
    moved: bool,
}

struct WidgetWindow {
    id: String,
    hwnd: HWND,
    target: Option<DesktopWindowTarget>,
    root: ContainerVisual,
    bounds: RECT,
    /// Calendar month offset from current month (0 = current).
    month_offset: i32,
}

impl Drop for WidgetWindow {
    fn drop(&mut self) {
        self.target = None;
        // SAFETY: Our own top-level widget window.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

pub struct WidgetHost {
    owner: HWND,
    hotkey_id: i32,
    registered_hotkey: Option<Hotkey>,
    config: WidgetsConfig,
    windows: Vec<WidgetWindow>,
    overlay_open: bool,
    scrim: Option<HWND>,
    drag: Option<DragState>,
    scale: f32,
    work_area: RECT,
    screen: RECT,
    look: appearance::Look,
    accent: [u8; 3],
    sampler: Sampler,
    reading: Reading,
    tick_count: u64,
    tick_timer_active: bool,
    media_watch: Option<media::Watch>,
    track: Option<media::Track>,
}

impl WidgetHost {
    pub fn new(
        gfx: &Gfx,
        owner: HWND,
        hotkey_id: i32,
        media_msg: u32,
        config: WidgetsConfig,
    ) -> Result<Self> {
        let monitor = primary_monitor();
        let scale = monitor.map_or(1.0, |m| m.scale);
        let screen = monitor.map_or(
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            |m| m.screen,
        );
        let work_area = monitor.map_or(screen, |m| RECT {
            left: m.work_left,
            top: m.work_top,
            right: m.work_right,
            bottom: m.work_bottom,
        });
        let mut host = Self {
            owner,
            hotkey_id,
            registered_hotkey: None,
            config,
            windows: Vec::new(),
            overlay_open: false,
            scrim: None,
            drag: None,
            scale,
            work_area,
            screen,
            look: appearance::menu_bar(),
            accent: accent_color().unwrap_or([0, 120, 212]),
            sampler: Sampler::default(),
            reading: Reading::default(),
            tick_count: 0,
            tick_timer_active: false,
            media_watch: None,
            track: None,
        };
        host.reading = host.sampler.sample();
        host.sync_hotkey();
        host.sync_media_watch(media_msg);
        host.rebuild_windows(gfx)?;
        Ok(host)
    }

    pub fn apply_config(&mut self, gfx: &Gfx, media_msg: u32, config: WidgetsConfig) -> Result<()> {
        let prev_enabled = self.config.enabled;
        let prev_hotkey = self.config.overlay_hotkey.clone();
        self.config = config;
        if !self.config.enabled && self.overlay_open {
            self.set_overlay(false);
        }
        if prev_hotkey != self.config.overlay_hotkey || prev_enabled != self.config.enabled {
            self.sync_hotkey();
        }
        self.sync_media_watch(media_msg);
        self.refresh_theme_and_display(gfx)?;
        self.rebuild_windows(gfx)
    }

    pub fn refresh_theme_and_display(&mut self, gfx: &Gfx) -> Result<()> {
        let look = appearance::menu_bar();
        let accent = accent_color().unwrap_or([0, 120, 212]);
        let monitor = primary_monitor();
        let scale = monitor.map_or(self.scale, |m| m.scale);
        let screen = monitor.map_or(self.screen, |m| m.screen);
        let work_area = monitor.map_or(self.work_area, |m| RECT {
            left: m.work_left,
            top: m.work_top,
            right: m.work_right,
            bottom: m.work_bottom,
        });
        let geometry_changed = (scale - self.scale).abs() > 0.01
            || screen != self.screen
            || work_area != self.work_area;
        let look_changed = look != self.look || accent != self.accent;
        self.look = look;
        self.accent = accent;
        self.scale = scale;
        self.screen = screen;
        self.work_area = work_area;
        if geometry_changed {
            self.rebuild_windows(gfx)?;
        } else if look_changed {
            self.redraw_all(gfx)?;
        }
        Ok(())
    }

    pub fn refresh_backdrops(&self, gfx: &Gfx) -> Result<()> {
        for win in &self.windows {
            gfx.refresh_backdrops(&win.root)?;
        }
        Ok(())
    }

    pub fn on_media_changed(&mut self, gfx: &Gfx) -> Result<()> {
        if let Some(watch) = &self.media_watch {
            self.track = watch.snapshot();
            self.redraw_kind(gfx, WidgetKind::Media)?;
        }
        Ok(())
    }

    /// Whether any desktop widget or the widget overlay needs the 1 Hz tick timer.
    pub fn needs_tick(&self) -> bool {
        self.overlay_open || (self.config.enabled && !self.windows.is_empty())
    }

    /// Arms or disarms the 1 Hz `WIDGET_TICK_TIMER` on `self.owner` only when
    /// widgets or the overlay are actually active.
    pub fn sync_tick_timer(&mut self, timer_id: usize, interval_ms: u32) {
        let active = self.needs_tick();
        if active == self.tick_timer_active {
            return;
        }
        // SAFETY: `self.owner` is the live main UI window on this thread.
        unsafe {
            self.tick_timer_active = if active {
                SetTimer(Some(self.owner), timer_id, interval_ms, None) != 0
            } else {
                let _ = KillTimer(Some(self.owner), timer_id);
                false
            };
        }
    }

    /// Periodic 1-second tick for Clock, System Monitor (every 2s), and Esc dismiss in overlay mode.
    pub fn tick(&mut self, gfx: &Gfx) -> Result<()> {
        if self.overlay_open {
            // SAFETY: Read-only key state check.
            let esc = unsafe { GetAsyncKeyState(i32::from(VK_ESCAPE.0)) < 0 };
            if esc {
                self.set_overlay(false);
            }
        }
        if !self.config.enabled || self.windows.is_empty() {
            return Ok(());
        }
        self.tick_count = self.tick_count.wrapping_add(1);
        self.redraw_kind(gfx, WidgetKind::Clock)?;
        if self.tick_count.is_multiple_of(2)
            && self
                .config
                .items
                .iter()
                .any(|item| item.kind == WidgetKind::SystemMonitor)
        {
            self.reading = self.sampler.sample();
            self.redraw_kind(gfx, WidgetKind::SystemMonitor)?;
        }
        if self.tick_count.is_multiple_of(60) {
            self.redraw_kind(gfx, WidgetKind::Calendar)?;
        }
        Ok(())
    }

    pub fn toggle_overlay(&mut self) {
        if !self.config.enabled || self.windows.is_empty() {
            return;
        }
        self.set_overlay(!self.overlay_open);
    }

    pub fn dismiss_overlay(&mut self) {
        if self.overlay_open {
            self.set_overlay(false);
        }
    }

    fn set_overlay(&mut self, open: bool) {
        self.overlay_open = open;
        OVERLAY_ACTIVE.store(open, Ordering::Relaxed);
        if open {
            if self.scrim.is_none() {
                self.scrim = create_scrim(virtual_screen_bounds(self.screen));
            }
            for win in &self.windows {
                // SAFETY: Raises our own widget window above the scrim.
                unsafe {
                    let _ = SetWindowPos(
                        win.hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
            }
        } else {
            if let Some(scrim) = self.scrim.take() {
                // SAFETY: Destroys our own scrim window.
                unsafe {
                    let _ = DestroyWindow(scrim);
                }
            }
            for win in &self.windows {
                // SAFETY: Returns our own widget window to the desktop bottom layer.
                unsafe {
                    let _ = SetWindowPos(
                        win.hwnd,
                        Some(HWND_BOTTOM),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
        }
    }

    fn sync_hotkey(&mut self) {
        if self.registered_hotkey.take().is_some() {
            // SAFETY: Unregisters the hotkey previously registered on `owner`.
            unsafe {
                let _ = UnregisterHotKey(Some(self.owner), self.hotkey_id);
            }
        }
        if !self.config.enabled {
            return;
        }
        let Some(hotkey) = self.config.shortcut() else {
            return;
        };
        // SAFETY: Registers a global hotkey on our own dock window.
        let ok = unsafe {
            RegisterHotKey(
                Some(self.owner),
                self.hotkey_id,
                HOT_KEY_MODIFIERS(hotkey.modifiers),
                hotkey.key,
            )
            .is_ok()
        };
        if ok {
            self.registered_hotkey = Some(hotkey);
        }
    }

    fn sync_media_watch(&mut self, media_msg: u32) {
        let wants_media = self.config.enabled
            && self
                .config
                .items
                .iter()
                .any(|item| item.kind == WidgetKind::Media);
        if wants_media && self.media_watch.is_none() {
            self.media_watch = media::Watch::start(self.owner, media_msg);
            if let Some(watch) = &self.media_watch {
                self.track = watch.snapshot();
            }
        } else if !wants_media {
            self.media_watch = None;
            self.track = None;
        }
    }

    fn rebuild_windows(&mut self, gfx: &Gfx) -> Result<()> {
        let old_offsets: Vec<(String, i32)> = self
            .windows
            .iter()
            .map(|w| (w.id.clone(), w.month_offset))
            .collect();
        self.windows.clear();
        if !self.config.enabled {
            return Ok(());
        }
        for item in &self.config.items {
            let bounds = self.item_bounds(item);
            let mut win = create_widget_window(gfx, &item.id, bounds, self.overlay_open)?;
            if let Some((_, offset)) = old_offsets.iter().find(|(id, _)| id == &item.id) {
                win.month_offset = *offset;
            }
            self.windows.push(win);
        }
        self.redraw_all(gfx)
    }

    fn item_bounds(&self, item: &WidgetItem) -> RECT {
        let (w_lp, h_lp) = item.size.dimensions();
        let w = (w_lp * self.scale).round() as i32;
        let h = (h_lp * self.scale).round() as i32;
        let raw_left = self.work_area.left + (item.x as f32 * self.scale).round() as i32;
        let raw_top = self.work_area.top + (item.y as f32 * self.scale).round() as i32;
        let center = POINT {
            x: raw_left + w / 2,
            y: raw_top + h / 2,
        };
        let (left, top) = if let Some(wa) = connected_work_area_at(center) {
            let max_x = (wa.right - w).max(wa.left);
            let max_y = (wa.bottom - h).max(wa.top);
            (raw_left.clamp(wa.left, max_x), raw_top.clamp(wa.top, max_y))
        } else {
            // Keep the saved coordinates untouched when that display is disconnected.
            (raw_left, raw_top)
        };
        RECT {
            left,
            top,
            right: left + w,
            bottom: top + h,
        }
    }

    fn redraw_all(&mut self, gfx: &Gfx) -> Result<()> {
        for idx in 0..self.windows.len() {
            self.redraw_index(gfx, idx)?;
        }
        Ok(())
    }

    fn redraw_kind(&mut self, gfx: &Gfx, kind: WidgetKind) -> Result<()> {
        for idx in 0..self.windows.len() {
            if self
                .config
                .items
                .get(idx)
                .is_some_and(|item| item.kind == kind)
            {
                self.redraw_index(gfx, idx)?;
            }
        }
        Ok(())
    }

    fn redraw_index(&mut self, gfx: &Gfx, idx: usize) -> Result<()> {
        let Some(item) = self.config.items.get(idx).cloned() else {
            return Ok(());
        };
        let Some(win) = self.windows.get(idx) else {
            return Ok(());
        };
        let width = (win.bounds.right - win.bounds.left) as f32;
        let height = (win.bounds.bottom - win.bounds.top) as f32;
        let layers = win.root.Children()?;
        layers.RemoveAll()?;
        let theme = Theme::for_controls(self.look);
        let panel = theme.panel(
            gfx,
            Vector2::new(width, height),
            (CORNER * self.scale).round(),
            self.scale,
        )?;
        layers.InsertAtTop(&panel)?;
        let painter = WidgetPainter {
            gfx,
            layers: &layers,
            scale: self.scale,
            light: self.look.light,
            accent: rgba(self.accent[0], self.accent[1], self.accent[2], 255),
            width_lp: item.size.dimensions().0,
            height_lp: item.size.dimensions().1,
        };
        match item.kind {
            WidgetKind::Clock => draw_clock(&painter, item.size)?,
            WidgetKind::Calendar => draw_calendar(&painter, item.size, win.month_offset)?,
            WidgetKind::SystemMonitor => draw_system(&painter, item.size, self.reading)?,
            WidgetKind::Media => draw_media(&painter, item.size, self.track.as_ref())?,
            WidgetKind::Notes => draw_notes(&painter, item.size, &item.note)?,
        }
        Ok(())
    }

    pub fn on_press(&mut self, hwnd: HWND) {
        let Some(idx) = self.windows.iter().position(|w| w.hwnd == hwnd) else {
            return;
        };
        let mut cursor = POINT::default();
        // SAFETY: Read-only cursor query and capture on our own widget window.
        unsafe {
            if GetCursorPos(&mut cursor).is_err() {
                return;
            }
            SetCapture(hwnd);
        }
        let origin = (self.windows[idx].bounds.left, self.windows[idx].bounds.top);
        self.drag = Some(DragState {
            widget_id: self.windows[idx].id.clone(),
            start_cursor: cursor,
            start_origin: origin,
            moved: false,
        });
    }

    pub fn on_move(&mut self, hwnd: HWND) {
        if self.config.locked {
            return;
        }
        let Some(drag) = &mut self.drag else {
            return;
        };
        let Some(idx) = self
            .windows
            .iter()
            .position(|w| w.hwnd == hwnd && w.id == drag.widget_id)
        else {
            return;
        };
        let mut cursor = POINT::default();
        // SAFETY: Read-only cursor query.
        if unsafe { GetCursorPos(&mut cursor) }.is_err() {
            return;
        }
        let dx = cursor.x - drag.start_cursor.x;
        let dy = cursor.y - drag.start_cursor.y;
        if !drag.moved && dx.abs() < DRAG_THRESHOLD_PX && dy.abs() < DRAG_THRESHOLD_PX {
            return;
        }
        drag.moved = true;
        let w = self.windows[idx].bounds.right - self.windows[idx].bounds.left;
        let h = self.windows[idx].bounds.bottom - self.windows[idx].bounds.top;
        let bounds = virtual_screen_bounds(self.work_area);
        let left =
            (drag.start_origin.0 + dx).clamp(bounds.left, (bounds.right - w).max(bounds.left));
        let top = (drag.start_origin.1 + dy).clamp(bounds.top, (bounds.bottom - h).max(bounds.top));
        self.windows[idx].bounds = RECT {
            left,
            top,
            right: left + w,
            bottom: top + h,
        };
        let z = if self.overlay_open {
            HWND_TOPMOST
        } else {
            HWND_BOTTOM
        };
        // SAFETY: Repositions our own widget window.
        unsafe {
            let _ = SetWindowPos(hwnd, Some(z), left, top, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }

    pub fn on_release(&mut self, gfx: &Gfx, hwnd: HWND, local: POINT) -> Result<()> {
        // SAFETY: Releases capture taken in `on_press`.
        unsafe {
            let _ = ReleaseCapture();
        }
        let Some(drag) = self.drag.take() else {
            return Ok(());
        };
        let Some(idx) = self
            .windows
            .iter()
            .position(|w| w.hwnd == hwnd && w.id == drag.widget_id)
        else {
            return Ok(());
        };
        if drag.moved {
            let bounds = self.windows[idx].bounds;
            let mut x_lp = ((bounds.left - self.work_area.left) as f32 / self.scale).round() as i32;
            let mut y_lp = ((bounds.top - self.work_area.top) as f32 / self.scale).round() as i32;
            if self.config.snap_to_grid {
                x_lp = snap_to_grid(x_lp);
                y_lp = snap_to_grid(y_lp);
            }
            if let Some(item) = self.config.items.get_mut(idx) {
                item.x = x_lp;
                item.y = y_lp;
            }
            if let Some(item) = self.config.items.get(idx) {
                let snapped = self.item_bounds(item);
                self.windows[idx].bounds = snapped;
                let z = if self.overlay_open {
                    HWND_TOPMOST
                } else {
                    HWND_BOTTOM
                };
                // SAFETY: Snaps our own widget window into place.
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(z),
                        snapped.left,
                        snapped.top,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
            self.persist_config();
            return Ok(());
        }
        // Not dragged: handle interactive widget clicks.
        let lx = local.x as f32 / self.scale;
        let ly = local.y as f32 / self.scale;
        let Some(item) = self.config.items.get(idx).cloned() else {
            return Ok(());
        };
        match item.kind {
            WidgetKind::SystemMonitor => {
                let _ = std::process::Command::new("taskmgr.exe").spawn();
            }
            WidgetKind::Media => {
                let (w_lp, h_lp) = item.size.dimensions();
                if ly >= h_lp - 52.0
                    && let (Some(watch), Some(track)) = (&self.media_watch, &self.track)
                {
                    let third = w_lp / 3.0;
                    let control = if lx < third {
                        media::Control::Previous
                    } else if lx < 2.0 * third {
                        media::Control::PlayPause
                    } else {
                        media::Control::Next
                    };
                    watch.send(track, control);
                }
            }
            WidgetKind::Calendar if item.size != WidgetSize::Small => {
                let (w_lp, _) = item.size.dimensions();
                if ly <= 42.0 {
                    if lx >= w_lp - 62.0 && lx < w_lp - 34.0 {
                        self.windows[idx].month_offset -= 1;
                        self.redraw_index(gfx, idx)?;
                    } else if lx >= w_lp - 34.0 {
                        self.windows[idx].month_offset += 1;
                        self.redraw_index(gfx, idx)?;
                    } else if lx < 140.0 && self.windows[idx].month_offset != 0 {
                        self.windows[idx].month_offset = 0;
                        self.redraw_index(gfx, idx)?;
                    }
                }
            }
            WidgetKind::Notes => {
                // Toggle checklist line when clicking on a `- [ ]` / `- [x]` row.
                let row_index = ((ly - 42.0) / 24.0).floor();
                if row_index >= 0.0 {
                    let target_line = row_index as usize;
                    if let Some(updated) = toggle_checklist_line(&item.note, target_line) {
                        if let Some(entry) = self.config.items.get_mut(idx) {
                            entry.note = updated;
                        }
                        self.redraw_index(gfx, idx)?;
                        self.persist_config();
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn on_context_menu(&mut self, gfx: &Gfx, hwnd: HWND) -> Result<()> {
        let Some(idx) = self.windows.iter().position(|w| w.hwnd == hwnd) else {
            return Ok(());
        };
        let Some(current_size) = self.config.items.get(idx).map(|i| i.size) else {
            return Ok(());
        };
        let mut cursor = POINT::default();
        // SAFETY: Standard Win32 popup menu on our own widget window.
        let cmd = unsafe {
            if GetCursorPos(&mut cursor).is_err() {
                return Ok(());
            }
            let Ok(menu) = CreatePopupMenu() else {
                return Ok(());
            };
            let check = |on: bool| if on { MF_CHECKED } else { MF_UNCHECKED };
            let _ = AppendMenuW(
                menu,
                MF_STRING | check(current_size == WidgetSize::Small),
                CMD_SMALL as usize,
                w!("Small"),
            );
            let _ = AppendMenuW(
                menu,
                MF_STRING | check(current_size == WidgetSize::Medium),
                CMD_MEDIUM as usize,
                w!("Medium"),
            );
            let _ = AppendMenuW(
                menu,
                MF_STRING | check(current_size == WidgetSize::Large),
                CMD_LARGE as usize,
                w!("Large"),
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(
                menu,
                MF_STRING | check(self.config.locked),
                CMD_LOCK as usize,
                w!("Lock positions"),
            );
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                CMD_SETTINGS as usize,
                w!("Widget settings…"),
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, CMD_REMOVE as usize, w!("Remove widget"));
            let picked = TrackPopupMenuEx(
                menu,
                (TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD).0,
                cursor.x,
                cursor.y,
                hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
            picked.0 as u32
        };
        match cmd {
            CMD_SMALL => {
                if let Some(item) = self.config.items.get_mut(idx) {
                    item.size = WidgetSize::Small;
                }
                self.persist_config();
                self.rebuild_windows(gfx)?;
            }
            CMD_MEDIUM => {
                if let Some(item) = self.config.items.get_mut(idx) {
                    item.size = WidgetSize::Medium;
                }
                self.persist_config();
                self.rebuild_windows(gfx)?;
            }
            CMD_LARGE => {
                if let Some(item) = self.config.items.get_mut(idx) {
                    item.size = WidgetSize::Large;
                }
                self.persist_config();
                self.rebuild_windows(gfx)?;
            }
            CMD_LOCK => {
                self.config.locked = !self.config.locked;
                self.persist_config();
            }
            CMD_REMOVE => {
                if idx < self.config.items.len() {
                    self.config.items.remove(idx);
                }
                self.persist_config();
                self.rebuild_windows(gfx)?;
            }
            CMD_SETTINGS => {
                self.set_overlay(false);
                if let Ok(exe) = std::env::current_exe() {
                    let settings = exe.with_file_name("soupdock-cfg.exe");
                    if settings.is_file() {
                        let _ = std::process::Command::new(settings)
                            .args(["--section", "widgets"])
                            .spawn();
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn persist_config(&self) {
        let updated = self.config.clone();
        let _ = muelle_config::update(&muelle_config::default_path(), |saved| {
            let mut cfg = saved.unwrap_or_default();
            cfg.widgets = updated;
            Ok(cfg)
        });
    }
}

impl Drop for WidgetHost {
    fn drop(&mut self) {
        self.set_overlay(false);
        if self.registered_hotkey.take().is_some() {
            // SAFETY: Releases the hotkey registered on `owner`.
            unsafe {
                let _ = UnregisterHotKey(Some(self.owner), self.hotkey_id);
            }
        }
    }
}

struct WidgetPainter<'a> {
    gfx: &'a Gfx,
    layers: &'a VisualCollection,
    scale: f32,
    light: bool,
    accent: Color,
    width_lp: f32,
    height_lp: f32,
}

impl WidgetPainter<'_> {
    fn ink(&self) -> Ink {
        if self.light { Ink::Dark } else { Ink::Light }
    }

    fn wash(&self) -> Color {
        if self.light {
            rgba(0, 0, 0, 22)
        } else {
            rgba(255, 255, 255, 34)
        }
    }

    #[expect(clippy::too_many_arguments, reason = "Text position, bounds and style")]
    fn text(
        &self,
        x: f32,
        y: f32,
        max_w: f32,
        value: &str,
        size: f32,
        bold: bool,
        opacity: f32,
    ) -> Result<()> {
        if value.is_empty() {
            return Ok(());
        }
        let label = self.gfx.text_brush_fitted(
            value,
            self.scale,
            size,
            bold,
            self.ink(),
            (max_w * self.scale).max(8.0),
        )?;
        add_visual(
            &self.gfx.compositor,
            self.layers,
            &label.brush.cast()?,
            x * self.scale,
            y * self.scale,
            label.width,
            label.height,
        )?
        .SetOpacity(opacity)?;
        Ok(())
    }

    #[expect(clippy::too_many_arguments, reason = "Text position, bounds and style")]
    fn centered_text(
        &self,
        cx: f32,
        y: f32,
        max_w: f32,
        value: &str,
        size: f32,
        bold: bool,
        opacity: f32,
    ) -> Result<()> {
        if value.is_empty() {
            return Ok(());
        }
        let label = self.gfx.text_brush_fitted(
            value,
            self.scale,
            size,
            bold,
            self.ink(),
            (max_w * self.scale).max(8.0),
        )?;
        add_visual(
            &self.gfx.compositor,
            self.layers,
            &label.brush.cast()?,
            cx * self.scale - label.width / 2.0,
            y * self.scale,
            label.width,
            label.height,
        )?
        .SetOpacity(opacity)?;
        Ok(())
    }

    fn rounded(&self, x: f32, y: f32, w: f32, h: f32, radius: f32, fill: Color) -> Result<()> {
        retained_rounded_box(
            &self.gfx.compositor,
            self.layers,
            (x * self.scale).round(),
            (y * self.scale).round(),
            (w * self.scale).round().max(1.0),
            (h * self.scale).round().max(1.0),
            (radius * self.scale).round(),
            fill,
            None,
        )?;
        Ok(())
    }
}

fn draw_clock(p: &WidgetPainter<'_>, size: WidgetSize) -> Result<()> {
    // SAFETY: Standard Win32 local time query.
    let t = unsafe { GetLocalTime() };
    let hhmm = format!("{:02}:{:02}", t.wHour, t.wMinute);
    let secs = format!(":{:02}", t.wSecond);
    let weekday = weekday_name(t.wDayOfWeek);
    let month = month_name(t.wMonth);
    let date_str = format!("{weekday}, {month} {}", t.wDay);

    p.rounded(16.0, 16.0, 4.0, 18.0, 2.0, p.accent)?;
    p.text(26.0, 14.0, p.width_lp - 40.0, "CLOCK", 11.0, true, 0.65)?;
    match size {
        WidgetSize::Small => {
            p.centered_text(
                p.width_lp / 2.0,
                52.0,
                p.width_lp - 20.0,
                &hhmm,
                40.0,
                true,
                1.0,
            )?;
            p.centered_text(
                p.width_lp / 2.0,
                104.0,
                p.width_lp - 24.0,
                &format!("{secs}  •  {weekday}"),
                12.0,
                false,
                0.7,
            )?;
            p.centered_text(
                p.width_lp / 2.0,
                128.0,
                p.width_lp - 24.0,
                &format!("{month} {}, {}", t.wDay, t.wYear),
                12.0,
                false,
                0.55,
            )?;
        }
        WidgetSize::Medium | WidgetSize::Large => {
            p.text(
                18.0,
                48.0,
                p.width_lp - 36.0,
                &format!("{hhmm}{secs}"),
                46.0,
                true,
                1.0,
            )?;
            p.text(20.0, 112.0, p.width_lp - 40.0, &date_str, 15.0, false, 0.78)?;
            if size == WidgetSize::Large {
                p.text(
                    20.0,
                    142.0,
                    p.width_lp - 40.0,
                    &format!("Year {}", t.wYear),
                    13.0,
                    false,
                    0.55,
                )?;
            }
        }
    }
    Ok(())
}

fn draw_calendar(p: &WidgetPainter<'_>, size: WidgetSize, month_offset: i32) -> Result<()> {
    // SAFETY: Standard Win32 local time query.
    let t = unsafe { GetLocalTime() };
    let (year, month) = shift_month(i32::from(t.wYear), u32::from(t.wMonth), month_offset);
    let m_name = month_name(month as u16);

    if size == WidgetSize::Small {
        p.rounded(16.0, 16.0, p.width_lp - 32.0, 24.0, 8.0, p.accent)?;
        p.centered_text(
            p.width_lp / 2.0,
            19.0,
            p.width_lp - 40.0,
            &format!("{} {}", m_name.to_uppercase(), t.wYear),
            11.0,
            true,
            0.95,
        )?;
        p.centered_text(
            p.width_lp / 2.0,
            50.0,
            p.width_lp - 24.0,
            &t.wDay.to_string(),
            54.0,
            true,
            1.0,
        )?;
        p.centered_text(
            p.width_lp / 2.0,
            124.0,
            p.width_lp - 24.0,
            weekday_name(t.wDayOfWeek),
            13.0,
            false,
            0.72,
        )?;
        return Ok(());
    }

    // Medium / Large: month grid with < > navigation arrows.
    p.text(
        18.0,
        14.0,
        p.width_lp - 96.0,
        &format!("{m_name} {year}"),
        14.0,
        true,
        0.95,
    )?;
    p.centered_text(p.width_lp - 48.0, 13.0, 24.0, "<", 14.0, true, 0.7)?;
    p.centered_text(p.width_lp - 22.0, 13.0, 24.0, ">", 14.0, true, 0.7)?;

    let headers = ["M", "T", "W", "T", "F", "S", "S"];
    let col_w = (p.width_lp - 32.0) / 7.0;
    for (c, h) in headers.iter().enumerate() {
        p.centered_text(
            16.0 + (c as f32 + 0.5) * col_w,
            40.0,
            col_w,
            h,
            10.0,
            true,
            0.5,
        )?;
    }
    let first_wd = weekday_monday_zero(year, month, 1);
    let total_days = days_in_month(year, month);
    let row_h = if size == WidgetSize::Large {
        42.0
    } else {
        18.0
    };
    let start_y = 58.0;
    let is_current_month = year == i32::from(t.wYear) && month == u32::from(t.wMonth);
    for day in 1..=total_days {
        let cell = first_wd + day - 1;
        let row = cell / 7;
        let col = cell % 7;
        let cx = 16.0 + (col as f32 + 0.5) * col_w;
        let cy = start_y + row as f32 * row_h;
        if cy + 16.0 > p.height_lp - 6.0 {
            break;
        }
        let is_today = is_current_month && day == u32::from(t.wDay);
        if is_today {
            let disc = if size == WidgetSize::Large {
                26.0
            } else {
                17.0
            };
            p.rounded(cx - disc / 2.0, cy - 1.0, disc, disc, disc / 2.0, p.accent)?;
        }
        p.centered_text(
            cx,
            cy,
            col_w,
            &day.to_string(),
            if size == WidgetSize::Large {
                13.0
            } else {
                11.0
            },
            is_today,
            if is_today { 1.0 } else { 0.85 },
        )?;
    }
    Ok(())
}

fn draw_system(p: &WidgetPainter<'_>, size: WidgetSize, reading: Reading) -> Result<()> {
    p.rounded(16.0, 16.0, 4.0, 18.0, 2.0, p.accent)?;
    p.text(26.0, 14.0, p.width_lp - 40.0, "SYSTEM", 11.0, true, 0.65)?;
    let cpu = reading.cpu.unwrap_or(0);
    let ram = reading.memory.unwrap_or(0);
    let down = format_rate(reading.down.unwrap_or(0));
    let up = format_rate(reading.up.unwrap_or(0));

    let bar_w = p.width_lp - 36.0;
    draw_meter(p, 18.0, 46.0, bar_w, "CPU", cpu)?;
    draw_meter(p, 18.0, 92.0, bar_w, "RAM", ram)?;
    let net_y = if size == WidgetSize::Large {
        150.0
    } else {
        136.0
    };
    p.text(
        18.0,
        net_y,
        bar_w,
        &format!("↓ {down}   ↑ {up}"),
        11.5,
        false,
        0.72,
    )?;
    Ok(())
}

fn draw_meter(p: &WidgetPainter<'_>, x: f32, y: f32, w: f32, label: &str, pct: u8) -> Result<()> {
    p.text(x, y, w * 0.6, label, 12.0, true, 0.88)?;
    p.text(x + w - 42.0, y, 42.0, &format!("{pct}%"), 12.0, true, 0.88)?;
    p.rounded(x, y + 20.0, w, 8.0, 4.0, p.wash())?;
    let filled = (w * f32::from(pct.min(100)) / 100.0).max(4.0);
    p.rounded(x, y + 20.0, filled, 8.0, 4.0, p.accent)?;
    Ok(())
}

fn draw_media(p: &WidgetPainter<'_>, size: WidgetSize, track: Option<&media::Track>) -> Result<()> {
    p.rounded(16.0, 16.0, 4.0, 18.0, 2.0, p.accent)?;
    p.text(
        26.0,
        14.0,
        p.width_lp - 40.0,
        "NOW PLAYING",
        11.0,
        true,
        0.65,
    )?;

    let (title, artist, playing) = match track {
        Some(t) => (
            if t.title.is_empty() {
                "Unknown track"
            } else {
                t.title.as_str()
            },
            t.artist.as_str(),
            t.playing,
        ),
        None => ("Not playing", "Start music in any app", false),
    };

    let art_size = if size == WidgetSize::Small {
        40.0
    } else {
        56.0
    };
    let art_x = 18.0;
    let art_y = 44.0;
    if let Some(art) = track.and_then(|t| t.artwork.as_deref()) {
        if let Ok(surface) = p.gfx.image_surface(art) {
            let brush = p.gfx.compositor.CreateSurfaceBrushWithSurface(&surface)?;
            brush.SetStretch(CompositionStretch::UniformToFill)?;
            add_visual(
                &p.gfx.compositor,
                p.layers,
                &brush.cast()?,
                art_x * p.scale,
                art_y * p.scale,
                art_size * p.scale,
                art_size * p.scale,
            )?;
        }
    } else {
        p.rounded(art_x, art_y, art_size, art_size, 10.0, p.wash())?;
        p.centered_text(
            art_x + art_size / 2.0,
            art_y + art_size / 2.0 - 11.0,
            art_size,
            "♫",
            18.0,
            true,
            0.7,
        )?;
    }

    let text_x = art_x + art_size + 12.0;
    let text_w = (p.width_lp - text_x - 16.0).max(40.0);
    p.text(text_x, art_y + 4.0, text_w, title, 14.0, true, 0.96)?;
    p.text(text_x, art_y + 26.0, text_w, artist, 12.0, false, 0.68)?;

    // Interactive transport buttons along the bottom row.
    let btn_y = p.height_lp - 44.0;
    let third = p.width_lp / 3.0;
    let play_label = if playing { "⏸" } else { "▶" };
    for (i, icon) in ["⏮", play_label, "⏭"].iter().enumerate() {
        let cx = (i as f32 + 0.5) * third;
        p.rounded(cx - 22.0, btn_y - 2.0, 44.0, 28.0, 14.0, p.wash())?;
        p.centered_text(cx, btn_y + 2.0, 36.0, icon, 14.0, true, 0.92)?;
    }
    Ok(())
}

fn draw_notes(p: &WidgetPainter<'_>, _size: WidgetSize, note: &str) -> Result<()> {
    p.rounded(16.0, 16.0, 4.0, 18.0, 2.0, p.accent)?;
    p.text(26.0, 14.0, p.width_lp - 40.0, "NOTES", 11.0, true, 0.65)?;
    let max_rows = ((p.height_lp - 52.0) / 24.0).floor().max(1.0) as usize;
    let mut y = 42.0;
    for line in note.lines().take(max_rows) {
        let trimmed = line.trim();
        let (display, opacity) = if let Some(rest) = trimmed
            .strip_prefix("- [x] ")
            .or_else(|| trimmed.strip_prefix("- [X] "))
        {
            (format!("☑  {rest}"), 0.5)
        } else if let Some(rest) = trimmed.strip_prefix("- [ ] ") {
            (format!("☐  {rest}"), 0.94)
        } else {
            (trimmed.to_owned(), 0.9)
        };
        p.text(18.0, y, p.width_lp - 36.0, &display, 13.0, false, opacity)?;
        y += 24.0;
    }
    if note.trim().is_empty() {
        p.text(
            18.0,
            46.0,
            p.width_lp - 36.0,
            "Edit notes in Settings → Widgets",
            12.0,
            false,
            0.55,
        )?;
    }
    Ok(())
}

/// Finds Explorer's desktop host window (`Progman` or the `WorkerW` containing
/// `SHELLDLL_DefView`) so owned widget popups stay visible during Win+D (Show Desktop).
fn find_desktop_owner() -> Option<HWND> {
    // SAFETY: Read-only Win32 window lookups with static class names.
    unsafe {
        if let Ok(progman) = FindWindowW(w!("Progman"), PCWSTR::null())
            && !progman.0.is_null()
            && FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null())
                .is_ok_and(|h| !h.0.is_null())
        {
            return Some(progman);
        }
        let mut worker = HWND::default();
        while let Ok(next) = FindWindowExW(None, Some(worker), w!("WorkerW"), PCWSTR::null()) {
            if next.0.is_null() {
                break;
            }
            if FindWindowExW(Some(next), None, w!("SHELLDLL_DefView"), PCWSTR::null())
                .is_ok_and(|h| !h.0.is_null())
            {
                return Some(next);
            }
            worker = next;
        }
        FindWindowW(w!("Progman"), PCWSTR::null())
            .ok()
            .filter(|h| !h.0.is_null())
    }
}

fn create_widget_window(gfx: &Gfx, id: &str, bounds: RECT, topmost: bool) -> Result<WidgetWindow> {
    let class = w!("MuelleWidgetWindow");
    // SAFETY: Registers and creates our own top-level desktop widget window on the UI thread.
    let hwnd = unsafe {
        let instance = GetModuleHandleW(None)?;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(widget_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class,
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            w!("SoupDock Widget"),
            WS_POPUP,
            bounds.left,
            bounds.top,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        // Attach the desktop shell window as owner so Win+D (Show Desktop) raises
        // widgets with the desktop instead of hiding them.
        if let Some(desktop) = find_desktop_owner() {
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, desktop.0 as isize);
        }
        hwnd
    };
    let enable = BOOL::from(true);
    // SAFETY: Our own live HWND.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_HOSTBACKDROPBRUSH,
            (&raw const enable).cast(),
            size_of::<BOOL>() as u32,
        );
    }
    let root = gfx.compositor.CreateContainerVisual()?;
    root.SetSize(Vector2::new(
        (bounds.right - bounds.left) as f32,
        (bounds.bottom - bounds.top) as f32,
    ))?;
    // SAFETY: This process owns `hwnd`.
    let target = unsafe {
        gfx.compositor
            .cast::<ICompositorDesktopInterop>()?
            .CreateDesktopWindowTarget(hwnd, true)?
    };
    target.SetRoot(&root)?;
    let z = if topmost { HWND_TOPMOST } else { HWND_BOTTOM };
    // SAFETY: Shows our widget window at the bottom desktop layer without stealing focus.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(z),
            bounds.left,
            bounds.top,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    Ok(WidgetWindow {
        id: id.to_owned(),
        hwnd,
        target: Some(target),
        root,
        bounds,
        month_offset: 0,
    })
}

fn create_scrim(screen: RECT) -> Option<HWND> {
    let class = w!("MuelleWidgetOverlayScrim");
    // SAFETY: Registers and creates a semi-transparent click-to-dismiss overlay scrim.
    unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(scrim_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).ok()?,
            lpszClassName: class,
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            w!("Muelle Widget Overlay"),
            WS_POPUP,
            screen.left,
            screen.top,
            screen.right - screen.left,
            screen.bottom - screen.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .ok()?;
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 75, LWA_ALPHA);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            screen.left,
            screen.top,
            screen.right - screen.left,
            screen.bottom - screen.top,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        Some(hwnd)
    }
}

unsafe extern "system" fn widget_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_WINDOWPOSCHANGING if !OVERLAY_ACTIVE.load(Ordering::Relaxed) && l.0 != 0 => {
            // Keep desktop-pinned widgets behind all application windows.
            // SAFETY: `l` points to a valid `WINDOWPOS` struct during `WM_WINDOWPOSCHANGING`.
            unsafe {
                let pos = &mut *(l.0 as *mut WINDOWPOS);
                pos.hwndInsertAfter = HWND_BOTTOM;
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => app::widget_press(hwnd),
        WM_MOUSEMOVE => app::widget_move(hwnd),
        WM_LBUTTONUP => {
            let point = POINT {
                x: i32::from((l.0 & 0xFFFF) as i16),
                y: i32::from((l.0 >> 16) as i16),
            };
            app::widget_release(hwnd, point);
        }
        WM_RBUTTONUP => app::widget_context_menu(hwnd),
        // SAFETY: Standard forwarding of unhandled messages.
        _ => return unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
    LRESULT(0)
}

unsafe extern "system" fn scrim_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => {
            // SAFETY: Standard Win32 paint cycle filling with black brush (alpha controlled by LWA_ALPHA).
            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
                let _ = FillRect(hdc, &ps.rcPaint, brush);
                let _ = EndPaint(hwnd, &ps);
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN | WM_RBUTTONUP => app::widget_dismiss_overlay(),
        // SAFETY: Standard forwarding of unhandled messages.
        _ => return unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
    LRESULT(0)
}

pub fn snap_to_grid(v: i32) -> i32 {
    ((v + GRID_STEP / 2).div_euclid(GRID_STEP)) * GRID_STEP
}

pub fn toggle_checklist_line(note: &str, target_line: usize) -> Option<String> {
    let mut lines: Vec<String> = note.lines().map(str::to_owned).collect();
    let line = lines.get_mut(target_line)?;
    let trimmed = line.trim_start();
    let indent_len = line.len() - trimmed.len();
    let indent = &line[..indent_len];
    if let Some(rest) = trimmed.strip_prefix("- [ ] ") {
        *line = format!("{indent}- [x] {rest}");
    } else {
        let rest = trimmed
            .strip_prefix("- [x] ")
            .or_else(|| trimmed.strip_prefix("- [X] "))?;
        *line = format!("{indent}- [ ] {rest}");
    }
    Some(lines.join("\n"))
}

fn format_rate(bytes_per_sec: u64) -> String {
    if bytes_per_sec >= 1_048_576 {
        format!("{:.1} MB/s", bytes_per_sec as f64 / 1_048_576.0)
    } else if bytes_per_sec >= 1024 {
        format!("{} KB/s", bytes_per_sec / 1024)
    } else {
        format!("{bytes_per_sec} B/s")
    }
}

fn weekday_name(day_of_week: u16) -> &'static str {
    match day_of_week {
        0 => "Sunday",
        1 => "Monday",
        2 => "Tuesday",
        3 => "Wednesday",
        4 => "Thursday",
        5 => "Friday",
        _ => "Saturday",
    }
}

fn month_name(month: u16) -> &'static str {
    match month {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        _ => "December",
    }
}

fn shift_month(year: i32, month: u32, delta: i32) -> (i32, u32) {
    let total = year * 12 + (month as i32 - 1) + delta;
    (total.div_euclid(12), total.rem_euclid(12) as u32 + 1)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// 0 = Monday .. 6 = Sunday (Sakamoto's algorithm).
fn weekday_monday_zero(year: i32, month: u32, day: u32) -> u32 {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y = if month < 3 { year - 1 } else { year };
    let sun_zero =
        (y + y / 4 - y / 100 + y / 400 + T[(month as usize).saturating_sub(1)] + day as i32)
            .rem_euclid(7) as u32;
    (sun_zero + 6) % 7
}

/// Union bounding rectangle of all connected monitors, falling back to `fallback`.
fn virtual_screen_bounds(fallback: RECT) -> RECT {
    let rects = monitor_rects();
    let Some(first) = rects.first().copied() else {
        return fallback;
    };
    rects.into_iter().skip(1).fold(first, |acc, r| RECT {
        left: acc.left.min(r.left),
        top: acc.top.min(r.top),
        right: acc.right.max(r.right),
        bottom: acc.bottom.max(r.bottom),
    })
}

/// Work area of the connected monitor actually containing `point`, or `None`
/// if `point` lies on a currently disconnected display.
fn connected_work_area_at(point: POINT) -> Option<RECT> {
    let contains = monitor_rects()
        .into_iter()
        .any(|r| point.x >= r.left && point.x < r.right && point.y >= r.top && point.y < r.bottom);
    if !contains {
        return None;
    }
    monitor_at(point).map(|m| RECT {
        left: m.work_left,
        top: m.work_top,
        right: m.work_right,
        bottom: m.work_bottom,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snap_rounds_to_nearest_grid_step() {
        assert_eq!(snap_to_grid(0), 0);
        assert_eq!(snap_to_grid(5), 0);
        assert_eq!(snap_to_grid(6), 12);
        assert_eq!(snap_to_grid(23), 24);
    }

    #[test]
    fn toggle_checklist_flips_checkbox_and_ignores_plain_lines() {
        let note = "- [ ] Buy milk\nPlain line\n- [x] Ship widgets";
        assert_eq!(
            toggle_checklist_line(note, 0).as_deref(),
            Some("- [x] Buy milk\nPlain line\n- [x] Ship widgets")
        );
        assert_eq!(toggle_checklist_line(note, 1), None);
        assert_eq!(
            toggle_checklist_line(note, 2).as_deref(),
            Some("- [ ] Buy milk\nPlain line\n- [ ] Ship widgets")
        );
    }
}
