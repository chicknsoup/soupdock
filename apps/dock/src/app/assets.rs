//! DPI/theme-aware icon and label cache; bounded shell asset delivery.

use anyhow::Result;
use muelle_core::frame::DockEdge;
use muelle_shell::{icons::IconImage, recycle_bin, tracker};

use crate::{assets::fallback_name, strings::text};

use super::{
    App, Asset, CLIPBOARD_ID, GROUP_LABEL_CHARS, Role, START_ID, WINDOW_TITLE_CHARS,
    preferences::explorer_id, shorten, window_of,
};

impl App {
    /// `wanted` is the pixel side icons are drawn at: their magnified size.
    pub(super) fn prepare_assets(
        &mut self,
        wanted: u32,
        scale: f32,
        look: crate::appearance::Look,
        edge: DockEdge,
        icon_style: muelle_config::IconStyle,
    ) {
        let light = look.light;
        if self.assets_for != Some((scale, look, wanted, edge, icon_style)) {
            self.assets.clear();
            self.remove_label = None;
            self.placeholder = None;
            self.assets_for = Some((scale, look, wanted, edge, icon_style));
        }
        if self.remove_label.is_none() {
            self.remove_label = self.gfx.label_brush(text().remove, scale, light, edge).ok();
        }
        if self.placeholder.is_none() {
            self.placeholder = self.gfx.placeholder_brush(wanted, light).ok();
        }
        let all_entries = if self.config.dock_displays == muelle_config::DockDisplays::PerMonitor {
            self.entries_for_monitor(None)
        } else {
            self.entries.clone()
        };
        for entry in &all_entries {
            let Some(id) = entry.id.as_ref() else {
                continue;
            };
            if entry.role == Role::Group {
                if self
                    .assets
                    .get(id)
                    .is_some_and(|asset| asset.drawn_for == entry.members)
                {
                    continue;
                }
                // Every app is asked for, not only the four on the tile: the
                // unfolded group shows them all.
                for member in &entry.members {
                    let window = self.window_icon_target(member);
                    let _ = self.icons.get_for_window(member, "", window);
                }
                let images: Vec<Option<&IconImage>> = entry
                    .members
                    .iter()
                    .take(4)
                    .map(|member| self.icons.peek(member, "").map(|visual| &visual.icon))
                    .collect();
                let icon = self
                    .gfx
                    .group_brush_styled(
                        wanted,
                        &images,
                        entry.members.len(),
                        crate::scene::Theme::new(look).group_style(),
                        icon_style,
                        light,
                    )
                    .inspect_err(|error| eprintln!("muelle: icono del grupo `{id}`: {error:#}"))
                    .ok()
                    .or_else(|| self.placeholder.clone());
                let names: Vec<String> = entry
                    .members
                    .iter()
                    .map(|member| {
                        self.icons
                            .peek(member, "")
                            .map_or_else(|| fallback_name(member), |visual| visual.name.clone())
                    })
                    .collect();
                let label = self
                    .gfx
                    .label_brush(
                        &shorten(&names.join(", "), GROUP_LABEL_CHARS),
                        scale,
                        light,
                        edge,
                    )
                    .inspect_err(|error| eprintln!("muelle: etiqueta del grupo `{id}`: {error:#}"))
                    .ok();
                self.assets.insert(
                    id.clone(),
                    Asset {
                        icon,
                        label,
                        drawn_for: entry.members.clone(),
                    },
                );
                continue;
            }
            let variant = if id == recycle_bin::PARSING_NAME {
                if self.bin_full {
                    recycle_bin::FULL
                } else {
                    recycle_bin::EMPTY
                }
            } else {
                ""
            };
            let visual = if id == START_ID || id == CLIPBOARD_ID || window_of(id).is_some() {
                None
            } else {
                let window = self.window_icon_target(id);
                self.icons.get_for_window(id, variant, window)
            };
            if self.assets.contains_key(id) {
                continue;
            }
            if let Some(hwnd) = window_of(id) {
                let title = shorten(&tracker::title(hwnd), WINDOW_TITLE_CHARS);
                let label = self.gfx.label_brush(&title, scale, light, edge).ok();
                self.assets.insert(
                    id.clone(),
                    Asset {
                        icon: None,
                        label,
                        drawn_for: Vec::new(),
                    },
                );
                continue;
            }
            if id == START_ID {
                let icon = self.gfx.start_brush_styled(wanted, icon_style, light).ok();
                let label = self.gfx.label_brush(text().start, scale, light, edge).ok();
                self.assets.insert(
                    id.clone(),
                    Asset {
                        icon,
                        label,
                        drawn_for: Vec::new(),
                    },
                );
                continue;
            }
            if id == CLIPBOARD_ID {
                let icon = self
                    .gfx
                    .clipboard_brush_styled(wanted, icon_style, light)
                    .ok();
                let label = self.gfx.label_brush("Clipboard", scale, light, edge).ok();
                self.assets.insert(
                    id.clone(),
                    Asset {
                        icon,
                        label,
                        drawn_for: Vec::new(),
                    },
                );
                continue;
            }
            // A missing icon should not prevent the rest of the dock from rendering.
            let icon = visual
                .and_then(|visual| {
                    let image = visual.unbadged.as_ref().unwrap_or(&visual.icon);
                    let side = if icon_style.shape == muelle_config::IconShape::Original {
                        wanted.min(image.width)
                    } else {
                        wanted
                    };
                    self.gfx
                        .icon_brush_styled(image, side, icon_style, light)
                        .inspect_err(|error| eprintln!("muelle: icono de `{id}`: {error:#}"))
                        .ok()
                })
                .or_else(|| self.placeholder.clone());
            let name = visual.map_or_else(|| fallback_name(id), |visual| visual.name.clone());
            let label = self
                .gfx
                .label_brush(&shorten(&name, WINDOW_TITLE_CHARS), scale, light, edge)
                .inspect_err(|error| eprintln!("muelle: etiqueta de `{id}`: {error:#}"))
                .ok();
            self.assets.insert(
                id.clone(),
                Asset {
                    icon,
                    label,
                    drawn_for: Vec::new(),
                },
            );
        }
        self.assets.retain(|id, _| {
            all_entries
                .iter()
                .any(|entry| entry.id.as_ref() == Some(id))
        });
        let windows = &self.windows;
        let explorer = explorer_id();
        // The apps in groups keep their icons: their group's tile and its
        // unfolded view draw them.
        self.icons.retain(|id| {
            id == explorer
                || all_entries.iter().any(|entry| {
                    entry.id.as_deref() == Some(id) || entry.members.iter().any(|app| app == id)
                })
                || windows.iter().any(|window| window.app_id == id)
        });
        self.icon_redraw_at.retain(|id, _| {
            windows.iter().any(|window| window.app_id == *id)
        });
    }

    pub(super) fn window_icon_target(&self, id: &str) -> Option<isize> {
        if !muelle_shell::icons::uses_window_icon(id) {
            return None;
        }
        // Use creation-ordered `preview_order` so focus/Z-order changes between
        // multiple windows of the same host (e.g. a Python GUI + console) never
        // flip the target HWND back and forth.
        self.preview_order
            .windows_of(&self.windows, id)
            .into_iter()
            .next()
            .or_else(|| {
                self.windows
                    .iter()
                    .find(|window| window.app_id == id)
                    .map(|window| window.hwnd)
            })
    }

    pub(super) fn on_window_redraw(&mut self, hwnd: isize) {
        let Some(id) = self
            .windows
            .iter()
            .find(|window| window.hwnd == hwnd)
            .map(|window| window.app_id.clone())
        else {
            return;
        };
        if !muelle_shell::icons::uses_window_icon(&id) {
            return;
        }
        let Some(target) = self.window_icon_target(&id) else {
            return;
        };
        let now = std::time::Instant::now();
        if self
            .icon_redraw_at
            .get(&id)
            .is_some_and(|last| now.duration_since(*last) < std::time::Duration::from_secs(1))
        {
            return;
        }
        self.icon_redraw_at.insert(id.clone(), now);
        self.icons.invalidate(&id);
        let _ = self.icons.get_for_window(&id, "", Some(target));
    }

    pub(super) fn assets_ready(&mut self) -> Result<()> {
        let loaded = self.icons.collect();
        if loaded.is_empty() {
            return Ok(());
        }
        for id in &loaded {
            self.assets.remove(id);
            self.names.remove(id);
        }
        // A group's tile and label show its apps' icons and names.
        let groups: Vec<String> = self
            .entries
            .iter()
            .filter(|entry| entry.members.iter().any(|app| loaded.contains(app)))
            .filter_map(|entry| entry.id.clone())
            .collect();
        for id in &groups {
            self.assets.remove(id);
        }
        self.stage = None;
        self.refresh()?;
        self.update_menu_bar_app()
    }
}
