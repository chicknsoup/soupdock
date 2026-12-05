//! Dynamic Island — Clipboard pill toast (1.8s) & quick-access tab (recent 4 items).

use std::{path::Path, sync::Arc};

use anyhow::Result;
use muelle_shell::{
    clipboard::{ClipContent, ClipEntry},
    icons::IconImage,
};
use windows::{UI::Composition::VisualCollection, core::Interface};
use windows_numerics::Vector2;

use super::{IslandAction, IslandGeometry, IslandHit};
use crate::{
    gfx::Gfx,
    menubar::{add_panel_text, add_rounded_box, add_visual, rgba},
};

pub(crate) const CLIPBOARD_PANEL_HEIGHT: f32 = 200.0;
const MAX_QUICK_ITEMS: usize = 4;

#[derive(Clone)]
pub(crate) struct ClipboardToast {
    pub id: u64,
    pub label: String,
    pub thumb: Option<Arc<IconImage>>,
}

pub(crate) fn toast_from_entry(entry: &ClipEntry) -> ClipboardToast {
    let (label, thumb) = match &entry.content {
        ClipContent::Text(_) => ("Copied text".to_owned(), None),
        ClipContent::Image { thumb, .. } => {
            ("Copied image".to_owned(), Some(Arc::new(thumb.clone())))
        }
        ClipContent::Files(files) => {
            let label = if files.len() == 1 {
                "Copied file".to_owned()
            } else {
                format!("Copied {} files", files.len())
            };
            (label, None)
        }
    };
    ClipboardToast {
        id: entry.id,
        label,
        thumb,
    }
}

fn entry_preview(entry: &ClipEntry) -> String {
    match &entry.content {
        ClipContent::Text(text) => {
            let single = text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("(empty text)");
            single.chars().take(64).collect()
        }
        ClipContent::Image { width, height, .. } => format!("Image · {width}×{height}"),
        ClipContent::Files(files) => {
            if let Some(first) = files.first() {
                let name = Path::new(first)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| first.clone());
                if files.len() > 1 {
                    format!("{name} (+{} more)", files.len() - 1)
                } else {
                    name
                }
            } else {
                "Files".to_owned()
            }
        }
    }
}

pub(crate) fn draw_compact_toast(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    height: f32,
    toast: &ClipboardToast,
) -> Result<()> {
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let ink = geometry.ink();
    let accent = if geometry.light {
        rgba(37, 99, 235, 230)
    } else {
        rgba(96, 165, 250, 245)
    };

    let side = px(16.0).min(height - px(6.0));
    let label = gfx.text_brush_fitted(
        &toast.label,
        geometry.scale,
        11.5,
        true,
        ink,
        (geometry.width - px(48.0)).max(px(24.0)),
    )?;
    let gap = px(6.0);
    let total = side + gap + label.width;
    let start_x = ((geometry.width - total) / 2.0).max(px(14.0)).round();

    if let Some(thumb) = &toast.thumb {
        if let Ok(brush) = gfx.icon_brush(thumb, side as u32) {
            let vis = add_visual(
                c,
                layers,
                &brush.cast()?,
                start_x,
                (height - side) / 2.0,
                side,
                side,
            )?;
            let clip = c.CreateRoundedRectangleGeometry()?;
            clip.SetSize(Vector2::new(side, side))?;
            clip.SetCornerRadius(Vector2::new(px(4.0), px(4.0)))?;
            vis.SetClip(&c.CreateGeometricClipWithGeometry(&clip)?)?;
        }
    } else {
        let icon = gfx.glyph_brush(&[('\u{E77F}', 0.92)], geometry.scale, ink)?;
        add_visual(
            c,
            layers,
            &icon.brush.cast()?,
            start_x + (side - icon.width) / 2.0,
            (height - icon.height) / 2.0,
            icon.width,
            icon.height,
        )?;
    }

    add_visual(
        c,
        layers,
        &label.brush.cast()?,
        start_x + side + gap,
        (height - label.height) / 2.0,
        label.width,
        label.height,
    )?;

    // Subtle accent bar at the bottom of the toast pill.
    let bar_w = (geometry.width - px(44.0)).max(px(16.0));
    let bar_h = px(2.0).max(2.0);
    add_rounded_box(
        c,
        layers,
        (geometry.width - bar_w) / 2.0,
        height - bar_h - px(2.0),
        bar_w,
        bar_h,
        bar_h / 2.0,
        accent,
        None,
    )
}

pub(crate) fn draw_clipboard_panel(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    entries: &[ClipEntry],
    hits: &mut Vec<IslandHit>,
) -> Result<()> {
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let ink = geometry.ink();
    let scale = geometry.scale;
    let side_pad = px(22.0);

    add_panel_text(
        gfx,
        layers,
        "Clipboard",
        side_pad,
        px(10.0),
        scale,
        13.0,
        true,
        ink,
        0.95,
    )?;

    // Right-aligned "More..." button to open the full native Clipboard Popup.
    let more_lbl = gfx.text_brush_sized("More...", scale, 10.5, true, ink)?;
    let more_w = more_lbl.width + px(18.0);
    let more_h = px(24.0);
    let more_x = geometry.width - side_pad - more_w;
    let more_y = px(7.0);
    add_rounded_box(
        c,
        layers,
        more_x,
        more_y,
        more_w,
        more_h,
        more_h / 2.0,
        geometry.control_fill(),
        Some(geometry.border()),
    )?;
    add_visual(
        c,
        layers,
        &more_lbl.brush.cast()?,
        more_x + px(9.0),
        more_y + (more_h - more_lbl.height) / 2.0,
        more_lbl.width,
        more_lbl.height,
    )?
    .SetOpacity(0.88)?;
    hits.push(geometry.hit(
        more_x,
        more_y,
        more_w,
        more_h,
        IslandAction::ClipboardOpenFull,
    ));

    let body_x = side_pad;
    let body_w = (geometry.width - side_pad * 2.0).max(px(60.0));
    let body_y = px(40.0);

    if entries.is_empty() {
        let box_h = px(138.0);
        add_rounded_box(
            c,
            layers,
            body_x,
            body_y,
            body_w,
            box_h,
            px(12.0),
            geometry.control_fill(),
            Some(geometry.border()),
        )?;
        let hint = gfx.text_brush_fitted(
            "Copy text, images, or files to see them here",
            scale,
            11.5,
            false,
            ink,
            body_w - px(24.0),
        )?;
        add_visual(
            c,
            layers,
            &hint.brush.cast()?,
            body_x + (body_w - hint.width) / 2.0,
            body_y + (box_h - hint.height) / 2.0,
            hint.width,
            hint.height,
        )?
        .SetOpacity(0.62)?;
        return Ok(());
    }

    let row_step = px(37.0);
    let row_h = px(33.0);
    let icon_side = px(20.0);

    for (index, entry) in entries.iter().take(MAX_QUICK_ITEMS).enumerate() {
        let y = body_y + index as f32 * row_step;
        add_rounded_box(
            c,
            layers,
            body_x,
            y,
            body_w,
            row_h,
            px(9.0),
            geometry.control_fill(),
            Some(geometry.border()),
        )?;

        match &entry.content {
            ClipContent::Image { thumb, .. } => {
                if let Ok(brush) = gfx.icon_brush(thumb, icon_side as u32) {
                    let vis = add_visual(
                        c,
                        layers,
                        &brush.cast()?,
                        body_x + px(8.0),
                        y + (row_h - icon_side) / 2.0,
                        icon_side,
                        icon_side,
                    )?;
                    let clip = c.CreateRoundedRectangleGeometry()?;
                    clip.SetSize(Vector2::new(icon_side, icon_side))?;
                    clip.SetCornerRadius(Vector2::new(px(4.0), px(4.0)))?;
                    vis.SetClip(&c.CreateGeometricClipWithGeometry(&clip)?)?;
                }
            }
            ClipContent::Files(_) => {
                let g = gfx.glyph_brush(&[('\u{E8A5}', 0.85)], scale, ink)?;
                add_visual(
                    c,
                    layers,
                    &g.brush.cast()?,
                    body_x + px(8.0) + (icon_side - g.width) / 2.0,
                    y + (row_h - g.height) / 2.0,
                    g.width,
                    g.height,
                )?
                .SetOpacity(0.82)?;
            }
            ClipContent::Text(_) => {
                let g = gfx.glyph_brush(&[('\u{E8C8}', 0.82)], scale, ink)?;
                add_visual(
                    c,
                    layers,
                    &g.brush.cast()?,
                    body_x + px(8.0) + (icon_side - g.width) / 2.0,
                    y + (row_h - g.height) / 2.0,
                    g.width,
                    g.height,
                )?
                .SetOpacity(0.82)?;
            }
        }

        let preview = entry_preview(entry);
        let text_x = body_x + px(36.0);
        let text_w = (body_w - px(46.0)).max(px(40.0));
        let lbl = gfx.text_brush_fitted(&preview, scale, 11.5, false, ink, text_w)?;
        add_visual(
            c,
            layers,
            &lbl.brush.cast()?,
            text_x,
            y + (row_h - lbl.height) / 2.0,
            lbl.width,
            lbl.height,
        )?
        .SetOpacity(0.92)?;

        hits.push(geometry.hit(
            body_x,
            y,
            body_w,
            row_h,
            IslandAction::ClipboardPaste(entry.id),
        ));
    }

    Ok(())
}
