//! Dynamic Island — Persistent File Shelf (NotchPixel-style horizontal card carousel).

use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use muelle_shell::icons::{self, IconImage};
use windows::{UI::Composition::VisualCollection, core::Interface};

use super::{IslandAction, IslandGeometry, IslandHit};
use crate::{
    gfx::{Gfx, Ink},
    menubar::{add_panel_text, add_rounded_box, add_visual, rgba},
};

const MAX_SHELF_ITEMS: usize = 24;
const CARDS_PER_PAGE: usize = 5;
pub(crate) const SHELF_PANEL_HEIGHT: f32 = 154.0;

#[derive(Clone)]
pub(crate) struct ShelfEntry {
    pub path: String,
    pub name: String,
    pub size_label: String,
    pub exists: bool,
    pub icon: Option<Arc<IconImage>>,
}

#[derive(Clone, Default)]
pub(crate) struct FileShelf {
    entries: Vec<ShelfEntry>,
}

fn shelf_storage_path() -> Option<PathBuf> {
    let appdata = env::var_os("APPDATA")?;
    if appdata.is_empty() {
        return None;
    }
    Some(PathBuf::from(appdata).join("SoupDock").join("shelf.json"))
}

fn normalize_key(path: &str) -> String {
    path.trim()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase()
}

pub(crate) fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn build_entry(path: String) -> ShelfEntry {
    let p = Path::new(&path);
    let name = p
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.clone());
    let (exists, size_label) = match fs::metadata(p) {
        Ok(meta) if meta.is_dir() => (true, "Folder".to_owned()),
        Ok(meta) => (true, format_file_size(meta.len())),
        Err(_) => (false, "Missing".to_owned()),
    };
    let icon = if exists {
        icons::load_icon(&path, 64).ok().map(Arc::new)
    } else {
        None
    };
    ShelfEntry {
        path,
        name,
        size_label,
        exists,
        icon,
    }
}

impl FileShelf {
    /// Loads persisted file paths from `%APPDATA%\SoupDock\shelf.json`.
    pub(crate) fn load() -> Self {
        let Some(storage) = shelf_storage_path() else {
            return Self::default();
        };
        let Ok(raw) = fs::read_to_string(&storage) else {
            return Self::default();
        };
        let Ok(paths) = serde_json::from_str::<Vec<String>>(&raw) else {
            return Self::default();
        };
        let mut shelf = Self::default();
        let _ = shelf.insert_dedup(&paths, false);
        shelf
    }

    fn save(&self) {
        let Some(storage) = shelf_storage_path() else {
            return;
        };
        if let Some(parent) = storage.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let paths: Vec<&str> = self.entries.iter().map(|e| e.path.as_str()).collect();
        if let Ok(json) = serde_json::to_string_pretty(&paths) {
            let _ = fs::write(&storage, json);
        }
    }

    fn insert_dedup(&mut self, paths: &[String], persist: bool) -> usize {
        let mut added = 0;
        for raw in paths {
            if self.entries.len() >= MAX_SHELF_ITEMS {
                break;
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() || !Path::new(trimmed).exists() {
                continue;
            }
            let key = normalize_key(trimmed);
            if self.entries.iter().any(|e| normalize_key(&e.path) == key) {
                continue;
            }
            self.entries.push(build_entry(trimmed.to_owned()));
            added += 1;
        }
        if persist && added > 0 {
            self.save();
        }
        added
    }

    pub(crate) fn add_paths(&mut self, paths: &[String]) -> usize {
        self.insert_dedup(paths, true)
    }

    pub(crate) fn remove_at(&mut self, index: usize) -> bool {
        if index < self.entries.len() {
            self.entries.remove(index);
            self.save();
            true
        } else {
            false
        }
    }

    pub(crate) fn clear(&mut self) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        self.entries.clear();
        self.save();
        true
    }

    /// Re-verifies whether each held file still exists on disk so externally
    /// deleted files never crash and display a clear `Missing` status.
    pub(crate) fn refresh_existence(&mut self) {
        for entry in &mut self.entries {
            let p = Path::new(&entry.path);
            match fs::metadata(p) {
                Ok(meta) => {
                    entry.exists = true;
                    entry.size_label = if meta.is_dir() {
                        "Folder".to_owned()
                    } else {
                        format_file_size(meta.len())
                    };
                }
                Err(_) => {
                    entry.exists = false;
                    entry.size_label = "Missing".to_owned();
                }
            }
        }
    }

    pub(crate) fn path_at(&self, index: usize) -> Option<String> {
        self.entries
            .get(index)
            .filter(|e| Path::new(&e.path).exists())
            .map(|e| e.path.clone())
    }

    pub(crate) fn existing_paths(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|e| Path::new(&e.path).exists())
            .map(|e| e.path.clone())
            .collect()
    }

    pub(crate) fn entries(&self) -> &[ShelfEntry] {
        &self.entries
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

pub(crate) fn shelf_panel_height(_count: usize, _drag_active: bool) -> f32 {
    SHELF_PANEL_HEIGHT
}

pub(crate) fn max_page_offset(count: usize) -> usize {
    count.saturating_sub(CARDS_PER_PAGE)
}

pub(crate) fn draw_compact_shelf(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    height: f32,
    count: usize,
    drag_active: bool,
) -> Result<()> {
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let ink = geometry.ink();
    let glyph = if drag_active { '\u{E896}' } else { '\u{E723}' };
    let icon = gfx.glyph_brush(&[(glyph, 1.0)], geometry.scale, ink)?;
    let text_str = if drag_active {
        "Drop".to_owned()
    } else {
        count.to_string()
    };
    let label = gfx.text_brush_sized(&text_str, geometry.scale, 11.5, true, ink)?;
    let gap = px(5.0);
    let total = icon.width + gap + label.width;
    let start_x = ((geometry.width - total) / 2.0).max(px(6.0));
    add_visual(
        c,
        layers,
        &icon.brush.cast()?,
        start_x,
        (height - icon.height) / 2.0,
        icon.width,
        icon.height,
    )?;
    if start_x + icon.width + gap + label.width <= geometry.width - px(4.0) {
        add_visual(
            c,
            layers,
            &label.brush.cast()?,
            start_x + icon.width + gap,
            (height - label.height) / 2.0,
            label.width,
            label.height,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_shelf_panel(
    gfx: &Gfx,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    panel_height: f32,
    entries: &[ShelfEntry],
    page_offset: usize,
    drag_active: bool,
    hits: &mut Vec<IslandHit>,
) -> Result<()> {
    let c = &gfx.compositor;
    let px = |v: f32| geometry.px(v);
    let ink = geometry.ink();
    let scale = geometry.scale;
    let side_pad = px(22.0);

    // Header row: "Shelf · N files" on left, "Drag All" pill + Clear trash icon on right.
    let title = if drag_active {
        "Drop files here"
    } else {
        "Shelf"
    };
    let title_brush = add_panel_text(
        gfx,
        layers,
        title,
        side_pad,
        px(10.0),
        scale,
        13.5,
        true,
        ink,
        0.96,
    )?;
    if !drag_active && !entries.is_empty() {
        let suffix = if entries.len() == 1 {
            " · 1 file".to_owned()
        } else {
            format!(" · {} files", entries.len())
        };
        add_panel_text(
            gfx,
            layers,
            &suffix,
            side_pad + title_brush.width + px(2.0),
            px(11.0),
            scale,
            12.5,
            false,
            ink,
            0.58,
        )?;
    }

    if !entries.is_empty() && !drag_active {
        let btn_h = px(26.0);
        let btn_y = px(6.0);

        // Trash icon button (Clear all) on the far right.
        let trash_w = px(28.0);
        let trash_x = geometry.width - side_pad - trash_w;
        let trash_glyph = gfx.glyph_brush(&[('\u{E74D}', 0.86)], scale, ink)?;
        add_visual(
            c,
            layers,
            &trash_glyph.brush.cast()?,
            trash_x + (trash_w - trash_glyph.width) / 2.0,
            btn_y + (btn_h - trash_glyph.height) / 2.0,
            trash_glyph.width,
            trash_glyph.height,
        )?
        .SetOpacity(0.72)?;
        hits.push(geometry.hit(trash_x, btn_y, trash_w, btn_h, IslandAction::ShelfClear));

        // High-contrast "Drag All" pill button (NotchPixel style).
        let pill_ink = if geometry.light {
            Ink::Light
        } else {
            Ink::Dark
        };
        let pill_fill = if geometry.light {
            rgba(24, 28, 36, 238)
        } else {
            rgba(244, 246, 250, 242)
        };
        let drag_icon = gfx.glyph_brush(&[('\u{E8DE}', 0.78)], scale, pill_ink)?;
        let drag_label = gfx.text_brush_sized("Drag All", scale, 11.5, true, pill_ink)?;
        let pill_gap = px(5.0);
        let pill_w = px(12.0) + drag_icon.width + pill_gap + drag_label.width + px(12.0);
        let pill_x = trash_x - px(8.0) - pill_w;
        add_rounded_box(
            c,
            layers,
            pill_x,
            btn_y,
            pill_w,
            btn_h,
            btn_h / 2.0,
            pill_fill,
            None,
        )?;
        add_visual(
            c,
            layers,
            &drag_icon.brush.cast()?,
            pill_x + px(12.0),
            btn_y + (btn_h - drag_icon.height) / 2.0,
            drag_icon.width,
            drag_icon.height,
        )?;
        add_visual(
            c,
            layers,
            &drag_label.brush.cast()?,
            pill_x + px(12.0) + drag_icon.width + pill_gap,
            btn_y + (btn_h - drag_label.height) / 2.0,
            drag_label.width,
            drag_label.height,
        )?;
        hits.push(geometry.hit(pill_x, btn_y, pill_w, btn_h, IslandAction::ShelfDragAll));
    }

    let body_x = side_pad;
    let body_w = (geometry.width - side_pad * 2.0).max(px(60.0));
    let body_y = px(42.0);
    let body_h = (panel_height - body_y - px(14.0)).max(px(72.0));

    if drag_active {
        let fill = if geometry.light {
            rgba(37, 99, 235, 22)
        } else {
            rgba(96, 165, 250, 32)
        };
        let border = if geometry.light {
            rgba(37, 99, 235, 165)
        } else {
            rgba(147, 197, 253, 185)
        };
        add_rounded_box(
            c,
            layers,
            body_x,
            body_y,
            body_w,
            body_h,
            px(14.0),
            fill,
            Some(border),
        )?;
        let prompt = gfx.text_brush_fitted(
            "Release to pin files to Shelf",
            scale,
            12.5,
            true,
            ink,
            body_w - px(24.0),
        )?;
        add_visual(
            c,
            layers,
            &prompt.brush.cast()?,
            body_x + (body_w - prompt.width) / 2.0,
            body_y + (body_h - prompt.height) / 2.0,
            prompt.width,
            prompt.height,
        )?
        .SetOpacity(0.94)?;
        return Ok(());
    }

    if entries.is_empty() {
        add_rounded_box(
            c,
            layers,
            body_x,
            body_y,
            body_w,
            body_h,
            px(14.0),
            geometry.control_fill(),
            Some(geometry.border()),
        )?;
        let hint = gfx.text_brush_fitted(
            "Drag files to the top bar to hold them here",
            scale,
            12.0,
            false,
            ink,
            body_w - px(24.0),
        )?;
        add_visual(
            c,
            layers,
            &hint.brush.cast()?,
            body_x + (body_w - hint.width) / 2.0,
            body_y + (body_h - hint.height) / 2.0,
            hint.width,
            hint.height,
        )?
        .SetOpacity(0.62)?;
        return Ok(());
    }

    // Horizontal card carousel (5 cards visible, NotchPixel style).
    let max_offset = max_page_offset(entries.len());
    let offset = page_offset.min(max_offset);
    let visible = entries.len().saturating_sub(offset).min(CARDS_PER_PAGE);
    let card_gap = px(8.0);
    let card_w = ((body_w - card_gap * (CARDS_PER_PAGE as f32 - 1.0)) / CARDS_PER_PAGE as f32)
        .floor()
        .max(px(48.0));
    let icon_side = px(54.0).min(card_w - px(8.0));

    for slot in 0..visible {
        let abs_index = offset + slot;
        let entry = &entries[abs_index];
        let card_x = body_x + slot as f32 * (card_w + card_gap);

        let icon_x = card_x + (card_w - icon_side) / 2.0;
        let icon_y = body_y + px(8.0);
        if let Some(icon) = &entry.icon {
            if let Ok(brush) = gfx.icon_brush(icon, icon_side as u32) {
                add_visual(
                    c,
                    layers,
                    &brush.cast()?,
                    icon_x,
                    icon_y,
                    icon_side,
                    icon_side,
                )?
                .SetOpacity(if entry.exists { 1.0 } else { 0.35 })?;
            }
        } else {
            let fallback = gfx.glyph_brush(&[('\u{E8A5}', 1.8)], scale, ink)?;
            add_visual(
                c,
                layers,
                &fallback.brush.cast()?,
                card_x + (card_w - fallback.width) / 2.0,
                icon_y + (icon_side - fallback.height) / 2.0,
                fallback.width,
                fallback.height,
            )?
            .SetOpacity(if entry.exists { 0.85 } else { 0.35 })?;
        }

        let caption = if entry.exists {
            entry.name.as_str()
        } else {
            "Missing"
        };
        let label = gfx.text_brush_fitted(caption, scale, 11.0, false, ink, card_w - px(4.0))?;
        add_visual(
            c,
            layers,
            &label.brush.cast()?,
            card_x + (card_w - label.width) / 2.0,
            icon_y + icon_side + px(8.0),
            label.width,
            label.height,
        )?
        .SetOpacity(if entry.exists { 0.88 } else { 0.5 })?;

        let rm_size = px(16.0);
        let rm_x = card_x + card_w - rm_size - px(2.0);
        let rm_y = body_y + px(2.0);
        let rm_glyph = gfx.glyph_brush(&[('\u{E711}', 0.52)], scale, ink)?;
        add_visual(
            c,
            layers,
            &rm_glyph.brush.cast()?,
            rm_x + (rm_size - rm_glyph.width) / 2.0,
            rm_y + (rm_size - rm_glyph.height) / 2.0,
            rm_glyph.width,
            rm_glyph.height,
        )?
        .SetOpacity(0.45)?;
        hits.push(geometry.hit(
            rm_x,
            rm_y,
            rm_size,
            rm_size,
            IslandAction::ShelfRemove(abs_index),
        ));

        if entry.exists {
            hits.push(geometry.hit(
                card_x,
                body_y + rm_size,
                card_w,
                (body_h - rm_size).max(px(24.0)),
                IslandAction::ShelfDragItem(abs_index),
            ));
        }
    }

    // Circular carousel paging chevrons (< / >) when there are more than 5 files.
    let nav_size = px(28.0);
    let nav_y = body_y + px(8.0) + (icon_side - nav_size) / 2.0;
    let nav_fill = if geometry.light {
        rgba(24, 28, 36, 210)
    } else {
        rgba(38, 42, 52, 230)
    };
    let nav_ink = Ink::Light;
    if offset > 0 {
        let nav_x = body_x + px(2.0);
        add_rounded_box(
            c,
            layers,
            nav_x,
            nav_y,
            nav_size,
            nav_size,
            nav_size / 2.0,
            nav_fill,
            Some(geometry.border()),
        )?;
        let arrow = gfx.glyph_brush(&[('\u{E76B}', 0.72)], scale, nav_ink)?;
        add_visual(
            c,
            layers,
            &arrow.brush.cast()?,
            nav_x + (nav_size - arrow.width) / 2.0,
            nav_y + (nav_size - arrow.height) / 2.0,
            arrow.width,
            arrow.height,
        )?;
        hits.push(geometry.hit(
            nav_x,
            nav_y,
            nav_size,
            nav_size,
            IslandAction::ShelfPage(-1),
        ));
    }
    if offset < max_offset {
        let nav_x = body_x + body_w - nav_size - px(2.0);
        add_rounded_box(
            c,
            layers,
            nav_x,
            nav_y,
            nav_size,
            nav_size,
            nav_size / 2.0,
            nav_fill,
            Some(geometry.border()),
        )?;
        let arrow = gfx.glyph_brush(&[('\u{E76C}', 0.72)], scale, nav_ink)?;
        add_visual(
            c,
            layers,
            &arrow.brush.cast()?,
            nav_x + (nav_size - arrow.width) / 2.0,
            nav_y + (nav_size - arrow.height) / 2.0,
            arrow.width,
            arrow.height,
        )?;
        hits.push(geometry.hit(nav_x, nav_y, nav_size, nav_size, IslandAction::ShelfPage(1)));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_file_size_renders_human_units() {
        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(2048), "2 KB");
        assert_eq!(format_file_size(3 * 1024 * 1024 / 2), "1.5 MB");
        assert_eq!(format_file_size(2 * 1024 * 1024 * 1024), "2.0 GB");
    }

    #[test]
    fn normalize_key_deduplicates_case_and_trailing_slashes() {
        assert_eq!(
            normalize_key(r"C:\Users\Demo\Folder\"),
            normalize_key(r"c:\users\demo\folder")
        );
    }

    #[test]
    fn shelf_deduplicates_existing_paths_and_handles_removal() {
        let temp = env::temp_dir();
        let path_a = temp.to_string_lossy().into_owned();
        let mut shelf = FileShelf::default();
        assert_eq!(
            shelf.insert_dedup(&[path_a.clone(), path_a.to_uppercase()], false),
            1
        );
        assert_eq!(shelf.len(), 1);
        assert!(shelf.entries()[0].exists);
        shelf.entries.remove(0);
        assert!(shelf.is_empty());
    }
}
