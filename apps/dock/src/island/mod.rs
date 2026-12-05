//! Dynamic Island architecture: multi-tab state, compact priority, geometry,
//! and panel modules (`music`, `usage`, and upcoming `shelf`, `timer`, `clipboard`).

pub mod clipboard;
pub mod music;
pub mod shelf;
pub mod timer;
pub mod usage;

use anyhow::Result;
use windows::{
    UI::{Color, Composition::VisualCollection},
    core::Interface,
};

use crate::{
    gfx::{Gfx, Ink},
    media::Control as MediaControl,
    menubar::{add_rounded_box, add_visual, rgba},
    strings,
};

pub(crate) const ISLAND_SINGLE_WIDTH: f32 = 145.0;
pub(crate) const ISLAND_EXPANDED_WIDTH: f32 = 440.0;
pub(crate) const ISLAND_ROW_HEIGHT: f32 = 118.0;
pub(crate) const BUBBLE_MUSIC_WIDTH: f32 = 164.0;
pub(crate) const BUBBLE_USAGE_PADDING: f32 = 16.0;
pub(crate) const BUBBLE_PROVIDER_WIDTH: f32 = 62.0;
pub(crate) const TAB_BAR_HEIGHT: f32 = 32.0;
pub(crate) const IDLE_NOTCH_WIDTH: f32 = 88.0;
pub(crate) const IDLE_BUBBLE_WIDTH: f32 = 44.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IslandTab {
    Music,
    Shelf,
    Timer,
    Clipboard,
    Usage,
    /// The volume slider under the speaker icon (issue #55): not opened
    /// from the island, so it has no trigger or tab there.
    Volume,
}

impl IslandTab {
    pub(crate) fn label(self) -> &'static str {
        let text = strings::text();
        match self {
            Self::Music => text.media_title,
            Self::Shelf => "Shelf",
            Self::Timer => "Timer",
            Self::Clipboard => "Clipboard",
            Self::Usage => text.usage_title,
            Self::Volume => "",
        }
    }

    pub(crate) fn glyph(self) -> char {
        match self {
            Self::Music => '\u{E8D6}',     // Music note
            Self::Shelf => '\u{E8B7}',     // Folder / Shelf
            Self::Timer => '\u{E916}',     // Stopwatch / Focus timer
            Self::Clipboard => '\u{E77F}', // Clipboard
            Self::Usage => '\u{E9D9}',     // Analytics / AI usage
            Self::Volume => '\u{E767}',
        }
    }
}

/// Display priority for the compact Dynamic Island pill.
/// Higher variants take precedence over lower ones.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum IslandPriority {
    Idle = 0,
    Usage = 1,
    Music = 2,
    Timer = 3,
    Alert = 4,
    FileDrag = 5,
}

/// Live signals used to compute compact pill priority.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CompactSignals {
    pub dragging_file: bool,
    pub urgent_alert: bool,
    pub timer_running: bool,
    pub music_playing: bool,
    pub has_music: bool,
    pub has_usage: bool,
}

/// Feature and content availability for the Dynamic Island.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct IslandAvailability {
    pub music: bool,
    pub usage: bool,
    pub volume: bool,
    pub shelf: bool,
    pub timer: bool,
    pub clipboard: bool,
    pub always_visible: bool,
}

impl IslandAvailability {
    /// Ordered tabs shown in the expanded Island tab bar (excluding standalone `Volume`).
    pub(crate) fn expanded_tabs(self) -> Vec<IslandTab> {
        let mut tabs = Vec::with_capacity(5);
        if self.music {
            tabs.push(IslandTab::Music);
        }
        if self.shelf {
            tabs.push(IslandTab::Shelf);
        }
        if self.timer {
            tabs.push(IslandTab::Timer);
        }
        if self.clipboard {
            tabs.push(IslandTab::Clipboard);
        }
        if self.usage {
            tabs.push(IslandTab::Usage);
        }
        tabs
    }

    /// True when the expanded panel should render the multi-tab switcher strip.
    pub(crate) fn show_tab_bar(self, open: Option<IslandTab>) -> bool {
        matches!(
            open,
            Some(
                IslandTab::Music
                    | IslandTab::Shelf
                    | IslandTab::Timer
                    | IslandTab::Clipboard
                    | IslandTab::Usage
            )
        ) && self.expanded_tabs().len() > 1
    }

    /// Returns the next (`delta > 0`) or previous (`delta < 0`) available tab, wrapping around.
    pub(crate) fn adjacent_tab(self, current: IslandTab, delta: i8) -> Option<IslandTab> {
        let tabs = self.expanded_tabs();
        if tabs.len() < 2 || delta == 0 {
            return None;
        }
        let pos = tabs.iter().position(|&tab| tab == current)?;
        let len = tabs.len() as isize;
        let step = if delta > 0 { 1 } else { -1 };
        let next = ((pos as isize + step).rem_euclid(len)) as usize;
        Some(tabs[next])
    }

    /// Computes the highest-priority compact activity according to the Island hierarchy:
    /// 1. File drag over top edge -> `FileDrag`
    /// 2. Urgent alert / timer finished / agent needs input -> `Alert`
    /// 3. Focus timer running -> `Timer`
    /// 4. Music playing -> `Music`
    /// 5. AI usage / paused music / idle -> `Usage` or `Idle`
    #[allow(dead_code)]
    pub(crate) fn compact_priority(self, signals: CompactSignals) -> IslandPriority {
        if self.shelf && signals.dragging_file {
            IslandPriority::FileDrag
        } else if signals.urgent_alert {
            IslandPriority::Alert
        } else if self.timer && signals.timer_running {
            IslandPriority::Timer
        } else if self.music && signals.music_playing {
            IslandPriority::Music
        } else if self.usage && signals.has_usage {
            IslandPriority::Usage
        } else if self.music && signals.has_music {
            IslandPriority::Music
        } else {
            IslandPriority::Idle
        }
    }

    /// Keep `open` only if its backing content is still available.
    pub(crate) fn validate_open(self, open: Option<IslandTab>) -> Option<IslandTab> {
        open.filter(|tab| match tab {
            IslandTab::Music => self.music,
            IslandTab::Shelf => self.shelf,
            IslandTab::Timer => self.timer,
            IslandTab::Clipboard => self.clipboard,
            IslandTab::Usage => self.usage,
            IslandTab::Volume => self.volume,
        })
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct Span {
    pub left: f32,
    pub right: f32,
}

impl Span {
    pub(crate) fn width(self) -> f32 {
        self.right - self.left
    }

    pub(crate) fn fraction(self, x: f32) -> Option<f64> {
        (x.is_finite() && self.width() > 0.0)
            .then(|| f64::from(((x - self.left) / self.width()).clamp(0.0, 1.0)))
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct VolumeTrack {
    pub center_x: f32,
    pub top: f32,
    pub bottom: f32,
    pub horizontal: Option<Span>,
}

#[derive(Clone, Copy)]
pub(crate) enum IslandAction {
    Toggle(IslandTab),
    SwitchTab(IslandTab),
    Media(MediaControl),
    Volume(VolumeTrack),
    Seek(Span),
    Mute,
    Refresh,
    ScrollUsage(i8),
    ShelfDragItem(usize),
    ShelfDragAll,
    ShelfRemove(usize),
    ShelfClear,
    ShelfPage(i8),
    TimerStartPause,
    TimerReset,
    TimerPreset(u32),
    TimerAddMinutes(u32),
    TimerSnooze(u32),
    TimerDone,
    TimerToggleMode,
    TimerToggleActionPicker,
    TimerSelectAction(muelle_core::timer::TimerAction),
    TimerPickApp,
    TimerCancelAction,
    ClipboardPaste(u64),
    ClipboardOpenFull,
}

#[derive(Clone, Copy)]
pub(crate) struct IslandHit {
    pub bounds: (f32, f32, f32, f32),
    pub action: IslandAction,
}

impl IslandHit {
    pub(crate) fn at(&self, x: f32, y: f32) -> bool {
        let (left, top, right, bottom) = self.bounds;
        x >= left && x < right && y >= top && y < bottom
    }
}

#[derive(Clone, Copy)]
pub(crate) struct IslandGeometry {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub scale: f32,
    pub light: bool,
}

impl IslandGeometry {
    pub(crate) fn from_parts(span: Span, top: f32, scale: f32, light: bool) -> Self {
        Self {
            left: span.left,
            top,
            width: span.width(),
            scale,
            light,
        }
    }

    pub(crate) fn hit(
        self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        action: IslandAction,
    ) -> IslandHit {
        let left = self.left + x;
        let top = self.top + y;
        IslandHit {
            bounds: (left, top, left + width, top + height),
            action,
        }
    }

    pub(crate) fn px(self, logical: f32) -> f32 {
        (logical * self.scale).round()
    }

    pub(crate) fn ink(self) -> Ink {
        if self.light { Ink::Dark } else { Ink::Light }
    }

    pub(crate) fn control_fill(self) -> Color {
        if self.light {
            rgba(0, 0, 0, 18)
        } else {
            rgba(255, 255, 255, 27)
        }
    }

    pub(crate) fn border(self) -> Color {
        if self.light {
            rgba(35, 57, 83, 31)
        } else {
            rgba(223, 237, 255, 37)
        }
    }
}

pub(crate) fn toggle_panel(open: Option<IslandTab>, clicked: IslandTab) -> Option<IslandTab> {
    (open != Some(clicked)).then_some(clicked)
}

/// Draws the compact multi-tab switcher pill bar at the top of an expanded Island panel.
/// Returns the vertical offset (in physical px) reserved for the tab bar, and appends
/// `IslandAction::SwitchTab` hit zones to `hits`.
pub(crate) fn draw_tab_bar(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    active: IslandTab,
    tabs: &[IslandTab],
    hits: &mut Vec<IslandHit>,
) -> Result<f32> {
    if tabs.len() < 2 {
        return Ok(0.0);
    }
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let ink = geometry.ink();
    let pad_x = px(10.0);
    let gap = px(4.0);
    let pill_h = px(22.0);
    let top = px(10.0);

    let mut labels = Vec::with_capacity(tabs.len());
    let mut total_width = 0.0_f32;
    for (index, &tab) in tabs.iter().enumerate() {
        let label = gfx.text_brush_sized(tab.label(), geometry.scale, 11.0, tab == active, ink)?;
        let item_w = label.width + pad_x * 2.0;
        if index > 0 {
            total_width += gap;
        }
        total_width += item_w;
        labels.push((tab, label, item_w));
    }

    let track_pad = px(3.0);
    let track_w = (total_width + track_pad * 2.0).min(geometry.width - px(32.0));
    let track_x = ((geometry.width - track_w) / 2.0).round();
    let track_fill = if geometry.light {
        rgba(0, 0, 0, 10)
    } else {
        rgba(255, 255, 255, 14)
    };
    add_rounded_box(
        c,
        layers,
        track_x,
        top - track_pad,
        track_w,
        pill_h + track_pad * 2.0,
        (pill_h + track_pad * 2.0) / 2.0,
        track_fill,
        Some(geometry.border()),
    )?;

    let mut x = track_x + track_pad;
    for (tab, label, item_w) in labels {
        let is_active = tab == active;
        if is_active {
            add_rounded_box(
                c,
                layers,
                x,
                top,
                item_w,
                pill_h,
                pill_h / 2.0,
                geometry.control_fill(),
                Some(geometry.border()),
            )?;
        }
        add_visual(
            c,
            layers,
            &label.brush.cast()?,
            x + (item_w - label.width) / 2.0,
            top + (pill_h - label.height) / 2.0,
            label.width,
            label.height,
        )?
        .SetOpacity(if is_active { 0.96 } else { 0.58 })?;
        hits.push(geometry.hit(
            x,
            top - track_pad,
            item_w,
            pill_h + track_pad * 2.0,
            IslandAction::SwitchTab(tab),
        ));
        x += item_w + gap;
    }

    Ok(px(TAB_BAR_HEIGHT))
}

/// Draws the NotchPixel-style centered monochrome icon tab strip inside the top
/// `bar_height` region (`y = 0..bar_height`) of the unified expanded Notch.
/// Clicking an inactive icon switches tabs; clicking the active icon collapses the Notch.
pub(crate) fn draw_notch_tab_bar(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    bar_height: f32,
    active: IslandTab,
    tabs: &[IslandTab],
    hits: &mut Vec<IslandHit>,
) -> Result<()> {
    if tabs.is_empty() {
        return Ok(());
    }
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let ink = geometry.ink();
    let item_w = px(32.0);
    let gap = px(6.0);
    let total_w = item_w * tabs.len() as f32 + gap * tabs.len().saturating_sub(1) as f32;
    let mut x = ((geometry.width - total_w) / 2.0).round();

    for &tab in tabs {
        let is_active = tab == active;
        let icon = gfx.glyph_brush(&[(tab.glyph(), 1.0)], geometry.scale * 0.92, ink)?;
        let icon_y = ((bar_height - icon.height) / 2.0 - px(1.0)).max(px(2.0));
        add_visual(
            c,
            layers,
            &icon.brush.cast()?,
            x + (item_w - icon.width) / 2.0,
            icon_y,
            icon.width,
            icon.height,
        )?
        .SetOpacity(if is_active { 0.98 } else { 0.45 })?;

        if is_active {
            let dot = px(3.0).max(2.0);
            let dot_color = if geometry.light {
                rgba(27, 34, 45, 235)
            } else {
                rgba(255, 255, 255, 240)
            };
            add_rounded_box(
                c,
                layers,
                x + (item_w - dot) / 2.0,
                bar_height - dot - px(2.0),
                dot,
                dot,
                dot / 2.0,
                dot_color,
                None,
            )?;
        }

        let action = if is_active {
            IslandAction::Toggle(tab)
        } else {
            IslandAction::SwitchTab(tab)
        };
        hits.push(geometry.hit(x, 0.0, item_w, bar_height, action));
        x += item_w + gap;
    }

    Ok(())
}

/// Draws a subtle resting indicator inside the always-visible idle pill when no
/// live activity is active.
pub(crate) fn draw_idle_pill(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    height: f32,
) -> Result<()> {
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let bar_w = px(22.0).min((geometry.width - px(16.0)).max(px(8.0)));
    let bar_h = px(3.0).max(2.0);
    let fill = if geometry.light {
        rgba(27, 34, 45, 72)
    } else {
        rgba(255, 255, 255, 92)
    };
    add_rounded_box(
        c,
        layers,
        (geometry.width - bar_w) / 2.0,
        (height - bar_h) / 2.0,
        bar_w,
        bar_h,
        bar_h / 2.0,
        fill,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_priority_follows_hierarchy() {
        let all = IslandAvailability {
            music: true,
            usage: true,
            volume: true,
            shelf: true,
            timer: true,
            clipboard: true,
            always_visible: true,
        };

        assert_eq!(
            all.compact_priority(CompactSignals {
                dragging_file: true,
                urgent_alert: true,
                timer_running: true,
                music_playing: true,
                has_music: true,
                has_usage: true,
            }),
            IslandPriority::FileDrag
        );
        assert_eq!(
            all.compact_priority(CompactSignals {
                urgent_alert: true,
                timer_running: true,
                music_playing: true,
                has_music: true,
                has_usage: true,
                ..Default::default()
            }),
            IslandPriority::Alert
        );
        assert_eq!(
            all.compact_priority(CompactSignals {
                timer_running: true,
                music_playing: true,
                has_music: true,
                has_usage: true,
                ..Default::default()
            }),
            IslandPriority::Timer
        );
        assert_eq!(
            all.compact_priority(CompactSignals {
                music_playing: true,
                has_music: true,
                has_usage: true,
                ..Default::default()
            }),
            IslandPriority::Music
        );
        assert_eq!(
            all.compact_priority(CompactSignals {
                has_usage: true,
                ..Default::default()
            }),
            IslandPriority::Usage
        );
        assert_eq!(
            all.compact_priority(CompactSignals::default()),
            IslandPriority::Idle
        );
    }

    #[test]
    fn adjacent_tab_wraps_and_respects_availability() {
        let both = IslandAvailability {
            music: true,
            usage: true,
            ..Default::default()
        };
        assert_eq!(
            both.adjacent_tab(IslandTab::Music, 1),
            Some(IslandTab::Usage)
        );
        assert_eq!(
            both.adjacent_tab(IslandTab::Usage, 1),
            Some(IslandTab::Music)
        );
        assert_eq!(
            both.adjacent_tab(IslandTab::Music, -1),
            Some(IslandTab::Usage)
        );

        let single = IslandAvailability {
            music: true,
            usage: false,
            ..Default::default()
        };
        assert!(!single.show_tab_bar(Some(IslandTab::Music)));
        assert_eq!(single.adjacent_tab(IslandTab::Music, 1), None);
    }
}
