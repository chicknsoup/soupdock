//! Window tracking, restore/minimize flights and Alt+Tab following.

use std::{sync::atomic::Ordering, time::Instant};

use anyhow::Result;
use muelle_core::bounce;
use muelle_shell::{
    launcher, status,
    system::{animations_enabled, set_window_transitions},
    tracker,
};
use windows::Win32::{
    Foundation::{HWND, RECT},
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, VIRTUAL_KEY, VK_DOWN, VK_END, VK_HOME, VK_LEFT, VK_LWIN, VK_MENU,
            VK_RIGHT, VK_RWIN, VK_SHIFT, VK_TAB, VK_UP,
        },
        WindowsAndMessaging::{
            IsIconic, IsWindow, KillTimer, SW_MINIMIZE, SW_RESTORE, SetTimer, ShowWindowAsync,
        },
    },
};

use crate::flight::{Flight, Placement as FlightPlacement};

/// Switches single-window minimize/restore genie between the layered-window
/// per-pixel funnel renderer (`true`) and DirectComposition strips (`false`).
const USE_FUNNEL_RENDERER: bool = false;

use super::{
    App, HIDE_TIMER, LAST_FRONT, Outside, Role, SWITCHER_APPEAR, SWITCHER_ECHO, SWITCHER_POLL_MS,
    SWITCHER_TIMER, SwitcherFollow,
    feedback::active_attention_window,
    preferences::{explorer_id, save_settings},
    window_id,
};

/// Where the switcher's selection lands once the windows marked `false` in
/// `alive` close: it stays at the same place in the list (the next window
/// takes the closed one's place), or on the new last one. `None` if none is
/// left.
pub(super) fn selection_after_closing(index: usize, alive: &[bool]) -> Option<usize> {
    let left = alive.iter().filter(|&&on| on).count();
    if left == 0 {
        return None;
    }
    let closed_before = alive[..index.min(alive.len())]
        .iter()
        .filter(|&&on| !on)
        .count();
    Some((index - closed_before).min(left - 1))
}

/// Keeps only windows (given in front-to-back Z-order) that have at least one
/// visible pixel not covered by higher Z-order windows in front of them.
fn filter_visible_windows(rects: &[(isize, RECT)]) -> Vec<(isize, RECT)> {
    let mut visible = Vec::with_capacity(rects.len());
    let mut occluders: Vec<RECT> = Vec::with_capacity(rects.len());
    for &(hwnd, rect) in rects {
        if has_visible_area(rect, &occluders) {
            visible.push((hwnd, rect));
        }
        occluders.push(rect);
    }
    visible
}

fn has_visible_area(rect: RECT, occluders: &[RECT]) -> bool {
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return false;
    }
    let mut remaining = vec![rect];
    for &occ in occluders {
        if remaining.is_empty() {
            return false;
        }
        let mut next = Vec::with_capacity(remaining.len());
        for r in remaining {
            let ix0 = r.left.max(occ.left);
            let iy0 = r.top.max(occ.top);
            let ix1 = r.right.min(occ.right);
            let iy1 = r.bottom.min(occ.bottom);
            if ix0 >= ix1 || iy0 >= iy1 {
                next.push(r);
                continue;
            }
            // Split `r` into up to 4 non-overlapping strips around the intersection.
            if iy0 > r.top {
                next.push(RECT {
                    left: r.left,
                    top: r.top,
                    right: r.right,
                    bottom: iy0,
                });
            }
            if iy1 < r.bottom {
                next.push(RECT {
                    left: r.left,
                    top: iy1,
                    right: r.right,
                    bottom: r.bottom,
                });
            }
            if ix0 > r.left {
                next.push(RECT {
                    left: r.left,
                    top: iy0,
                    right: ix0,
                    bottom: iy1,
                });
            }
            if ix1 < r.right {
                next.push(RECT {
                    left: ix1,
                    top: iy0,
                    right: r.right,
                    bottom: iy1,
                });
            }
        }
        remaining = next;
    }
    !remaining.is_empty()
}

#[cfg(test)]
mod win_d_visibility_tests {
    use super::*;

    const fn r(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn maximized_window_occludes_windows_behind_it() {
        let windows = [
            (1, r(0, 0, 1920, 1080)),
            (2, r(100, 100, 900, 700)),
            (3, r(0, 0, 1920, 1080)),
        ];
        let kept = filter_visible_windows(&windows);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].0, 1);
    }

    #[test]
    fn side_by_side_and_partially_visible_windows_all_survive() {
        let windows = [
            (1, r(0, 0, 960, 1080)),
            (2, r(960, 0, 1920, 1080)),
            (3, r(400, 200, 1400, 800)), // completely covered by 1 + 2 combined
            (4, r(0, 0, 1920, 1080)),    // completely covered by 1 + 2 combined
        ];
        let kept = filter_visible_windows(&windows);
        assert_eq!(kept.iter().map(|&(h, _)| h).collect::<Vec<_>>(), vec![1, 2]);

        let staggered = [
            (1, r(100, 100, 700, 600)),
            (2, r(0, 0, 1200, 900)), // partially visible around 1
        ];
        let kept = filter_visible_windows(&staggered);
        assert_eq!(kept.iter().map(|&(h, _)| h).collect::<Vec<_>>(), vec![1, 2]);
    }
}

impl App {
    fn use_funnel_renderer(&self) -> bool {
        USE_FUNNEL_RENDERER && !self.position().is_vertical()
    }

    /// Target display screen, dock visual HWND (for Z-order tucking), and optional
    /// secondary dock index for a window's Genie / switch flight.
    fn flight_target(&self, hwnd: isize) -> Option<(RECT, HWND, Option<usize>)> {
        if let Some(window) = self.windows.iter().find(|w| w.hwnd == hwnd)
            && let Some((idx, dock)) = self
                .secondary_docks
                .iter()
                .enumerate()
                .find(|(_, d)| d.screen == window.monitor)
        {
            return Some((dock.screen, dock.visual_hwnd(), Some(idx)));
        }
        let screen = self.stage.as_ref()?.key.screen;
        Some((screen, self.visual, None))
    }

    /// Screen rectangle, at rest and with the window's aspect ratio, where a
    /// minimized window lives in the dock: its app's icon, or its own
    /// thumbnail slot with "show minimized windows". The genie flies into it
    /// and back out of it.
    pub(super) fn minimized_slot(&self, hwnd: isize, aspect: f32) -> Option<RECT> {
        let id = if !self.config.show_minimized {
            self.windows
                .iter()
                .find(|window| window.hwnd == hwnd)?
                .app_id
                .clone()
        } else {
            window_id(hwnd)
        };
        if let Some((_, _, Some(dock_idx))) = self.flight_target(hwnd)
            && let Some(dock) = self.secondary_docks.get(dock_idx)
            && let Some(rect) = dock.minimized_slot(&id, aspect)
        {
            return Some(rect);
        }
        let stage = self.stage.as_ref()?;
        // An app in a group lives in its group's icon.
        let index = self
            .entries
            .iter()
            .position(|entry| entry.id.as_deref() == Some(id.as_str()))
            .or_else(|| {
                self.entries
                    .iter()
                    .position(|entry| entry.members.contains(&id))
            })?;
        let rect = stage.frame.rect(stage.layout.slots.get(index)?.rect);
        let (width, height) = if aspect >= 1.0 {
            (rect.width, rect.width / aspect)
        } else {
            (rect.height * aspect, rect.height)
        };
        let left = rect.x + (rect.width - width) / 2.0;
        let top = rect.y + (rect.height - height) / 2.0;
        Some(RECT {
            left: left as i32,
            top: top as i32,
            right: (left + width) as i32,
            bottom: (top + height) as i32,
        })
    }

    /// A window starts minimizing: put it in the dock right away and fly it there.
    pub(super) fn on_minimize_start(&mut self, hwnd: isize) -> Result<()> {
        if self.fullscreen
            || self.minimized.contains(&hwnd)
            || !self.windows.iter().any(|window| window.hwnd == hwnd)
        {
            return Ok(());
        }
        // If an armed `t = 0` overlay is already waiting for `hwnd` (custom
        // title-bar minimize button), launch it right away with zero flicker.
        let launched_armed = self
            .flights
            .iter_mut()
            .find(|f| f.hwnd == hwnd)
            .is_some_and(|f| f.launch_armed(&self.gfx, Instant::now()));
        if launched_armed {
            self.last_frame = Instant::now();
        } else if !crate::genie_funnel::is_busy(hwnd) && !self.try_start_prepared_flight(hwnd) {
            // The window has already vanished (its system transition is off):
            // the stand-in goes up before anything else, or the desktop shows.
            self.show_stand_ins(&[hwnd]);
        }
        self.minimized.push(hwnd);
        self.sync_thumbnails();
        self.refresh()?;
        self.aim_flights();
        Ok(())
    }

    /// Launches a genie flight directly from a pre-captured title-bar snapshot
    /// when one is ready and the dock slot is already known.
    fn try_start_prepared_flight(&mut self, hwnd: isize) -> bool {
        if !self.config.genie
            || !animations_enabled()
            || !self.flights.is_empty()
            || crate::genie_funnel::busy()
        {
            return false;
        }
        let Some((screen, visual, _)) = self.flight_target(hwnd) else {
            return false;
        };
        let last_seen = self.last_rects.get(&hwnd).copied();
        let Some((_, frame)) = tracker::rect_before_minimize(hwnd, last_seen) else {
            return false;
        };
        let visible = RECT {
            left: frame.left.max(screen.left),
            top: frame.top.max(screen.top),
            right: frame.right.min(screen.right),
            bottom: frame.bottom.min(screen.bottom),
        };
        let Some(image) = crate::title_bar_hook::take_prepared(hwnd, visible) else {
            return false;
        };
        let aspect = (frame.right - frame.left) as f32 / (frame.bottom - frame.top).max(1) as f32;
        let Some(slot) = self.minimized_slot(hwnd, aspect) else {
            return false;
        };
        let behind = (!self.config.show_minimized).then_some(visual);
        if self.use_funnel_renderer() {
            return crate::genie_funnel::minimize(
                hwnd,
                image,
                visible,
                slot,
                self.config.genie_speed.seconds(),
                false,
            );
        }
        if let Some(flight) = Flight::start_captured_image(
            &self.gfx,
            hwnd,
            image,
            frame,
            slot,
            FlightPlacement {
                screen,
                edge: self.position(),
                behind,
            },
            self.config.genie_speed.seconds(),
            false,
        ) {
            self.flights.push(flight);
            self.last_frame = Instant::now();
            return true;
        }
        false
    }

    /// Live thumbnails exist only for minimized windows shown in the dock:
    /// none while they hide in their app's icon, so DWM draws nothing extra.
    pub(super) fn sync_thumbnails(&mut self) {
        let shown: &[isize] = if self.config.show_minimized {
            &self.minimized
        } else {
            &[]
        };
        self.thumbnails.sync(shown);
    }

    /// Turns off the system's transitions for every tracked window. Windows
    /// starts its own minimize animation before the dock hears about the
    /// minimize, and it cannot be cancelled afterwards, so it has to be off in
    /// advance for the genie to be the only animation. The cost: those windows
    /// also lose the system's maximize and close animations while the dock runs.
    pub(super) fn calm_windows(&mut self) {
        if !self.config.genie || !animations_enabled() {
            return;
        }
        let windows = &self.windows;
        self.calmed
            .retain(|hwnd| windows.iter().any(|window| window.hwnd == *hwnd));
        for window in windows {
            if !self.calmed.contains(&window.hwnd) {
                set_window_transitions(window.hwnd, false);
                self.calmed.push(window.hwnd);
            }
        }
    }

    pub(super) fn restore_transitions(&mut self) {
        for hwnd in self.calmed.drain(..) {
            set_window_transitions(hwnd, true);
        }
    }

    /// Installs or removes the dedicated `WH_KEYBOARD_LL` hook thread to match
    /// `config.win_d_genie` and `config.start_menu`.
    pub(super) fn sync_win_d_hook(&mut self) {
        let want_win_d = self.config.genie && self.config.win_d_genie;
        let want_genie_keys = self.config.genie && animations_enabled();
        let want_start_menu = self.config.start_menu;
        super::events::set_keyboard_hook_flags(
            want_win_d,
            want_genie_keys,
            want_start_menu,
            self.fullscreen,
        );
        let want = want_win_d || want_genie_keys || want_start_menu;
        if want && self.win_d_hook == 0 {
            super::events::start_keyboard_hook_thread();
            self.win_d_hook = 1;
        } else if !want && self.win_d_hook != 0 {
            super::events::stop_keyboard_hook_thread();
            self.win_d_hook = 0;
            self.win_d_batch.clear();
            self.win_d_restore_order.clear();
        }
    }

    /// Installs or removes the dedicated `WH_MOUSE_LL` hook thread for
    /// title-bar minimize clicks when Genie is enabled.
    pub(super) fn sync_title_bar_hook(&mut self) {
        let want = self.config.genie && animations_enabled();
        crate::title_bar_hook::set_fullscreen(self.fullscreen);
        if want {
            if let Some(&prepare_msg) = super::PREPARE_MINIMIZE.get() {
                crate::title_bar_hook::start(self.input.0 as isize, prepare_msg);
            }
        } else {
            crate::title_bar_hook::stop();
        }
    }

    /// Handles intercepted `Win+D`: runs parallel Genie flights for all windows
    /// that are at least partially visible (skipping 100%-occluded windows) on
    /// both minimize and restore.
    pub(super) fn on_win_d(&mut self) -> Result<Option<Outside>> {
        const MAX_WIN_D_FLIGHTS: usize = 8;
        if !self.flights.is_empty() || crate::genie_funnel::busy() {
            return Ok(None);
        }
        let fg = tracker::foreground_window();
        let mut visible: Vec<isize> = self
            .windows
            .iter()
            .map(|w| w.hwnd)
            .filter(|&hwnd| {
                // SAFETY: Read-only window state query.
                unsafe { !IsIconic(HWND(hwnd as *mut _)).as_bool() }
            })
            .collect();
        if let Some(pos) = visible.iter().position(|&hwnd| hwnd == fg) {
            let front = visible.remove(pos);
            visible.insert(0, front);
        }
        if !visible.is_empty() {
            self.win_d_batch = visible.clone();
            self.win_d_restore_order.clear();
            if self.config.genie && animations_enabled() && !self.fullscreen {
                let mut rects = Vec::with_capacity(visible.len());
                let mut targets = Vec::with_capacity(visible.len());
                for &hwnd in &visible {
                    self.remember_rect(hwnd);
                    let Some((screen, visual, _)) = self.flight_target(hwnd) else {
                        continue;
                    };
                    let last_seen = self.last_rects.get(&hwnd).copied();
                    if let Some((_, frame)) = tracker::rect_before_minimize(hwnd, last_seen) {
                        let clipped = RECT {
                            left: frame.left.max(screen.left),
                            top: frame.top.max(screen.top),
                            right: frame.right.min(screen.right),
                            bottom: frame.bottom.min(screen.bottom),
                        };
                        if clipped.right > clipped.left && clipped.bottom > clipped.top {
                            rects.push((hwnd, clipped));
                            targets.push((hwnd, screen, visual));
                        }
                    }
                }
                let animated = filter_visible_windows(&rects);
                let top_hwnd = animated.first().map(|&(h, _)| h);
                let seconds = self.config.genie_speed.seconds();
                // Launch back-to-front so higher Z-order windows fly above lower ones.
                let mut launched = false;
                for &(hwnd, frame) in animated.iter().take(MAX_WIN_D_FLIGHTS).rev() {
                    let Some(&(_, screen, visual)) = targets.iter().find(|&&(h, _, _)| h == hwnd)
                    else {
                        continue;
                    };
                    let behind = (!self.config.show_minimized).then_some(visual);
                    let aspect = (frame.right - frame.left) as f32
                        / (frame.bottom - frame.top).max(1) as f32;
                    let Some(slot) = self.minimized_slot(hwnd, aspect) else {
                        continue;
                    };
                    let image = if Some(hwnd) == top_hwnd {
                        muelle_shell::screen::capture(frame)
                            .or_else(|| muelle_shell::screen::capture_window(hwnd, frame))
                    } else {
                        muelle_shell::screen::capture_window(hwnd, frame)
                    };
                    let Some(image) = image else {
                        continue;
                    };
                    if let Some(flight) = Flight::start_captured_image(
                        &self.gfx,
                        hwnd,
                        image,
                        frame,
                        slot,
                        FlightPlacement {
                            screen,
                            edge: self.position(),
                            behind,
                        },
                        seconds,
                        false,
                    ) {
                        self.flights.push(flight);
                        launched = true;
                    }
                }
                if launched {
                    self.last_frame = Instant::now();
                    let _ = self.render();
                    // SAFETY: Present all t=0 Genie overlays before windows minimize.
                    unsafe {
                        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                    }
                }
            }
            for hwnd in visible {
                // SAFETY: Minimizes tracked top-level windows asynchronously.
                unsafe {
                    let _ = ShowWindowAsync(HWND(hwnd as *mut _), SW_MINIMIZE);
                }
            }
            return Ok(None);
        }
        let batch: Vec<isize> = self
            .win_d_batch
            .iter()
            .copied()
            .filter(|&hwnd| {
                // SAFETY: Read-only window validity and iconic queries.
                unsafe {
                    IsWindow(Some(HWND(hwnd as *mut _))).as_bool()
                        && IsIconic(HWND(hwnd as *mut _)).as_bool()
                }
            })
            .collect();
        self.win_d_batch.clear();
        let Some(&top) = batch.first() else {
            return Ok(None);
        };
        if self.config.genie && animations_enabled() && !self.fullscreen {
            let seconds = self.config.genie_speed.seconds();
            let mut launched = 0usize;
            // Launch back-to-front so the top-most window's restore flight renders on top.
            for &hwnd in batch.iter().rev() {
                if launched < MAX_WIN_D_FLIGHTS
                    && let Some((screen, visual, _)) = self.flight_target(hwnd)
                    && let Some(pos) = self.snapshots.iter().position(|(owner, _)| *owner == hwnd)
                    && let Some(flight) = self.snapshots.get(pos).and_then(|(_, snapshot)| {
                        let slot = self.minimized_slot(hwnd, snapshot.aspect())?;
                        let behind = (!self.config.show_minimized).then_some(visual);
                        Flight::restore(
                            &self.gfx,
                            hwnd,
                            snapshot,
                            slot,
                            FlightPlacement {
                                screen,
                                edge: self.position(),
                                behind,
                            },
                            seconds,
                        )
                    })
                {
                    self.snapshots.remove(pos);
                    self.flights.push(flight);
                    launched += 1;
                }
            }
            if launched > 0 {
                // Keep exact front-to-back order so `tick` restores background windows
                // synchronously first and activates `batch[0]` last on top.
                self.win_d_restore_order = batch;
                self.last_frame = Instant::now();
                return Ok(None);
            }
        }
        for &hwnd in batch[1..].iter().rev() {
            // SAFETY: Restores tracked windows synchronously behind `top`.
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                    HWND(hwnd as *mut _),
                    SW_RESTORE,
                );
            }
        }
        Ok(Some(Outside::Activate(vec![top])))
    }

    /// Brings windows to the front. A minimized one flies out of the dock if
    /// it flew in; otherwise it gets its system transitions back first, so it
    /// returns with the system's restore animation (the next `sync` turns
    /// them off again).
    pub(crate) fn activating(&mut self, windows: Vec<isize>) -> Option<Outside> {
        if self.start_restore_flight(&windows) {
            // `tick` restores the window when the genie reaches full size.
            return None;
        }
        let mut any_minimized = false;
        for hwnd in &windows {
            if self.minimized.contains(hwnd) {
                any_minimized = true;
                set_window_transitions(*hwnd, true);
                self.calmed.retain(|calmed| calmed != hwnd);
            }
        }
        if !any_minimized {
            self.start_switch_flight(&windows);
        }
        Some(Outside::Activate(windows))
    }

    /// Starts an orbital depth-swap overlay before bringing a non-minimized
    /// window to the front.
    fn start_switch_flight(&mut self, windows: &[isize]) {
        if !self.config.window_switch_animation
            || !animations_enabled()
            || self.fullscreen
            || !self.flights.is_empty()
            || crate::genie_funnel::busy()
        {
            return;
        }
        let foreground = tracker::foreground_window();
        let Some(&bg_hwnd) = windows.iter().find(|&&w| {
            w != foreground
                && !unsafe {
                    windows::Win32::UI::WindowsAndMessaging::IsIconic(HWND(w as *mut _)).as_bool()
                }
        }) else {
            return;
        };
        let Some(bg_frame) = tracker::visible_rect(bg_hwnd) else {
            return;
        };
        let fg_frame = tracker::visible_rect(foreground).unwrap_or(bg_frame);
        let Some((screen, visual, _)) = self.flight_target(bg_hwnd) else {
            return;
        };
        if let Some(flight) = Flight::switch_window(
            &self.gfx,
            fg_frame,
            bg_hwnd,
            bg_frame,
            FlightPlacement {
                screen,
                edge: self.position(),
                behind: Some(visual),
            },
        ) {
            self.flights.push(flight);
            self.last_frame = Instant::now();
        }
    }

    /// Flies out of the dock the window that activating `windows` would
    /// restore. `false` if the genie does not apply and the caller must
    /// restore it directly.
    pub(super) fn start_restore_flight(&mut self, windows: &[isize]) -> bool {
        if !self.config.genie || !animations_enabled() {
            return false;
        }
        // Activation restores a window only when all of them are minimized,
        // and then only the first.
        let Some(&hwnd) = windows.first() else {
            return false;
        };
        if self.use_funnel_renderer() {
            if crate::genie_funnel::is_busy(hwnd) {
                return true;
            }
            let all_iconic = windows.iter().all(|window| unsafe {
                windows::Win32::UI::WindowsAndMessaging::IsIconic(HWND(*window as *mut _)).as_bool()
            });
            if all_iconic
                && let Some(aspect) = crate::genie_funnel::snapshot_aspect(hwnd)
                && let Some(slot) = self.minimized_slot(hwnd, aspect)
                && crate::genie_funnel::restore(hwnd, slot, self.config.genie_speed.seconds())
            {
                return true;
            }
        }
        // If `hwnd` is already mid-flight:
        // - Already restoring: let the restore genie finish instead of falling
        //   through to an instant `SW_RESTORE`.
        // - Currently minimizing: cancel the minimize flight and salvage its
        //   snapshot so the restore genie can start immediately.
        if let Some(pos) = self.flights.iter().position(|f| f.hwnd == hwnd) {
            if self.flights[pos].is_restoring() {
                return true;
            }
            let mut canceled = self.flights.remove(pos);
            if let Some(snapshot) = canceled.take_snapshot_for_restore() {
                self.snapshots.retain(|(owner, _)| *owner != hwnd);
                if self.snapshots.len() >= super::MAX_SNAPSHOTS {
                    self.snapshots.remove(0);
                }
                self.snapshots.push((hwnd, snapshot));
            }
        }
        if !self.flights.is_empty() {
            return false;
        }
        // The tracker can lag behind a rapid restore/minimize. Never play an
        // old snapshot over a window that is already visible again.
        if !windows.iter().all(|window| unsafe {
            windows::Win32::UI::WindowsAndMessaging::IsIconic(HWND(*window as *mut _)).as_bool()
        }) {
            return false;
        }
        let Some(position) = self.snapshots.iter().position(|(owner, _)| *owner == hwnd) else {
            return false;
        };
        let Some((screen, visual, _)) = self.flight_target(hwnd) else {
            return false;
        };
        let flight = self.snapshots.get(position).and_then(|(_, snapshot)| {
            let slot = self.minimized_slot(hwnd, snapshot.aspect())?;
            Flight::restore(
                &self.gfx,
                hwnd,
                snapshot,
                slot,
                FlightPlacement {
                    screen,
                    edge: self.position(),
                    behind: (!self.config.show_minimized).then_some(visual),
                },
                self.config.genie_speed.seconds(),
            )
        });
        let Some(flight) = flight else {
            return false;
        };
        self.snapshots.remove(position);
        self.flights.push(flight);
        self.last_frame = Instant::now();
        true
    }

    pub(super) fn start_flights(&mut self, windows: &[isize]) {
        self.show_stand_ins(windows);
        self.aim_flights();
    }

    /// Gives each new minimize flight its slot, now that the dock shows it.
    pub(super) fn aim_flights(&mut self) {
        let slots: Vec<(usize, Option<RECT>, Option<HWND>)> = self
            .flights
            .iter()
            .enumerate()
            .filter(|(_, flight)| flight.needs_aim())
            .map(|(index, flight)| {
                let visual = self.flight_target(flight.hwnd).map(|(_, v, _)| v);
                (
                    index,
                    self.minimized_slot(flight.hwnd, flight.aspect()),
                    visual,
                )
            })
            .collect();
        for (index, slot, visual) in slots {
            if let (Some(slot), Some(flight)) = (slot, self.flights.get_mut(index)) {
                flight.aim(&self.gfx, slot);
                if !self.config.show_minimized {
                    flight.tuck_under(visual.unwrap_or(self.visual));
                }
            }
        }
    }

    /// Puts up the genie overlay *before* the real window hides so the desktop
    /// never flashes through and there is zero pixel shift from a DWM stand-in.
    pub(super) fn prepare_minimize(&mut self, windows: &[isize]) {
        self.prepare_minimize_mode(windows, false);
    }

    pub(super) fn prepare_minimize_mode(&mut self, windows: &[isize], armed: bool) {
        if self.fullscreen || !self.config.genie || !animations_enabled() || windows.is_empty() {
            return;
        }
        // A landed restore flight (`Settling`) is only fading its overlay out;
        // drop it so a rapid re-minimize still plays the genie.
        self.flights.retain(|flight| !flight.is_settling());
        if !self.flights.is_empty() || crate::genie_funnel::busy() {
            return;
        }
        for &hwnd in windows {
            self.remember_rect(hwnd);
        }
        for &hwnd in windows {
            let Some((screen, visual, _)) = self.flight_target(hwnd) else {
                continue;
            };
            let behind = (!self.config.show_minimized).then_some(visual);
            let last_seen = self.last_rects.get(&hwnd).copied();
            let Some((_, frame)) = tracker::rect_before_minimize(hwnd, last_seen) else {
                continue;
            };
            let aspect =
                (frame.right - frame.left) as f32 / (frame.bottom - frame.top).max(1) as f32;
            let Some(slot) = self.minimized_slot(hwnd, aspect) else {
                continue;
            };
            let visible = RECT {
                left: frame.left.max(screen.left),
                top: frame.top.max(screen.top),
                right: frame.right.min(screen.right),
                bottom: frame.bottom.min(screen.bottom),
            };
            let is_fg = tracker::foreground_window() == hwnd;
            let raw = crate::title_bar_hook::take_prepared(hwnd, visible).or_else(|| {
                if is_fg {
                    muelle_shell::screen::capture(visible)
                        .or_else(|| muelle_shell::screen::capture_window(hwnd, visible))
                } else {
                    muelle_shell::screen::capture_window(hwnd, visible)
                        .or_else(|| muelle_shell::screen::capture(visible))
                }
            });
            if let Some(image) = raw {
                if self.use_funnel_renderer() {
                    if crate::genie_funnel::minimize(
                        hwnd,
                        image,
                        visible,
                        slot,
                        self.config.genie_speed.seconds(),
                        true,
                    ) {
                        if !self.minimized.contains(&hwnd) {
                            self.minimized.push(hwnd);
                        }
                        return;
                    }
                } else {
                    let placement = FlightPlacement {
                        screen,
                        edge: self.position(),
                        behind,
                    };
                    let seconds = self.config.genie_speed.seconds();
                    let flight = if armed {
                        Flight::arm_captured_image(
                            &self.gfx, hwnd, image, frame, slot, placement, seconds,
                        )
                    } else {
                        Flight::start_captured_image(
                            &self.gfx, hwnd, image, frame, slot, placement, seconds, true,
                        )
                    };
                    if let Some(flight) = flight {
                        self.flights.push(flight);
                        self.last_frame = Instant::now();
                        let _ = self.render();
                        return;
                    }
                }
            }
        }
        if armed {
            return;
        }
        // Fallback when the slot is not yet on the dock (e.g. show_minimized).
        self.show_stand_ins(windows);
        if !self.flights.is_empty() {
            self.aim_flights();
            let _ = self.render();
            // SAFETY: Let DWM present the stand-in before the real window hides.
            unsafe {
                let _ = windows::Win32::Graphics::Dwm::DwmFlush();
            }
        }
    }

    pub(super) fn show_stand_ins(&mut self, windows: &[isize]) {
        // Respect "Animation effects" being turned off in Windows settings.
        // One genie at a time: minimizing everything at once (Win+D) would
        // otherwise take a screen snapshot per window.
        if !self.config.genie
            || !animations_enabled()
            || !self.flights.is_empty()
            || crate::genie_funnel::busy()
        {
            return;
        }
        for &hwnd in windows {
            let Some((screen, visual, _)) = self.flight_target(hwnd) else {
                continue;
            };
            let behind = (!self.config.show_minimized).then_some(visual);
            let last_seen = self.last_rects.get(&hwnd).copied();
            let Some((from, frame)) = tracker::rect_before_minimize(hwnd, last_seen) else {
                continue;
            };
            if let Some(flight) = Flight::start(
                &self.gfx,
                hwnd,
                from,
                frame,
                FlightPlacement {
                    screen,
                    edge: self.position(),
                    behind,
                },
                self.config.genie_speed.seconds(),
            ) {
                self.flights.push(flight);
                self.last_frame = Instant::now();
                break;
            }
        }
    }

    /// Alt+Tab (or Task View) opened: an auto-hidden dock comes up to show
    /// the open apps until the switcher closes. It cannot follow the
    /// selection: Windows 11's switcher reports it to no one (no accessible
    /// focus, selection or name on its items; checked with MSAA and UIA).
    pub(super) fn task_switcher_opened(&mut self) -> Result<()> {
        // Only Alt+Tab (and Ctrl+Alt+Tab). Task View shares the switcher's
        // window, and on Windows 11 its virtual desktops sit along the
        // bottom edge, where the dock would cover them.
        // SAFETY: Read-only keyboard state query.
        let alt = unsafe { GetAsyncKeyState(i32::from(VK_MENU.0)) < 0 };
        // After it closes, Windows sometimes hands the focus back to the
        // switcher's hidden window for a moment: not a new Alt+Tab.
        let echo = self
            .switch_ended
            .is_some_and(|ended| ended.elapsed() < SWITCHER_ECHO)
            && tracker::task_switcher_state() != Some(true);
        if self.switching || !alt || echo {
            return Ok(());
        }
        self.switching = true;
        self.close_preview();
        self.close_group_view();
        self.flights.clear();
        self.switch_started = Instant::now();
        // SAFETY: Timers on our own window.
        unsafe {
            SetTimer(Some(self.input), SWITCHER_TIMER, SWITCHER_POLL_MS, None);
            let _ = KillTimer(Some(self.input), HIDE_TIMER);
        }
        if self.config.hides_automatically() && !self.fullscreen {
            self.slide.target = 0.0;
            self.last_frame = Instant::now();
            self.place_windows()?;
            self.render()?;
        }
        if let Err(error) = self.start_following() {
            eprintln!("muelle: Alt+Tab: {error:#}");
        }
        Ok(())
    }

    pub(super) fn check_task_switcher(&mut self) -> Result<()> {
        let open = match tracker::task_switcher_state() {
            Some(shown) => shown || self.switch_started.elapsed() < SWITCHER_APPEAR,
            None => false,
        };
        if open {
            return self.follow_selection();
        }
        self.switching = false;
        self.switch_ended = Some(Instant::now());
        // SAFETY: Our own timer.
        unsafe {
            let _ = KillTimer(Some(self.input), SWITCHER_TIMER);
        }
        self.stop_following()?;
        self.hide_if_unused()
    }

    /// Starts following the switcher's selection, when it can be known:
    /// opened with Alt+Tab, and listing exactly this desktop's windows.
    ///
    /// Windows does not say which item is selected, so it is worked out the
    /// way the switcher moves: it lists the windows from the most recently
    /// used, starts on the second (the last with Alt+Shift+Tab), and each Tab
    /// moves one ahead, Shift+Tab one back.
    pub(super) fn start_following(&mut self) -> Result<()> {
        // SAFETY: Read-only keyboard state queries.
        let (alt, win, shift) = unsafe {
            (
                GetAsyncKeyState(i32::from(VK_MENU.0)) < 0,
                GetAsyncKeyState(i32::from(VK_LWIN.0)) < 0
                    || GetAsyncKeyState(i32::from(VK_RWIN.0)) < 0,
                GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0,
            )
        };
        if !alt || win {
            return Ok(());
        }
        // Topmost first, which is the order of last use.
        let order: Vec<isize> = self
            .tracker
            .list()
            .iter()
            .map(|window| window.hwnd)
            .collect();
        let edge_open = self.windows.iter().any(|window| {
            muelle_shell::browser_profiles::program(&window.app_id)
                .is_some_and(|program| program.ends_with("\\msedge.exe"))
        });
        if order.len() < 2 || status::alt_tab_lists_more_than_windows(edge_open) {
            return Ok(());
        }
        // Opened from the desktop or another unlisted window, the switcher
        // starts on the first window rather than the second.
        let from_listed = order.first() == Some(&LAST_FRONT.load(Ordering::Relaxed));
        let index = match (shift, from_listed) {
            (true, _) => order.len() - 1,
            (false, true) => 1,
            (false, false) => 0,
        };
        self.follow = Some(SwitcherFollow {
            order,
            index,
            // The Tab that opened the switcher is still down: not a new press.
            tab_down: true,
        });
        self.point_at_selection()
    }

    /// Moves the selection with each Tab press. Arrow keys can change it in
    /// ways that cannot be followed: the highlight then goes away rather
    /// than point at the wrong app.
    pub(super) fn follow_selection(&mut self) -> Result<()> {
        let Some(follow) = &mut self.follow else {
            return Ok(());
        };
        let down = |key: VIRTUAL_KEY| {
            // SAFETY: Read-only keyboard state query.
            unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 }
        };
        // Only these move the selection in ways that cannot be followed. A
        // click on an item switches to it and closes the switcher; a click
        // anywhere else, or moving the pointer, leaves the selection alone.
        let lost = [VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN, VK_HOME, VK_END]
            .into_iter()
            .any(down);
        if lost {
            return self.stop_following();
        }
        // A window closed from the switcher (its "x", or Delete) leaves the
        // list, and the switcher keeps the selection on the same place.
        let before = follow.order.len();
        let index = follow.index;
        let alive: Vec<bool> = follow
            .order
            .iter()
            .map(|&hwnd| {
                let window = HWND(hwnd as *mut _);
                // SAFETY: Read-only queries; a closed window simply fails them.
                unsafe {
                    windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(window)).as_bool()
                        && windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(window)
                            .as_bool()
                }
            })
            .collect();
        let mut position = 0;
        follow.order.retain(|_| {
            position += 1;
            alive[position - 1]
        });
        let closed = follow.order.len() != before;
        let Some(selected) = selection_after_closing(index, &alive) else {
            return self.stop_following();
        };
        follow.index = selected;
        let tab = down(VK_TAB);
        let pressed = tab && !follow.tab_down;
        follow.tab_down = tab;
        if !pressed {
            return if closed {
                self.point_at_selection()
            } else {
                Ok(())
            };
        }
        let count = follow.order.len();
        follow.index = if down(VK_SHIFT) {
            (follow.index + count - 1) % count
        } else {
            (follow.index + 1) % count
        };
        self.point_at_selection()
    }

    /// Magnifies the dock icon of the selected window, as if the pointer
    /// rested on it, and shows its name.
    pub(super) fn point_at_selection(&mut self) -> Result<()> {
        let Some(follow) = &self.follow else {
            return Ok(());
        };
        let selected = follow.order[follow.index];
        let window_entry = window_id(selected);
        let app = self
            .windows
            .iter()
            .find(|window| window.hwnd == selected)
            .map(|window| window.app_id.clone());
        let index = self
            .entries
            .iter()
            .position(|entry| entry.id.as_deref() == Some(window_entry.as_str()))
            .or_else(|| {
                let app = app?;
                self.entries
                    .iter()
                    .position(|entry| entry.role == Role::App && entry.id.as_ref() == Some(&app))
                    .or_else(|| {
                        self.entries
                            .iter()
                            .position(|entry| entry.members.contains(&app))
                    })
            });
        let (Some(index), Some(stage)) = (index, &self.stage) else {
            return self.stop_following();
        };
        let Some(slot) = stage.layout.slots.get(index) else {
            return self.stop_following();
        };
        if self.hovering {
            return Ok(());
        }
        self.cursor = slot.rect.x + slot.rect.width / 2.0;
        self.pointed = true;
        self.amount.target = 1.0;
        self.last_frame = Instant::now();
        self.render()
    }

    pub(super) fn stop_following(&mut self) -> Result<()> {
        self.follow = None;
        if !self.pointed {
            return Ok(());
        }
        self.pointed = false;
        if !self.hovering {
            self.amount.target = 0.0;
            self.last_frame = Instant::now();
        }
        self.render()
    }

    pub(super) fn windows_of(&self, id: &str) -> Vec<isize> {
        self.windows
            .iter()
            .filter(|window| window.app_id == id)
            .map(|window| window.hwnd)
            .collect()
    }

    /// Refreshes open windows and recomposes the dock if anything changed.
    pub(super) fn sync(&mut self) -> Result<()> {
        let monitors_before: Vec<(isize, RECT)> =
            self.windows.iter().map(|w| (w.hwnd, w.monitor)).collect();
        let attention_changed = self.read_windows();
        if self.preview.as_ref().is_some_and(|view| {
            !view.matches(&self.preview_windows_for(&view.app_id, view.filter_monitor))
        }) {
            self.close_preview();
        }
        let windows = &self.windows;
        self.last_rects
            .retain(|hwnd, _| windows.iter().any(|window| window.hwnd == *hwnd));
        let tracked: Vec<isize> = self.windows.iter().map(|window| window.hwnd).collect();
        for hwnd in tracked {
            self.remember_rect(hwnd);
        }
        self.calm_windows();
        let recent_before = self.roster.recent().to_vec();
        let mut refined = false;
        for window in &self.windows {
            if let Some(profile) = muelle_shell::browser_profiles::Profile::parse(&window.app_id)
                && profile.is_default()
            {
                refined |= self.roster.refine_pin(&profile.executable, &window.app_id);
            }
        }
        let mut changed = refined
            | self
                .roster
                .sync(self.windows.iter().map(|window| window.app_id.as_str()));
        // A window first seen before its profile properties were ready must
        // not leave a second, generic browser icon in the recent-app section.
        for window in &self.windows {
            if let Some(profile) = muelle_shell::browser_profiles::Profile::parse(&window.app_id) {
                changed |= self.roster.forget_recent(&profile.executable);
            }
        }
        if !self.config.pin_explorer {
            self.roster.forget_recent(&explorer_id());
        }
        if refined || self.roster.recent() != recent_before.as_slice() {
            save_settings(&self.roster, &self.config);
        }

        // The launching app has opened a window, so finish its current bounce.
        let now = Instant::now();
        for (id, bounce) in &mut self.bounces {
            if bounce.until.is_none() && self.roster.is_running(id) {
                let elapsed = now.duration_since(bounce.start).as_secs_f32();
                bounce.until = Some(bounce::end_of_hop(elapsed));
            }
        }

        let minimized_before = self.minimized.clone();
        let now_minimized: Vec<isize> = self
            .windows
            .iter()
            .filter(|window| window.minimized)
            .map(|window| window.hwnd)
            .collect();
        // A window still flying in was added at minimize start and may not
        // report as minimized yet.
        let flights = &self.flights;
        self.minimized.retain(|hwnd| {
            now_minimized.contains(hwnd) || flights.iter().any(|flight| flight.hwnd == *hwnd)
        });
        for hwnd in now_minimized {
            if !self.minimized.contains(&hwnd) {
                self.minimized.push(hwnd);
            }
        }
        self.sync_thumbnails();
        let minimized = &self.minimized;
        self.snapshots.retain(|(hwnd, _)| minimized.contains(hwnd));
        crate::genie_funnel::retain_minimized(minimized);

        let monitors_changed = self.config.dock_displays == muelle_config::DockDisplays::PerMonitor
            && (monitors_before.len() != self.windows.len()
                || monitors_before
                    .iter()
                    .zip(&self.windows)
                    .any(|((h, m), w)| *h != w.hwnd || *m != w.monitor));
        if changed || self.minimized != minimized_before || monitors_changed {
            self.refresh()?;
        }
        let newly_minimized: Vec<isize> = self
            .minimized
            .iter()
            .copied()
            .filter(|hwnd| !minimized_before.contains(hwnd))
            .collect();
        if self.started && !self.fullscreen {
            self.start_flights(&newly_minimized);
        }
        self.started = true;
        if attention_changed {
            self.sync_badge_visuals()?;
            self.render()?;
        }
        // A foreground-window change may mean an app entered or exited full-screen mode.
        self.update_fullscreen()
    }

    pub(super) fn on_foreground_changed(&mut self) -> Result<()> {
        self.close_preview();
        let foreground = tracker::foreground_window();
        let identity_changed = self.tracker.refresh_browser(foreground);
        self.flights.retain(|flight| flight.is_current(foreground));
        if identity_changed {
            // A late browser/PWA identity changes grouping, not only z-order.
            // Reuse normal roster reconciliation instead of waiting for a new window.
            return self.sync();
        }
        // The app roster can stay identical while its windows change z-order.
        // Refresh their order so the next dock activation selects the actual
        // most recently used window rather than a stale group leader.
        let attention_changed = self.read_windows();
        #[cfg(feature = "recover-browser-z-order")]
        tracker::recover_browser_z_order(&self.windows, foreground);
        self.update_fullscreen()?;
        if attention_changed {
            self.sync_badge_visuals()?;
            self.render()?;
        }
        Ok(())
    }

    /// The hidden taskbar got the focus (see `taskbar::is_hidden`): it goes
    /// to the window in front instead, or to the desktop when none is left,
    /// so that no tooltip of the invisible taskbar shows (issue #48).
    pub(super) fn leave_hidden_taskbar(&mut self) -> Result<()> {
        // WinEvent delivery is asynchronous; a newer app activation wins.
        if !muelle_shell::taskbar::is_hidden(HWND(tracker::foreground_window() as *mut _))
            || launcher::opening_hidden_icons()
        {
            return Ok(());
        }
        muelle_shell::taskbar::dismiss_hidden_tooltips();
        self.on_foreground_changed()?;
        let windows: Vec<isize> = self.windows.iter().map(|window| window.hwnd).collect();
        launcher::focus_front_or_desktop(&windows);
        Ok(())
    }

    pub(super) fn read_windows(&mut self) -> bool {
        self.windows = self
            .tracker
            .list_with_workspaces(self.config.show_other_workspaces);
        let changed = muelle_shell::browser_profiles::take_changed();
        for id in &changed {
            self.icons.invalidate(id);
            let _ = self.icons.get(id, "");
        }
        self.preview_order.update(&self.windows);
        let pruned = self
            .attention
            .retain(|hwnd| self.windows.iter().any(|window| window.hwnd == hwnd));
        self.attention.acknowledge(active_attention_window(
            &self.windows,
            tracker::foreground_window(),
        )) || pruned
    }

    /// Notes where `hwnd` is on screen. A maximized window forgets it: its
    /// rectangle then comes from the work area, and a stale one from before
    /// could be taken after it is un-maximized.
    pub(super) fn remember_rect(&mut self, hwnd: isize) {
        match tracker::screen_rect(hwnd) {
            Some((rect, false)) => {
                self.last_rects.insert(hwnd, rect);
            }
            Some((_, true)) => {
                self.last_rects.remove(&hwnd);
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod switcher_tests {
    use super::selection_after_closing;

    #[test]
    fn selection_after_closing_should_keep_its_place_in_the_list() {
        // Nothing closed.
        assert_eq!(selection_after_closing(1, &[true, true, true]), Some(1));
        // A window before the selection closes: the selection moves up one.
        assert_eq!(selection_after_closing(2, &[true, false, true]), Some(1));
        // A window after it closes: nothing moves.
        assert_eq!(selection_after_closing(0, &[true, true, false]), Some(0));
        // The selected window closes: the next one takes its place.
        assert_eq!(selection_after_closing(1, &[true, false, true]), Some(1));
        // The selected window was the last: the new last one.
        assert_eq!(selection_after_closing(2, &[true, true, false]), Some(1));
        // Everything closed.
        assert_eq!(selection_after_closing(0, &[false, false]), None);
    }
}
