//! Win32 callbacks and popup/OLE entry points forwarding into the UI state.

use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

use anyhow::Result;
use muelle_shell::{apps_catalog, launcher, power, taskbar, tracker};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    System::{
        Ole::{DROPEFFECT, DROPEFFECT_NONE},
        Threading::GetCurrentThreadId,
    },
    UI::{
        Accessibility::HWINEVENTHOOK,
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetCapture, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS,
            KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_CONTROL,
            VK_D, VK_DOWN, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_M, VK_MENU, VK_RCONTROL,
            VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, keybd_event,
        },
        WindowsAndMessaging::{
            CallNextHookEx, DefWindowProcW, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
            EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, GetMessageW, HMENU, IsIconic,
            IsWindowVisible, IsZoomed, KBDLLHOOKSTRUCT, KillTimer, MA_ACTIVATE, MA_NOACTIVATE, MSG,
            OBJID_WINDOW, PostMessageW, PostQuitMessage, PostThreadMessageW, SMTO_ABORTIFHUNG,
            SMTO_NORMAL, SPI_SETDESKWALLPAPER, SendMessageTimeoutW, SetTimer, SetWindowsHookExW,
            UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_CAPTURECHANGED, WM_DESTROY, WM_DISPLAYCHANGE,
            WM_DPICHANGED, WM_DWMCOLORIZATIONCOLORCHANGED, WM_HOTKEY, WM_INITMENUPOPUP, WM_KEYDOWN,
            WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE,
            WM_MOUSEMOVE, WM_QUIT, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_SYSKEYDOWN, WM_SYSKEYUP,
            WM_THEMECHANGED, WM_TIMER, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
        },
    },
};

use crate::menubar::MenuBar;
use crate::{
    control_center::Opening, edge_watch, folder_menu, multi_window_view::MultiWindowAction,
};

use super::{
    APP_BADGES_CHANGED, APPBAR_CALLBACK, ASSETS_DELAY_MS, ASSETS_READY, ASSETS_TIMER, App,
    BIN_CHANGED, BIN_DELAY_MS, BIN_STATE, BIN_TIMER, BREAK_TIMER, CLIPBOARD_HOTKEY_ID,
    CLIPBOARD_UPDATED, CONFIG_CHANGED, DOCK_MOVED, DRAG_CANCELLED, DRAG_TIMER, DROP_RUN,
    EDGE_TIMER, FULLSCREEN_TIMER, HEALTH_CHECK, HIDE_TIMER, HSHELL_FLASH, HSHELL_LANGUAGE,
    HSHELL_REDRAW, HSHELL_RUDEAPPACTIVATED, HSHELL_WINDOWACTIVATED, HSHELL_WINDOWDESTROYED,
    LAST_FRONT, LEAVE_TIMER, MASCOT_TIMER, Outside, PBT_APMPOWERSTATUSCHANGE,
    PBT_APMRESUMEAUTOMATIC, PBT_POWERSETTINGCHANGE, PINS_CHANGED, PINS_DELAY_MS, PINS_TIMER,
    PREPARE_MINIMIZE, PREVIEW_TIMER, REFRESH_DELAY_MS, REFRESH_TIMER, SHELL_HOOK, SPI_SETWORKAREA,
    SPRING_TIMER, START_MENU_CATALOG_READY, START_MENU_TOGGLE, SWITCHER_TIMER, SYNC_DELAY_MS,
    SYNC_TIMER, TASKBAR_CREATED, TASKBAR_DELAY_MS, TASKBAR_PREFS_CHANGED, TASKBAR_TAKEN,
    TASKBAR_TIMER, TRIM_TIMER, UPDATE_TIMER, VIDEO_CHANGED, WELCOME_TIMER, WIDGET_HOTKEY_ID,
    WIDGET_MEDIA_CHANGED, WIDGET_TICK_TIMER, WIN_D_PRESSED, WM_MOUSELEAVE, WM_POWERBROADCAST,
    feedback::query_bin_in_background,
    lifecycle::{is_tracked, main_window, rebind_location_hook},
    with_app, with_app_then,
};

const BACKDROP_REFRESH: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 11;
static BACKDROP_PENDING: AtomicBool = AtomicBool::new(false);
/// The displays or a dock window's scale changed since the dock was last
/// rebuilt. Windows then moves and rescales the dock's windows itself, and
/// until the dock is rebuilt it shows its old content at the wrong scale (a
/// smaller dock off centre on a laptop at 125 % after a monitor at 100 %),
/// even when its display and scale end up as before. Set without the app
/// state: Windows also sends these while the dock is moving its windows.
static DISPLAYS_CHANGED: AtomicBool = AtomicBool::new(false);

fn queue_backdrop_refresh(hwnd: HWND) {
    if hwnd.0.is_null() || BACKDROP_PENDING.swap(true, Ordering::Relaxed) {
        return;
    }
    // SAFETY: Only a payload-free notification is queued, never a synchronous
    // call into another app. Both dock HWNDs coalesce onto the main UI window.
    if unsafe { PostMessageW(Some(hwnd), BACKDROP_REFRESH, WPARAM(0), LPARAM(0)) }.is_err() {
        BACKDROP_PENDING.store(false, Ordering::Relaxed);
    }
}

pub(super) unsafe extern "system" fn on_win_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    if object != OBJID_WINDOW.0 {
        return;
    }
    if event == EVENT_SYSTEM_MINIMIZESTART {
        with_app("minimizar", |app| app.on_minimize_start(hwnd.0 as isize));
    } else if event == EVENT_SYSTEM_MINIMIZEEND {
        // Restored from outside the dock (Alt+Tab, the app itself): no shell
        // hook reports it, and a window the dock still thought minimized kept
        // its thumbnail and skipped the genie on its next minimize.
        with_app("restaurar", App::sync);
    } else if event == EVENT_SYSTEM_FOREGROUND {
        rebind_location_hook(hwnd);
        if tracker::is_task_switcher(hwnd) {
            with_app("Alt+Tab", App::task_switcher_opened);
        } else if taskbar::is_hidden(hwnd) && !launcher::opening_hidden_icons() {
            with_app("barra de tareas oculta", App::leave_hidden_taskbar);
        } else if !tracker::is_switch_transient(hwnd) {
            LAST_FRONT.store(hwnd.0 as isize, Ordering::Relaxed);
            with_app("ventana activa", App::on_foreground_changed);
        }
    } else if event == EVENT_OBJECT_LOCATIONCHANGE {
        // Only the foreground top-level window matters. Ignore child controls,
        // carets and background animations, and coalesce resize bursts using
        // the existing full-screen timer, without enumerating apps or polling.
        if child == 0 && hwnd.0 as isize == tracker::foreground_window() {
            unsafe { SetTimer(Some(main_window()), FULLSCREEN_TIMER, SYNC_DELAY_MS, None) };
        }
    } else if event == EVENT_SYSTEM_MOVESIZEEND {
        // A window let go of after a drag, even one that did not move at the
        // end: the same re-check, which keeps its title bar out from under
        // the menu bar (issue #53). One event per drag.
        // SAFETY: A timer on our own window.
        unsafe { SetTimer(Some(main_window()), FULLSCREEN_TIMER, SYNC_DELAY_MS, None) };
    } else if event == EVENT_OBJECT_CLOAKED || event == EVENT_OBJECT_UNCLOAKED {
        // Shows the windows of the virtual desktop in front, as the Windows
        // taskbar does. A desktop switch cloaks many windows at once; the
        // timer turns the burst into one re-read.
        // SAFETY: A timer on our own window.
        unsafe {
            SetTimer(Some(main_window()), SYNC_TIMER, SYNC_DELAY_MS, None);
        }
    }
}

/// Like `with_app`, for callers that need a value back (OLE callbacks).
pub(super) fn with_app_value<T: Default>(
    what: &str,
    action: impl FnOnce(&mut App) -> Result<T>,
) -> T {
    let mut value = T::default();
    with_app(what, |app| {
        value = action(app)?;
        Ok(())
    });
    value
}

pub fn menu_bar_clicked(x: f32, y: f32) {
    with_app_then("barra superior", |app| {
        let Some(window) = app.menubar.as_ref().map(MenuBar::window) else {
            return Ok(None);
        };
        press_menu_bar(app, window, x, y)
    });
}

pub fn menu_bar_right_clicked(x: f32, y: f32) {
    with_app("barra superior", |app| {
        if let Some((index, button)) = app
            .menubar
            .as_ref()
            .and_then(|bar| bar.pinned_tray_at(x, y))
        {
            app.close_tray_menu();
            app.click_pinned_tray(index, button, true, false);
        }
        Ok(())
    });
}

pub fn menu_bar_middle_clicked(x: f32, y: f32) {
    with_app("barra superior", |app| {
        if let Some((index, button)) = app
            .menubar
            .as_ref()
            .and_then(|bar| bar.pinned_tray_at(x, y))
        {
            app.close_tray_menu();
            app.click_pinned_tray(index, button, false, true);
        }
        Ok(())
    });
}

pub fn menu_bar_sync_pinned_tray() {
    with_app("barra superior", |app| {
        app.sync_pinned_tray();
        Ok(())
    });
}

/// A click at `x`, `y` on the menu bar, or its copy on another display, whose
/// window is `window`.
fn press_menu_bar(app: &mut App, window: isize, x: f32, y: f32) -> Result<Option<Outside>> {
    // What is under the pointer on that bar.
    fn on<T>(
        app: &mut App,
        window: isize,
        find: impl FnOnce(&mut MenuBar) -> Option<T>,
    ) -> Option<T> {
        app.menubar
            .as_mut()
            .and_then(|bar| bar.bar_mut(window))
            .and_then(find)
    }
    if let Some(button) = on(app, window, |bar| bar.system_menu_button(x, y)) {
        return app.system_menu(button);
    }
    if let Some(button) = on(app, window, |bar| bar.clipboard_button(x, y)) {
        app.toggle_clipboard_from_menubar(button)?;
        return Ok(None);
    }
    app.close_clipboard();
    // The clock opens Muelle's calendar unless Settings turns it off or
    // names something else for the clock to open.
    let calendar = app.config.calendar && app.config.menu_bar_clock_target.is_none();
    let clock = on(app, window, |bar| bar.clock_button(x, y)).filter(|_| calendar);
    if let Some(button) = clock {
        app.toggle_calendar(button)?;
        return Ok(None);
    }
    // Any other press on the bar closes it.
    app.close_calendar();
    // Turned off in Settings, a button opens Windows' own, below.
    let (tiles, network) = (app.config.control_center, app.config.network_menu);
    let button = on(app, window, |bar| {
        bar.control_center_button(x, y)
            .filter(|_| tiles)
            .map(|button| (button, Opening::Tiles))
            .or_else(|| {
                let button = bar.network_button(x, y).filter(|_| network)?;
                Some((button, Opening::Network))
            })
    });
    if let Some((button, opening)) = button {
        app.close_tray_menu();
        app.toggle_control_center(button, opening)?;
        return Ok(None);
    }
    // Any other press on the bar closes it.
    app.close_control_center();
    // A press that dismissed Windows' own flyout goes to it, below.
    let tray = on(app, window, |bar| bar.tray_button(x, y))
        .filter(|_| !launcher::hidden_icons_were_open());
    if let Some(button) = tray
        && app.toggle_tray_menu(button)?
    {
        return Ok(None);
    }
    app.close_tray_menu();
    if let Some((index, button)) = on(app, window, |bar| bar.pinned_tray_at(x, y)) {
        app.click_pinned_tray(index, button, false, false);
        return Ok(None);
    }
    let gfx = app.gfx.clone();
    let Some(primary) = &mut app.menubar else {
        return Ok(None);
    };
    let outside = primary.with_bar(&gfx, window, |bar| {
        if let Some(anchor) = bar.input_switcher_anchor(x, y) {
            bar.dismiss_island(&gfx)?;
            return Ok(Some(Outside::InputMenu {
                gfx: gfx.clone(),
                anchor,
                look: crate::appearance::menu_bar(),
            }));
        }
        bar.click(&gfx, x, y)?;
        Ok(None)
    })?;
    let pending_clipboard = app
        .menubar
        .as_mut()
        .and_then(MenuBar::take_pending_clipboard);
    if let Some(action) = pending_clipboard {
        match action {
            crate::menubar::PendingClipboardAction::Paste(id) => {
                if let Some(mgr) = &app.clipboard_manager {
                    // MenuBar uses WS_EX_NOACTIVATE, so GetForegroundWindow() is still
                    // the target application the user was working in.
                    let target =
                        unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
                    if let Err(error) = mgr.paste(id, target, app.config.clipboard_auto_paste) {
                        eprintln!("muelle: clipboard paste: {error}");
                    }
                }
            }
            crate::menubar::PendingClipboardAction::OpenFull => {
                app.toggle_clipboard_at_cursor()?;
            }
        }
    }
    Ok(outside.flatten())
}

pub fn control_center_tick() {
    with_app("centro de control", |app| {
        let tick = match &mut app.control_center {
            Some(center) => center.tick(&app.gfx)?,
            None => return Ok(()),
        };
        app.control_center_checked(tick);
        Ok(())
    });
}

pub fn control_center_secondary(point: POINT) {
    with_app("centro de control", |app| match &mut app.control_center {
        Some(center) => center.secondary(&app.gfx, point),
        None => Ok(()),
    });
}

pub fn control_center_press(point: POINT) {
    with_app("centro de control", |app| {
        let outcome = match &mut app.control_center {
            Some(center) => center.press(point)?,
            None => return Ok(()),
        };
        app.follow_control_center(outcome);
        Ok(())
    });
}

pub fn control_center_moved(point: POINT) {
    with_app("centro de control", |app| match &mut app.control_center {
        Some(center) => center.moved(point),
        None => Ok(()),
    });
}

pub fn control_center_release(point: POINT) {
    with_app("centro de control", |app| {
        let outcome = match &mut app.control_center {
            Some(center) => center.release(&app.gfx, point)?,
            None => return Ok(()),
        };
        app.follow_control_center(outcome);
        Ok(())
    });
}

pub fn control_center_scrim(down: bool) {
    with_app("centro de control", |app| match &mut app.control_center {
        Some(center) => center.scrim_clicked(down),
        None => Ok(()),
    });
}

pub fn control_center_changed(message: u32) {
    with_app("centro de control", |app| match &mut app.control_center {
        Some(center) => center.changed(&app.gfx, message),
        None => Ok(()),
    });
}

pub fn tray_menu_tick() {
    with_app("bandeja", |app| {
        let tick = match &mut app.tray_menu {
            Some(menu) => menu.tick(&app.gfx, app.tray_host.as_ref())?,
            None => return Ok(()),
        };
        app.tray_menu_checked(tick);
        Ok(())
    });
}

pub fn tray_menu_input(message: u32, point: POINT) {
    with_app("bandeja", |app| {
        let outcome = match &mut app.tray_menu {
            Some(menu) => menu.input(message, point)?,
            None => return Ok(()),
        };
        app.follow_tray_menu(outcome);
        Ok(())
    });
}

pub fn menu_bar_tray_tick() {
    with_app("bandeja", |app| match &mut app.menubar {
        Some(bar) => bar.follow_windows_tray(&app.gfx),
        None => Ok(()),
    });
}

pub fn calendar_tick() {
    with_app("calendario", |app| {
        let tick = match &mut app.calendar {
            Some(calendar) => calendar.tick(&app.gfx)?,
            None => return Ok(()),
        };
        app.calendar_checked(tick);
        Ok(())
    });
}

pub fn calendar_input(message: u32, point: POINT) {
    with_app_then("calendario", |app| {
        let outcome = match &mut app.calendar {
            Some(calendar) => calendar.input(&app.gfx, message, point)?,
            None => return Ok(None),
        };
        Ok(app.follow_calendar(outcome))
    });
}

pub fn calendar_scrolled(delta: i16) {
    with_app("calendario", |app| match &mut app.calendar {
        Some(calendar) => calendar.scrolled(&app.gfx, delta),
        None => Ok(()),
    });
}

pub fn menu_bar_fold_done() {
    with_app("volumen", |app| match &mut app.menubar {
        Some(bar) => bar.finish_fold(),
        None => Ok(()),
    });
}

/// The pointer or a timer on a copy of the menu bar on another display: the
/// same handling as the primary bar's. Returns whether a scroll was used.
pub fn menu_bar_mirror_event(hwnd: HWND, event: crate::menubar::MirrorEvent) -> bool {
    use crate::menubar::MirrorEvent;
    let mut used = false;
    with_app_then("barra superior en otra pantalla", |app| {
        let menu_open = app.menu_open;
        let gfx = app.gfx.clone();
        let Some(primary) = app.menubar.as_mut() else {
            return Ok(None);
        };
        // A click is handled as on the primary bar, once the gesture is over.
        let mut click = None;
        let mut pinned_click = None;
        primary.with_bar(&gfx, hwnd.0 as isize, |bar| {
            match event {
                MirrorEvent::Press(x, y) => {
                    if !bar.press_progress(&gfx, x, y)? {
                        bar.press_volume(&gfx, x, y)?;
                    }
                }
                MirrorEvent::Release(x, y) => {
                    let seek = bar.release_progress(Some(x));
                    let volume = bar.release_volume(Some(y))?;
                    if seek {
                        bar.progress_tick(&gfx)?;
                    }
                    if !seek && !volume {
                        click = Some((x, y));
                    }
                }
                MirrorEvent::RightClick(x, y) => {
                    if let Some((index, button)) = bar.pinned_tray_at(x, y) {
                        pinned_click = Some((index, button, true, false));
                    }
                }
                MirrorEvent::MiddleClick(x, y) => {
                    if let Some((index, button)) = bar.pinned_tray_at(x, y) {
                        pinned_click = Some((index, button, false, true));
                    }
                }
                MirrorEvent::CaptureLost => {
                    bar.release_progress(None);
                    bar.release_volume(None)?;
                }
                MirrorEvent::PointerMoved(x, y) => bar.pointer_moved(&gfx, x, y)?,
                MirrorEvent::CheckPointer if !menu_open => bar.check_pointer(&gfx)?,
                MirrorEvent::CheckPointer => {}
                MirrorEvent::FinishHide(epoch) => bar.finish_hide(&gfx, epoch)?,
                MirrorEvent::Scroll(point, delta) => used = bar.scroll_at(&gfx, point, delta)?,
                MirrorEvent::VolumeFlush => bar.flush_volume()?,
                MirrorEvent::VolumePopupTimeout => bar.volume_popup_timeout(&gfx)?,
                MirrorEvent::ProgressTick => bar.progress_tick(&gfx)?,
                MirrorEvent::FoldDone => bar.finish_fold()?,
                MirrorEvent::TrayTick => bar.follow_windows_tray(&gfx)?,
                MirrorEvent::AppBarPosChanged => bar.ensure_reserved(),
                MirrorEvent::Dismiss => bar.dismiss_island(&gfx)?,
            }
            Ok(())
        })?;
        if let Some((index, button, right, middle)) = pinned_click {
            app.close_tray_menu();
            app.click_pinned_tray(index, button, right, middle);
            return Ok(None);
        }
        match click {
            Some((x, y)) => press_menu_bar(app, hwnd.0 as isize, x, y),
            None => Ok(None),
        }
    });
    used
}

pub fn menu_bar_slider_press(x: f32, y: f32) {
    with_app("volumen", |app| {
        if let Some(bar) = &mut app.menubar
            && !bar.press_progress(&app.gfx, x, y)?
            && !bar.press_shelf_drag(x, y)
        {
            bar.press_volume(&app.gfx, x, y)?;
        }
        Ok(())
    });
}

pub fn menu_bar_scrolled(point: POINT, delta: i16) -> bool {
    with_app_value("desplazar barra superior", |app| match &mut app.menubar {
        Some(bar) => bar.scroll_at(&app.gfx, point, delta),
        None => Ok(false),
    })
}

pub fn menu_bar_volume_popup_timeout() {
    with_app("ocultar volumen", |app| match &mut app.menubar {
        Some(bar) => bar.volume_popup_timeout(&app.gfx),
        None => Ok(()),
    });
}

pub fn menu_bar_slider_release(point: Option<(f32, f32)>) -> bool {
    with_app_value("control multimedia", |app| match &mut app.menubar {
        Some(bar) => {
            bar.cancel_shelf_drag();
            let seek = bar.release_progress(point.map(|point| point.0));
            let volume = bar.release_volume_at(point)?;
            if seek {
                bar.progress_tick(&app.gfx)?;
            }
            Ok(seek || volume)
        }
        None => Ok(false),
    })
}

pub fn menu_bar_volume_flush() {
    with_app("volumen", |app| match &mut app.menubar {
        Some(bar) => bar.flush_volume(),
        None => Ok(()),
    });
}

pub fn menu_bar_music_key(key: u16, repeated: bool) {
    with_app("teclado multimedia", |app| match &mut app.menubar {
        Some(bar) => bar.music_key(&app.gfx, key, repeated),
        None => Ok(()),
    });
}
pub fn menu_bar_music_focus_lost() {
    with_app("foco multimedia", |app| match &mut app.menubar {
        Some(bar) => bar.music_focus_lost(&app.gfx),
        None => Ok(()),
    });
}

pub fn menu_bar_progress_tick() {
    with_app("progreso multimedia", |app| match &mut app.menubar {
        Some(bar) => bar.progress_tick(&app.gfx),
        None => Ok(()),
    });
}

pub fn menu_bar_visualizer_tick() {
    with_app("visualizador multimedia", |app| match &mut app.menubar {
        Some(bar) => {
            let peak = bar.visualizer_tick()?;
            if let Some(lw) = &app.live_wallpaper {
                lw.set_audio_peak(peak);
            }
            Ok(())
        }
        None => Ok(()),
    });
}

pub fn menu_bar_clipboard_toast_timeout() {
    with_app("toast portapapeles", |app| match &mut app.menubar {
        Some(bar) => bar.clipboard_toast_timeout(&app.gfx),
        None => Ok(()),
    });
}

pub fn menu_bar_focus_timer_tick() {
    with_app("temporizador de enfoque", |app| {
        if let Some(bar) = &mut app.menubar {
            bar.focus_timer_tick(&app.gfx)?;
        }
        Ok(())
    });
}

pub fn menu_bar_timer_app_picked() {
    with_app("seleccionar app temporizador", |app| {
        if let Some(path) = crate::menubar::take_picked_timer_app() {
            app.config.island_timer_app = Some(path.clone());
            let _ = muelle_config::save(&muelle_config::default_path(), &app.config);
            if let Some(bar) = &mut app.menubar {
                bar.apply_picked_timer_app(&app.gfx, path)?;
            }
        }
        Ok(())
    });
}

pub fn menu_bar_monitor_tick() {
    with_app("monitor del sistema", |app| match &mut app.menubar {
        Some(bar) => bar.monitor_tick(&app.gfx),
        None => Ok(()),
    });
}

pub fn menu_bar_media_changed() {
    with_app("reproducción", |app| match &mut app.menubar {
        Some(bar) => {
            bar.media_changed(&app.gfx)?;
            if let Some(lw) = &app.live_wallpaper {
                lw.set_music_accent(bar.track_accent());
            }
            Ok(())
        }
        None => Ok(()),
    });
}

pub fn menu_bar_audio_changed() {
    with_app("audio", |app| match &mut app.menubar {
        Some(bar) => bar.audio_changed(&app.gfx),
        None => Ok(()),
    });
}

pub fn menu_bar_bluetooth_changed() {
    with_app("Bluetooth", |app| match &mut app.menubar {
        Some(bar) => bar.bluetooth_changed(&app.gfx),
        None => Ok(()),
    });
}

pub fn menu_bar_accessories_changed() {
    with_app("accesorios", |app| match &mut app.menubar {
        Some(bar) => bar.accessories_changed(&app.gfx),
        None => Ok(()),
    });
}

pub fn menu_bar_accessories_reset() {
    with_app("reanudar accesorios", |app| match &mut app.menubar {
        Some(bar) => bar.restart_accessories(&app.gfx),
        None => Ok(()),
    });
}

pub fn multi_window_view_tick() {
    with_app("vistas de ventanas", |app| {
        if let Some(view) = &mut app.preview
            && !view.tick()?
        {
            app.close_preview();
            app.render()?;
        }
        Ok(())
    });
}

pub fn multi_window_view_press() {
    with_app("seleccionar ventana", |app| {
        if let Some(view) = &mut app.preview {
            view.press()?;
        }
        Ok(())
    });
}

pub fn multi_window_view_release() {
    with_app_then("abrir ventana", |app| {
        let action = match &mut app.preview {
            Some(view) => view.release()?,
            None => None,
        };
        match action {
            Some(MultiWindowAction::Activate(hwnd)) => {
                app.close_preview();
                // Resolve against the current tracker snapshot: a closed window
                // must never select a different entry by its former index.
                if app.windows.iter().any(|window| window.hwnd == hwnd) {
                    return Ok(app.activating(vec![hwnd]));
                }
            }
            Some(MultiWindowAction::Close(hwnd)) => {
                muelle_shell::tracker::request_close_window(hwnd);
                if let Some(view) = &mut app.preview {
                    let still_open = view.remove_window(&app.gfx, hwnd)?;
                    if !still_open {
                        app.close_preview();
                    }
                }
            }
            None => {}
        }
        Ok(None)
    });
}

pub fn multi_window_view_middle_click() {
    with_app("cerrar ventana por clic central", |app| {
        let target = match &mut app.preview {
            Some(view) => view.middle_click()?,
            None => None,
        };
        if let Some(hwnd) = target {
            muelle_shell::tracker::request_close_window(hwnd);
            if let Some(view) = &mut app.preview {
                let still_open = view.remove_window(&app.gfx, hwnd)?;
                if !still_open {
                    app.close_preview();
                }
            }
        }
        Ok(())
    });
}

pub fn multi_window_view_scroll(previous: bool) {
    with_app("más ventanas", |app| {
        if let Some(view) = &mut app.preview {
            view.scroll(&app.gfx, previous)?;
        }
        Ok(())
    });
}

pub fn multi_window_view_dismiss() {
    with_app("cerrar vistas", |app| {
        app.close_preview();
        app.render()
    });
}

pub fn group_view_tick() {
    with_app("grupo", |app| {
        if let Some(view) = &mut app.group_view
            && !view.tick()?
        {
            app.close_group_view();
        }
        // Capture from a background popup does not guarantee mouse-move
        // delivery once the pointer leaves it. Poll only its active press.
        if let Some(view) = &app.group_view
            && let Some((id, point)) = view.drag_started()?
        {
            app.start_group_drag(id, point)?;
        }
        Ok(())
    });
}

pub fn group_view_press() {
    with_app("grupo", |app| match &mut app.group_view {
        Some(view) => view.press(),
        None => Ok(()),
    });
}

pub fn group_view_moved() {
    with_app("arrastre desde un grupo", App::group_view_moved);
}

pub fn group_view_release() {
    with_app_then("abrir desde un grupo", App::group_view_released);
}

pub fn group_view_menu() {
    with_app_then("menú de un grupo", App::group_view_menu);
}

pub fn group_view_press_lost() {
    with_app("grupo", |app| {
        if let Some(view) = &mut app.group_view {
            view.cancel_press();
        }
        Ok(())
    });
}

pub fn menu_bar_check_pointer() {
    with_app("barra superior", |app| {
        if app.menu_open {
            Ok(())
        } else {
            match &mut app.menubar {
                Some(bar) => bar.check_pointer(&app.gfx),
                None => Ok(()),
            }
        }
    });
}

pub fn menu_bar_finish_hide(completed_epoch: Option<usize>) {
    with_app("ocultar barra superior", |app| match &mut app.menubar {
        Some(bar) => bar.finish_hide(&app.gfx, completed_epoch),
        None => Ok(()),
    });
}

pub fn menu_bar_pointer_moved(x: f32, y: f32) {
    let drag_paths = with_app_value("barra superior", |app| match &mut app.menubar {
        Some(bar) => {
            bar.pointer_moved(&app.gfx, x, y)?;
            Ok(bar.take_ready_shelf_drag(x, y))
        }
        None => Ok(None),
    });
    if let Some(paths) = drag_paths {
        // Run `DoDragDrop` strictly outside `App`'s `RefCell` borrow because OLE
        // pumps a nested modal message loop while dragging.
        let _ = muelle_shell::drag_out::start_file_drag(&paths);
    }
}

pub fn menu_bar_shelf_drag_enter(files: Vec<String>) -> DROPEFFECT {
    with_app_value("estante de archivos", |app| match &mut app.menubar {
        Some(bar) => bar.shelf_drag_enter(&app.gfx, files),
        None => Ok(DROPEFFECT_NONE),
    })
}

pub fn menu_bar_shelf_drag_over() -> DROPEFFECT {
    with_app_value("estante de archivos", |app| match &mut app.menubar {
        Some(bar) => Ok(bar.shelf_drag_over()),
        None => Ok(DROPEFFECT_NONE),
    })
}

pub fn menu_bar_shelf_drag_leave() {
    with_app("estante de archivos", |app| match &mut app.menubar {
        Some(bar) => bar.shelf_drag_leave(&app.gfx),
        None => Ok(()),
    });
}

pub fn menu_bar_shelf_drop() -> DROPEFFECT {
    with_app_value("estante de archivos", |app| match &mut app.menubar {
        Some(bar) => bar.shelf_drop(&app.gfx),
        None => Ok(DROPEFFECT_NONE),
    })
}

pub fn menu_bar_dismiss_island() {
    with_app("barra superior", |app| match &mut app.menubar {
        Some(bar) => bar.dismiss_island(&app.gfx),
        None => Ok(()),
    });
}

/// Redraws the menu bar from what it reads on each draw (input language,
/// clock), without asking the network or audio again.
pub fn menu_bar_refresh() {
    with_app("barra superior", |app| {
        if let Some(bar) = &mut app.menubar {
            bar.refresh(&app.gfx)?;
        }
        app.take_bar_cue();
        Ok(())
    });
}

pub fn menu_bar_registry_changed() {
    with_app("barra superior", |app| match &mut app.menubar {
        Some(bar) => bar.registry_changed(&app.gfx),
        None => Ok(()),
    });
}

pub fn menu_bar_tick() {
    with_app("barra superior", |app| {
        if let Some(bar) = &mut app.menubar {
            bar.tick(&app.gfx)?;
        }
        app.take_bar_cue();
        Ok(())
    });
}

pub fn menu_bar_clock_tick() {
    with_app("reloj barra superior", |app| {
        if let Some(bar) = &mut app.menubar {
            bar.clock_tick(&app.gfx)?;
        }
        app.take_bar_cue();
        Ok(())
    });
}

pub fn menu_bar_appbar_pos_changed() {
    with_app("reserva de barra superior", |app| {
        if let Some(bar) = &mut app.menubar {
            bar.ensure_reserved();
        }
        Ok(())
    });
}

pub fn drag_enter(files: Vec<String>, x: i32, y: i32) -> DROPEFFECT {
    with_app_value("arrastre de archivos", |app| {
        app.on_drag_enter(files, POINT { x, y })
    })
}

pub fn drag_over(x: i32, y: i32) -> DROPEFFECT {
    with_app_value("arrastre de archivos", |app| {
        app.on_drag_over(POINT { x, y })
    })
}

pub fn drag_leave() {
    with_app("arrastre de archivos", App::on_drag_leave);
}

pub fn drop_files(x: i32, y: i32) -> DROPEFFECT {
    with_app_value("soltar archivos", |app| app.on_drop(POINT { x, y }))
}

pub fn widget_press(hwnd: HWND) {
    with_app("widgets", |app| {
        if let Some(widgets) = &mut app.widgets {
            widgets.on_press(hwnd);
        }
        Ok(())
    });
}

pub fn widget_move(hwnd: HWND) {
    with_app("widgets", |app| {
        if let Some(widgets) = &mut app.widgets {
            widgets.on_move(hwnd);
        }
        Ok(())
    });
}

pub fn widget_release(hwnd: HWND, point: POINT) {
    with_app("widgets", |app| {
        if let Some(widgets) = &mut app.widgets {
            widgets.on_release(&app.gfx, hwnd, point)?;
        }
        Ok(())
    });
}

pub fn widget_context_menu(hwnd: HWND) {
    with_app("widgets", |app| {
        if let Some(widgets) = &mut app.widgets {
            widgets.on_context_menu(&app.gfx, hwnd)?;
        }
        app.sync_widget_timer();
        Ok(())
    });
}

pub fn widget_dismiss_overlay() {
    with_app("widgets", |app| {
        if let Some(widgets) = &mut app.widgets {
            widgets.dismiss_overlay();
        }
        app.sync_widget_timer();
        Ok(())
    });
}

/// Harmless unassigned virtual key injected before releasing a lone `Win` tap
/// (or a swallowed `Win+<key>` combo) so Windows does not open its Start Menu.
const VK_MASK: u8 = 0xE8;
const LLKHF_INJECTED: u32 = 0x10;

static HOOK_WIN_D: AtomicBool = AtomicBool::new(false);
static HOOK_GENIE_KEYS: AtomicBool = AtomicBool::new(false);
static HOOK_START_MENU: AtomicBool = AtomicBool::new(false);
static HOOK_FULLSCREEN: AtomicBool = AtomicBool::new(false);
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static HOOK_THREAD_HANDLE: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static WIN_KEY_STATE: Mutex<WinKeyState> = Mutex::new(WinKeyState::new());

pub(super) fn set_keyboard_hook_flags(
    win_d: bool,
    genie_keys: bool,
    start_menu: bool,
    fullscreen: bool,
) {
    HOOK_WIN_D.store(win_d, Ordering::Relaxed);
    HOOK_GENIE_KEYS.store(genie_keys, Ordering::Relaxed);
    HOOK_START_MENU.store(start_menu, Ordering::Relaxed);
    HOOK_FULLSCREEN.store(fullscreen, Ordering::Relaxed);
}

pub(super) fn set_keyboard_hook_fullscreen(fullscreen: bool) {
    HOOK_FULLSCREEN.store(fullscreen, Ordering::Relaxed);
}

pub(super) fn start_keyboard_hook_thread() {
    let Ok(mut guard) = HOOK_THREAD_HANDLE.lock() else {
        return;
    };
    if guard.is_some() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<u32>(1);
    if let Ok(handle) = std::thread::Builder::new()
        .name("soupdock-kb-hook".into())
        .spawn(move || {
            // SAFETY: Standard Win32 thread ID query and `WH_KEYBOARD_LL` loop.
            unsafe {
                let tid = GetCurrentThreadId();
                HOOK_THREAD_ID.store(tid, Ordering::Release);
                let hook =
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), None, 0);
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
        let _ = rx.recv_timeout(std::time::Duration::from_millis(500));
        *guard = Some(handle);
    }
}

pub(super) fn stop_keyboard_hook_thread() {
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
    if let Ok(mut state) = WIN_KEY_STATE.lock() {
        *state = WinKeyState::new();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WinKeyAction {
    Pass,
    Swallow,
    MaskAndPass,
    MaskAndToggleStart,
    TriggerWinD,
    PrepareMinimizeAndPass { skip_if_zoomed: bool },
    UnholdWinAndPass(u8),
}

#[derive(Clone, Copy, Debug)]
struct WinKeyState {
    win_down: bool,
    other_key: bool,
    held: bool,
    held_vk: u8,
    swallowed_combo: bool,
    ctrl: bool,
    alt: bool,
    shift: bool,
}

impl WinKeyState {
    const fn new() -> Self {
        Self {
            win_down: false,
            other_key: false,
            held: false,
            held_vk: 0,
            swallowed_combo: false,
            ctrl: false,
            alt: false,
            shift: false,
        }
    }

    fn is_modifier(vk: u32) -> bool {
        matches!(
            vk as u16,
            x if x == VK_SHIFT.0
                || x == VK_CONTROL.0
                || x == VK_MENU.0
                || x == VK_LSHIFT.0
                || x == VK_RSHIFT.0
                || x == VK_LCONTROL.0
                || x == VK_RCONTROL.0
                || x == VK_LMENU.0
                || x == VK_RMENU.0
        )
    }

    fn track_modifier(&mut self, vk: u32, down: bool, up: bool) {
        let v = vk as u16;
        if v == VK_CONTROL.0 || v == VK_LCONTROL.0 || v == VK_RCONTROL.0 {
            if down {
                self.ctrl = true;
            } else if up {
                self.ctrl = false;
            }
        } else if v == VK_MENU.0 || v == VK_LMENU.0 || v == VK_RMENU.0 {
            if down {
                self.alt = true;
            } else if up {
                self.alt = false;
            }
        } else if v == VK_SHIFT.0 || v == VK_LSHIFT.0 || v == VK_RSHIFT.0 {
            if down {
                self.shift = true;
            } else if up {
                self.shift = false;
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Pure state transition for low-level key events"
    )]
    fn handle(
        &mut self,
        vk: u32,
        down: bool,
        up: bool,
        injected: bool,
        want_win_d: bool,
        want_start_menu: bool,
        fullscreen: bool,
        async_mods: (bool, bool, bool),
        async_win: bool,
    ) -> WinKeyAction {
        let is_win = vk == u32::from(VK_LWIN.0) || vk == u32::from(VK_RWIN.0);
        if injected {
            // Another hook/IME (e.g. UniKey, RustyFiles, PowerToys) may re-inject
            // shortcut keys like `E` or inject a mask key (`0xE8`) after swallowing
            // a `Win+<key>` combo. Our own `VK_MASK` is only sent after `win_down`
            // is cleared on Win-up (or after `other_key` is already set on Win+D),
            // so any non-Win, non-modifier injected key while `win_down` is true
            // disqualifies a lone Win tap.
            if self.win_down && !is_win && !Self::is_modifier(vk) {
                self.other_key = true;
            }
            return WinKeyAction::Pass;
        }
        self.track_modifier(vk, down, up);
        if is_win {
            if down {
                // Start a fresh Win press if Win wasn't down, or if a prior Win
                // key-up was lost (on a fresh physical press `async_win` is false,
                // whereas on Win key-repeat while held `async_win` is true).
                if !self.win_down || (!self.held && !async_win) {
                    self.win_down = true;
                    self.other_key = false;
                    self.swallowed_combo = false;
                    self.ctrl = async_mods.0;
                    self.alt = async_mods.1;
                    self.shift = async_mods.2;
                    self.held_vk = vk as u8;
                    self.held = want_start_menu && fullscreen;
                }
                return if self.held {
                    WinKeyAction::Swallow
                } else {
                    WinKeyAction::Pass
                };
            }
            if up && self.win_down {
                self.win_down = false;
                if self.held {
                    self.held = false;
                    return WinKeyAction::Swallow;
                }
                if !self.other_key {
                    if want_start_menu {
                        return WinKeyAction::MaskAndToggleStart;
                    }
                    return WinKeyAction::Pass;
                }
                if self.swallowed_combo {
                    self.swallowed_combo = false;
                    return WinKeyAction::MaskAndPass;
                }
            }
            return WinKeyAction::Pass;
        }

        if Self::is_modifier(vk) {
            return WinKeyAction::Pass;
        }

        // Any non-Win, non-modifier key event (down or up) while Win is down
        // disqualifies a lone Win tap — even if key-down was swallowed by
        // another hook or `GetAsyncKeyState` lagged on a fast `Win+E`.
        if self.win_down {
            self.other_key = true;
        }

        if !down {
            return WinKeyAction::Pass;
        }

        // Recover if a prior Win key-up was lost (e.g. Win+L lock screen, UAC,
        // or elevated window): never trigger Win+D when the OS reports Win is
        // not held, while keeping `other_key = true` so a subsequent Win repeat
        // or release cannot falsely open Start Menu.
        if self.win_down && !self.held && !async_win {
            return WinKeyAction::Pass;
        }

        if self.win_down {
            let other_mod =
                self.ctrl || self.alt || self.shift || async_mods.0 || async_mods.1 || async_mods.2;
            if want_win_d && vk == u32::from(VK_D.0) && !other_mod && !self.held {
                self.swallowed_combo = true;
                return WinKeyAction::TriggerWinD;
            }
            if !other_mod && !self.held && !fullscreen {
                if vk == u32::from(VK_DOWN.0) {
                    return WinKeyAction::PrepareMinimizeAndPass {
                        skip_if_zoomed: true,
                    };
                }
                if vk == u32::from(VK_M.0) {
                    return WinKeyAction::PrepareMinimizeAndPass {
                        skip_if_zoomed: false,
                    };
                }
            }
            if self.held {
                self.held = false;
                return WinKeyAction::UnholdWinAndPass(self.held_vk);
            }
        }
        WinKeyAction::Pass
    }
}

type CatalogLoadResult = (Vec<apps_catalog::AppCatalogEntry>, Vec<String>);
static START_MENU_CATALOG_RESULT: Mutex<Option<CatalogLoadResult>> = Mutex::new(None);

pub fn on_secondary_dock_input(hwnd: HWND, msg: u32, l: LPARAM) {
    use crate::secondary_dock::SecondaryDockEvent;
    with_app_then("dock secundario", |app| {
        let was_animating = app.is_animating();
        let event = app
            .secondary_docks
            .iter_mut()
            .find(|dock| dock.input_hwnd() == hwnd)
            .and_then(|dock| dock.handle_input(msg, l));
        if !was_animating && app.is_animating() {
            app.last_frame = std::time::Instant::now();
        }
        if msg == WM_LBUTTONUP {
            app.close_preview();
        } else if msg == WM_MOUSEMOVE || msg == WM_MOUSELEAVE {
            app.aim_preview();
        }
        let Some(event) = event else {
            return Ok(None);
        };
        match event {
            SecondaryDockEvent::Click {
                role,
                id,
                screen,
                work_area,
                scale,
                edge,
            } => match role {
                super::Role::Start => {
                    // SAFETY: Read-only keyboard state query.
                    let shift = unsafe {
                        windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(i32::from(
                            VK_SHIFT.0,
                        )) < 0
                    };
                    if app.config.start_menu && !shift {
                        app.toggle_start_menu_on(screen, work_area, edge, scale)?;
                        Ok(None)
                    } else {
                        Ok(Some(Outside::OpenStart))
                    }
                }
                super::Role::App => {
                    let monitor = (app.config.dock_displays
                        == muelle_config::DockDisplays::PerMonitor)
                        .then_some(screen);
                    Ok(app.click_app_on_monitor(id, monitor))
                }
                super::Role::Window => {
                    Ok(super::window_of(&id).and_then(|w| app.activating(vec![w])))
                }
                super::Role::Folder | super::Role::Trash => Ok(Some(Outside::Open(id))),
                super::Role::Clipboard => {
                    app.toggle_clipboard_from_dock(screen, work_area, edge, scale)?;
                    Ok(None)
                }
                super::Role::Shortcuts => app.folder_menu(id),
                super::Role::Group => Ok(None),
            },
        }
    });
}

pub fn on_clipboard_popup_message(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) {
    use crate::clipboard_popup::ClipboardAction;
    with_app("portapapeles", |app| {
        let action = {
            let Some(popup) = &mut app.clipboard_popup else {
                return Ok(());
            };
            if popup.hwnd() != hwnd {
                return Ok(());
            }
            popup.handle_message(&app.gfx, msg, w, l)?
        };
        let Some(action) = action else {
            return Ok(());
        };
        match action {
            ClipboardAction::Close => {
                app.close_clipboard();
            }
            ClipboardAction::DropNow => {
                app.drop_clipboard();
            }
            ClipboardAction::Select { id, target_hwnd } => {
                app.drop_clipboard();
                if let Some(mgr) = &app.clipboard_manager {
                    let target = HWND(target_hwnd as *mut core::ffi::c_void);
                    if let Err(err) = mgr.paste(id, target, app.config.clipboard_auto_paste) {
                        eprintln!("muelle: clipboard paste: {err}");
                    }
                }
            }
            ClipboardAction::TogglePin(id) => {
                if let Some(mgr) = &app.clipboard_manager {
                    mgr.toggle_pin(id);
                }
            }
            ClipboardAction::Delete(id) => {
                if let Some(mgr) = &app.clipboard_manager {
                    mgr.delete(id);
                }
            }
            ClipboardAction::ClearRecent => {
                if let Some(mgr) = &app.clipboard_manager {
                    mgr.clear_recent();
                }
            }
        }
        Ok(())
    });
}

fn monitor_metrics_at(pt: POINT) -> (windows::Win32::Foundation::RECT, f32) {
    use windows::Win32::{
        Foundation::RECT,
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
    };
    // SAFETY: Standard Win32 monitor/DPI queries with initialized structs.
    unsafe {
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let work = if GetMonitorInfoW(mon, &mut info).as_bool() {
            info.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        };
        let (mut dx, mut dy) = (96u32, 96u32);
        let scale = if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0
        {
            dx as f32 / 96.0
        } else {
            1.0
        };
        (work, scale)
    }
}

pub fn on_start_menu_message(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) {
    use crate::start_menu::{StartMenu, StartMenuAction};
    enum PendingPopup {
        App {
            gfx: crate::gfx::Gfx,
            look: crate::appearance::Look,
            items: Vec<crate::menu::MenuItem>,
            entry: apps_catalog::AppCatalogEntry,
            cursor: POINT,
        },
        Power {
            gfx: crate::gfx::Gfx,
            look: crate::appearance::Look,
            items: Vec<crate::menu::MenuItem>,
            cursor: POINT,
        },
    }
    let mut pending_popup: Option<PendingPopup> = None;
    with_app_then("menú inicio", |app| {
        let action = {
            let Some(menu) = &mut app.start_menu else {
                return Ok(None);
            };
            if menu.hwnd() != hwnd {
                return Ok(None);
            }
            menu.handle_message(&app.gfx, msg, w, l)?
        };
        let Some(action) = action else {
            return Ok(None);
        };
        match action {
            StartMenuAction::ShowAppMenu { entry, cursor } => {
                if let Some(menu) = &app.start_menu {
                    pending_popup = Some(PendingPopup::App {
                        gfx: app.gfx.clone(),
                        look: menu.look(),
                        items: menu.app_menu_items(&entry),
                        entry,
                        cursor,
                    });
                }
                Ok(None)
            }
            StartMenuAction::ShowPowerMenu { cursor } => {
                if let Some(menu) = &app.start_menu {
                    pending_popup = Some(PendingPopup::Power {
                        gfx: app.gfx.clone(),
                        look: menu.look(),
                        items: StartMenu::power_menu_items(),
                        cursor,
                    });
                }
                Ok(None)
            }
            other => app.handle_start_menu_action(other),
        }
    });

    if let Some(popup) = pending_popup {
        let resolved = match popup {
            PendingPopup::App {
                gfx,
                look,
                items,
                entry,
                cursor,
            } => {
                let choice = crate::menu::show_below(&gfx, hwnd, &items, cursor, look);
                StartMenu::resolve_app_menu_choice(&entry, choice)
            }
            PendingPopup::Power {
                gfx,
                look,
                items,
                cursor,
            } => {
                let choice = crate::menu::show_below(&gfx, hwnd, &items, cursor, look);
                StartMenu::resolve_power_menu_choice(choice)
            }
        };
        with_app_then("menú inicio", |app| {
            if let Some(menu) = &mut app.start_menu {
                menu.set_menu_open(false);
            }
            if let Some(action) = resolved {
                app.handle_start_menu_action(action)
            } else {
                Ok(None)
            }
        });
    }
}

impl App {
    pub(super) fn toggle_start_menu(&mut self) -> Result<()> {
        let Some(stage) = self.stage.as_ref() else {
            return Ok(());
        };
        let screen = stage.key.screen;
        let work_area = windows::Win32::Foundation::RECT {
            top: screen.top + stage.key.top_inset,
            ..screen
        };
        let edge = stage.key.edge;
        let scale = stage.key.scale;
        self.toggle_start_menu_on(screen, work_area, edge, scale)
    }

    pub(super) fn toggle_start_menu_on(
        &mut self,
        screen: windows::Win32::Foundation::RECT,
        work_area: windows::Win32::Foundation::RECT,
        edge: muelle_core::frame::DockEdge,
        scale: f32,
    ) -> Result<()> {
        if self.start_menu.is_some() {
            self.start_menu = None;
            return Ok(());
        }
        // Kick off background catalog enumeration once if not loaded yet.
        if self.start_menu_catalog.is_empty() && !self.start_menu_catalog_loading {
            self.start_menu_catalog_loading = true;
            let _ = std::thread::Builder::new()
                .name("soupdock-apps-catalog".into())
                .spawn(|| {
                    let mut apps = apps_catalog::enumerate_apps();
                    let win_pinned = apps_catalog::windows_start_pinned();
                    // Add portable / direct `.exe` entries pinned in Windows 11 Start Menu
                    // that are not present in `shell:AppsFolder`.
                    for id in &win_pinned {
                        let exists = apps.iter().any(|e| {
                            e.aumid.eq_ignore_ascii_case(id)
                                || e.exe_path
                                    .as_deref()
                                    .is_some_and(|p| p.eq_ignore_ascii_case(id))
                        });
                        if !exists && id.to_ascii_lowercase().ends_with(".exe") {
                            let path = std::path::Path::new(id);
                            if path.exists()
                                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                            {
                                apps.push(apps_catalog::AppCatalogEntry {
                                    name: stem.to_owned(),
                                    aumid: id.clone(),
                                    target: id.clone(),
                                    exe_path: Some(id.clone()),
                                });
                            }
                        }
                    }
                    if let Ok(mut slot) = START_MENU_CATALOG_RESULT.lock() {
                        *slot = Some((apps, win_pinned));
                    }
                    // SAFETY: Posts notification to the dock's message window.
                    unsafe {
                        let _ = PostMessageW(
                            Some(main_window()),
                            START_MENU_CATALOG_READY,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                });
        }
        let look = self
            .stage
            .as_ref()
            .map_or_else(crate::appearance::current, |s| s.key.look);
        let dock_thickness = ((self.config.icon_size as f32 + 28.0) * scale).round() as i32;
        let menu = crate::start_menu::StartMenu::open(
            &self.gfx,
            look,
            screen,
            work_area,
            edge,
            dock_thickness,
            scale,
            self.start_menu_catalog.clone(),
            self.config.start_menu_pinned.clone(),
            self.start_menu_win_pinned.clone(),
            self.config.pinned.clone(),
        )?;
        self.start_menu = Some(menu);
        Ok(())
    }

    fn on_start_menu_catalog_ready(&mut self) -> Result<()> {
        self.start_menu_catalog_loading = false;
        let loaded = START_MENU_CATALOG_RESULT
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some((catalog, win_pinned)) = loaded {
            self.start_menu_catalog = catalog.clone();
            self.start_menu_win_pinned = win_pinned.clone();
            if let Some(menu) = &mut self.start_menu {
                menu.set_catalog(&self.gfx, catalog, win_pinned)?;
            }
        }
        Ok(())
    }

    pub(super) fn sync_clipboard_service(&mut self) {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            HOT_KEY_MODIFIERS, RegisterHotKey, UnregisterHotKey,
        };
        // SAFETY: Always unregister any prior hotkey before applying new settings.
        unsafe {
            let _ = UnregisterHotKey(Some(self.input), CLIPBOARD_HOTKEY_ID);
        }
        if !self.config.clipboard {
            self.clipboard_popup = None;
            self.clipboard_manager = None;
            return;
        }
        if let Some(mgr) = &self.clipboard_manager {
            mgr.set_max_recent(self.config.clipboard_max_items as usize);
        } else {
            match muelle_shell::clipboard::ClipboardManager::start(
                self.config.clipboard_max_items as usize,
                self.input,
                CLIPBOARD_UPDATED,
            ) {
                Ok(mgr) => self.clipboard_manager = Some(mgr),
                Err(error) => eprintln!("muelle: clipboard: {error}"),
            }
        }
        if let (Some(bar), Some(mgr)) = (&mut self.menubar, &self.clipboard_manager) {
            let _ = bar.set_clipboard_entries(&self.gfx, mgr.entries(), false);
        }
        if let Some(hotkey) = self.config.clipboard_shortcut() {
            // SAFETY: Registers global shortcut on our dock input HWND.
            unsafe {
                if let Err(error) = RegisterHotKey(
                    Some(self.input),
                    CLIPBOARD_HOTKEY_ID,
                    HOT_KEY_MODIFIERS(hotkey.modifiers),
                    hotkey.key,
                ) {
                    eprintln!(
                        "muelle: clipboard hotkey `{}`: {error}",
                        self.config.clipboard_hotkey
                    );
                }
            }
        }
    }

    fn on_clipboard_updated(&mut self) -> Result<()> {
        if let Some(mgr) = &self.clipboard_manager {
            let entries = mgr.entries();
            if let Some(popup) = &mut self.clipboard_popup {
                popup.update_entries(&self.gfx, entries.clone())?;
            }
            if let Some(bar) = &mut self.menubar {
                bar.set_clipboard_entries(&self.gfx, entries, true)?;
            }
        }
        Ok(())
    }

    pub(super) fn close_clipboard(&mut self) {
        let Some(popup) = &mut self.clipboard_popup else {
            return;
        };
        if popup.is_closing() {
            return;
        }
        match popup.begin_close() {
            Ok(true) => self.release_clipboard_button(),
            Ok(false) => self.drop_clipboard(),
            Err(error) => {
                eprintln!("muelle: clipboard close: {error:#}");
                self.drop_clipboard();
            }
        }
    }

    pub(super) fn drop_clipboard(&mut self) {
        if self.clipboard_popup.take().is_some() {
            self.release_clipboard_button();
        }
    }

    fn release_clipboard_button(&mut self) {
        if let Some(bar) = &mut self.menubar
            && let Err(error) = bar.each_bar(|bar| bar.set_clipboard(&self.gfx, false))
        {
            eprintln!("muelle: clipboard button: {error:#}");
        }
    }

    fn toggle_clipboard_at_cursor(&mut self) -> Result<()> {
        if self
            .clipboard_popup
            .as_ref()
            .is_some_and(|popup| !popup.is_closing())
        {
            self.close_clipboard();
            return Ok(());
        }
        let mut pt = POINT::default();
        // SAFETY: Standard Win32 cursor query.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt);
        }
        let (work_area, scale) = monitor_metrics_at(pt);
        self.open_clipboard_popup(
            crate::clipboard_popup::ClipboardAnchor::Cursor {
                x: pt.x,
                y: pt.y,
                work_area,
            },
            scale,
            None,
        )
    }

    fn toggle_clipboard_from_menubar(
        &mut self,
        button: windows::Win32::Foundation::RECT,
    ) -> Result<()> {
        if self
            .clipboard_popup
            .as_ref()
            .is_some_and(|popup| !popup.is_closing())
        {
            self.close_clipboard();
            return Ok(());
        }
        let pt = POINT {
            x: (button.left + button.right) / 2,
            y: button.bottom,
        };
        let (work_area, scale) = monitor_metrics_at(pt);
        self.open_clipboard_popup(
            crate::clipboard_popup::ClipboardAnchor::MenuBar { button, work_area },
            scale,
            Some(button),
        )
    }

    pub(super) fn toggle_clipboard_from_primary_dock(&mut self) -> Result<()> {
        let Some(stage) = self.stage.as_ref() else {
            return Ok(());
        };
        let screen = stage.key.screen;
        let work_area = windows::Win32::Foundation::RECT {
            top: screen.top + stage.key.top_inset,
            ..screen
        };
        let edge = stage.key.edge;
        let scale = stage.key.scale;
        self.toggle_clipboard_from_dock(screen, work_area, edge, scale)
    }

    fn toggle_clipboard_from_dock(
        &mut self,
        screen: windows::Win32::Foundation::RECT,
        work_area: windows::Win32::Foundation::RECT,
        edge: muelle_core::frame::DockEdge,
        scale: f32,
    ) -> Result<()> {
        if self
            .clipboard_popup
            .as_ref()
            .is_some_and(|popup| !popup.is_closing())
        {
            self.close_clipboard();
            return Ok(());
        }
        let mut pt = POINT::default();
        // SAFETY: Standard Win32 cursor query for anchoring above the clicked Dock icon.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt);
        }
        let dock_thickness_px = ((self.config.icon_size as f32 + 28.0) * scale).round() as i32;
        self.open_clipboard_popup(
            crate::clipboard_popup::ClipboardAnchor::Dock {
                screen,
                work_area,
                edge,
                dock_thickness_px,
                anchor_x: pt.x,
                anchor_y: pt.y,
            },
            scale,
            None,
        )
    }

    fn open_clipboard_popup(
        &mut self,
        anchor: crate::clipboard_popup::ClipboardAnchor,
        scale: f32,
        menubar_button: Option<windows::Win32::Foundation::RECT>,
    ) -> Result<()> {
        if !self.config.clipboard {
            return Ok(());
        }
        self.drop_clipboard();
        self.close_calendar();
        self.close_control_center();
        self.close_tray_menu();
        self.close_preview();
        self.close_group_view();
        if let Some(bar) = &mut self.menubar {
            bar.dismiss_panels(&self.gfx)?;
        }
        let Some(mgr) = &self.clipboard_manager else {
            return Ok(());
        };
        // Capture current foreground window BEFORE our popup takes focus, so we can paste back into it.
        // SAFETY: Read-only foreground window query.
        let target_hwnd = unsafe {
            let fg = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
            if fg == self.visual || fg == self.input {
                HWND(std::ptr::null_mut())
            } else {
                fg
            }
        };
        let look = if menubar_button.is_some() {
            crate::appearance::menu_bar()
        } else {
            self.stage
                .as_ref()
                .map_or_else(crate::appearance::menu_bar, |s| s.key.look)
        };
        let popup = crate::clipboard_popup::ClipboardPopup::open(
            &self.gfx,
            look,
            scale,
            anchor,
            mgr.entries(),
            target_hwnd,
        )?;
        self.clipboard_popup = Some(popup);
        if let (Some(button), Some(bar)) = (menubar_button, &mut self.menubar) {
            bar.bar_at(button).set_clipboard(&self.gfx, true)?;
        }
        Ok(())
    }

    fn handle_start_menu_action(
        &mut self,
        action: crate::start_menu::StartMenuAction,
    ) -> Result<Option<Outside>> {
        use crate::start_menu::StartMenuAction;
        match action {
            StartMenuAction::Close => {
                self.start_menu = None;
                Ok(None)
            }
            StartMenuAction::Launch(target) => {
                self.start_menu = None;
                Ok(Some(Outside::Open(target)))
            }
            StartMenuAction::LaunchAdmin(target) => {
                self.start_menu = None;
                Ok(Some(Outside::OpenAsAdmin(target)))
            }
            StartMenuAction::Reveal(path) => {
                self.start_menu = None;
                Ok(Some(Outside::Reveal(path)))
            }
            StartMenuAction::TogglePin(aumid) => {
                if self.config.start_menu_pinned.is_empty()
                    && let Some(menu) = &self.start_menu
                {
                    self.config.start_menu_pinned = menu.effective_pinned_aumids();
                }
                if let Some(pos) = self
                    .config
                    .start_menu_pinned
                    .iter()
                    .position(|p| p.eq_ignore_ascii_case(&aumid))
                {
                    self.config.start_menu_pinned.remove(pos);
                } else {
                    self.config.start_menu_pinned.push(aumid);
                }
                super::preferences::save_settings(&self.roster, &self.config);
                if let Some(menu) = &mut self.start_menu {
                    menu.set_pinned(&self.gfx, self.config.start_menu_pinned.clone())?;
                }
                Ok(None)
            }
            StartMenuAction::OpenSettings => {
                self.start_menu = None;
                Ok(Some(Outside::OpenSettings))
            }
            StartMenuAction::Lock => {
                self.start_menu = None;
                let _ = muelle_shell::session::lock();
                Ok(None)
            }
            StartMenuAction::Sleep => {
                self.start_menu = None;
                let _ = muelle_shell::session::sleep();
                Ok(None)
            }
            StartMenuAction::SignOut => {
                self.start_menu = None;
                let _ = muelle_shell::session::sign_out();
                Ok(None)
            }
            StartMenuAction::Restart => {
                self.start_menu = None;
                let _ = muelle_shell::session::restart();
                Ok(None)
            }
            StartMenuAction::ShutDown => {
                self.start_menu = None;
                let _ = muelle_shell::session::shut_down();
                Ok(None)
            }
            StartMenuAction::ShowAppMenu { .. } | StartMenuAction::ShowPowerMenu { .. } => Ok(None),
        }
    }
}

/// Low-level keyboard hook running on a dedicated lightweight thread when
/// either `win_d_genie` or `start_menu` is enabled.
pub(super) unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    if code >= 0 && l.0 != 0 {
        let msg = w.0 as u32;
        let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        if down || up {
            // SAFETY: `l` points to a valid `KBDLLHOOKSTRUCT` during `WH_KEYBOARD_LL`.
            let kb = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
            let injected = (kb.flags.0 & LLKHF_INJECTED) != 0;
            let want_win_d = HOOK_WIN_D.load(Ordering::Relaxed);
            let want_start_menu = HOOK_START_MENU.load(Ordering::Relaxed);
            let is_win_down =
                down && (kb.vkCode == u32::from(VK_LWIN.0) || kb.vkCode == u32::from(VK_RWIN.0));
            let fullscreen = if is_win_down && want_start_menu {
                HOOK_FULLSCREEN.load(Ordering::Relaxed)
                    || apps_catalog::is_fullscreen_notification_state()
            } else {
                HOOK_FULLSCREEN.load(Ordering::Relaxed)
            };
            // SAFETY: Read-only modifier key queries.
            let (async_mods, async_win) = unsafe {
                (
                    (
                        GetAsyncKeyState(i32::from(VK_CONTROL.0)) < 0,
                        GetAsyncKeyState(i32::from(VK_MENU.0)) < 0,
                        GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0,
                    ),
                    GetAsyncKeyState(i32::from(VK_LWIN.0)) < 0
                        || GetAsyncKeyState(i32::from(VK_RWIN.0)) < 0,
                )
            };
            let action = WIN_KEY_STATE
                .lock()
                .map(|mut state| {
                    state.handle(
                        kb.vkCode,
                        down,
                        up,
                        injected,
                        want_win_d,
                        want_start_menu,
                        fullscreen,
                        async_mods,
                        async_win,
                    )
                })
                .unwrap_or(WinKeyAction::Pass);
            match action {
                WinKeyAction::Pass => {}
                WinKeyAction::Swallow => return LRESULT(1),
                WinKeyAction::MaskAndPass => {
                    // Atomically inject VK_MASK down/up strictly BEFORE releasing Win,
                    // and swallow the physical Win-up so win32k can never race and
                    // open the native Start Menu.
                    send_masked_win_up(kb.vkCode as u16);
                    return LRESULT(1);
                }
                WinKeyAction::MaskAndToggleStart => {
                    send_masked_win_up(kb.vkCode as u16);
                    // SAFETY: Notifies our dock UI thread to toggle the custom Start Menu.
                    unsafe {
                        let _ = PostMessageW(
                            Some(main_window()),
                            START_MENU_TOGGLE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                    return LRESULT(1);
                }
                WinKeyAction::TriggerWinD => {
                    // SAFETY: Suppress Start Menu on Win release and notify UI thread.
                    unsafe {
                        keybd_event(VK_MASK, 0, KEYBD_EVENT_FLAGS(0), 0);
                        keybd_event(VK_MASK, 0, KEYEVENTF_KEYUP, 0);
                        let _ =
                            PostMessageW(Some(main_window()), WIN_D_PRESSED, WPARAM(0), LPARAM(0));
                    }
                    return LRESULT(1);
                }
                WinKeyAction::PrepareMinimizeAndPass { skip_if_zoomed } => {
                    if HOOK_GENIE_KEYS.load(Ordering::Relaxed)
                        && !HOOK_FULLSCREEN.load(Ordering::Relaxed)
                        && let Some(&prepare_msg) = PREPARE_MINIMIZE.get()
                    {
                        let fg = tracker::foreground_window();
                        if fg != 0 {
                            let hwnd = HWND(fg as *mut _);
                            // SAFETY: Read-only window state query + bounded sync notify to our dock.
                            let should_prepare = unsafe {
                                IsWindowVisible(hwnd).as_bool()
                                    && !IsIconic(hwnd).as_bool()
                                    && (!skip_if_zoomed || !IsZoomed(hwnd).as_bool())
                            };
                            if should_prepare {
                                let mut result = 0usize;
                                // SAFETY: Bounded synchronous notification to our own dock window.
                                unsafe {
                                    let _ = SendMessageTimeoutW(
                                        main_window(),
                                        prepare_msg,
                                        WPARAM(fg as usize),
                                        LPARAM(0),
                                        SMTO_ABORTIFHUNG | SMTO_NORMAL,
                                        120,
                                        Some(&mut result),
                                    );
                                }
                            }
                        }
                    }
                }
                WinKeyAction::UnholdWinAndPass(vk) => {
                    // SAFETY: Re-emit the held Win key so a Win+<key> shortcut in fullscreen works.
                    unsafe {
                        keybd_event(vk, 0, KEYBD_EVENT_FLAGS(0), 0);
                    }
                }
            }
        }
    }
    // SAFETY: Standard forwarding to the next hook in the chain.
    unsafe { CallNextHookEx(None, code, w, l) }
}

/// Atomically emits `[VK_MASK down, VK_MASK up, win_vk up]` via a single
/// `SendInput` batch so `win32k` is guaranteed to see the mask key strictly
/// before `Win` key-up (eliminating the race where Windows pops up its native
/// Start Menu).
fn send_masked_win_up(win_vk: u16) {
    let key_input = |vk: u16, flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let inputs = [
        key_input(u16::from(VK_MASK), KEYBD_EVENT_FLAGS(0)),
        key_input(u16::from(VK_MASK), KEYEVENTF_KEYUP),
        key_input(win_vk, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP),
    ];
    // SAFETY: `inputs` is a valid stack array of `INPUT` structs.
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

pub(super) unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    match msg {
        BACKDROP_REFRESH => {
            BACKDROP_PENDING.store(false, Ordering::Relaxed);
            with_app("cristal del fondo de pantalla", App::refresh_backdrops);
        }
        HEALTH_CHECK => with_app("estado del dispositivo gráfico", |app| {
            app.gfx.check_device()?;
            app.repair_taskbar_if_needed()
        }),
        WM_MOUSEACTIVATE => {
            let mouse = ((l.0 >> 16) & 0xFFFF) as u32;
            let activate = matches!(mouse, WM_LBUTTONDOWN | WM_MBUTTONDOWN)
                && with_app_value("activación por clic", |app| {
                    Ok(hwnd == app.input && app.activate_for_pointer())
                });
            // This is Windows' actual pointer activation negotiation. Preserve
            // the button message so the same click also opens the chosen app.
            return LRESULT(if activate { MA_ACTIVATE } else { MA_NOACTIVATE } as isize);
        }
        ASSETS_READY => {
            // SAFETY: Coalesce background results on this UI window.
            unsafe { SetTimer(Some(hwnd), ASSETS_TIMER, ASSETS_DELAY_MS, None) };
        }
        WM_TIMER if w.0 == ASSETS_TIMER => {
            // SAFETY: This UI thread owns the one-shot timer.
            unsafe {
                let _ = KillTimer(Some(hwnd), ASSETS_TIMER);
            }
            with_app("iconos del shell", App::assets_ready);
        }
        WM_MOUSEMOVE => with_app("movimiento del ratón", App::on_mouse_move),
        WM_MOUSELEAVE => with_app("salida del ratón", App::on_tracked_mouse_leave),
        DOCK_MOVED => with_app("cambio de pantalla", |app| {
            app.set_moving(false);
            Ok(())
        }),
        VIDEO_CHANGED => with_app("vídeo en reproducción", App::on_video_changed),
        WM_LBUTTONDOWN => with_app("pulsación", App::on_press),
        WM_LBUTTONUP => with_app_then("clic", App::on_release),
        WM_MBUTTONUP => with_app_then("clic central", App::on_middle_click),
        WM_CAPTURECHANGED => {
            // SAFETY: Posting a message to our own window.
            unsafe {
                let _ = PostMessageW(Some(hwnd), DRAG_CANCELLED, WPARAM(0), LPARAM(0));
            }
        }
        DRAG_CANCELLED => {
            // ReleaseCapture posts this too. A newer press may already
            // own capture by the time the deferred cancellation runs.
            if unsafe { GetCapture() } != hwnd {
                with_app("arrastre", App::cancel_drag);
            }
        }
        WM_TIMER if w.0 == DRAG_TIMER => with_app_then("arrastre", App::poll_drag),
        DROP_RUN => with_app_then("soltar archivos", |app| Ok(app.pending_drop.take())),
        WM_RBUTTONUP => with_app_then("menú", App::on_right_click),
        BIN_STATE => with_app("papelera", |app| app.set_bin_full(w.0 != 0)),
        TASKBAR_PREFS_CHANGED => {
            with_app("preferencias de badges", App::taskbar_preferences_changed)
        }
        BIN_CHANGED => {
            // SAFETY: `hwnd` is this live window on its owning UI thread.
            unsafe { SetTimer(Some(hwnd), BIN_TIMER, BIN_DELAY_MS, None) };
        }
        WM_SETTINGCHANGE if w.0 == SPI_SETWORKAREA => {}
        WM_SETTINGCHANGE if w.0 == SPI_SETDESKWALLPAPER.0 as usize => {
            // FindWindow can return either dock HWND. Both must accept Settings'
            // notification; broadcast duplicates share one queued brush update.
            queue_backdrop_refresh(main_window());
            with_app("fondo animado tras cambio de fondo", |app| {
                if let Some(lw) = &app.live_wallpaper {
                    lw.on_desktop_refresh();
                }
                Ok(())
            });
        }
        WM_DWMCOLORIZATIONCOLORCHANGED | WM_THEMECHANGED => {
            queue_backdrop_refresh(main_window());
            if hwnd == main_window() {
                // Rebind the host sample now without discarding geometry or
                // closing previews. A real light/glass change is still picked
                // up by the normal scene keys when Windows finishes settling.
                // SAFETY: This is our live main UI window.
                unsafe {
                    SetTimer(Some(hwnd), REFRESH_TIMER, REFRESH_DELAY_MS, None);
                }
            }
        }
        WM_SETTINGCHANGE | WM_DISPLAYCHANGE | WM_DPICHANGED => {
            with_app("entorno del popup del clima", |app| {
                app.weather_environment_changed(matches!(msg, WM_DISPLAYCHANGE | WM_DPICHANGED));
                Ok(())
            });
            if matches!(msg, WM_DISPLAYCHANGE | WM_DPICHANGED) {
                DISPLAYS_CHANGED.store(true, Ordering::Relaxed);
                with_app("pantalla de la mascota", |app| {
                    app.stop_mascot();
                    if msg == WM_DISPLAYCHANGE
                        && let Some(lw) = &app.live_wallpaper
                    {
                        lw.on_display_change();
                    }
                    Ok(())
                });
            }
            if msg == WM_DPICHANGED {
                // Windows rescaled a dock window: rebuild now rather than
                // show it at the wrong scale while the displays settle. When
                // the dock itself is moving its windows, the app is busy and
                // this is skipped: its new stage already has the right scale.
                with_app("escala de pantalla", |app| {
                    DISPLAYS_CHANGED.store(false, Ordering::Relaxed);
                    app.rebuild()
                });
            }
            // SAFETY: `hwnd` is our window; scheduling the same timer resets it.
            unsafe {
                SetTimer(Some(hwnd), REFRESH_TIMER, REFRESH_DELAY_MS, None);
                if msg == WM_DISPLAYCHANGE && hwnd == main_window() {
                    // Let Explorer settle and create any new secondary taskbars.
                    SetTimer(Some(hwnd), TASKBAR_TIMER, TASKBAR_DELAY_MS, None);
                }
            }
        }
        // On battery or charging, or energy saver turned on or off: glass may
        // have to become solid, or the other way round.
        WM_POWERBROADCAST if w.0 == PBT_APMPOWERSTATUSCHANGE || w.0 == PBT_POWERSETTINGCHANGE => {
            if w.0 == PBT_POWERSETTINGCHANGE {
                // SAFETY: Windows owns the setting payload for this message.
                unsafe {
                    power::power_setting_changed(l);
                }
            }
            // SAFETY: `hwnd` is our window; scheduling the same timer resets it.
            unsafe { SetTimer(Some(hwnd), REFRESH_TIMER, REFRESH_DELAY_MS, None) };
        }
        WM_TIMER if w.0 == BIN_TIMER => {
            // SAFETY: `hwnd` is this live window on its owning UI thread.
            unsafe {
                let _ = KillTimer(Some(hwnd), w.0);
            }
            query_bin_in_background();
        }
        PINS_CHANGED => {
            with_app("apps fijadas", |app| {
                if let Some(watch) = &mut app.pin_watch {
                    watch.arm();
                }
                Ok(())
            });
            // SAFETY: `hwnd` is our window; scheduling the same timer resets it.
            unsafe { SetTimer(Some(hwnd), PINS_TIMER, PINS_DELAY_MS, None) };
        }
        WM_TIMER if w.0 == PINS_TIMER => {
            // SAFETY: `hwnd` is this live window on its owning UI thread.
            unsafe {
                let _ = KillTimer(Some(hwnd), w.0);
            }
            with_app("apps fijadas", App::sync_taskbar_pins);
        }
        WM_TIMER if w.0 == UPDATE_TIMER => {
            with_app("actualización", |app| {
                app.update_now();
                Ok(())
            });
        }
        WM_TIMER if w.0 == SWITCHER_TIMER => {
            with_app("Alt+Tab", App::check_task_switcher);
        }
        WM_TIMER if w.0 == FULLSCREEN_TIMER => {
            // SAFETY: `hwnd` is this live window on its owning UI thread; always
            // cancel on the exact HWND that fired (`self.visual` or `self.input`).
            // `update_fullscreen()` re-arms the 3s recheck on `self.input` if needed.
            unsafe {
                let _ = KillTimer(Some(hwnd), FULLSCREEN_TIMER);
            }
            with_app("pantalla completa", |app| {
                app.update_fullscreen()?;
                if app.config.dock_displays == muelle_config::DockDisplays::PerMonitor {
                    app.sync()?;
                }
                Ok(())
            });
        }
        WM_TIMER if w.0 == SPRING_TIMER => {
            with_app_then("arrastre sobre una app", App::spring_open);
        }
        WM_TIMER if w.0 == MASCOT_TIMER => with_app("mascota", App::mascot_tick),
        super::weather::READY => with_app("datos del clima", App::weather_ready),
        super::weather::NETWORK => with_app("red del clima", App::weather_network),
        super::weather::POPUP_EVENT => with_app_then("popup del clima", |app| {
            app.weather_popup_event(HWND(w.0 as *mut _), l.0)
        }),
        super::weather::EVENT => with_app_then("tarjeta del clima", |app| {
            app.weather_event(HWND(l.0 as *mut _), w.0)
        }),
        WM_TIMER if w.0 == super::weather::TIMER => {
            with_app("actualización del clima", App::weather_tick)
        }
        WM_TIMER if w.0 == super::COMPANION_TIMER => {
            with_app("mascota en reposo", App::companion_tick)
        }
        WM_TIMER if w.0 == WIDGET_TICK_TIMER => {
            with_app("widgets", |app| {
                if let Some(widgets) = &mut app.widgets {
                    widgets.tick(&app.gfx)?;
                }
                app.sync_widget_timer();
                Ok(())
            });
        }
        WM_HOTKEY if w.0 == WIDGET_HOTKEY_ID as usize => {
            with_app("overlay de widgets", |app| {
                if let Some(widgets) = &mut app.widgets {
                    widgets.toggle_overlay();
                }
                app.sync_widget_timer();
                Ok(())
            });
        }
        WM_HOTKEY if w.0 == CLIPBOARD_HOTKEY_ID as usize => {
            with_app("portapapeles", App::toggle_clipboard_at_cursor);
        }
        CLIPBOARD_UPDATED => {
            with_app("portapapeles", App::on_clipboard_updated);
        }
        WIDGET_MEDIA_CHANGED => {
            with_app("medios de widgets", |app| {
                if let Some(widgets) = &mut app.widgets {
                    widgets.on_media_changed(&app.gfx)?;
                }
                Ok(())
            });
        }
        WIN_D_PRESSED => with_app_then("Win+D", App::on_win_d),
        START_MENU_TOGGLE => with_app("menú inicio", App::toggle_start_menu),
        START_MENU_CATALOG_READY => with_app("catálogo inicio", App::on_start_menu_catalog_ready),
        WM_TIMER if w.0 == WELCOME_TIMER => with_app("bienvenida", App::welcome),
        WM_TIMER if w.0 == BREAK_TIMER => with_app("descanso", App::break_tick),
        // Unlocked: maybe the first time today (see `App::welcome`).
        WM_WTSSESSION_CHANGE if w.0 == WTS_SESSION_LOCK as usize => {
            if let Ok(mut state) = WIN_KEY_STATE.lock() {
                *state = WinKeyState::new();
            }
            with_app("pausar mascota", |app| {
                app.companion_locked(true);
                app.weather_locked(true);
                Ok(())
            });
        }
        WM_WTSSESSION_CHANGE if w.0 == WTS_SESSION_UNLOCK as usize => {
            if let Ok(mut state) = WIN_KEY_STATE.lock() {
                *state = WinKeyState::new();
            }
            with_app("desbloqueo", |app| {
                app.taskbar_attempts = 0;
                app.repair_taskbar_if_needed()?;
                if let Some(bar) = &mut app.menubar {
                    bar.re_reserve();
                }
                if let Some(lw) = &app.live_wallpaper {
                    lw.on_desktop_refresh();
                }
                app.companion_locked(false);
                app.weather_locked(false);
                app.weather_resumed()?;
                app.arm_welcome();
                Ok(())
            });
        }
        edge_watch::CHANGED => with_app("borde de pantalla", App::edge_changed),
        WM_TIMER if w.0 == EDGE_TIMER => with_app("mostrar al llegar al borde", App::edge_rested),
        WM_TIMER if w.0 == PREVIEW_TIMER => with_app("selector de ventanas", App::preview_tick),
        WM_TIMER if w.0 == LEAVE_TIMER => {
            // SAFETY: `hwnd` is this live window on its owning UI thread.
            unsafe {
                let _ = KillTimer(Some(hwnd), w.0);
            }
            with_app("salida del ratón", App::recheck_leave);
        }
        WM_TIMER if w.0 == HIDE_TIMER => {
            // SAFETY: Same as above.
            unsafe {
                let _ = KillTimer(Some(hwnd), w.0);
            }
            with_app("ocultación", App::hide_if_unused);
        }
        WM_TIMER if w.0 == TRIM_TIMER => {
            // SAFETY: `hwnd` is this live window on its owning UI thread.
            unsafe {
                let _ = KillTimer(Some(hwnd), w.0);
            }
            with_app("recorte de memoria", |app| {
                app.trim_if_idle();
                Ok(())
            });
        }
        WM_TIMER if [REFRESH_TIMER, SYNC_TIMER, TASKBAR_TIMER].contains(&w.0) => {
            // SAFETY: `hwnd` is this live window on its owning UI thread.
            unsafe {
                let _ = KillTimer(Some(hwnd), w.0);
            }
            match w.0 {
                REFRESH_TIMER => with_app("recomposición del dock", |app| {
                    app.apply_edge_settings();
                    app.sync_menu_bar_displays();
                    if DISPLAYS_CHANGED.swap(false, Ordering::Relaxed) {
                        app.rebuild()?;
                    } else {
                        app.refresh()?;
                    }
                    if let Some(bar) = &mut app.menubar {
                        bar.re_reserve();
                    }
                    app.update_fullscreen()?;
                    app.power_moment();
                    Ok(())
                }),
                SYNC_TIMER => with_app("lectura de ventanas", App::sync),
                _ => with_app("ocultar la barra de Windows", |app| {
                    app.request_taskbar(true)
                }),
            }
        }
        APPBAR_CALLBACK => with_app("aviso de AppBar", |app| app.on_appbar_notice(w.0)),
        // Once the taskbar is set to auto-hide, the dock strip moves to the
        // screen edge, so reserve and reposition it again.
        TASKBAR_TAKEN => with_app("reserva de espacio", |app| {
            app.taskbar_taken(w.0 != 0, l.0 != 0)
        }),
        0x001E => with_app("horario del clima", App::weather_resumed), // WM_TIMECHANGE
        WM_POWERBROADCAST if w.0 == 4 => {
            // PBT_APMSUSPEND
            with_app("suspender clima", |app| {
                app.weather_suspended(true);
                Ok(())
            });
        }
        WM_POWERBROADCAST if w.0 == PBT_APMRESUMEAUTOMATIC => {
            with_app("reanudar reserva de espacio", |app| {
                app.taskbar_attempts = 0;
                if let Some(bar) = &mut app.menubar {
                    bar.re_reserve();
                }
                if let Some(lw) = &app.live_wallpaper {
                    lw.on_desktop_refresh();
                }
                app.weather_suspended(false);
                app.weather_resumed()?;
                // Asleep was a pause; awake may be the first time today.
                app.suspend_companion();
                app.sync_companion();
                app.moments.rested();
                app.arm_welcome();
                Ok(())
            });
            // SAFETY: `hwnd` is this live window on its owning UI thread.
            unsafe { SetTimer(Some(hwnd), TASKBAR_TIMER, TASKBAR_DELAY_MS, None) };
            // Timers do not count the time asleep: aim it again by the clock.
            with_app("actualización", |app| {
                app.schedule_update();
                Ok(())
            });
        }
        _ if CONFIG_CHANGED.get() == Some(&msg) => with_app("ajustes", |app| {
            app.reload_config()?;
            if w.0 == muelle_shell::dock_link::PREVIEW_MASCOT {
                app.preview_mascot();
            }
            Ok(())
        }),
        _ if PREPARE_MINIMIZE.get() == Some(&msg) => {
            let target = w.0 as isize;
            let armed = l.0 != 0;
            if target != 0 {
                with_app("preparar minimizar", |app| {
                    app.prepare_minimize_mode(&[target], armed);
                    Ok(())
                });
            }
            return LRESULT(1);
        }
        APP_BADGES_CHANGED => with_app("insignias de Windows", App::app_badges_changed),
        crate::overlays::OVERLAYS_CHANGED => {
            with_app("insignias de apps", |app| {
                app.sync_badge_visuals()?;
                app.render()
            });
        }
        _ if TASKBAR_CREATED.get() == Some(&msg) => {
            // The new taskbar points its overlay calls at itself again.
            crate::overlays::reclaim();
            with_app("Explorer reiniciado", |app| {
                app.taskbar_attempts = 0;
                if let Some(lw) = &app.live_wallpaper {
                    lw.on_desktop_refresh();
                }
                Ok(())
            });
            // SAFETY: `hwnd` is this live window on its owning UI thread.
            unsafe { SetTimer(Some(hwnd), TASKBAR_TIMER, TASKBAR_DELAY_MS, None) };
        }
        // A folder's submenu in the shortcuts folder's menu is about to open.
        WM_INITMENUPOPUP if folder_menu::init_popup(HMENU(w.0 as *mut _)) => {}
        WM_DESTROY => {
            stop_keyboard_hook_thread();
            crate::title_bar_hook::stop();
            unsafe { PostQuitMessage(0) };
        }
        _ if SHELL_HOOK.get() == Some(&msg) => match w.0 {
            // Changing the foreground window does not change the app list; it
            // can only enter or exit full-screen mode.
            HSHELL_WINDOWACTIVATED | HSHELL_RUDEAPPACTIVATED => {
                with_app("ventana activa", App::on_foreground_changed);
            }
            // Terminals and browsers retitle their windows many times a minute.
            // The dock shows no titles, so only a window it does not list yet
            // (an app that declares its identity late) needs a new look, except
            // shared runtime hosts (Electron/Python) that may apply a custom
            // window icon via WM_SETICON after creation.
            HSHELL_REDRAW if is_tracked(l.0) => {
                with_app("icono de ventana", |app| {
                    app.on_window_redraw(l.0);
                    Ok(())
                });
            }
            // The input language indicator of the menu bar.
            HSHELL_LANGUAGE => menu_bar_refresh(),
            code => {
                if code == HSHELL_FLASH {
                    with_app("aviso de atención", |app| app.on_attention(l.0));
                } else if code == HSHELL_WINDOWDESTROYED {
                    with_app("ventana cerrada", |app| app.forget_attention(l.0));
                }
                // SAFETY: `hwnd` is this live window on its owning UI thread.
                unsafe { SetTimer(Some(hwnd), SYNC_TIMER, SYNC_DELAY_MS, None) };
            }
        },
        _ => return unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
    LRESULT(0)
}

#[cfg(test)]
mod backdrop_tests {
    use super::*;
    use windows::{
        Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, MSG, PM_REMOVE, PeekMessageW, WS_EX_TOOLWINDOW,
            WS_POPUP,
        },
        core::w,
    };

    struct Window(HWND);
    impl Drop for Window {
        fn drop(&mut self) {
            // SAFETY: Only this test's hidden window is destroyed.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    #[test]
    #[ignore = "Native event queue regression; hidden test window, no desktop changes"]
    fn wallpaper_notifications_coalesce_and_can_be_posted_again() -> Result<()> {
        // SAFETY: A hidden STATIC window owned solely by this test thread.
        let window = Window(unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("Muelle backdrop regression"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                None,
                None,
            )?
        });
        queue_backdrop_refresh(HWND::default());
        assert!(!BACKDROP_PENDING.load(Ordering::Relaxed));
        queue_backdrop_refresh(HWND(std::ptr::dangling_mut())); // Failed posts must not latch.
        assert!(!BACKDROP_PENDING.load(Ordering::Relaxed));
        for _ in 0..8 {
            queue_backdrop_refresh(window.0);
        }
        let mut message = MSG::default();
        // SAFETY: Only payload-free notifications on the test-owned window.
        unsafe {
            assert!(
                PeekMessageW(
                    &mut message,
                    Some(window.0),
                    BACKDROP_REFRESH,
                    BACKDROP_REFRESH,
                    PM_REMOVE
                )
                .as_bool()
            );
            assert!(
                !PeekMessageW(
                    &mut message,
                    Some(window.0),
                    BACKDROP_REFRESH,
                    BACKDROP_REFRESH,
                    PM_REMOVE
                )
                .as_bool()
            );
            // No App lives on this test thread; this acknowledges the event
            // without touching the real desktop or constructing its UI.
            wndproc(window.0, BACKDROP_REFRESH, WPARAM(0), LPARAM(0));
            queue_backdrop_refresh(window.0);
            assert!(
                PeekMessageW(
                    &mut message,
                    Some(window.0),
                    BACKDROP_REFRESH,
                    BACKDROP_REFRESH,
                    PM_REMOVE
                )
                .as_bool()
            );
            wndproc(window.0, BACKDROP_REFRESH, WPARAM(0), LPARAM(0));
        }
        assert!(!BACKDROP_PENDING.load(Ordering::Relaxed));
        Ok(())
    }

    #[test]
    fn win_key_state_toggles_start_on_lone_tap_and_preserves_combos() {
        let mut st = WinKeyState::new();
        let lwin = u32::from(VK_LWIN.0);
        let vk_e = u32::from(b'E');
        let vk_d = u32::from(VK_D.0);
        let no_mods = (false, false, false);

        // Lone Win tap -> toggles Start Menu with VK_MASK
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, false, no_mods, true),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(lwin, false, true, false, true, true, false, no_mods, false),
            WinKeyAction::MaskAndToggleStart
        );

        // Win+E -> passes through without opening Start Menu
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, false, no_mods, true),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(vk_e, true, false, false, true, true, false, no_mods, true),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(lwin, false, true, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );

        // Win+D with win_d_genie -> triggers Win+D and masks Win release
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, false, no_mods, true),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(vk_d, true, false, false, true, true, false, no_mods, true),
            WinKeyAction::TriggerWinD
        );
        assert_eq!(
            st.handle(lwin, false, true, false, true, true, false, no_mods, false),
            WinKeyAction::MaskAndPass
        );

        // Lost Win key-up (e.g. Win+L / UAC): later typing 'D' must NOT trigger Win+D
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, false, no_mods, true),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(vk_d, true, false, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );

        // Injected keys are ignored
        assert_eq!(
            st.handle(lwin, true, false, true, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );

        // Fullscreen: lone tap is swallowed silently; Win+E unholds Win
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, true, no_mods, false),
            WinKeyAction::Swallow
        );
        assert_eq!(
            st.handle(lwin, false, true, false, true, true, true, no_mods, false),
            WinKeyAction::Swallow
        );
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, true, no_mods, false),
            WinKeyAction::Swallow
        );
        assert_eq!(
            st.handle(vk_e, true, false, false, true, true, true, no_mods, false),
            WinKeyAction::UnholdWinAndPass(VK_LWIN.0 as u8)
        );
        assert_eq!(
            st.handle(lwin, false, true, false, true, true, true, no_mods, false),
            WinKeyAction::Pass
        );

        // Win+E where E is re-injected by an IME/hook (e.g. UniKey): Win up must not open Start Menu
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(vk_e, true, false, true, true, true, false, no_mods, true),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(vk_e, false, true, true, true, true, false, no_mods, true),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(lwin, false, true, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );

        // Win+Down and Win+M -> pre-minimize and pass through without swallowing
        let vk_down = u32::from(VK_DOWN.0);
        let vk_m = u32::from(VK_M.0);
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, false, no_mods, true),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(
                vk_down, true, false, false, true, true, false, no_mods, true
            ),
            WinKeyAction::PrepareMinimizeAndPass {
                skip_if_zoomed: true
            }
        );
        assert_eq!(
            st.handle(vk_m, true, false, false, true, true, false, no_mods, true),
            WinKeyAction::PrepareMinimizeAndPass {
                skip_if_zoomed: false
            }
        );
        assert_eq!(
            st.handle(lwin, false, true, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );

        // Win+E where async_win lags on E down and Win repeats while held: Win up must not open Start Menu
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(vk_e, true, false, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, false, no_mods, true),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(vk_e, false, true, false, true, true, false, no_mods, true),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(lwin, false, true, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );

        // Win+E where E down was swallowed and only E up arrives: Win up must not open Start Menu
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(vk_e, false, true, false, true, true, false, no_mods, true),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(lwin, false, true, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );

        // Win+E where an upstream hook swallows E and injects VK_MASK (0xE8)
        // while Win is held: Win up must not open Start Menu
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(
                u32::from(VK_MASK),
                true,
                false,
                true,
                true,
                true,
                false,
                no_mods,
                true
            ),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(
                u32::from(VK_MASK),
                false,
                true,
                true,
                true,
                true,
                false,
                no_mods,
                true
            ),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(lwin, false, true, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );

        // After a lost Win key-up + typing D, a subsequent fresh lone Win tap still opens Start Menu
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(vk_d, true, false, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(lwin, true, false, false, true, true, false, no_mods, false),
            WinKeyAction::Pass
        );
        assert_eq!(
            st.handle(lwin, false, true, false, true, true, false, no_mods, false),
            WinKeyAction::MaskAndToggleStart
        );
    }
}
