//! Opening and closing the control center and the tray menu, and what they
//! ask to open.

use std::{thread, time::Duration};

use anyhow::Result;
use muelle_shell::{
    launcher,
    system::{Monitor, monitor_at},
    tray_host::TrayHost,
};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    UI::WindowsAndMessaging::IsWindow,
};

use crate::{
    calendar::{self, Calendar},
    control_center::{ControlCenter, Launch, Opening, Outcome, Projection, Tick},
    tray_menu::{self, TrayMenu},
};

use super::{App, Outside};

/// Long enough for a closed window to leave the screen before a capture.
const CAPTURE_DELAY: Duration = Duration::from_millis(250);

/// The display of the menu bar that `button`, on screen, is on.
fn display_of(button: RECT) -> Option<Monitor> {
    monitor_at(POINT {
        x: (button.left + button.right) / 2,
        y: (button.top + button.bottom) / 2,
    })
}

/// Whether two buttons are on the same display's bar.
fn same_display(a: RECT, b: RECT) -> bool {
    display_of(a).map(|monitor| monitor.screen) == display_of(b).map(|monitor| monitor.screen)
}

impl App {
    /// The menu bar's control center button or network icon, at `button` on
    /// screen, was pressed.
    pub(super) fn toggle_control_center(&mut self, button: RECT, opening: Opening) -> Result<()> {
        // The other item's replaces what is open.
        if self.control_center.as_ref().is_some_and(|center| {
            !center.is_closing()
                && center.opening() == opening
                && same_display(center.button(), button)
        }) {
            self.close_control_center();
            return Ok(());
        }
        let Some(monitor) = display_of(button) else {
            return Ok(());
        };
        // One still folding away, or on another display, gives way.
        self.drop_control_center();
        self.close_calendar();
        self.close_preview();
        self.close_group_view();
        if let Some(bar) = &mut self.menubar {
            bar.dismiss_panels(&self.gfx)?;
        }
        self.control_center = Some(ControlCenter::show(
            &self.gfx,
            monitor.screen,
            button,
            monitor.scale,
            opening,
            self.config.control_center_tiles,
        )?);
        if let Some(bar) = &mut self.menubar {
            let bar = bar.bar_at(button);
            match opening {
                Opening::Tiles => bar.set_control_center(&self.gfx, true)?,
                Opening::Network => bar.set_network_menu(&self.gfx, true)?,
            }
        }
        Ok(())
    }

    /// Closes it with its animation.
    pub(super) fn close_control_center(&mut self) {
        let Some(center) = &mut self.control_center else {
            return;
        };
        if center.is_closing() {
            return;
        }
        match center.begin_close() {
            Ok(true) => self.release_menu_bar(),
            Ok(false) => self.drop_control_center(),
            Err(error) => {
                muelle_shell::log::line(&format!("centro de control: {error:#}"));
                self.drop_control_center();
            }
        }
    }

    /// Removes it at once: when what it hangs from is changing.
    pub(super) fn drop_control_center(&mut self) {
        if self.control_center.take().is_some() {
            self.release_menu_bar();
        }
    }

    fn release_menu_bar(&mut self) {
        if let Some(bar) = &mut self.menubar
            && let Err(error) = bar.each_bar(|bar| {
                bar.set_control_center(&self.gfx, false)?;
                bar.set_network_menu(&self.gfx, false)
            })
        {
            muelle_shell::log::line(&format!("centro de control: {error:#}"));
        }
    }

    /// The notification area is listened to while Muelle's tray menu, on the
    /// menu bar, offers its icons.
    pub(super) fn sync_tray_host(&mut self) {
        if !self.config.menu_bar || !self.config.tray_menu {
            if self.tray_host.take().is_some() {
                self.pinned_tray_cache = None;
            }
        } else if self.tray_host.is_none() {
            self.tray_host = TrayHost::start();
            self.pinned_tray_cache = None;
        }
        self.sync_pinned_tray();
    }

    /// Pushes currently-running pinned tray icons to the menu bar.
    pub(super) fn sync_pinned_tray(&mut self) {
        let Some(bar) = &mut self.menubar else {
            return;
        };
        let bar_hwnd = bar.window();
        let host_gen = self.tray_host.as_ref().map(TrayHost::generation);
        if let Some((cached_bar, cached_gen, cached_ids, live_hwnds)) = &self.pinned_tray_cache
            && *cached_bar == bar_hwnd
            && *cached_gen == host_gen
            && *cached_ids == self.config.pinned_tray_icons
            && live_hwnds.iter().all(|&hwnd| {
                // SAFETY: Read-only check whether a cached window handle still exists.
                unsafe { IsWindow(Some(HWND(hwnd as *mut _))) }.as_bool()
            })
        {
            return;
        }
        let poll = self.tray_host.is_some() && !self.config.pinned_tray_icons.is_empty();
        let mut live_hwnds = Vec::new();
        let items = match &self.tray_host {
            Some(host) if !self.config.pinned_tray_icons.is_empty() => {
                let all = host.icons();
                self.config
                    .pinned_tray_icons
                    .iter()
                    .filter_map(|id| {
                        let icon = all.iter().find(|icon| icon.stable_id() == *id)?;
                        live_hwnds.push(icon.window);
                        Some(crate::menubar::PinnedTrayItem {
                            id: id.clone(),
                            image: icon.image.clone(),
                        })
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        if let Err(error) = bar.set_pinned_tray(&self.gfx, items, poll) {
            muelle_shell::log::line(&format!("pinned tray: {error:#}"));
            return;
        }
        self.pinned_tray_cache = Some((
            bar_hwnd,
            host_gen,
            self.config.pinned_tray_icons.clone(),
            live_hwnds,
        ));
    }

    /// Handles left, double, right, or middle click on a pinned tray icon.
    pub(super) fn click_pinned_tray(
        &mut self,
        index: usize,
        button: RECT,
        right: bool,
        middle: bool,
    ) {
        let Some(host) = &self.tray_host else {
            return;
        };
        let all = host.icons();
        let Some((id, icon)) = self
            .config
            .pinned_tray_icons
            .iter()
            .filter_map(|id| {
                let icon = all.iter().find(|icon| icon.stable_id() == *id)?;
                Some((id.clone(), icon))
            })
            .nth(index)
        else {
            return;
        };
        // Middle-click (or Shift+Right-click) unpins the icon back to the tray popup.
        // SAFETY: Read-only keyboard state query.
        let shift = unsafe {
            windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(i32::from(
                windows::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT.0,
            )) < 0
        };
        if middle || (right && shift) {
            self.config.pinned_tray_icons.retain(|pinned| pinned != &id);
            super::preferences::save_pinned_tray_icons(&self.config);
            self.sync_pinned_tray();
            if let Some(menu) = &mut self.tray_menu
                && let Some(host) = &self.tray_host
            {
                let _ = menu.set_pinned(&self.gfx, host, self.config.pinned_tray_icons.clone());
            }
            return;
        }
        let now = std::time::Instant::now();
        let again = !right
            && self
                .pinned_tray_lingering
                .as_ref()
                .is_some_and(|(prev, until)| prev == &id && now < *until);
        let click = if right {
            self.pinned_tray_lingering = None;
            muelle_shell::tray_host::Click::Right
        } else if again {
            self.pinned_tray_lingering = None;
            muelle_shell::tray_host::Click::Double
        } else {
            // SAFETY: Read-only system double-click threshold.
            let wait = std::time::Duration::from_millis(u64::from(unsafe {
                windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime()
            }));
            self.pinned_tray_lingering = Some((id, now + wait));
            muelle_shell::tray_host::Click::Left
        };
        let anchor = ((button.left + button.right) / 2, button.bottom);
        let _ = muelle_shell::tray_host::click(icon, click, anchor);
    }

    /// The menu bar's arrow, at `button` on screen, was pressed. `false` if
    /// there is nothing to show, so Windows' own menu should open instead.
    pub(super) fn toggle_tray_menu(&mut self, button: RECT) -> Result<bool> {
        if self
            .tray_menu
            .as_ref()
            .is_some_and(|menu| !menu.is_closing() && same_display(menu.button(), button))
        {
            self.close_tray_menu();
            return Ok(true);
        }
        // One still folding away, or on another display, gives way.
        self.drop_tray_menu();
        self.close_calendar();
        let Some(monitor) = display_of(button) else {
            return Ok(false);
        };
        if self
            .tray_host
            .as_ref()
            .is_none_or(|host| host.icons().is_empty())
        {
            return Ok(false);
        }
        self.close_preview();
        self.close_group_view();
        if let Some(bar) = &mut self.menubar {
            bar.dismiss_panels(&self.gfx)?;
        }
        let Some(host) = &self.tray_host else {
            return Ok(false);
        };
        self.tray_menu = Some(TrayMenu::show(
            &self.gfx,
            monitor.screen,
            button,
            monitor.scale,
            host,
            &self.config.pinned_tray_icons,
        )?);
        if let Some(bar) = &mut self.menubar {
            bar.bar_at(button).set_tray_menu(&self.gfx, true)?;
        }
        Ok(true)
    }

    /// Closes it with its animation.
    pub(super) fn close_tray_menu(&mut self) {
        let Some(menu) = &mut self.tray_menu else {
            return;
        };
        if menu.is_closing() {
            return;
        }
        match menu.begin_close() {
            Ok(true) => self.release_tray_button(),
            Ok(false) => self.drop_tray_menu(),
            Err(error) => {
                muelle_shell::log::line(&format!("bandeja: {error:#}"));
                self.drop_tray_menu();
            }
        }
    }

    /// Removes it at once: when what it hangs from is changing.
    pub(super) fn drop_tray_menu(&mut self) {
        if self.tray_menu.take().is_some() {
            self.release_tray_button();
        }
    }

    fn release_tray_button(&mut self) {
        if let Some(bar) = &mut self.menubar
            && let Err(error) = bar.each_bar(|bar| bar.set_tray_menu(&self.gfx, false))
        {
            muelle_shell::log::line(&format!("bandeja: {error:#}"));
        }
    }

    pub(super) fn tray_menu_checked(&mut self, tick: Tick) {
        match tick {
            Tick::Keep => {}
            Tick::Close => self.close_tray_menu(),
            Tick::Closed => self.drop_tray_menu(),
        }
    }

    pub(super) fn follow_tray_menu(&mut self, outcome: tray_menu::Outcome) {
        match outcome {
            tray_menu::Outcome::Stay => {}
            tray_menu::Outcome::Close => self.close_tray_menu(),
            tray_menu::Outcome::Pin(id) => {
                if !self.config.pinned_tray_icons.contains(&id) {
                    self.config.pinned_tray_icons.push(id);
                    super::preferences::save_pinned_tray_icons(&self.config);
                }
                self.sync_pinned_tray();
                if let Some(menu) = &mut self.tray_menu
                    && let Some(host) = &self.tray_host
                    && let Err(error) =
                        menu.set_pinned(&self.gfx, host, self.config.pinned_tray_icons.clone())
                {
                    muelle_shell::log::line(&format!("bandeja: {error:#}"));
                }
            }
            tray_menu::Outcome::Windows(anchor) => {
                self.close_tray_menu();
                launcher::toggle_hidden_icons(anchor);
                // The bar the flyout was opened from.
                let under = RECT {
                    left: anchor.0,
                    right: anchor.0,
                    top: anchor.1 - 1,
                    bottom: anchor.1,
                };
                let from = display_of(under).map_or(under, |monitor| RECT {
                    top: monitor.screen.top,
                    ..under
                });
                if let Some(bar) = &mut self.menubar
                    && let Err(error) = bar.bar_at(from).follow_windows_tray(&self.gfx)
                {
                    muelle_shell::log::line(&format!("bandeja: {error:#}"));
                }
            }
        }
    }

    /// The menu bar's clock, at `button` on screen, was pressed.
    pub(super) fn toggle_calendar(&mut self, button: RECT) -> Result<()> {
        if self.calendar.as_ref().is_some_and(|calendar| {
            !calendar.is_closing() && same_display(calendar.button(), button)
        }) {
            self.close_calendar();
            return Ok(());
        }
        // One still folding away, or on another display, gives way.
        self.drop_calendar();
        let Some(monitor) = display_of(button) else {
            return Ok(());
        };
        self.close_control_center();
        self.close_tray_menu();
        self.close_preview();
        self.close_group_view();
        if let Some(bar) = &mut self.menubar {
            bar.dismiss_panels(&self.gfx)?;
        }
        self.calendar = Some(Calendar::show(
            &self.gfx,
            monitor.screen,
            button,
            monitor.scale,
            self.config.calendar_week_start,
        )?);
        if let Some(bar) = &mut self.menubar {
            bar.bar_at(button).set_calendar(&self.gfx, true)?;
        }
        Ok(())
    }

    /// Closes it with its animation.
    pub(super) fn close_calendar(&mut self) {
        let Some(calendar) = &mut self.calendar else {
            return;
        };
        if calendar.is_closing() {
            return;
        }
        match calendar.begin_close() {
            Ok(true) => self.release_clock(),
            Ok(false) => self.drop_calendar(),
            Err(error) => {
                muelle_shell::log::line(&format!("calendario: {error:#}"));
                self.drop_calendar();
            }
        }
    }

    /// Removes it at once: when what it hangs from is changing.
    pub(super) fn drop_calendar(&mut self) {
        if self.calendar.take().is_some() {
            self.release_clock();
        }
    }

    fn release_clock(&mut self) {
        if let Some(bar) = &mut self.menubar
            && let Err(error) = bar.each_bar(|bar| bar.set_calendar(&self.gfx, false))
        {
            muelle_shell::log::line(&format!("calendario: {error:#}"));
        }
    }

    pub(super) fn calendar_checked(&mut self, tick: Tick) {
        match tick {
            Tick::Keep => {}
            Tick::Close => self.close_calendar(),
            Tick::Closed => self.drop_calendar(),
        }
    }

    /// What a click on the calendar asks for, if it takes more than the
    /// calendar itself.
    pub(super) fn follow_calendar(&self, outcome: calendar::Outcome) -> Option<Outside> {
        let calendar::Outcome::Menu { anchor, origin } = outcome else {
            return None;
        };
        Some(Outside::CalendarMenu {
            gfx: self.gfx.clone(),
            anchor,
            look: crate::appearance::menu_bar(),
            spring: muelle_shell::system::animations_enabled().then_some(origin),
        })
    }

    pub(super) fn control_center_checked(&mut self, tick: Tick) {
        match tick {
            Tick::Keep => {}
            Tick::Close => self.close_control_center(),
            Tick::Closed => self.drop_control_center(),
        }
    }

    pub(super) fn follow_control_center(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Stay => {}
            Outcome::Close => self.close_control_center(),
            Outcome::Launch(launch) => {
                // A picture of the screen must not include it.
                if launch.captures() {
                    self.drop_control_center();
                } else {
                    self.close_control_center();
                }
                open(launch);
            }
        }
    }
}

fn open(launch: Launch) {
    let page = match launch {
        Launch::NetworkList => return launcher::open_network_list(),
        Launch::BluetoothSettings => return launcher::open_bluetooth(),
        Launch::TaskView => return launcher::open_task_view(),
        Launch::NewDesktop => return launcher::new_desktop(),
        Launch::PreviousDesktop => return launcher::switch_desktop(false),
        Launch::NextDesktop => return launcher::switch_desktop(true),
        Launch::ShowDesktop => return launcher::show_desktop(),
        Launch::Cast => return launcher::open_cast(),
        Launch::QuickSettings => return launcher::open_quick_settings(),
        Launch::Project(projection) => return project(projection),
        Launch::Screenshot => {
            return after_closing(|| {
                if let Err(error) = launcher::open("ms-screenclip:") {
                    muelle_shell::log::line(&format!("centro de control, captura: {error}"));
                }
            });
        }
        Launch::CaptureScreen => return after_closing(launcher::capture_screen),
        Launch::RecordScreen => return after_closing(launcher::record_screen),
        Launch::WifiSettings => "ms-settings:network-wifi",
        Launch::NearbySharing => "ms-settings:crossdevice",
        Launch::Focus => "ms-settings:quiethours",
        Launch::Notifications => "ms-settings:notifications",
        Launch::DisplaySettings => "ms-settings:display",
        Launch::NightLight => "ms-settings:nightlight",
        Launch::Personalize => "ms-settings:personalization-colors",
        Launch::SoundSettings => "ms-settings:sound",
        Launch::SnippingTool => "ms-screensketch:",
        Launch::Calculator => "calc.exe",
        Launch::Timer => "ms-clock:",
    };
    if let Err(error) = launcher::open(page) {
        muelle_shell::log::line(&format!("centro de control, abrir {page}: {error}"));
    }
}

/// Runs `capture` once the closed window is off the screen, without keeping
/// the dock waiting.
fn after_closing(capture: impl FnOnce() + Send + 'static) {
    thread::spawn(move || {
        thread::sleep(CAPTURE_DELAY);
        capture();
    });
}

/// Windows' own projection switch, as Win+P offers it.
fn project(projection: Projection) {
    let mode = match projection {
        Projection::ThisScreen => "/internal",
        Projection::Duplicate => "/clone",
        Projection::Extend => "/extend",
        Projection::SecondScreen => "/external",
    };
    if let Err(error) = std::process::Command::new("DisplaySwitch.exe")
        .arg(mode)
        .spawn()
    {
        muelle_shell::log::line(&format!("centro de control, pantallas: {error}"));
    }
}
