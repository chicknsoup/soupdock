//! Secondary-monitor Dock instances for `DockDisplays::Duplicate` and
//! `DockDisplays::PerMonitor`.
//!
//! Each non-primary display owns its own visual/input HWND pair, `AppBar`,
//! `Scene`, and hover/magnification state while sharing `App`'s `Gfx`, icon
//! `Asset`s, `Config`, and `WindowTracker`.

use std::collections::HashMap;

use anyhow::Result;
use muelle_core::{
    frame::{DockEdge, Frame as DockFrame},
    layout::{ItemKind, Layout, Metrics, layout},
    magnify::{Magnifier, magnify},
    spring::Spring,
};
use muelle_shell::{
    appbar::{AppBar, Edge},
    system::{Monitor, animations_enabled},
    tracker::TrackedWindow,
};
use windows::{
    UI::Composition::Desktop::DesktopWindowTarget,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DwmSetWindowAttribute},
        System::{LibraryLoader::GetModuleHandleW, WinRT::Composition::ICompositorDesktopInterop},
        UI::{
            Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, IDC_ARROW,
                LoadCursorW, MA_NOACTIVATE, RegisterClassW, SWP_HIDEWINDOW, SWP_NOACTIVATE,
                SWP_SHOWWINDOW, SetWindowPos, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
                WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
            },
        },
    },
    core::{BOOL, Interface, w},
};

use crate::{
    app::{self, Asset, Entry, Role},
    appearance::Look,
    gfx::{Gfx, LabelBrush},
    scene::{Frame, Scene, SceneInput, SlotContent, Theme},
};

const WM_MOUSELEAVE: u32 = 0x02A3;
const APPBAR_CALLBACK: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 55;
const HOVER_OMEGA: f32 = 22.0;
const FLOAT_MARGIN: f32 = 6.0;
const SHADOW_ROOM: f32 = 44.0;
const LABEL_ROOM: f32 = 34.0;
const SIDE_LABEL_MAX: f32 = 180.0;
const RANGE_IN_ICONS: f32 = 2.0;

/// Click emitted from a secondary-monitor dock back to `App`.
#[derive(Clone, Debug)]
pub enum SecondaryDockEvent {
    Click {
        role: Role,
        id: String,
        screen: RECT,
        work_area: RECT,
        scale: f32,
        edge: DockEdge,
    },
}

struct BuiltStage {
    dock: Layout,
    magnifier: Magnifier,
    scene: Scene,
    dock_origin: (f32, f32),
    entries: Vec<Entry>,
    visual_rect: RECT,
    input_rect: RECT,
    edge_rect: RECT,
    slide_distance: f32,
}

/// One dock instance living on a non-primary display.
pub struct SecondaryDock {
    pub screen: RECT,
    pub work_area: RECT,
    pub scale: f32,
    edge: DockEdge,
    visual: HWND,
    input: HWND,
    _target: DesktopWindowTarget,
    appbar: Option<AppBar>,
    stage: Option<BuiltStage>,
    hovering: bool,
    hovered: Option<usize>,
    cursor: f32,
    amount: Spring,
    slide: Spring,
    hidden_by_fullscreen: bool,
    hidden_by_video: bool,
    hide_label: bool,
}

impl SecondaryDock {
    pub fn new(gfx: &Gfx, monitor: &Monitor, edge: DockEdge) -> Result<Self> {
        let visual = create_dock_window(w!("SoupDockSecondaryVisual"), true)?;
        let input = create_dock_window(w!("SoupDockSecondaryInput"), false)?;
        // SAFETY: Valid owned window; enables DWM host backdrop for acrylic/glass.
        unsafe {
            let enable = BOOL::from(true);
            let _ = DwmSetWindowAttribute(
                visual,
                DWMWA_USE_HOSTBACKDROPBRUSH,
                (&raw const enable).cast(),
                std::mem::size_of::<BOOL>() as u32,
            );
        }
        let target = unsafe {
            gfx.compositor
                .cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(visual, true)?
        };
        let appbar = AppBar::register(visual, APPBAR_CALLBACK);
        Ok(Self {
            screen: monitor.screen,
            work_area: RECT {
                left: monitor.work_left,
                top: monitor.work_top,
                right: monitor.screen.right,
                bottom: monitor.screen.bottom,
            },
            scale: monitor.scale,
            edge,
            visual,
            input,
            _target: target,
            appbar,
            stage: None,
            hovering: false,
            hovered: None,
            cursor: 0.0,
            amount: Spring::at(0.0, HOVER_OMEGA),
            slide: Spring::at(0.0, muelle_config::DockAutoHideSpeed::Normal.omega()),
            hidden_by_fullscreen: false,
            hidden_by_video: false,
            hide_label: false,
        })
    }

    pub fn input_hwnd(&self) -> HWND {
        self.input
    }

    pub fn visual_hwnd(&self) -> HWND {
        self.visual
    }

    pub fn minimized_slot(&self, id: &str, aspect: f32) -> Option<RECT> {
        let stage = self.stage.as_ref()?;
        let index = stage
            .entries
            .iter()
            .position(|entry| entry.id.as_deref() == Some(id))
            .or_else(|| {
                stage
                    .entries
                    .iter()
                    .position(|entry| entry.members.iter().any(|m| m == id))
            })?;
        let frame = DockFrame::new(self.edge, stage.dock_origin, stage.dock.height);
        let rect = frame.rect(stage.dock.slots.get(index)?.rect);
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

    pub fn edge(&self) -> DockEdge {
        self.edge
    }

    pub fn is_hovering(&self) -> bool {
        self.hovering
    }

    pub fn hovered_entry(&self) -> Option<(usize, &Entry)> {
        let index = self.hovering.then_some(self.hovered).flatten()?;
        let entry = self.stage.as_ref()?.entries.get(index)?;
        Some((index, entry))
    }

    pub fn screen_rect_for(&self, index: usize) -> Option<RECT> {
        let stage = self.stage.as_ref()?;
        let state = magnify(
            &stage.dock,
            self.cursor,
            self.amount.value,
            &stage.magnifier,
        );
        let slot = *state.rects.get(index)?;
        let frame = DockFrame::new(self.edge, stage.dock_origin, stage.dock.height);
        let rect = frame.rect(slot);
        Some(RECT {
            left: rect.x.round() as i32,
            top: rect.y.round() as i32,
            right: (rect.x + rect.width).round() as i32,
            bottom: (rect.y + rect.height).round() as i32,
        })
    }

    pub fn set_hide_label(&mut self, hide: bool) {
        if self.hide_label != hide {
            self.hide_label = hide;
            let _ = self.render();
        }
    }

    pub fn set_slide_omega(&mut self, omega: f32) {
        self.slide.omega = omega;
    }

    pub fn set_hidden_by_fullscreen(&mut self, hidden: bool) {
        if self.hidden_by_fullscreen != hidden {
            self.hidden_by_fullscreen = hidden;
            self.apply_visibility();
        }
    }

    /// Slides this secondary dock out of view when a video plays on its monitor,
    /// keeping a thin edge strip so hovering still reveals it.
    pub fn set_hidden_by_video(&mut self, hidden: bool) -> bool {
        if self.hidden_by_video == hidden {
            return false;
        }
        self.hidden_by_video = hidden;
        if !self.hovering {
            self.slide.target = if hidden { 1.0 } else { 0.0 };
            self.apply_visibility();
            let _ = self.render();
        }
        true
    }

    fn apply_visibility(&self) {
        let Some(stage) = &self.stage else {
            return;
        };
        let flags = if self.hidden_by_fullscreen {
            SWP_NOACTIVATE | SWP_HIDEWINDOW
        } else {
            SWP_NOACTIVATE | SWP_SHOWWINDOW
        };
        let input_rect = if !self.hovering && self.slide.target == 1.0 {
            stage.edge_rect
        } else {
            stage.input_rect
        };
        // SAFETY: Moves/shows our own owned HWNDs without activating.
        unsafe {
            let _ = SetWindowPos(
                self.visual,
                Some(HWND_TOPMOST),
                stage.visual_rect.left,
                stage.visual_rect.top,
                stage.visual_rect.right - stage.visual_rect.left,
                stage.visual_rect.bottom - stage.visual_rect.top,
                flags,
            );
            let _ = SetWindowPos(
                self.input,
                Some(HWND_TOPMOST),
                input_rect.left,
                input_rect.top,
                input_rect.right - input_rect.left,
                input_rect.bottom - input_rect.top,
                flags,
            );
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Rebuilds secondary dock scene from shared App state"
    )]
    pub fn rebuild(
        &mut self,
        gfx: &Gfx,
        entries: Vec<Entry>,
        assets: &HashMap<String, Asset>,
        windows: &[TrackedWindow],
        config: &muelle_config::Config,
        look: Look,
        edge: DockEdge,
        top_inset: i32,
        min_width_lp: Option<f32>,
        remove_label: Option<&LabelBrush>,
    ) -> Result<()> {
        self.edge = edge;
        let scale = self.scale;
        let px = |v: f32| (v * scale).round();
        let kinds: Vec<ItemKind> = entries.iter().map(|e| e.kind).collect();
        let screen = self.screen;
        let (gap, padding) = config.dock_density.spacing();
        let metrics = Metrics {
            icon: config.icon_size as f32,
            gap,
            padding,
            dock_height: config.dock_size.map(|size| size as f32),
            ..Metrics::DEFAULT
        }
        .scaled(scale);
        let max_scale = if config.magnification && animations_enabled() {
            config.max_scale()
        } else {
            1.0
        };
        let mut dock = layout(&kinds, &metrics);
        let margin = px(FLOAT_MARGIN);
        let length_room = if edge.is_vertical() {
            (screen.bottom - screen.top - top_inset) as f32
        } else {
            (screen.right - screen.left) as f32
        };
        let available = (length_room - 2.0 * margin).max(1.0);
        if let Some(min_lp) = min_width_lp {
            let target = (min_lp * scale).min(available);
            dock.widen_centered(target);
        }
        dock.width = dock.width.round();
        dock.elastic_width = dock.width;
        let magnifier = Magnifier {
            max_scale,
            range: metrics.icon * RANGE_IN_ICONS,
        };
        let rise = (metrics.icon * (max_scale - 1.0)).max(0.0);
        let side_growth = rise * 1.4;

        let (dock_x, dock_y) = match edge {
            DockEdge::Bottom => (
                screen.left as f32 + ((screen.right - screen.left) as f32 - dock.width) / 2.0,
                screen.bottom as f32 - margin - dock.height,
            ),
            DockEdge::Left => (
                screen.left as f32 + margin,
                (screen.top + top_inset) as f32
                    + ((screen.bottom - screen.top - top_inset) as f32 - dock.width) / 2.0,
            ),
            DockEdge::Right => (
                screen.right as f32 - margin - dock.height,
                (screen.top + top_inset) as f32
                    + ((screen.bottom - screen.top - top_inset) as f32 - dock.width) / 2.0,
            ),
        };
        let (dock_right, dock_bottom) = if edge.is_vertical() {
            (dock_x + dock.height, dock_y + dock.width)
        } else {
            (dock_x + dock.width, dock_y + dock.height)
        };

        let zone = |before: f32, inward: f32, after: f32, outward: f32| match edge {
            DockEdge::Bottom => RECT {
                left: (dock_x - before) as i32,
                top: (dock_y - inward) as i32,
                right: (dock_right + after) as i32,
                bottom: ((dock_bottom + outward) as i32).min(screen.bottom),
            },
            DockEdge::Left => RECT {
                left: ((dock_x - outward) as i32).max(screen.left),
                top: (dock_y - before) as i32,
                right: (dock_right + inward) as i32,
                bottom: (dock_bottom + after) as i32,
            },
            DockEdge::Right => RECT {
                left: (dock_x - inward) as i32,
                top: (dock_y - before) as i32,
                right: ((dock_right + outward) as i32).min(screen.right),
                bottom: (dock_bottom + after) as i32,
            },
        };

        let room = px(SHADOW_ROOM);
        let label_room = if edge.is_vertical() {
            px(12.0) + px(SIDE_LABEL_MAX)
        } else {
            px(LABEL_ROOM)
        };
        let visual_rect = zone(
            room + side_growth,
            rise + label_room,
            room + side_growth,
            room,
        );
        let input_rect = zone(side_growth, rise + px(8.0), side_growth, margin);
        let strip = (4.0 * scale).round().max(2.0) as i32;
        let edge_rect = match edge {
            DockEdge::Bottom => RECT {
                left: input_rect.left,
                top: (screen.bottom - strip).max(screen.top),
                right: input_rect.right,
                bottom: screen.bottom,
            },
            DockEdge::Left => RECT {
                left: screen.left,
                top: input_rect.top,
                right: (screen.left + strip).min(screen.right),
                bottom: input_rect.bottom,
            },
            DockEdge::Right => RECT {
                left: (screen.right - strip).max(screen.left),
                top: input_rect.top,
                right: screen.right,
                bottom: input_rect.bottom,
            },
        };
        let window_frame = DockFrame::new(
            edge,
            (
                dock_x - visual_rect.left as f32,
                dock_y - visual_rect.top as f32,
            ),
            dock.height,
        );

        let contents: Vec<SlotContent<'_>> = entries
            .iter()
            .map(|entry| {
                let asset = entry.id.as_ref().and_then(|id| assets.get(id));
                let badge = entry
                    .id
                    .as_deref()
                    .and_then(|id| id.strip_prefix("win:"))
                    .and_then(|s| s.parse::<isize>().ok())
                    .and_then(|hwnd| windows.iter().find(|w| w.hwnd == hwnd))
                    .and_then(|w| assets.get(&w.app_id))
                    .and_then(|a| a.icon.as_ref());
                SlotContent {
                    icon: asset.and_then(|a| a.icon.as_ref()),
                    label: asset.and_then(|a| a.label.as_ref()),
                    running: entry.running && config.show_indicators,
                    badge,
                }
            })
            .collect();

        let theme = Theme::new(look);
        let scene = Scene::build(
            gfx,
            &SceneInput {
                layout: &dock,
                contents: &contents,
                theme,
                scale,
                frame: window_frame,
                remove_label,
            },
        )?;
        self._target.SetRoot(&scene.root)?;

        // Reserve AppBar space on this secondary monitor unless auto-hiding.
        if let Some(appbar) = &mut self.appbar {
            let thickness = if config.hides_automatically() {
                0
            } else {
                (dock.height + margin * 2.0).round() as i32
            };
            let ab_edge = match edge {
                DockEdge::Bottom => Edge::Bottom,
                DockEdge::Left => Edge::Left,
                DockEdge::Right => Edge::Right,
            };
            appbar.reserve(ab_edge, screen, thickness);
        }

        let slide_distance = dock.height + margin + room;
        self.stage = Some(BuiltStage {
            dock,
            magnifier,
            scene,
            dock_origin: (dock_x, dock_y),
            entries,
            visual_rect,
            input_rect,
            edge_rect,
            slide_distance,
        });
        self.apply_visibility();
        self.render()
    }

    pub fn tick(&mut self, dt: f32) -> bool {
        self.amount.step(dt);
        self.slide.step(dt);
        let _ = self.render();
        !self.amount.is_settled() || !self.slide.is_settled()
    }

    pub fn is_animating(&self) -> bool {
        !self.amount.is_settled() || !self.slide.is_settled()
    }

    fn render(&self) -> Result<()> {
        let Some(stage) = &self.stage else {
            return Ok(());
        };
        let state = magnify(
            &stage.dock,
            self.cursor,
            self.amount.value,
            &stage.magnifier,
        );
        let hovered = (!self.hide_label && self.hovering)
            .then_some(self.hovered)
            .flatten();
        let lifts = vec![0.0_f32; stage.entries.len()];
        let snap = !self.hovering && self.amount.is_settled();
        stage.scene.apply(&Frame {
            state: &state,
            hovered,
            lifts: &lifts,
            drag: None,
            target: None,
            slide: self.slide.value * stage.slide_distance,
            snap,
        })
    }

    pub fn handle_input(&mut self, msg: u32, l: LPARAM) -> Option<SecondaryDockEvent> {
        let stage = self.stage.as_ref()?;
        match msg {
            WM_MOUSEMOVE => {
                if !self.hovering {
                    self.hovering = true;
                    self.amount.target = 1.0;
                    if self.slide.target != 0.0 {
                        self.slide.target = 0.0;
                        self.apply_visibility();
                    }
                    // SAFETY: Standard Win32 mouse leave tracking on our owned input HWND.
                    unsafe {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: self.input,
                            dwHoverTime: 0,
                        };
                        let _ = TrackMouseEvent(&mut tme);
                    }
                }
                let stage = self.stage.as_ref()?;
                let x = (l.0 & 0xFFFF) as i16 as f32 + stage.input_rect.left as f32;
                let y = ((l.0 >> 16) & 0xFFFF) as i16 as f32 + stage.input_rect.top as f32;
                let along = if self.edge.is_vertical() {
                    y - stage.dock_origin.1
                } else {
                    x - stage.dock_origin.0
                };
                self.cursor = along;
                let state = magnify(
                    &stage.dock,
                    self.cursor,
                    self.amount.value,
                    &stage.magnifier,
                );
                self.hovered = hit_slot(&state.rects, &stage.entries, along);
                let _ = self.render();
                None
            }
            WM_MOUSELEAVE => {
                self.hovering = false;
                self.hovered = None;
                self.amount.target = 0.0;
                if self.hidden_by_video {
                    self.slide.target = 1.0;
                    self.apply_visibility();
                }
                let _ = self.render();
                None
            }
            WM_LBUTTONUP => {
                let x = (l.0 & 0xFFFF) as i16 as f32 + stage.input_rect.left as f32;
                let y = ((l.0 >> 16) & 0xFFFF) as i16 as f32 + stage.input_rect.top as f32;
                let along = if self.edge.is_vertical() {
                    y - stage.dock_origin.1
                } else {
                    x - stage.dock_origin.0
                };
                let state = magnify(&stage.dock, along, self.amount.value, &stage.magnifier);
                let idx = hit_slot(&state.rects, &stage.entries, along)?;
                let entry = stage.entries.get(idx)?;
                let id = entry.id.clone()?;
                Some(SecondaryDockEvent::Click {
                    role: entry.role,
                    id,
                    screen: self.screen,
                    work_area: self.work_area,
                    scale: self.scale,
                    edge: self.edge,
                })
            }
            _ => None,
        }
    }
}

impl Drop for SecondaryDock {
    fn drop(&mut self) {
        self.appbar = None;
        // SAFETY: Owned HWNDs created in `SecondaryDock::new`.
        unsafe {
            let _ = DestroyWindow(self.input);
            let _ = DestroyWindow(self.visual);
        }
    }
}

fn hit_slot(rects: &[muelle_core::layout::Rect], entries: &[Entry], along: f32) -> Option<usize> {
    rects.iter().enumerate().find_map(|(i, rect)| {
        (entries.get(i)?.kind == ItemKind::Icon && along >= rect.x && along <= rect.x + rect.width)
            .then_some(i)
    })
}

fn create_dock_window(class: windows::core::PCWSTR, visual: bool) -> Result<HWND> {
    // SAFETY: Standard Win32 class registration and layered/non-activating popup window creation.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(if visual {
                secondary_visual_proc
            } else {
                secondary_input_proc
            }),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let base = WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let ex_style = if visual {
            base | WS_EX_LAYERED | WS_EX_TRANSPARENT
        } else {
            base
        };
        let hwnd = CreateWindowExW(
            ex_style,
            class,
            w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        Ok(hwnd)
    }
}

unsafe extern "system" fn secondary_visual_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

unsafe extern "system" fn secondary_input_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE | WM_MOUSELEAVE | WM_LBUTTONUP => {
            app::on_secondary_dock_input(hwnd, msg, l);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}
