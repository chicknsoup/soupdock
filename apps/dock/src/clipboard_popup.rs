//! Floating native glass Clipboard Manager popup.
//!
//! Exists only while open: closing drops the HWND, DirectComposition visuals,
//! and drawing surface so idle RAM stays zero.

use std::{
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use muelle_core::frame::DockEdge;
use muelle_shell::{
    clipboard::{ClipContent, ClipEntry},
    system,
};
use windows::{
    UI::Composition::{
        CompositionSurfaceBrush, ContainerVisual, Desktop::DesktopWindowTarget, SpriteVisual,
    },
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::{
            Direct2D::{
                Common::{
                    D2D_RECT_F, D2D_SIZE_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED,
                    D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_BEGIN_HOLLOW,
                    D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_PIXEL_FORMAT,
                },
                D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_SMALL,
                D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_CAP_STYLE_ROUND,
                D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE,
                D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_LINE_JOIN_ROUND,
                D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES, D2D1_SWEEP_DIRECTION_CLOCKWISE,
                D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE, ID2D1Brush, ID2D1DeviceContext,
                ID2D1Factory, ID2D1StrokeStyle,
            },
            DirectWrite::{
                DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_MEDIUM,
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING,
                DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
                DWRITE_WORD_WRAPPING_WRAP,
            },
            Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DwmSetWindowAttribute},
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::{AttachThreadInput, GetCurrentThreadId},
            WinRT::Composition::ICompositorDesktopInterop,
        },
        UI::{
            Input::KeyboardAndMouse::{
                SetFocus, VK_BACK, VK_DELETE, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_UP,
            },
            WindowsAndMessaging::{
                BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow,
                GetForegroundWindow, GetWindowThreadProcessId, HWND_TOPMOST, IDC_ARROW, IDC_IBEAM,
                KillTimer, LoadCursorW, RegisterClassW, SWP_SHOWWINDOW, SetCursor,
                SetForegroundWindow, SetTimer, SetWindowPos, WA_INACTIVE, WM_ACTIVATE, WM_CHAR,
                WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_TIMER,
                WNDCLASSW, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::{BOOL, Interface, w},
};
use windows_numerics::{Vector2, Vector3};

use crate::{
    app,
    appearance::Look,
    control_center::motion::{self, Motion},
    gfx::Gfx,
    scene::Theme,
};

const WIDTH: f32 = 388.0;
const HEIGHT: f32 = 490.0;
const CORNER: f32 = 16.0;
/// Room around the glass card inside the window for the spring overshoot bounce.
const MARGIN: f32 = 12.0;
const PAD: f32 = 14.0;
const SEARCH_TOP: f32 = 14.0;
const SEARCH_H: f32 = 36.0;
const FILTER_TOP: f32 = 58.0;
const FILTER_H: f32 = 28.0;
const CONTENT_TOP: f32 = 94.0;
const FOOTER_H: f32 = 30.0;
const CONTENT_BOTTOM: f32 = HEIGHT - FOOTER_H;
const ROW_H: f32 = 66.0;
const ROW_GAP: f32 = 6.0;
const ROW_STEP: f32 = ROW_H + ROW_GAP;
const ACTION_BTN_SIZE: f32 = 26.0;
const CARET_TIMER: usize = 1;
const CARET_BLINK_MS: u32 = 530;
const CLOSE_TIMER: usize = 2;

/// Where the popup should anchor on screen.
#[derive(Clone, Copy, Debug)]
pub enum ClipboardAnchor {
    /// Opened via global shortcut (`Alt+V`): position at the cursor.
    Cursor { x: i32, y: i32, work_area: RECT },
    /// Opened from the top Menu Bar icon: drop down below the icon.
    MenuBar { button: RECT, work_area: RECT },
    /// Opened from the Dock icon: open above or beside the Dock.
    Dock {
        screen: RECT,
        work_area: RECT,
        edge: DockEdge,
        dock_thickness_px: i32,
        anchor_x: i32,
        anchor_y: i32,
    },
}

/// Action emitted by the Clipboard popup back to `App`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardAction {
    /// Request animated fold-back close (Esc, click outside).
    Close,
    /// Close animation finished; drop the popup immediately.
    DropNow,
    Select {
        id: u64,
        target_hwnd: isize,
    },
    TogglePin(u64),
    Delete(u64),
    ClearRecent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilterMode {
    All,
    Pinned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Search,
    TabAll,
    TabPinned,
    ClearRecent,
    Row(usize),
    PinBtn(usize),
    DeleteBtn(usize),
}

pub struct ClipboardPopup {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    sheet: ContainerVisual,
    content_visual: SpriteVisual,
    motion: Motion,
    bounds: RECT,
    origin_screen: (i32, i32),
    scale: f32,
    width_px: u32,
    height_px: u32,
    look: Look,
    target_hwnd: isize,
    entries: Vec<ClipEntry>,
    query: String,
    filter: FilterMode,
    scroll: f32,
    selected: usize,
    hovered: Option<Hit>,
    caret_visible: bool,
    closing: Option<Instant>,
}

impl ClipboardPopup {
    pub fn open(
        gfx: &Gfx,
        look: Look,
        scale: f32,
        anchor: ClipboardAnchor,
        entries: Vec<ClipEntry>,
        target_hwnd: HWND,
    ) -> Result<Self> {
        let width_px = (WIDTH * scale).round() as u32;
        let height_px = (HEIGHT * scale).round() as u32;
        let margin_px = (MARGIN * scale).round() as i32;
        let card_rect = compute_rect(
            anchor,
            width_px as i32,
            height_px as i32,
            (6.0 * scale).round() as i32,
        );
        let bounds = RECT {
            left: card_rect.left - margin_px,
            top: card_rect.top - margin_px,
            right: card_rect.right + margin_px,
            bottom: card_rect.bottom + margin_px,
        };
        let bounds_w = (bounds.right - bounds.left) as f32;
        let bounds_h = (bounds.bottom - bounds.top) as f32;
        let origin_screen = anchor_origin(anchor);

        let hwnd = create_window(bounds)?;
        // SAFETY: Valid owned window; enables DWM host backdrop for acrylic/glass.
        unsafe {
            let enable = BOOL::from(true);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_HOSTBACKDROPBRUSH,
                (&raw const enable).cast(),
                std::mem::size_of::<BOOL>() as u32,
            );
        }

        // SAFETY: Compositor interop creating a DirectComposition target for our popup HWND.
        let target = unsafe {
            gfx.compositor
                .cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(hwnd, true)?
        };
        let sheet = gfx.compositor.CreateContainerVisual()?;
        sheet.SetSize(Vector2 {
            X: bounds_w,
            Y: bounds_h,
        })?;
        sheet.SetCenterPoint(Vector3 {
            X: bounds_w / 2.0,
            Y: bounds_h / 2.0,
            Z: 0.0,
        })?;

        let card = gfx.compositor.CreateContainerVisual()?;
        let card_size = Vector2 {
            X: width_px as f32,
            Y: height_px as f32,
        };
        card.SetSize(card_size)?;
        card.SetOffset(Vector3 {
            X: margin_px as f32,
            Y: margin_px as f32,
            Z: 0.0,
        })?;
        let clip = gfx.compositor.CreateRoundedRectangleGeometry()?;
        clip.SetSize(card_size)?;
        clip.SetCornerRadius(Vector2 {
            X: CORNER * scale,
            Y: CORNER * scale,
        })?;
        let geometric_clip = gfx.compositor.CreateGeometricClipWithGeometry(&clip)?;
        card.SetClip(&geometric_clip)?;

        let panel = Theme::for_controls(look).panel(gfx, card_size, CORNER * scale, scale)?;
        card.Children()?.InsertAtTop(&panel)?;

        let content_visual = gfx.compositor.CreateSpriteVisual()?;
        content_visual.SetSize(card_size)?;
        content_visual.SetOffset(Vector3 {
            X: 0.0,
            Y: 0.0,
            Z: 0.0,
        })?;
        card.Children()?.InsertAtTop(&content_visual)?;
        sheet.Children()?.InsertAtTop(&card)?;
        target.SetRoot(&sheet)?;

        let motion = Motion::new(&gfx.compositor, system::animations_enabled());
        let mut this = Self {
            hwnd,
            _target: target,
            sheet,
            content_visual,
            motion,
            bounds,
            origin_screen,
            scale,
            width_px,
            height_px,
            look,
            target_hwnd: target_hwnd.0 as isize,
            entries,
            query: String::new(),
            filter: FilterMode::All,
            scroll: 0.0,
            selected: 0,
            hovered: None,
            caret_visible: true,
            closing: None,
        };
        this.paint(gfx)?;
        this.motion
            .appear(&this.sheet, this.middle(), this.origin())?;

        // SAFETY: Show and focus the popup so keyboard typing and arrows work immediately.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                SWP_SHOWWINDOW,
            );
            let fg = GetForegroundWindow();
            let fg_tid = if fg.0.is_null() {
                0
            } else {
                GetWindowThreadProcessId(fg, None)
            };
            let cur_tid = GetCurrentThreadId();
            let attached = fg_tid != 0
                && fg_tid != cur_tid
                && AttachThreadInput(fg_tid, cur_tid, true).as_bool();
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
            if attached {
                let _ = AttachThreadInput(fg_tid, cur_tid, false);
            }
            let _ = SetTimer(Some(hwnd), CARET_TIMER, CARET_BLINK_MS, None);
        }

        Ok(this)
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn is_closing(&self) -> bool {
        self.closing.is_some()
    }

    fn middle(&self) -> Vector2 {
        Vector2 {
            X: (self.bounds.right - self.bounds.left) as f32 / 2.0,
            Y: (self.bounds.bottom - self.bounds.top) as f32 / 2.0,
        }
    }

    fn origin(&self) -> Vector2 {
        Vector2 {
            X: (self.origin_screen.0 - self.bounds.left) as f32,
            Y: (self.origin_screen.1 - self.bounds.top) as f32,
        }
    }

    /// Starts the fold-back close animation matching Calendar and Control Center.
    /// Returns `Ok(true)` if animating, or `Ok(false)` if the caller should drop immediately.
    pub fn begin_close(&mut self) -> Result<bool> {
        if self.closing.is_some() {
            return Ok(true);
        }
        if !self.motion.enabled() {
            return Ok(false);
        }
        self.motion
            .close(&[(self.sheet.clone(), self.middle())], self.origin())?;
        self.closing = Some(Instant::now());
        // SAFETY: One-shot timer matching `motion::CLOSE_MS` to drop the window after folding away.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), CARET_TIMER);
            let _ = SetTimer(Some(self.hwnd), CLOSE_TIMER, motion::CLOSE_MS as u32, None);
        }
        Ok(true)
    }

    pub fn refresh_backdrops(&self, gfx: &Gfx) -> Result<()> {
        gfx.refresh_backdrops(&self.sheet)?;
        Ok(())
    }

    pub fn update_entries(&mut self, gfx: &Gfx, entries: Vec<ClipEntry>) -> Result<()> {
        self.entries = entries;
        let visible = self.visible_indices().len();
        if visible == 0 {
            self.selected = 0;
        } else if self.selected >= visible {
            self.selected = visible - 1;
        }
        let max_s = self.max_scroll(visible);
        self.scroll = self.scroll.clamp(0.0, max_s);
        self.paint(gfx)
    }

    fn visible_indices(&self) -> Vec<usize> {
        let q = self.query.trim().to_lowercase();
        let mut out = Vec::new();
        // Pinned items first, then recent items, preserving order within each group.
        for pinned_pass in [true, false] {
            if self.filter == FilterMode::Pinned && !pinned_pass {
                continue;
            }
            for (idx, entry) in self.entries.iter().enumerate() {
                if entry.pinned != pinned_pass {
                    continue;
                }
                if !q.is_empty() && !matches_query(entry, &q) {
                    continue;
                }
                out.push(idx);
            }
        }
        out
    }

    fn max_scroll(&self, count: usize) -> f32 {
        let content_h = if count == 0 {
            0.0
        } else {
            count as f32 * ROW_STEP - ROW_GAP
        };
        let viewport = CONTENT_BOTTOM - CONTENT_TOP;
        (content_h - viewport).max(0.0)
    }

    fn ensure_selected_visible(&mut self, count: usize) {
        if count == 0 {
            self.scroll = 0.0;
            return;
        }
        let top = self.selected as f32 * ROW_STEP;
        let bottom = top + ROW_H;
        let viewport = CONTENT_BOTTOM - CONTENT_TOP;
        if top < self.scroll {
            self.scroll = top;
        } else if bottom > self.scroll + viewport {
            self.scroll = (bottom - viewport).max(0.0);
        }
        self.scroll = self.scroll.clamp(0.0, self.max_scroll(count));
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<Hit> {
        if (PAD..=WIDTH - PAD).contains(&x) && (SEARCH_TOP..=SEARCH_TOP + SEARCH_H).contains(&y) {
            return Some(Hit::Search);
        }
        if (FILTER_TOP..=FILTER_TOP + FILTER_H).contains(&y) {
            if (PAD..=PAD + 54.0).contains(&x) {
                return Some(Hit::TabAll);
            }
            if (PAD + 60.0..=PAD + 148.0).contains(&x) {
                return Some(Hit::TabPinned);
            }
            if (WIDTH - PAD - 64.0..=WIDTH - PAD).contains(&x) {
                return Some(Hit::ClearRecent);
            }
        }
        if (CONTENT_TOP..=CONTENT_BOTTOM).contains(&y) && (PAD..=WIDTH - PAD).contains(&x) {
            let visible = self.visible_indices();
            let rel_y = y - CONTENT_TOP + self.scroll;
            if rel_y >= 0.0 {
                let row = (rel_y / ROW_STEP) as usize;
                let within_row = rel_y - row as f32 * ROW_STEP;
                if row < visible.len() && within_row <= ROW_H {
                    let del_right = WIDTH - PAD - 8.0;
                    let del_left = del_right - ACTION_BTN_SIZE;
                    let pin_right = del_left - 4.0;
                    let pin_left = pin_right - ACTION_BTN_SIZE;
                    let btn_top = 8.0;
                    let btn_bottom = btn_top + ACTION_BTN_SIZE;
                    if (btn_top..=btn_bottom).contains(&within_row) {
                        if (del_left..=del_right).contains(&x) {
                            return Some(Hit::DeleteBtn(row));
                        }
                        if (pin_left..=pin_right).contains(&x) {
                            return Some(Hit::PinBtn(row));
                        }
                    }
                    return Some(Hit::Row(row));
                }
            }
        }
        None
    }

    pub fn handle_message(
        &mut self,
        gfx: &Gfx,
        msg: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> Result<Option<ClipboardAction>> {
        match msg {
            WM_TIMER if w.0 == CLOSE_TIMER => {
                return Ok(Some(ClipboardAction::DropNow));
            }
            WM_ACTIVATE => {
                let state = (w.0 & 0xFFFF) as u32;
                if state == WA_INACTIVE && self.closing.is_none() {
                    return Ok(Some(ClipboardAction::Close));
                }
            }
            _ if self.closing.is_some() => return Ok(None),
            WM_TIMER if w.0 == CARET_TIMER => {
                self.caret_visible = !self.caret_visible;
                self.paint(gfx)?;
            }
            WM_MOUSEMOVE => {
                let x = (l.0 & 0xFFFF) as i16 as f32 / self.scale - MARGIN;
                let y = ((l.0 >> 16) & 0xFFFF) as i16 as f32 / self.scale - MARGIN;
                let hit = self.hit_test(x, y);
                // SAFETY: Standard Win32 cursor update on hover.
                unsafe {
                    let cursor_id = if hit == Some(Hit::Search) {
                        IDC_IBEAM
                    } else {
                        IDC_ARROW
                    };
                    if let Ok(cur) = LoadCursorW(None, cursor_id) {
                        let _ = SetCursor(Some(cur));
                    }
                }
                if hit != self.hovered {
                    self.hovered = hit;
                    self.paint(gfx)?;
                }
            }
            WM_MOUSEWHEEL => {
                let delta = ((w.0 >> 16) as i16) as f32;
                let count = self.visible_indices().len();
                let next = (self.scroll - delta * 0.45).clamp(0.0, self.max_scroll(count));
                if (next - self.scroll).abs() > 0.5 {
                    self.scroll = next;
                    self.paint(gfx)?;
                }
            }
            WM_LBUTTONDOWN => {
                // SAFETY: Keep keyboard focus on our popup when clicking inside.
                unsafe {
                    let _ = SetFocus(Some(self.hwnd));
                }
            }
            WM_LBUTTONUP => {
                let x = (l.0 & 0xFFFF) as i16 as f32 / self.scale - MARGIN;
                let y = ((l.0 >> 16) & 0xFFFF) as i16 as f32 / self.scale - MARGIN;
                let visible = self.visible_indices();
                match self.hit_test(x, y) {
                    Some(Hit::TabAll) => {
                        if self.filter != FilterMode::All {
                            self.filter = FilterMode::All;
                            self.scroll = 0.0;
                            self.selected = 0;
                            self.paint(gfx)?;
                        }
                    }
                    Some(Hit::TabPinned) => {
                        if self.filter != FilterMode::Pinned {
                            self.filter = FilterMode::Pinned;
                            self.scroll = 0.0;
                            self.selected = 0;
                            self.paint(gfx)?;
                        }
                    }
                    Some(Hit::ClearRecent) => {
                        return Ok(Some(ClipboardAction::ClearRecent));
                    }
                    Some(Hit::PinBtn(row)) => {
                        if let Some(&idx) = visible.get(row) {
                            return Ok(Some(ClipboardAction::TogglePin(self.entries[idx].id)));
                        }
                    }
                    Some(Hit::DeleteBtn(row)) => {
                        if let Some(&idx) = visible.get(row) {
                            return Ok(Some(ClipboardAction::Delete(self.entries[idx].id)));
                        }
                    }
                    Some(Hit::Row(row)) => {
                        if let Some(&idx) = visible.get(row) {
                            return Ok(Some(ClipboardAction::Select {
                                id: self.entries[idx].id,
                                target_hwnd: self.target_hwnd,
                            }));
                        }
                    }
                    _ => {}
                }
            }
            WM_KEYDOWN => {
                let vk = w.0 as u16;
                let visible = self.visible_indices();
                match vk {
                    k if k == VK_ESCAPE.0 => return Ok(Some(ClipboardAction::Close)),
                    k if k == VK_UP.0 => {
                        if !visible.is_empty() && self.selected > 0 {
                            self.selected -= 1;
                            self.ensure_selected_visible(visible.len());
                            self.paint(gfx)?;
                        }
                    }
                    k if k == VK_DOWN.0 => {
                        if !visible.is_empty() && self.selected + 1 < visible.len() {
                            self.selected += 1;
                            self.ensure_selected_visible(visible.len());
                            self.paint(gfx)?;
                        }
                    }
                    k if k == VK_RETURN.0 => {
                        if let Some(&idx) = visible.get(self.selected) {
                            return Ok(Some(ClipboardAction::Select {
                                id: self.entries[idx].id,
                                target_hwnd: self.target_hwnd,
                            }));
                        }
                    }
                    k if k == VK_DELETE.0 && self.query.is_empty() => {
                        if let Some(&idx) = visible.get(self.selected) {
                            return Ok(Some(ClipboardAction::Delete(self.entries[idx].id)));
                        }
                    }
                    k if k == VK_BACK.0 && self.query.pop().is_some() => {
                        self.scroll = 0.0;
                        self.selected = 0;
                        self.caret_visible = true;
                        self.paint(gfx)?;
                    }
                    _ => {}
                }
            }
            WM_CHAR => {
                let code = w.0 as u32;
                if let Some(ch) = char::from_u32(code)
                    && !ch.is_control()
                {
                    self.query.push(ch);
                    self.scroll = 0.0;
                    self.selected = 0;
                    self.caret_visible = true;
                    self.paint(gfx)?;
                }
            }
            _ => {}
        }
        Ok(None)
    }

    fn paint(&mut self, gfx: &Gfx) -> Result<()> {
        let s = self.scale;
        let light = self.look.light;
        let visible = self.visible_indices();
        let pinned_count = self.entries.iter().filter(|e| e.pinned).count();
        let total_count = self.entries.len();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);

        let query = self.query.clone();
        let filter = self.filter;
        let scroll = self.scroll;
        let selected = self.selected;
        let hovered = self.hovered;
        let caret_visible = self.caret_visible;
        let entries = &self.entries;

        let brush: CompositionSurfaceBrush =
            gfx.draw_custom(self.width_px, self.height_px, |dc, dwrite| {
                let ink = if light {
                    D2D1_COLOR_F {
                        r: 0.08,
                        g: 0.09,
                        b: 0.12,
                        a: 1.0,
                    }
                } else {
                    D2D1_COLOR_F {
                        r: 0.96,
                        g: 0.97,
                        b: 0.99,
                        a: 1.0,
                    }
                };
                let muted = D2D1_COLOR_F { a: 0.56, ..ink };
                let accent = if light {
                    D2D1_COLOR_F {
                        r: 0.0,
                        g: 0.44,
                        b: 0.94,
                        a: 1.0,
                    }
                } else {
                    D2D1_COLOR_F {
                        r: 0.38,
                        g: 0.72,
                        b: 1.0,
                        a: 1.0,
                    }
                };
                let surface_fill = if light {
                    D2D1_COLOR_F {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: 0.055,
                    }
                } else {
                    D2D1_COLOR_F {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: 0.075,
                    }
                };
                let hover_fill = if light {
                    D2D1_COLOR_F {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: 0.095,
                    }
                } else {
                    D2D1_COLOR_F {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: 0.13,
                    }
                };
                let select_fill = if light {
                    D2D1_COLOR_F {
                        r: 0.0,
                        g: 0.45,
                        b: 0.95,
                        a: 0.13,
                    }
                } else {
                    D2D1_COLOR_F {
                        r: 0.35,
                        g: 0.68,
                        b: 1.0,
                        a: 0.20,
                    }
                };
                let border_color = if light {
                    D2D1_COLOR_F {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: 0.12,
                    }
                } else {
                    D2D1_COLOR_F {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: 0.15,
                    }
                };

                // SAFETY: All Direct2D/DirectWrite resources are scoped to this draw pass.
                unsafe {
                    dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                    let ink_brush = dc.CreateSolidColorBrush(&ink, None)?;
                    let muted_brush = dc.CreateSolidColorBrush(&muted, None)?;
                    let accent_brush = dc.CreateSolidColorBrush(&accent, None)?;
                    let surface_brush = dc.CreateSolidColorBrush(&surface_fill, None)?;
                    let hover_brush = dc.CreateSolidColorBrush(&hover_fill, None)?;
                    let select_brush = dc.CreateSolidColorBrush(&select_fill, None)?;
                    let border_brush = dc.CreateSolidColorBrush(&border_color, None)?;

                    // Outer glass rim
                    dc.DrawRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: 0.5 * s,
                                top: 0.5 * s,
                                right: (WIDTH - 0.5) * s,
                                bottom: (HEIGHT - 0.5) * s,
                            },
                            radiusX: CORNER * s,
                            radiusY: CORNER * s,
                        },
                        &border_brush,
                        1.0 * s,
                        None,
                    );

                    let d2d_factory = dc.GetFactory()?;
                    let lucide_stroke = d2d_factory.CreateStrokeStyle(
                        &D2D1_STROKE_STYLE_PROPERTIES {
                            startCap: D2D1_CAP_STYLE_ROUND,
                            endCap: D2D1_CAP_STYLE_ROUND,
                            lineJoin: D2D1_LINE_JOIN_ROUND,
                            ..Default::default()
                        },
                        None,
                    )?;

                    // 1. Search bar
                    let search_rect = D2D_RECT_F {
                        left: PAD * s,
                        top: SEARCH_TOP * s,
                        right: (WIDTH - PAD) * s,
                        bottom: (SEARCH_TOP + SEARCH_H) * s,
                    };
                    dc.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: search_rect,
                            radiusX: 10.0 * s,
                            radiusY: 10.0 * s,
                        },
                        &surface_brush,
                    );
                    dc.DrawRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: search_rect,
                            radiusX: 10.0 * s,
                            radiusY: 10.0 * s,
                        },
                        &border_brush,
                        1.0 * s,
                        None,
                    );

                    draw_lucide_icon(
                        dc,
                        &d2d_factory,
                        &lucide_stroke,
                        &muted_brush.cast()?,
                        LucideIcon::Search,
                        centered_icon_rect(
                            (PAD + 6.0) * s,
                            SEARCH_TOP * s,
                            26.0 * s,
                            SEARCH_H * s,
                            14.0 * s,
                        ),
                    )?;

                    let search_fmt = dwrite.CreateTextFormat(
                        crate::gfx::text_font(),
                        None,
                        DWRITE_FONT_WEIGHT_NORMAL,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        13.0 * s,
                        w!(""),
                    )?;
                    search_fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                    search_fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;

                    let display_query = if query.is_empty() {
                        "Search clipboard…"
                    } else {
                        query.as_str()
                    };
                    let q_utf16: Vec<u16> = display_query.encode_utf16().collect();
                    let text_left = (PAD + 34.0) * s;
                    let text_right = (WIDTH - PAD - 10.0) * s;
                    dc.DrawText(
                        &q_utf16,
                        &search_fmt,
                        &D2D_RECT_F {
                            left: text_left,
                            top: SEARCH_TOP * s,
                            right: text_right,
                            bottom: (SEARCH_TOP + SEARCH_H) * s,
                        },
                        if query.is_empty() {
                            &muted_brush
                        } else {
                            &ink_brush
                        },
                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                        windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                    );

                    if caret_visible {
                        let caret_x = if query.is_empty() {
                            text_left
                        } else {
                            let layout = dwrite.CreateTextLayout(
                                &q_utf16,
                                &search_fmt,
                                (text_right - text_left).max(1.0),
                                SEARCH_H * s,
                            )?;
                            let mut metrics = Default::default();
                            layout.GetMetrics(&mut metrics)?;
                            (text_left + metrics.widthIncludingTrailingWhitespace + 1.5 * s)
                                .min(text_right)
                        };
                        dc.DrawLine(
                            Vector2 {
                                X: caret_x,
                                Y: (SEARCH_TOP + 9.0) * s,
                            },
                            Vector2 {
                                X: caret_x,
                                Y: (SEARCH_TOP + SEARCH_H - 9.0) * s,
                            },
                            &accent_brush,
                            1.5 * s,
                            None,
                        );
                    }

                    // 2. Filter bar (All | Pinned | Clear)
                    let tab_fmt = dwrite.CreateTextFormat(
                        crate::gfx::text_font(),
                        None,
                        DWRITE_FONT_WEIGHT_SEMI_BOLD,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        12.0 * s,
                        w!(""),
                    )?;
                    tab_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
                    tab_fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;

                    let all_rect = D2D_RECT_F {
                        left: PAD * s,
                        top: FILTER_TOP * s,
                        right: (PAD + 54.0) * s,
                        bottom: (FILTER_TOP + FILTER_H) * s,
                    };
                    let pinned_rect = D2D_RECT_F {
                        left: (PAD + 60.0) * s,
                        top: FILTER_TOP * s,
                        right: (PAD + 148.0) * s,
                        bottom: (FILTER_TOP + FILTER_H) * s,
                    };
                    let clear_rect = D2D_RECT_F {
                        left: (WIDTH - PAD - 64.0) * s,
                        top: FILTER_TOP * s,
                        right: (WIDTH - PAD) * s,
                        bottom: (FILTER_TOP + FILTER_H) * s,
                    };

                    for (rect, active, is_hovered, label) in [
                        (
                            all_rect,
                            filter == FilterMode::All,
                            hovered == Some(Hit::TabAll),
                            "All".to_owned(),
                        ),
                        (
                            pinned_rect,
                            filter == FilterMode::Pinned,
                            hovered == Some(Hit::TabPinned),
                            format!("Pinned ({pinned_count})"),
                        ),
                        (
                            clear_rect,
                            false,
                            hovered == Some(Hit::ClearRecent),
                            "Clear".to_owned(),
                        ),
                    ] {
                        let fill = if active {
                            Some(&select_brush)
                        } else if is_hovered {
                            Some(&hover_brush)
                        } else {
                            Some(&surface_brush)
                        };
                        if let Some(b) = fill {
                            dc.FillRoundedRectangle(
                                &D2D1_ROUNDED_RECT {
                                    rect,
                                    radiusX: 7.0 * s,
                                    radiusY: 7.0 * s,
                                },
                                b,
                            );
                        }
                        let u16s: Vec<u16> = label.encode_utf16().collect();
                        dc.DrawText(
                            &u16s,
                            &tab_fmt,
                            &rect,
                            if active { &accent_brush } else { &ink_brush },
                            D2D1_DRAW_TEXT_OPTIONS_NONE,
                            windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                        );
                    }

                    // 3. Scrollable clipboard items
                    let clip_rect = D2D_RECT_F {
                        left: 0.0,
                        top: CONTENT_TOP * s,
                        right: WIDTH * s,
                        bottom: CONTENT_BOTTOM * s,
                    };
                    dc.PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);

                    if visible.is_empty() {
                        let empty_fmt = dwrite.CreateTextFormat(
                            crate::gfx::text_font(),
                            None,
                            DWRITE_FONT_WEIGHT_NORMAL,
                            DWRITE_FONT_STYLE_NORMAL,
                            DWRITE_FONT_STRETCH_NORMAL,
                            13.0 * s,
                            w!(""),
                        )?;
                        empty_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
                        empty_fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                        let msg = if query.is_empty() {
                            if filter == FilterMode::Pinned {
                                "No pinned items yet"
                            } else {
                                "Clipboard is empty"
                            }
                        } else {
                            "No matching items"
                        };
                        let u16s: Vec<u16> = msg.encode_utf16().collect();
                        dc.DrawText(
                            &u16s,
                            &empty_fmt,
                            &clip_rect,
                            &muted_brush,
                            D2D1_DRAW_TEXT_OPTIONS_NONE,
                            windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                        );
                    } else {
                        let body_fmt = dwrite.CreateTextFormat(
                            crate::gfx::text_font(),
                            None,
                            DWRITE_FONT_WEIGHT_MEDIUM,
                            DWRITE_FONT_STYLE_NORMAL,
                            DWRITE_FONT_STRETCH_NORMAL,
                            12.5 * s,
                            w!(""),
                        )?;
                        body_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
                        body_fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
                        body_fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
                        let trimming = DWRITE_TRIMMING {
                            granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                            delimiter: 0,
                            delimiterCount: 0,
                        };
                        let ellipsis = dwrite.CreateEllipsisTrimmingSign(&body_fmt)?;
                        body_fmt.SetTrimming(&trimming, Some(&ellipsis))?;

                        let meta_fmt = dwrite.CreateTextFormat(
                            crate::gfx::text_font(),
                            None,
                            DWRITE_FONT_WEIGHT_NORMAL,
                            DWRITE_FONT_STYLE_NORMAL,
                            DWRITE_FONT_STRETCH_NORMAL,
                            11.0 * s,
                            w!(""),
                        )?;
                        meta_fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                        meta_fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;

                        for (row_idx, &entry_idx) in visible.iter().enumerate() {
                            let y = CONTENT_TOP + row_idx as f32 * ROW_STEP - scroll;
                            if y + ROW_H < CONTENT_TOP || y > CONTENT_BOTTOM {
                                continue;
                            }
                            let entry = &entries[entry_idx];
                            let row_hovered = matches!(
                                hovered,
                                Some(Hit::Row(r) | Hit::PinBtn(r) | Hit::DeleteBtn(r)) if r == row_idx
                            );
                            let is_selected = row_idx == selected;

                            let card_rect = D2D_RECT_F {
                                left: PAD * s,
                                top: y * s,
                                right: (WIDTH - PAD) * s,
                                bottom: (y + ROW_H) * s,
                            };
                            let fill = if is_selected {
                                &select_brush
                            } else if row_hovered {
                                &hover_brush
                            } else {
                                &surface_brush
                            };
                            dc.FillRoundedRectangle(
                                &D2D1_ROUNDED_RECT {
                                    rect: card_rect,
                                    radiusX: 10.0 * s,
                                    radiusY: 10.0 * s,
                                },
                                fill,
                            );

                            let right_reserve = if row_hovered || entry.pinned {
                                68.0
                            } else {
                                12.0
                            };

                            match &entry.content {
                                ClipContent::Text(text) => {
                                    let preview = compact_preview(text, 160);
                                    let u16s: Vec<u16> = preview.encode_utf16().collect();
                                    dc.DrawText(
                                        &u16s,
                                        &body_fmt,
                                        &D2D_RECT_F {
                                            left: (PAD + 12.0) * s,
                                            top: (y + 8.0) * s,
                                            right: (WIDTH - PAD - right_reserve) * s,
                                            bottom: (y + ROW_H - 22.0) * s,
                                        },
                                        &ink_brush,
                                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                                        windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                                    );

                                    let meta = format!(
                                        "{} chars · {}",
                                        text.chars().count(),
                                        relative_time(entry.timestamp_ms, now_ms)
                                    );
                                    let m_u16: Vec<u16> = meta.encode_utf16().collect();
                                    dc.DrawText(
                                        &m_u16,
                                        &meta_fmt,
                                        &D2D_RECT_F {
                                            left: (PAD + 12.0) * s,
                                            top: (y + ROW_H - 21.0) * s,
                                            right: (WIDTH - PAD - right_reserve) * s,
                                            bottom: (y + ROW_H - 5.0) * s,
                                        },
                                        &muted_brush,
                                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                                        windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                                    );
                                }
                                ClipContent::Image {
                                    thumb,
                                    width,
                                    height,
                                    ..
                                } => {
                                    let thumb_box = D2D_RECT_F {
                                        left: (PAD + 10.0) * s,
                                        top: (y + 8.0) * s,
                                        right: (PAD + 60.0) * s,
                                        bottom: (y + ROW_H - 8.0) * s,
                                    };
                                    draw_bgra_thumb(dc, thumb, thumb_box);

                                    let title: Vec<u16> = "Image".encode_utf16().collect();
                                    dc.DrawText(
                                        &title,
                                        &body_fmt,
                                        &D2D_RECT_F {
                                            left: (PAD + 70.0) * s,
                                            top: (y + 12.0) * s,
                                            right: (WIDTH - PAD - right_reserve) * s,
                                            bottom: (y + 34.0) * s,
                                        },
                                        &ink_brush,
                                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                                        windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                                    );
                                    let meta = format!(
                                        "{width} × {height} · {}",
                                        relative_time(entry.timestamp_ms, now_ms)
                                    );
                                    let m_u16: Vec<u16> = meta.encode_utf16().collect();
                                    dc.DrawText(
                                        &m_u16,
                                        &meta_fmt,
                                        &D2D_RECT_F {
                                            left: (PAD + 70.0) * s,
                                            top: (y + 36.0) * s,
                                            right: (WIDTH - PAD - right_reserve) * s,
                                            bottom: (y + ROW_H - 8.0) * s,
                                        },
                                        &muted_brush,
                                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                                        windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                                    );
                                }
                                ClipContent::Files(files) => {
                                    draw_lucide_icon(
                                        dc,
                                        &d2d_factory,
                                        &lucide_stroke,
                                        &accent_brush.cast()?,
                                        LucideIcon::Folder,
                                        centered_icon_rect(
                                            (PAD + 10.0) * s,
                                            (y + 10.0) * s,
                                            28.0 * s,
                                            28.0 * s,
                                            16.0 * s,
                                        ),
                                    )?;

                                    let first = files.first().map_or("", String::as_str);
                                    let name = Path::new(first)
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or(first);
                                    let title = if files.len() > 1 {
                                        format!("{name} (+{} more)", files.len() - 1)
                                    } else {
                                        name.to_owned()
                                    };
                                    let t_u16: Vec<u16> = title.encode_utf16().collect();
                                    dc.DrawText(
                                        &t_u16,
                                        &body_fmt,
                                        &D2D_RECT_F {
                                            left: (PAD + 42.0) * s,
                                            top: (y + 10.0) * s,
                                            right: (WIDTH - PAD - right_reserve) * s,
                                            bottom: (y + 34.0) * s,
                                        },
                                        &ink_brush,
                                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                                        windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                                    );

                                    let meta = format!(
                                        "{} · {}",
                                        first,
                                        relative_time(entry.timestamp_ms, now_ms)
                                    );
                                    let m_u16: Vec<u16> = meta.encode_utf16().collect();
                                    dc.DrawText(
                                        &m_u16,
                                        &meta_fmt,
                                        &D2D_RECT_F {
                                            left: (PAD + 42.0) * s,
                                            top: (y + 38.0) * s,
                                            right: (WIDTH - PAD - right_reserve) * s,
                                            bottom: (y + ROW_H - 6.0) * s,
                                        },
                                        &muted_brush,
                                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                                        windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                                    );
                                }
                            }

                            // Pin & Delete action buttons (shown on hover; Pin also stays visible when pinned)
                            let del_right = WIDTH - PAD - 8.0;
                            let del_left = del_right - ACTION_BTN_SIZE;
                            let pin_right = del_left - 4.0;
                            let pin_left = pin_right - ACTION_BTN_SIZE;
                            let btn_top = y + 8.0;
                            let btn_bottom = btn_top + ACTION_BTN_SIZE;

                            if row_hovered || entry.pinned {
                                let pin_rect = D2D_RECT_F {
                                    left: pin_left * s,
                                    top: btn_top * s,
                                    right: pin_right * s,
                                    bottom: btn_bottom * s,
                                };
                                if hovered == Some(Hit::PinBtn(row_idx)) {
                                    dc.FillRoundedRectangle(
                                        &D2D1_ROUNDED_RECT {
                                            rect: pin_rect,
                                            radiusX: 6.0 * s,
                                            radiusY: 6.0 * s,
                                        },
                                        &hover_brush,
                                    );
                                }
                                draw_lucide_icon(
                                    dc,
                                    &d2d_factory,
                                    &lucide_stroke,
                                    &if entry.pinned {
                                        accent_brush.cast()?
                                    } else {
                                        muted_brush.cast()?
                                    },
                                    LucideIcon::Pin {
                                        filled: entry.pinned,
                                    },
                                    centered_icon_rect(
                                        pin_left * s,
                                        btn_top * s,
                                        ACTION_BTN_SIZE * s,
                                        ACTION_BTN_SIZE * s,
                                        13.5 * s,
                                    ),
                                )?;
                            }

                            if row_hovered {
                                let del_rect = D2D_RECT_F {
                                    left: del_left * s,
                                    top: btn_top * s,
                                    right: del_right * s,
                                    bottom: btn_bottom * s,
                                };
                                if hovered == Some(Hit::DeleteBtn(row_idx)) {
                                    dc.FillRoundedRectangle(
                                        &D2D1_ROUNDED_RECT {
                                            rect: del_rect,
                                            radiusX: 6.0 * s,
                                            radiusY: 6.0 * s,
                                        },
                                        &hover_brush,
                                    );
                                }
                                draw_lucide_icon(
                                    dc,
                                    &d2d_factory,
                                    &lucide_stroke,
                                    &muted_brush.cast()?,
                                    LucideIcon::Trash2,
                                    centered_icon_rect(
                                        del_left * s,
                                        btn_top * s,
                                        ACTION_BTN_SIZE * s,
                                        ACTION_BTN_SIZE * s,
                                        13.5 * s,
                                    ),
                                )?;
                            }
                        }
                    }
                    dc.PopAxisAlignedClip();

                    // 4. Footer
                    let footer_fmt = dwrite.CreateTextFormat(
                        crate::gfx::text_font(),
                        None,
                        DWRITE_FONT_WEIGHT_NORMAL,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        11.0 * s,
                        w!(""),
                    )?;
                    footer_fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                    let hint: Vec<u16> = "Click / Enter to paste · Esc to close".encode_utf16().collect();
                    dc.DrawText(
                        &hint,
                        &footer_fmt,
                        &D2D_RECT_F {
                            left: PAD * s,
                            top: CONTENT_BOTTOM * s,
                            right: (WIDTH - PAD - 70.0) * s,
                            bottom: HEIGHT * s,
                        },
                        &muted_brush,
                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                        windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                    );

                    let count_fmt = dwrite.CreateTextFormat(
                        crate::gfx::text_font(),
                        None,
                        DWRITE_FONT_WEIGHT_NORMAL,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        11.0 * s,
                        w!(""),
                    )?;
                    count_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?;
                    count_fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                    let count_str: Vec<u16> = format!("{total_count} items").encode_utf16().collect();
                    dc.DrawText(
                        &count_str,
                        &count_fmt,
                        &D2D_RECT_F {
                            left: (WIDTH - PAD - 70.0) * s,
                            top: CONTENT_BOTTOM * s,
                            right: (WIDTH - PAD) * s,
                            bottom: HEIGHT * s,
                        },
                        &muted_brush,
                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                        windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
                Ok(())
            })?;

        self.content_visual.SetBrush(&brush)?;
        Ok(())
    }
}

impl Drop for ClipboardPopup {
    fn drop(&mut self) {
        // SAFETY: Clean up our timers and owned popup HWND on close.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), CARET_TIMER);
            let _ = KillTimer(Some(self.hwnd), CLOSE_TIMER);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum LucideIcon {
    Search,
    Folder,
    Pin { filled: bool },
    Trash2,
}

fn centered_icon_rect(left: f32, top: f32, box_w: f32, box_h: f32, icon_side: f32) -> D2D_RECT_F {
    let x = left + (box_w - icon_side) * 0.5;
    let y = top + (box_h - icon_side) * 0.5;
    D2D_RECT_F {
        left: x,
        top: y,
        right: x + icon_side,
        bottom: y + icon_side,
    }
}

/// Renders an OS-independent Lucide vector icon (24×24 viewBox, `stroke-width: 2`,
/// round caps & joins) directly via Direct2D geometry.
fn draw_lucide_icon(
    dc: &ID2D1DeviceContext,
    factory: &ID2D1Factory,
    stroke: &ID2D1StrokeStyle,
    brush: &ID2D1Brush,
    icon: LucideIcon,
    rect: D2D_RECT_F,
) -> Result<()> {
    let side = (rect.right - rect.left).min(rect.bottom - rect.top);
    let u = side / 24.0;
    let stroke_w = (2.0 * u).max(1.0);
    let pt = |x: f32, y: f32| Vector2 {
        X: rect.left + x * u,
        Y: rect.top + y * u,
    };
    let arc = |x: f32, y: f32, r: f32, cw: bool| D2D1_ARC_SEGMENT {
        point: pt(x, y),
        size: D2D_SIZE_F {
            width: r * u,
            height: r * u,
        },
        rotationAngle: 0.0,
        sweepDirection: if cw {
            D2D1_SWEEP_DIRECTION_CLOCKWISE
        } else {
            D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE
        },
        arcSize: D2D1_ARC_SIZE_SMALL,
    };

    // SAFETY: All Direct2D geometries and sinks are created and closed within this call.
    unsafe {
        match icon {
            LucideIcon::Search => {
                // lucide:search — <circle cx="11" cy="11" r="8" /><path d="m21 21-4.3-4.3" />
                dc.DrawEllipse(
                    &D2D1_ELLIPSE {
                        point: pt(11.0, 11.0),
                        radiusX: 8.0 * u,
                        radiusY: 8.0 * u,
                    },
                    brush,
                    stroke_w,
                    Some(stroke),
                );
                dc.DrawLine(
                    pt(16.65, 16.65),
                    pt(21.0, 21.0),
                    brush,
                    stroke_w,
                    Some(stroke),
                );
            }
            LucideIcon::Folder => {
                // lucide:folder — M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z
                let geom = factory.CreatePathGeometry()?;
                let sink = geom.Open()?;
                sink.BeginFigure(pt(4.0, 20.0), D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddLine(pt(20.0, 20.0));
                sink.AddArc(&arc(22.0, 18.0, 2.0, false));
                sink.AddLine(pt(22.0, 8.0));
                sink.AddArc(&arc(20.0, 6.0, 2.0, false));
                sink.AddLine(pt(12.1, 6.0));
                sink.AddLine(pt(10.41, 5.1));
                sink.AddLine(pt(9.6, 3.9));
                sink.AddLine(pt(7.93, 3.0));
                sink.AddLine(pt(4.0, 3.0));
                sink.AddArc(&arc(2.0, 5.0, 2.0, false));
                sink.AddLine(pt(2.0, 18.0));
                sink.AddArc(&arc(4.0, 20.0, 2.0, false));
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                sink.Close()?;
                dc.DrawGeometry(&geom, brush, stroke_w, Some(stroke));
            }
            LucideIcon::Pin { filled } => {
                // lucide:pin — <path d="M12 17v5" /> + pin body
                dc.DrawLine(
                    pt(12.0, 17.0),
                    pt(12.0, 22.0),
                    brush,
                    stroke_w,
                    Some(stroke),
                );
                let geom = factory.CreatePathGeometry()?;
                let sink = geom.Open()?;
                sink.BeginFigure(
                    pt(9.0, 10.76),
                    if filled {
                        D2D1_FIGURE_BEGIN_FILLED
                    } else {
                        D2D1_FIGURE_BEGIN_HOLLOW
                    },
                );
                sink.AddArc(&arc(7.89, 12.55, 2.0, true));
                sink.AddLine(pt(6.11, 13.45));
                sink.AddArc(&arc(5.0, 15.24, 2.0, false));
                sink.AddLine(pt(5.0, 16.0));
                sink.AddArc(&arc(6.0, 17.0, 1.0, false));
                sink.AddLine(pt(18.0, 17.0));
                sink.AddArc(&arc(19.0, 16.0, 1.0, false));
                sink.AddLine(pt(19.0, 15.24));
                sink.AddArc(&arc(17.89, 13.45, 2.0, false));
                sink.AddLine(pt(16.11, 12.55));
                sink.AddArc(&arc(15.0, 10.76, 2.0, true));
                sink.AddLine(pt(15.0, 7.0));
                sink.AddArc(&arc(16.0, 6.0, 1.0, true));
                sink.AddArc(&arc(16.0, 2.0, 2.0, false));
                sink.AddLine(pt(8.0, 2.0));
                sink.AddArc(&arc(8.0, 6.0, 2.0, false));
                sink.AddArc(&arc(9.0, 7.0, 1.0, true));
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                sink.Close()?;
                if filled {
                    dc.FillGeometry(&geom, brush, None);
                }
                dc.DrawGeometry(&geom, brush, stroke_w, Some(stroke));
            }
            LucideIcon::Trash2 => {
                // lucide:trash-2 — lid, handle, body, and two vertical ribs
                dc.DrawLine(pt(3.0, 6.0), pt(21.0, 6.0), brush, stroke_w, Some(stroke));

                // Handle: M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2
                let handle = factory.CreatePathGeometry()?;
                let hsink = handle.Open()?;
                hsink.BeginFigure(pt(8.0, 6.0), D2D1_FIGURE_BEGIN_HOLLOW);
                hsink.AddLine(pt(8.0, 4.0));
                hsink.AddArc(&arc(10.0, 2.0, 2.0, true));
                hsink.AddLine(pt(14.0, 2.0));
                hsink.AddArc(&arc(16.0, 4.0, 2.0, true));
                hsink.AddLine(pt(16.0, 6.0));
                hsink.EndFigure(D2D1_FIGURE_END_OPEN);
                hsink.Close()?;
                dc.DrawGeometry(&handle, brush, stroke_w, Some(stroke));

                // Body: M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6
                let body = factory.CreatePathGeometry()?;
                let bsink = body.Open()?;
                bsink.BeginFigure(pt(19.0, 6.0), D2D1_FIGURE_BEGIN_HOLLOW);
                bsink.AddLine(pt(19.0, 20.0));
                bsink.AddArc(&arc(17.0, 22.0, 2.0, true));
                bsink.AddLine(pt(7.0, 22.0));
                bsink.AddArc(&arc(5.0, 20.0, 2.0, true));
                bsink.AddLine(pt(5.0, 6.0));
                bsink.EndFigure(D2D1_FIGURE_END_OPEN);
                bsink.Close()?;
                dc.DrawGeometry(&body, brush, stroke_w, Some(stroke));

                // Vertical ribs: x=10 and x=14, y=11..17
                dc.DrawLine(
                    pt(10.0, 11.0),
                    pt(10.0, 17.0),
                    brush,
                    stroke_w,
                    Some(stroke),
                );
                dc.DrawLine(
                    pt(14.0, 11.0),
                    pt(14.0, 17.0),
                    brush,
                    stroke_w,
                    Some(stroke),
                );
            }
        }
    }
    Ok(())
}

fn anchor_origin(anchor: ClipboardAnchor) -> (i32, i32) {
    match anchor {
        ClipboardAnchor::Cursor { x, y, .. } => (x, y),
        ClipboardAnchor::MenuBar { button, .. } => (
            (button.left + button.right) / 2,
            (button.top + button.bottom) / 2,
        ),
        ClipboardAnchor::Dock {
            anchor_x, anchor_y, ..
        } => (anchor_x, anchor_y),
    }
}

fn draw_bgra_thumb(
    dc: &ID2D1DeviceContext,
    thumb: &muelle_shell::icons::IconImage,
    dest: D2D_RECT_F,
) {
    if thumb.width == 0
        || thumb.height == 0
        || thumb.bgra.len() < (thumb.width * thumb.height * 4) as usize
    {
        return;
    }
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        ..Default::default()
    };
    // SAFETY: `thumb.bgra` has exact pitch `width * 4` and stays alive during CreateBitmap.
    unsafe {
        if let Ok(bitmap) = dc.CreateBitmap(
            D2D_SIZE_U {
                width: thumb.width,
                height: thumb.height,
            },
            Some(thumb.bgra.as_ptr().cast()),
            thumb.width * 4,
            &props,
        ) {
            let box_w = dest.right - dest.left;
            let box_h = dest.bottom - dest.top;
            let scale = (box_w / thumb.width as f32).min(box_h / thumb.height as f32);
            let draw_w = thumb.width as f32 * scale;
            let draw_h = thumb.height as f32 * scale;
            let left = dest.left + (box_w - draw_w) * 0.5;
            let top = dest.top + (box_h - draw_h) * 0.5;
            let fitted = D2D_RECT_F {
                left,
                top,
                right: left + draw_w,
                bottom: top + draw_h,
            };
            dc.DrawBitmap(
                &bitmap,
                Some(&fitted),
                1.0,
                D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                None,
                None,
            );
        }
    }
}

fn matches_query(entry: &ClipEntry, q_lower: &str) -> bool {
    match &entry.content {
        ClipContent::Text(text) => text.to_lowercase().contains(q_lower),
        ClipContent::Files(files) => files.iter().any(|f| f.to_lowercase().contains(q_lower)),
        ClipContent::Image { width, height, .. } => {
            "image".contains(q_lower) || format!("{width}x{height}").contains(q_lower)
        }
    }
}

fn compact_preview(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(max_chars.min(text.len()));
    let mut prev_space = false;
    for ch in text.trim().chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
        if out.chars().count() >= max_chars {
            break;
        }
    }
    out
}

fn relative_time(timestamp_ms: i64, now_ms: i64) -> String {
    let secs = ((now_ms - timestamp_ms).max(0)) / 1000;
    if secs < 15 {
        "just now".to_owned()
    } else if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

fn compute_rect(anchor: ClipboardAnchor, width_px: i32, height_px: i32, gap_px: i32) -> RECT {
    let (mut left, mut top, work) = match anchor {
        ClipboardAnchor::Cursor { x, y, work_area } => (x + 8, y + 8, work_area),
        ClipboardAnchor::MenuBar { button, work_area } => {
            (button.right - width_px, button.bottom + gap_px, work_area)
        }
        ClipboardAnchor::Dock {
            screen,
            work_area,
            edge,
            dock_thickness_px,
            anchor_x,
            anchor_y,
        } => match edge {
            DockEdge::Bottom => (
                anchor_x - width_px / 2,
                screen.bottom - dock_thickness_px - gap_px - height_px,
                work_area,
            ),
            DockEdge::Left => (
                screen.left + dock_thickness_px + gap_px,
                anchor_y - height_px / 2,
                work_area,
            ),
            DockEdge::Right => (
                screen.right - dock_thickness_px - gap_px - width_px,
                anchor_y - height_px / 2,
                work_area,
            ),
        },
    };
    let margin = 8;
    let max_left = (work.right - margin - width_px).max(work.left + margin);
    let max_top = (work.bottom - margin - height_px).max(work.top + margin);
    left = left.clamp(work.left + margin, max_left);
    top = top.clamp(work.top + margin, max_top);
    RECT {
        left,
        top,
        right: left + width_px,
        bottom: top + height_px,
    }
}

fn create_window(rect: RECT) -> Result<HWND> {
    // SAFETY: Standard Win32 popup window creation with DirectComposition surface.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = w!("SoupDockClipboardPopup");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(clipboard_popup_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class,
            w!("SoupDock Clipboard"),
            WS_POPUP,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        Ok(hwnd)
    }
}

unsafe extern "system" fn clipboard_popup_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    match msg {
        WM_ACTIVATE | WM_MOUSEMOVE | WM_MOUSEWHEEL | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_KEYDOWN
        | WM_CHAR | WM_TIMER => {
            app::on_clipboard_popup_message(hwnd, msg, w, l);
            LRESULT(0)
        }
        // SAFETY: Standard Win32 default window procedure.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}
