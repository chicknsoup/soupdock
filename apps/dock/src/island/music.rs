//! Dynamic Island — Music compact trigger, bubble helpers, album art accent color,
//! and retained 4-bar WASAPI audio equalizer visualizer.

use anyhow::Result;
use windows::{
    UI::{
        Color,
        Composition::{
            CompositionRoundedRectangleGeometry, CompositionSurfaceBrush, VisualCollection,
        },
    },
    core::Interface,
};
use windows_numerics::Vector2;

use super::{BUBBLE_MUSIC_WIDTH, IslandGeometry};
use crate::{
    gfx::{Gfx, Ink, LabelBrush},
    media::Track,
    menubar::{add_visual, retained_rounded_box, rgba},
    strings,
};

pub(crate) fn track_title(track: &Track) -> &str {
    if track.title.trim().is_empty() {
        strings::text().media_title
    } else {
        &track.title
    }
}

/// Resolves a readable accent color for `track`, using its extracted album-art
/// accent when available or a clean theme-aware fallback otherwise.
pub(crate) fn track_accent_color(track: &Track, light: bool) -> Color {
    if let Some((r, g, b)) = track.accent {
        if light {
            // Deepen slightly so accent stays crisp on bright glass surfaces.
            rgba(
                (f32::from(r) * 0.78) as u8,
                (f32::from(g) * 0.78) as u8,
                (f32::from(b) * 0.78) as u8,
                240,
            )
        } else {
            rgba(r, g, b, 245)
        }
    } else if light {
        rgba(56, 138, 86, 235)
    } else {
        rgba(167, 212, 137, 245)
    }
}

const SILENCE_PEAK: f32 = 0.002;
const SILENCE_TICKS: u8 = 16;
const HEIGHT_EPSILON: f32 = 0.15;

/// Retained DirectComposition geometries for the 4 compact equalizer bars.
/// Updated at ~20 Hz from live WASAPI output peak with zero visual-tree rebuilds.
pub(crate) struct VisualizerControls {
    bars: [CompositionRoundedRectangleGeometry; 4],
    bar_width: f32,
    min_height: f32,
    max_height: f32,
    phase: f32,
    smoothed_peak: f32,
    last_heights: [f32; 4],
    silent_ticks: u8,
}

impl VisualizerControls {
    pub(crate) fn is_idle(&self) -> bool {
        self.silent_ticks >= SILENCE_TICKS && self.smoothed_peak == 0.0
    }

    pub(crate) fn update(&mut self, peak: f32, playing: bool) -> Result<()> {
        let audible = playing && peak >= SILENCE_PEAK;
        if audible {
            self.silent_ticks = 0;
        } else if playing {
            self.silent_ticks = self.silent_ticks.saturating_add(1);
        } else {
            self.silent_ticks = SILENCE_TICKS;
        }
        let active = playing && self.silent_ticks < SILENCE_TICKS;

        let target = if active {
            // Boost quiet signals gently so normal listening volume dances visibly.
            (peak.clamp(0.0, 1.0).powf(0.65)).max(0.14)
        } else {
            0.0
        };
        let alpha = if target > self.smoothed_peak {
            0.55
        } else {
            0.25
        };
        self.smoothed_peak += (target - self.smoothed_peak) * alpha;
        if !active && self.smoothed_peak < 0.005 {
            self.smoothed_peak = 0.0;
        }
        let moving = active || self.smoothed_peak > 0.0;
        if moving {
            // 0.525 at 20 Hz matches the former 0.42 step at 25 Hz.
            self.phase = (self.phase + 0.525) % std::f32::consts::TAU;
        }
        let span = (self.max_height - self.min_height).max(1.0);
        let weights = [0.78_f32, 1.0, 0.88, 0.68];
        let phase_offsets = [0.0_f32, 1.35, 2.55, 3.85];

        for (i, bar) in self.bars.iter().enumerate() {
            let h = if moving {
                let wave = 0.55 + 0.45 * (self.phase + phase_offsets[i]).sin().abs();
                (self.min_height + span * self.smoothed_peak * weights[i] * wave)
                    .clamp(self.min_height, self.max_height)
            } else {
                self.min_height
            };
            if (h - self.last_heights[i]).abs() < HEIGHT_EPSILON {
                continue;
            }
            self.last_heights[i] = h;
            let y = (self.max_height - h) / 2.0;
            bar.SetSize(Vector2::new(self.bar_width, h))?;
            bar.SetOffset(Vector2::new(0.0, y))?;
        }
        Ok(())
    }
}

fn visualizer_metrics(px: impl Fn(f32) -> f32) -> (f32, f32, f32) {
    let bar_width = px(2.5).max(2.0);
    let gap = px(2.0).max(1.5);
    let total_width = bar_width * 4.0 + gap * 3.0;
    (bar_width, gap, total_width)
}

fn build_visualizer_bars(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    x: f32,
    container_height: f32,
    accent: Color,
    playing: bool,
) -> Result<VisualizerControls> {
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let (bar_width, gap, _) = visualizer_metrics(px);
    let max_height = px(13.0).min(container_height - px(6.0)).max(px(6.0));
    let min_height = px(3.0).max(2.0);
    let top = ((container_height - max_height) / 2.0).round();

    let mut geometries = Vec::with_capacity(4);
    for i in 0..4 {
        let bx = x + i as f32 * (bar_width + gap);
        let (_, rect) = retained_rounded_box(
            c,
            layers,
            bx,
            top,
            bar_width,
            max_height,
            bar_width / 2.0,
            accent,
            None,
        )?;
        geometries.push(rect);
    }
    let bars: [CompositionRoundedRectangleGeometry; 4] = geometries
        .try_into()
        .map_err(|_| anyhow::anyhow!("visualizer bars"))?;
    let mut controls = VisualizerControls {
        bars,
        bar_width,
        min_height,
        max_height,
        phase: 0.0,
        smoothed_peak: if playing { 0.35 } else { 0.0 },
        last_heights: [0.0; 4],
        silent_ticks: 0,
    };
    controls.update(if playing { 0.35 } else { 0.0 }, playing)?;
    Ok(controls)
}

pub(crate) struct BubbleMusic {
    pub artwork_size: f32,
    pub label: LabelBrush,
    pub width: f32,
}

pub(crate) fn prepare_bubble_music(
    gfx: &Gfx,
    scale: f32,
    light: bool,
    track: &Track,
    visualizer_enabled: bool,
) -> Result<BubbleMusic> {
    let px = |v: f32| (v * scale).round();
    let ink = if light { Ink::Dark } else { Ink::Light };
    let artwork_size = px(18.0);
    let left_pad = px(10.0);
    let gap = px(6.0);
    let (_, _, viz_width) = visualizer_metrics(px);
    let viz_reserve = if visualizer_enabled {
        viz_width + px(10.0)
    } else {
        0.0
    };
    let right_pad = px(12.0) + viz_reserve;
    let max_text =
        (px(BUBBLE_MUSIC_WIDTH) - left_pad - artwork_size - gap - right_pad).max(px(18.0));
    let label = gfx.text_brush_fitted(track_title(track), scale, 11.5, true, ink, max_text)?;
    let width = (left_pad + artwork_size + gap + label.width + right_pad)
        .min(px(BUBBLE_MUSIC_WIDTH))
        .ceil();
    Ok(BubbleMusic {
        artwork_size,
        label,
        width,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_compact_player(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    width: f32,
    height: f32,
    track: &Track,
    cover: Option<&CompositionSurfaceBrush>,
    visualizer_enabled: bool,
) -> Result<Option<VisualizerControls>> {
    let c = &gfx.compositor;
    let px = |v| geometry.px(v);
    let ink = geometry.ink();
    let side = px(18.0).min(height).min(width);
    let x = px(23.0) + side;
    let show_viz = visualizer_enabled && width >= px(80.0);
    let (_, _, viz_width) = visualizer_metrics(px);
    let right_margin = px(22.0);
    let right_pad = if show_viz {
        right_margin + viz_width + px(8.0)
    } else {
        px(16.0)
    };
    let show_title = width > x + px(18.0) + if show_viz { viz_width + px(12.0) } else { 0.0 };
    let note_x = if show_title || show_viz {
        px(18.0)
    } else {
        (width - side) / 2.0
    };
    if let Some(cover) = cover {
        add_visual(
            c,
            layers,
            &cover.cast()?,
            note_x,
            (height - side) / 2.0,
            side,
            side,
        )?
        .SetOpacity(if track.playing { 1.0 } else { 0.7 })?;
    }
    if show_title {
        let label = gfx.text_brush_fitted(
            track_title(track),
            geometry.scale,
            11.5,
            true,
            ink,
            (width - x - right_pad).max(px(16.0)),
        )?;
        add_visual(
            c,
            layers,
            &label.brush.cast()?,
            x,
            (height - label.height) / 2.0,
            label.width,
            label.height,
        )?;
    }
    if show_viz {
        let accent = track_accent_color(track, geometry.light);
        let viz_x = (width - right_margin - viz_width).max(x);
        return Ok(Some(build_visualizer_bars(
            gfx,
            layers,
            geometry,
            viz_x,
            height,
            accent,
            track.playing,
        )?));
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_bubble_player(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    height: f32,
    track: &Track,
    prepared: &BubbleMusic,
    cover: Option<&CompositionSurfaceBrush>,
    visualizer_enabled: bool,
) -> Result<Option<VisualizerControls>> {
    let width = geometry.width;
    let c = &gfx.compositor;
    let px = |v| geometry.px(v);
    let ink = geometry.ink();
    let side = prepared.artwork_size.min(height).min(width);
    let left_pad = px(10.0);
    let gap = px(6.0);
    let show_viz = visualizer_enabled && width >= px(64.0);
    let (_, _, viz_width) = visualizer_metrics(px);
    let right_margin = px(12.0);
    let right_pad = if show_viz {
        right_margin + viz_width + px(6.0)
    } else {
        px(8.0)
    };
    let text_x = left_pad + side + gap;
    let max_label_width = width - text_x - right_pad;
    let show_title = max_label_width >= px(18.0);
    let note_x = if show_title || show_viz {
        left_pad
    } else {
        (width - side) / 2.0
    };
    if let Some(cover) = cover {
        add_visual(
            c,
            layers,
            &cover.cast()?,
            note_x,
            (height - side) / 2.0,
            side,
            side,
        )?
        .SetOpacity(if track.playing { 1.0 } else { 0.7 })?;
    }
    if show_title {
        let fitted;
        let label = if prepared.label.width <= max_label_width {
            &prepared.label
        } else {
            fitted = gfx.text_brush_fitted(
                track_title(track),
                geometry.scale,
                11.5,
                true,
                ink,
                max_label_width,
            )?;
            &fitted
        };
        add_visual(
            c,
            layers,
            &label.brush.cast()?,
            text_x,
            (height - label.height) / 2.0,
            label.width,
            label.height,
        )?;
    }
    if show_viz {
        let accent = track_accent_color(track, geometry.light);
        let viz_x = (width - right_margin - viz_width).max(text_x);
        return Ok(Some(build_visualizer_bars(
            gfx,
            layers,
            geometry,
            viz_x,
            height,
            accent,
            track.playing,
        )?));
    }
    Ok(None)
}
