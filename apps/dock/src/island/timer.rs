//! Dynamic Island — Focus Timer / Pomodoro compact pill & expanded panel
//! with fixed-width zero-jitter digits, balanced Notch padding, and custom finish actions.

use std::{path::Path, time::Instant};

use anyhow::Result;
use muelle_core::timer::{FocusTimer, PomodoroPhase, TimerAction, TimerMode, TimerState};
use windows::{UI::Composition::VisualCollection, core::Interface};

use super::{IslandAction, IslandGeometry, IslandHit};
use crate::{
    gfx::{Gfx, Ink},
    menubar::{add_panel_text, add_rounded_box, add_visual, rgba},
};

pub(crate) const TIMER_PANEL_HEIGHT: f32 = 166.0;
pub(crate) const TIMER_PICKER_HEIGHT: f32 = 194.0;
const PRESETS: [u32; 4] = [5, 15, 25, 45];

fn short_app_name(target: Option<&str>) -> String {
    let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) else {
        return "Choose app...".to_owned();
    };
    Path::new(raw)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| raw.to_owned())
}

fn accent_color(timer: &FocusTimer) -> windows::UI::Color {
    if matches!(timer.state, TimerState::PendingAction { .. }) {
        rgba(239, 68, 68, 255) // Warning crimson during 10s power safety countdown
    } else if timer.is_finished() {
        rgba(52, 211, 153, 255) // Emerald
    } else if matches!(timer.mode, TimerMode::Pomodoro { .. })
        && matches!(
            timer.phase,
            PomodoroPhase::ShortBreak | PomodoroPhase::LongBreak
        )
    {
        rgba(96, 165, 250, 255) // Sky blue for break
    } else {
        rgba(251, 146, 60, 255) // Warm amber for focus
    }
}

pub(crate) fn draw_compact_timer(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    height: f32,
    right_inset: f32,
    timer: &FocusTimer,
    now: Instant,
) -> Result<()> {
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let ink = geometry.ink();
    let accent = accent_color(timer);

    let icon = gfx.glyph_brush(&[('\u{E916}', 0.92)], geometry.scale, ink)?;
    let (text, fixed_anchor) = if let Some((_, secs)) = timer.pending_action(now) {
        (format!("00:{secs:02}"), true)
    } else if timer.is_finished() {
        ("Done!".to_owned(), false)
    } else {
        (timer.format_mm_ss(now), true)
    };
    let label = gfx.text_brush_sized(&text, geometry.scale, 11.5, true, ink)?;
    let anchor_w = if fixed_anchor {
        gfx.text_brush_sized("00:00", geometry.scale, 11.5, true, ink)?
            .width
            .max(label.width)
    } else {
        label.width
    };
    let gap = px(5.0);
    let usable_w = (geometry.width - right_inset).max(px(24.0));
    let total = icon.width + gap + anchor_w;
    let start_x = ((usable_w - total) / 2.0).max(px(6.0)).round();
    add_visual(
        c,
        layers,
        &icon.brush.cast()?,
        start_x,
        (height - icon.height) / 2.0 - px(1.0),
        icon.width,
        icon.height,
    )?;
    if start_x + icon.width + gap + label.width <= usable_w - px(2.0) {
        add_visual(
            c,
            layers,
            &label.brush.cast()?,
            start_x + icon.width + gap,
            (height - label.height) / 2.0 - px(1.0),
            label.width,
            label.height,
        )?;
    }

    // Subtle micro progress bar along the bottom edge, staying cleanly inside
    // the rounded Notch bottom corners.
    let bar_left = if right_inset > 0.0 { px(8.0) } else { px(22.0) };
    let bar_right = if right_inset > 0.0 {
        right_inset + px(8.0)
    } else {
        px(22.0)
    };
    let bar_w = (geometry.width - bar_left - bar_right).max(px(12.0));
    let bar_h = px(2.0).max(2.0);
    let bar_y = height - bar_h - px(2.0);
    add_rounded_box(
        c,
        layers,
        bar_left,
        bar_y,
        bar_w,
        bar_h,
        bar_h / 2.0,
        geometry.control_fill(),
        None,
    )?;
    let progress = timer.progress(now);
    let fill_w = (bar_w * progress).clamp(0.0, bar_w);
    if fill_w > 0.5 {
        add_rounded_box(
            c,
            layers,
            bar_left,
            bar_y,
            fill_w,
            bar_h,
            bar_h / 2.0,
            accent,
            None,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_timer_panel(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    timer: &FocusTimer,
    action_picker_open: bool,
    timer_app_target: Option<&str>,
    now: Instant,
    hits: &mut Vec<IslandHit>,
) -> Result<()> {
    if action_picker_open {
        return draw_action_picker(gfx, layers, geometry, timer, timer_app_target, hits);
    }
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let ink = geometry.ink();
    let scale = geometry.scale;
    let side_pad = px(24.0);
    let accent = accent_color(timer);

    // Header: phase title on left, Action selector pill + Mode toggle pill on right.
    let title = timer.phase_title();
    add_panel_text(
        gfx,
        layers,
        &title,
        side_pad,
        px(10.0),
        scale,
        13.0,
        true,
        ink,
        0.95,
    )?;

    let pill_h = px(24.0);
    let pill_y = px(7.0);

    let mode_text = match timer.mode {
        TimerMode::Countdown => "Pomodoro",
        TimerMode::Pomodoro { .. } => "Countdown",
    };
    let mode_label = gfx.text_brush_sized(mode_text, scale, 10.5, true, ink)?;
    let mode_w = mode_label.width + px(16.0);
    let mode_x = geometry.width - side_pad - mode_w;
    add_rounded_box(
        c,
        layers,
        mode_x,
        pill_y,
        mode_w,
        pill_h,
        pill_h / 2.0,
        geometry.control_fill(),
        Some(geometry.border()),
    )?;
    add_visual(
        c,
        layers,
        &mode_label.brush.cast()?,
        mode_x + px(8.0),
        pill_y + (pill_h - mode_label.height) / 2.0,
        mode_label.width,
        mode_label.height,
    )?
    .SetOpacity(0.86)?;
    hits.push(geometry.hit(
        mode_x,
        pill_y,
        mode_w,
        pill_h,
        IslandAction::TimerToggleMode,
    ));

    // Action selector pill ("⚡ <Action> ▾") — opens the categorized Action Picker grid.
    let action_text = format!("⚡ {} ▾", timer.on_finish.label());
    let action_label = gfx.text_brush_sized(&action_text, scale, 10.5, true, ink)?;
    let action_w = action_label.width + px(16.0);
    let action_x = mode_x - px(6.0) - action_w;
    add_rounded_box(
        c,
        layers,
        action_x,
        pill_y,
        action_w,
        pill_h,
        pill_h / 2.0,
        geometry.control_fill(),
        Some(geometry.border()),
    )?;
    add_visual(
        c,
        layers,
        &action_label.brush.cast()?,
        action_x + px(8.0),
        pill_y + (pill_h - action_label.height) / 2.0,
        action_label.width,
        action_label.height,
    )?
    .SetOpacity(0.90)?;
    hits.push(geometry.hit(
        action_x,
        pill_y,
        action_w,
        pill_h,
        IslandAction::TimerToggleActionPicker,
    ));

    // If `Open App` is selected, show a compact clickable app target badge on the left under the title.
    if timer.on_finish == TimerAction::OpenApp {
        let app_text = format!("App: {}", short_app_name(timer_app_target));
        let max_w = (geometry.width / 2.0 - side_pad - px(48.0)).max(px(72.0));
        let app_lbl = gfx.text_brush_fitted(&app_text, scale, 10.0, false, ink, max_w)?;
        let badge_w = app_lbl.width + px(12.0);
        let badge_h = px(20.0);
        let badge_y = px(44.0);
        add_rounded_box(
            c,
            layers,
            side_pad,
            badge_y,
            badge_w,
            badge_h,
            badge_h / 2.0,
            geometry.control_fill(),
            Some(geometry.border()),
        )?;
        add_visual(
            c,
            layers,
            &app_lbl.brush.cast()?,
            side_pad + px(6.0),
            badge_y + (badge_h - app_lbl.height) / 2.0,
            app_lbl.width,
            app_lbl.height,
        )?
        .SetOpacity(0.84)?;
        hits.push(geometry.hit(
            side_pad,
            badge_y,
            badge_w,
            badge_h,
            IslandAction::TimerPickApp,
        ));
    }

    // Hero readout: 10s safety countdown for power actions, "Time's up!", or fixed-anchor MM:SS.
    let pending = timer.pending_action(now);
    if let Some((action, secs_left)) = pending {
        let warn_text = format!("{} in {secs_left}s", action.label());
        let big = gfx.text_brush_sized(&warn_text, scale, 24.0, true, ink)?;
        add_visual(
            c,
            layers,
            &big.brush.cast()?,
            ((geometry.width - big.width) / 2.0).round(),
            px(40.0),
            big.width,
            big.height,
        )?;
    } else if timer.is_finished() {
        let big = gfx.text_brush_sized("Time's up!", scale, 28.0, true, ink)?;
        add_visual(
            c,
            layers,
            &big.brush.cast()?,
            ((geometry.width - big.width) / 2.0).round(),
            px(38.0),
            big.width,
            big.height,
        )?;
    } else {
        let readout = timer.format_mm_ss(now);
        let big = gfx.text_brush_sized(&readout, scale, 30.0, true, ink)?;
        let anchor = gfx.text_brush_sized("00:00", scale, 30.0, true, ink)?;
        let x = ((geometry.width - anchor.width.max(big.width)) / 2.0).round();
        add_visual(
            c,
            layers,
            &big.brush.cast()?,
            x,
            px(36.0),
            big.width,
            big.height,
        )?;
    }

    // Progress bar beneath the hero readout.
    let track_w = (geometry.width - side_pad * 2.0).max(px(60.0));
    let track_y = px(82.0);
    let track_h = px(4.0);
    add_rounded_box(
        c,
        layers,
        side_pad,
        track_y,
        track_w,
        track_h,
        track_h / 2.0,
        geometry.control_fill(),
        None,
    )?;
    let frac = timer.progress(now);
    let fill_w = (track_w * frac).clamp(0.0, track_w);
    if fill_w > 0.5 {
        add_rounded_box(
            c,
            layers,
            side_pad,
            track_y,
            fill_w,
            track_h,
            track_h / 2.0,
            accent,
            None,
        )?;
    }

    // Preset chips row (5m, 15m, 25m, 45m) when not finished or in safety countdown.
    if pending.is_none() && !timer.is_finished() {
        let chip_h = px(22.0);
        let chip_y = px(96.0);
        let chip_gap = px(6.0);
        let mut chips = Vec::with_capacity(PRESETS.len());
        let mut total_w = 0.0_f32;
        for (idx, &mins) in PRESETS.iter().enumerate() {
            let label = gfx.text_brush_sized(&format!("{mins}m"), scale, 11.0, true, ink)?;
            let w = label.width + px(16.0);
            if idx > 0 {
                total_w += chip_gap;
            }
            total_w += w;
            chips.push((mins, label, w));
        }
        let mut x = ((geometry.width - total_w) / 2.0).round();
        for (mins, label, w) in chips {
            let selected =
                timer.selected_minutes == mins && matches!(timer.state, TimerState::Idle);
            let fill = if selected {
                rgba(
                    accent.R,
                    accent.G,
                    accent.B,
                    if geometry.light { 50 } else { 65 },
                )
            } else {
                geometry.control_fill()
            };
            add_rounded_box(
                c,
                layers,
                x,
                chip_y,
                w,
                chip_h,
                chip_h / 2.0,
                fill,
                Some(geometry.border()),
            )?;
            add_visual(
                c,
                layers,
                &label.brush.cast()?,
                x + (w - label.width) / 2.0,
                chip_y + (chip_h - label.height) / 2.0,
                label.width,
                label.height,
            )?
            .SetOpacity(if selected { 0.98 } else { 0.72 })?;
            hits.push(geometry.hit(x, chip_y, w, chip_h, IslandAction::TimerPreset(mins)));
            x += w + chip_gap;
        }
    }

    // Bottom action controls row.
    let btn_h = px(28.0);
    let btn_y = px(126.0);
    let btn_gap = px(8.0);
    let primary_ink = if geometry.light {
        Ink::Light
    } else {
        Ink::Dark
    };
    let primary_fill = if geometry.light {
        rgba(24, 28, 36, 238)
    } else {
        rgba(244, 246, 250, 242)
    };

    if pending.is_some() {
        let cancel_lbl = gfx.text_brush_sized("Cancel Action", scale, 12.0, true, Ink::Light)?;
        let cancel_w = cancel_lbl.width + px(36.0);
        let cx = ((geometry.width - cancel_w) / 2.0).round();
        add_rounded_box(
            c,
            layers,
            cx,
            btn_y,
            cancel_w,
            btn_h,
            btn_h / 2.0,
            rgba(220, 38, 38, 240),
            None,
        )?;
        add_visual(
            c,
            layers,
            &cancel_lbl.brush.cast()?,
            cx + (cancel_w - cancel_lbl.width) / 2.0,
            btn_y + (btn_h - cancel_lbl.height) / 2.0,
            cancel_lbl.width,
            cancel_lbl.height,
        )?;
        hits.push(geometry.hit(cx, btn_y, cancel_w, btn_h, IslandAction::TimerCancelAction));
    } else if timer.is_finished() {
        let done_lbl = gfx.text_brush_sized("Done", scale, 11.5, true, primary_ink)?;
        let snooze_lbl = gfx.text_brush_sized("Snooze +5m", scale, 11.5, true, ink)?;
        let done_w = done_lbl.width + px(28.0);
        let snooze_w = snooze_lbl.width + px(22.0);
        let total_w = done_w + btn_gap + snooze_w;
        let start_x = ((geometry.width - total_w) / 2.0).round();

        add_rounded_box(
            c,
            layers,
            start_x,
            btn_y,
            done_w,
            btn_h,
            btn_h / 2.0,
            primary_fill,
            None,
        )?;
        add_visual(
            c,
            layers,
            &done_lbl.brush.cast()?,
            start_x + (done_w - done_lbl.width) / 2.0,
            btn_y + (btn_h - done_lbl.height) / 2.0,
            done_lbl.width,
            done_lbl.height,
        )?;
        hits.push(geometry.hit(start_x, btn_y, done_w, btn_h, IslandAction::TimerDone));

        let sx = start_x + done_w + btn_gap;
        add_rounded_box(
            c,
            layers,
            sx,
            btn_y,
            snooze_w,
            btn_h,
            btn_h / 2.0,
            geometry.control_fill(),
            Some(geometry.border()),
        )?;
        add_visual(
            c,
            layers,
            &snooze_lbl.brush.cast()?,
            sx + (snooze_w - snooze_lbl.width) / 2.0,
            btn_y + (btn_h - snooze_lbl.height) / 2.0,
            snooze_lbl.width,
            snooze_lbl.height,
        )?;
        hits.push(geometry.hit(sx, btn_y, snooze_w, btn_h, IslandAction::TimerSnooze(5)));
    } else {
        let main_text = if timer.is_running() { "Pause" } else { "Start" };
        let main_lbl = gfx.text_brush_sized(main_text, scale, 11.5, true, primary_ink)?;
        let add_lbl = gfx.text_brush_sized("+5m", scale, 11.5, true, ink)?;
        let reset_lbl = gfx.text_brush_sized("Reset", scale, 11.5, true, ink)?;
        let main_w = main_lbl.width + px(30.0);
        let add_w = add_lbl.width + px(20.0);
        let reset_w = reset_lbl.width + px(20.0);
        let total_w = main_w + btn_gap + add_w + btn_gap + reset_w;
        let mut x = ((geometry.width - total_w) / 2.0).round();

        add_rounded_box(
            c,
            layers,
            x,
            btn_y,
            main_w,
            btn_h,
            btn_h / 2.0,
            primary_fill,
            None,
        )?;
        add_visual(
            c,
            layers,
            &main_lbl.brush.cast()?,
            x + (main_w - main_lbl.width) / 2.0,
            btn_y + (btn_h - main_lbl.height) / 2.0,
            main_lbl.width,
            main_lbl.height,
        )?;
        hits.push(geometry.hit(x, btn_y, main_w, btn_h, IslandAction::TimerStartPause));
        x += main_w + btn_gap;

        add_rounded_box(
            c,
            layers,
            x,
            btn_y,
            add_w,
            btn_h,
            btn_h / 2.0,
            geometry.control_fill(),
            Some(geometry.border()),
        )?;
        add_visual(
            c,
            layers,
            &add_lbl.brush.cast()?,
            x + (add_w - add_lbl.width) / 2.0,
            btn_y + (btn_h - add_lbl.height) / 2.0,
            add_lbl.width,
            add_lbl.height,
        )?;
        hits.push(geometry.hit(x, btn_y, add_w, btn_h, IslandAction::TimerAddMinutes(5)));
        x += add_w + btn_gap;

        add_rounded_box(
            c,
            layers,
            x,
            btn_y,
            reset_w,
            btn_h,
            btn_h / 2.0,
            geometry.control_fill(),
            Some(geometry.border()),
        )?;
        add_visual(
            c,
            layers,
            &reset_lbl.brush.cast()?,
            x + (reset_w - reset_lbl.width) / 2.0,
            btn_y + (btn_h - reset_lbl.height) / 2.0,
            reset_lbl.width,
            reset_lbl.height,
        )?;
        hits.push(geometry.hit(x, btn_y, reset_w, btn_h, IslandAction::TimerReset));
    }

    Ok(())
}

fn draw_action_picker(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    timer: &FocusTimer,
    timer_app_target: Option<&str>,
    hits: &mut Vec<IslandHit>,
) -> Result<()> {
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let ink = geometry.ink();
    let scale = geometry.scale;
    let side_pad = px(22.0);
    let accent = accent_color(timer);

    // Header: "On Finish Action" + Back button.
    add_panel_text(
        gfx,
        layers,
        "On Finish Action",
        side_pad,
        px(10.0),
        scale,
        13.0,
        true,
        ink,
        0.95,
    )?;
    let back_lbl = gfx.text_brush_sized("Done", scale, 10.5, true, ink)?;
    let back_w = back_lbl.width + px(18.0);
    let back_h = px(24.0);
    let back_x = geometry.width - side_pad - back_w;
    let back_y = px(7.0);
    add_rounded_box(
        c,
        layers,
        back_x,
        back_y,
        back_w,
        back_h,
        back_h / 2.0,
        geometry.control_fill(),
        Some(geometry.border()),
    )?;
    add_visual(
        c,
        layers,
        &back_lbl.brush.cast()?,
        back_x + px(9.0),
        back_y + (back_h - back_lbl.height) / 2.0,
        back_lbl.width,
        back_lbl.height,
    )?;
    hits.push(geometry.hit(
        back_x,
        back_y,
        back_w,
        back_h,
        IslandAction::TimerToggleActionPicker,
    ));

    let rows: [(&str, &[TimerAction]); 3] = [
        (
            "Alert & Media",
            &[
                TimerAction::Notify,
                TimerAction::Beep,
                TimerAction::PauseMedia,
                TimerAction::MuteAudio,
            ],
        ),
        (
            "System & App",
            &[TimerAction::LockScreen, TimerAction::OpenApp],
        ),
        (
            "Power (10s countdown)",
            &[
                TimerAction::Sleep,
                TimerAction::Hibernate,
                TimerAction::SignOut,
                TimerAction::Restart,
                TimerAction::ShutDown,
            ],
        ),
    ];

    let chip_h = px(24.0);
    let chip_gap = px(6.0);
    let mut y = px(40.0);

    for (row_idx, (heading, actions)) in rows.iter().enumerate() {
        add_panel_text(
            gfx, layers, heading, side_pad, y, scale, 10.0, true, ink, 0.55,
        )?;
        let chip_y = y + px(15.0);
        let mut x = side_pad;

        for &action in *actions {
            let selected = timer.on_finish == action;
            let lbl = gfx.text_brush_sized(action.label(), scale, 10.5, selected, ink)?;
            let w = lbl.width + px(14.0);
            let fill = if selected {
                rgba(
                    accent.R,
                    accent.G,
                    accent.B,
                    if geometry.light { 58 } else { 74 },
                )
            } else {
                geometry.control_fill()
            };
            add_rounded_box(
                c,
                layers,
                x,
                chip_y,
                w,
                chip_h,
                chip_h / 2.0,
                fill,
                Some(geometry.border()),
            )?;
            add_visual(
                c,
                layers,
                &lbl.brush.cast()?,
                x + (w - lbl.width) / 2.0,
                chip_y + (chip_h - lbl.height) / 2.0,
                lbl.width,
                lbl.height,
            )?
            .SetOpacity(if selected { 0.98 } else { 0.80 })?;
            hits.push(geometry.hit(
                x,
                chip_y,
                w,
                chip_h,
                IslandAction::TimerSelectAction(action),
            ));
            x += w + chip_gap;
        }

        // In Row 2 ("System & App"), place the clickable [Choose app...] picker right next to Open App.
        if row_idx == 1 {
            let max_w = (geometry.width - side_pad - x - px(14.0)).max(px(64.0));
            let pick_text = format!("📁 {}", short_app_name(timer_app_target));
            let pick_lbl = gfx.text_brush_fitted(&pick_text, scale, 10.5, false, ink, max_w)?;
            let pick_w = pick_lbl.width + px(14.0);
            add_rounded_box(
                c,
                layers,
                x,
                chip_y,
                pick_w,
                chip_h,
                chip_h / 2.0,
                geometry.control_fill(),
                Some(geometry.border()),
            )?;
            add_visual(
                c,
                layers,
                &pick_lbl.brush.cast()?,
                x + px(7.0),
                chip_y + (chip_h - pick_lbl.height) / 2.0,
                pick_lbl.width,
                pick_lbl.height,
            )?
            .SetOpacity(0.88)?;
            hits.push(geometry.hit(x, chip_y, pick_w, chip_h, IslandAction::TimerPickApp));
        }

        y += px(49.0);
    }

    Ok(())
}
