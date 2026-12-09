//! Minimal macOS-style menu bar across the top of the screen.
//!
//! Hiding the Windows taskbar also hides its clock and status area; this bar
//! brings them back: the name of the app in front, the battery, a control
//! center button (opens Muelle's control center, see `control_center`) and
//! the date and time (opens the notification center).
//!
//! Cost while idle: one timer that fires once a minute, on the minute, to
//! redraw the clock. Everything else is event-driven.
//!
//! With auto-hide on, the bar reserves no space and stays off screen. Resting
//! the pointer briefly at the top edge reveals it.
//!
//! Status items, right to left as on a Mac: clock, control center, search,
//! network, volume, battery, then Task View and Widgets. Search, Task View and
//! Widgets appear only if the user has them on the Windows taskbar. Network
//! and volume changes arrive through separate notifications; nothing polls.

use anyhow::Result;
#[path = "menubar/keyboard.rs"]
mod keyboard;
use muelle_config::{IslandStyle, Language, MenuBarIcon};
use muelle_shell::{
    accessories::{Kind as AccessoryKind, Snapshot as AccessorySnapshot},
    appbar::{ABN_POSCHANGED, AppBar, Edge},
    launcher,
    status::{self, AudioWatch, Network, NetworkWatch, Privacy, TaskbarButtons, Volume},
    system::{self, Battery},
    watch::RegistryWatch,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicIsize, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    UI::{
        Color,
        Composition::{
            CompositionBatchTypes, CompositionBrush, CompositionRoundedRectangleGeometry,
            CompositionScopedBatch, CompositionSpriteShape, CompositionSurfaceBrush, Compositor,
            ContainerVisual, Desktop::DesktopWindowTarget, ShapeVisual, SpriteVisual, Visual,
            VisualCollection,
        },
    },
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SYSTEMTIME, WPARAM},
        Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DwmSetWindowAttribute},
        System::{
            LibraryLoader::GetModuleHandleW,
            Ole::{
                DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, RegisterDragDrop,
                RevokeDragDrop,
            },
            SystemInformation::GetLocalTime,
            WinRT::Composition::ICompositorDesktopInterop,
        },
        UI::Input::KeyboardAndMouse::{
            GetCapture, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
        },
        UI::WindowsAndMessaging::{
            CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, HHOOK,
            HWND_TOPMOST, IDC_ARROW, KillTimer, LoadCursorW, MSLLHOOKSTRUCT,
            PBT_POWERSETTINGCHANGE, PostMessageW, RegisterClassW, SWP_HIDEWINDOW, SWP_NOACTIVATE,
            SWP_SHOWWINDOW, SetCursor, SetTimer, SetWindowPos, SetWindowsHookExW,
            UnhookWindowsHookEx, WH_MOUSE_LL, WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED, WM_CHAR,
            WM_CLOSE, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
            WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
            WM_SETTINGCHANGE, WM_TIMECHANGE, WM_TIMER, WM_XBUTTONDOWN, WNDCLASSW, WS_EX_NOACTIVATE,
            WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
        },
    },
    core::{BOOL, Interface, h, w},
};
use windows_numerics::{Vector2, Vector3};

use crate::{
    accessories, app,
    appearance::{self, Material},
    bluetooth, edge_watch,
    gfx::{Gfx, Ink, LabelBrush},
    island::{
        self, BUBBLE_MUSIC_WIDTH, BUBBLE_PROVIDER_WIDTH, BUBBLE_USAGE_PADDING, IDLE_BUBBLE_WIDTH,
        IDLE_NOTCH_WIDTH, ISLAND_EXPANDED_WIDTH, ISLAND_SINGLE_WIDTH, IslandAction,
        IslandAvailability, IslandGeometry, IslandHit, IslandTab as Island, Span, TAB_BAR_HEIGHT,
        VolumeTrack,
        clipboard::{self, ClipboardToast},
        music::{
            VisualizerControls, draw_bubble_player, draw_compact_player, prepare_bubble_music,
            track_accent_color, track_title,
        },
        shelf::{self, FileShelf},
        timer, toggle_panel,
        usage::{
            IslandProvider, draw_bubble_usage, draw_compact_usage, draw_usage_row,
            island_providers as build_island_providers, usage_row_height,
        },
    },
    mascot,
    media::{self, Control as MediaControl, Track},
    menu,
    scene::Theme,
    strings,
    usage::{self, ActiveProviders, Monitor as UsageMonitor, Provider, Snapshot, State},
};

// Logical pixels.
const HEIGHT: f32 = 28.0;
const SIDE_MARGIN: f32 = 14.0;
const ITEM_GAP: f32 = 16.0;
/// The hollow circle before the app's name: its size, the thickness of its
/// line and the room after it.
const CIRCLE: f32 = 12.0;
const CIRCLE_LINE: f32 = 1.5;
const CIRCLE_GAP: f32 = 10.0;
/// The other looks' sizes: Windows' squares, with the room between them, and
/// the user's picture.
const SQUARES: f32 = 13.0;
const SQUARES_GAP: f32 = 1.0;
const PICTURE: f32 = 16.0;
/// Pixels read from the user's picture, enough for any scale.
const PICTURE_PIXELS: u32 = 64;
/// How long the icon takes to open or close, and how small it gets midway.
const ICON_MS: i64 = 260;
const ICON_DIP: f32 = 0.72;
/// How often Windows' tray flyout is checked, only while it is open.
const TRAY_TIMER: usize = 8;
const TRAY_CHECK_MS: u32 = 150;
/// The end of the volume slider's fold back into the speaker.
const FOLD_TIMER: usize = 9;
/// 1 Hz tick for the Dynamic Island Focus Timer, armed ONLY while running.
const FOCUS_TIMER: usize = 12;
/// ~25 Hz tick for the compact WASAPI music visualizer, armed ONLY while playing & visible.
const VISUALIZER_TIMER: usize = 13;
/// One-shot 1.8 s timer dismissing the temporary clipboard copy toast pill.
const CLIPBOARD_TOAST_TIMER: usize = 14;
const CLIPBOARD_TOAST_MS: u32 = 1800;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingClipboardAction {
    Paste(u64),
    OpenFull,
}
/// Extra clickable room around an item.
const HIT_SLOP: f32 = 7.0;

const MEDIA_CHANGED: u32 = WM_APP + 28;
const VOLUME_CAPTURE_LOST: u32 = WM_APP + 31;
const AUDIO_CHANGED: u32 = WM_APP + 32;
const AUDIO_TICK: u32 = WM_APP + 33;
const BLUETOOTH_CHANGED: u32 = WM_APP + 34;
const MUSIC_FOCUS_LOST: u32 = WM_APP + 35;
const VOLUME_TIMER: usize = 4;
const PROGRESS_TIMER: usize = 5;
const VOLUME_POPUP_TIMER: usize = 10;
/// Polls `TrayHost::generation()` while at least one tray icon is pinned.
const PINNED_TRAY_TIMER: usize = 11;
const PINNED_TRAY_MS: u32 = 400;
const MAX_PINNED_TRAY: usize = 8;
const PINNED_TRAY_ICON: f32 = 16.0;
const VOLUME_POPUP_AUTO_HIDE_MS: u32 = 1_500;
const VOLUME_SCROLL_STEP: i32 = 2;
/// The system monitor's samples (issue #64): every 2 s while it shows, and
/// a first one soon after it appears.
const MONITOR_TIMER: usize = 6;
const MONITOR_EVERY_MS: u32 = 2_000;
const MONITOR_FIRST_MS: u32 = 500;
/// Its two lines per column, smaller than the bar's text so both fit.
const MONITOR_FONT: f32 = 10.0;
/// How far each line reaches past the middle of the bar, in logical pixels.
const MONITOR_TUCK: f32 = 1.0;
const MONITOR_COLUMN_GAP: f32 = 8.0;
/// The network lost this long is worth a word from the mascot; shorter
/// drops (Wi-Fi roaming, a router restarting) say nothing.
const NETWORK_TIMER: usize = 7;
const OFFLINE_GRACE: Duration = Duration::from_secs(8);
const ACCESSORIES_CHANGED: u32 = WM_APP + 30;

const CLOCK_TIMER: usize = 1;
const POINTER_TIMER: usize = 2;
const POINTER_CHECK_MS: u32 = 100;
/// The same while the volume slider is open, to catch a tap of Escape.
const MENU_CHECK_MS: u32 = 30;
const HIDE_ANIMATION_TIMER: usize = 3;
const REVEAL_MS: u32 = 180;
const HIDE_MS: u32 = 130;
// Recovery only; normal completion comes from the compositor, not this timer.
const HIDE_FALLBACK_MS: u32 = HIDE_MS + 250;
const HIDE_ANIMATION_DONE: u32 = WM_APP + 29;
const BUBBLE_VERTICAL_INSET: f32 = 2.5;
const PANEL_GAP: f32 = 5.0;
const PANEL_RADIUS: f32 = 18.0;
const PANEL_SHADOW_MARGIN: f32 = 20.0;
const WM_POWERBROADCAST: u32 = 0x0218;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// AppBar notifications (e.g. `ABN_POSCHANGED` when Explorer recalculates work areas).
const APPBAR_CALLBACK: u32 = WM_APP + 20;
/// Deferred re-reservation posted from `APPBAR_CALLBACK` to avoid re-entrancy.
const APPBAR_RE_RESERVE: u32 = WM_APP + 36;
/// Posted when the user chooses an app for the Focus Timer's `Open App` action.
const TIMER_APP_PICKED: u32 = WM_APP + 37;

static PICKED_TIMER_APP: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub fn take_picked_timer_app() -> Option<String> {
    PICKED_TIMER_APP
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())
}
/// Posted by the network watch; audio uses its own coalesced notification.
const STATUS_CHANGED: u32 = WM_APP + 21;
/// Posted by the bar to itself to update from the message loop.
const TICK: u32 = WM_APP + 22;
const USAGE_CHANGED: u32 = WM_APP + 23;
const DISMISS_ISLAND: u32 = WM_APP + 24;
/// Privacy activity or the user's taskbar preferences changed.
const REGISTRY_CHANGED: u32 = WM_APP + 25;
/// `wParam` of WM_SETTINGCHANGE when the work area changes, which every
/// AppBar reservation (the dock's, this bar's) causes.
const SPI_SETWORKAREA: usize = 0x002F;
/// A `TICK` is already posted.
static TICK_PENDING: AtomicBool = AtomicBool::new(false);
static AUDIO_TICK_PENDING: AtomicBool = AtomicBool::new(false);
/// Where a bar's window takes the pointer and where its popup's hook sees a
/// click as inside, in screen pixels. Each bar (one per display) has its own.
#[derive(Clone, Copy, Default)]
struct HitZones {
    bar_top: i32,
    bar_bottom: i32,
    /// The island, from left to right.
    triggers: (i32, i32),
    /// The popup under it, with its bottom edge.
    panel: (i32, i32),
    panel_bottom: i32,
    /// The speaker icon while its volume slider is open, else empty.
    speaker: (i32, i32),
}

impl HitZones {
    /// Whether a click at `point` stays with the open popup.
    fn keeps(&self, point: POINT) -> bool {
        let within = |(left, right): (i32, i32)| point.x >= left && point.x < right;
        let in_bar = point.y >= self.bar_top && point.y < self.bar_bottom;
        let in_panel = point.y >= self.bar_bottom && point.y < self.panel_bottom;
        (in_bar && (within(self.triggers) || within(self.speaker)))
            || (in_panel && within(self.panel))
    }

    /// Whether the window lets the pointer through at `(x, y)`: below the
    /// bar, beside or under its popup.
    fn passes(&self, x: i32, y: i32) -> bool {
        y >= self.bar_bottom && (y >= self.panel_bottom || x < self.panel.0 || x >= self.panel.1)
    }
}

static HIT_ZONES: std::sync::Mutex<Vec<(isize, HitZones)>> = std::sync::Mutex::new(Vec::new());

fn hit_zones(window: isize) -> HitZones {
    HIT_ZONES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(id, _)| *id == window)
        .map_or_else(HitZones::default, |(_, zones)| *zones)
}

fn set_hit_zones(window: isize, zones: Option<HitZones>) {
    let mut all = HIT_ZONES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    all.retain(|(id, _)| *id != window);
    all.extend(zones.map(|zones| (window, zones)));
}

/// The bar window's hit test: through its transparent area, else as usual.
fn hit_test(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let x = (l.0 & 0xFFFF) as i16 as i32;
    let y = (l.0 >> 16) as i16 as i32;
    if hit_zones(hwnd.0 as isize).passes(x, y) {
        return LRESULT(-1);
    }
    // SAFETY: Default hit testing for the bar and the island.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}
/// The hook exists only while the island is expanded.
static ISLAND_HOOK_WINDOW: AtomicIsize = AtomicIsize::new(0);
/// Segoe Fluent Icons code points.
pub(crate) mod glyph {
    pub const ETHERNET: char = '\u{E839}';
    pub const OFFLINE: char = '\u{F384}';
    pub const VOLUME: [char; 4] = ['\u{E992}', '\u{E993}', '\u{E994}', '\u{E995}'];
    pub const MUTE: char = '\u{E74F}';
    pub const SEARCH: char = '\u{E721}';
    pub const CLIPBOARD: char = '\u{E77F}';
    pub const TASK_VIEW: char = '\u{E7C4}';
    pub const WIDGETS: char = '\u{F246}';
    /// The taskbar's "show hidden icons" arrow.
    pub const HIDDEN_ICONS: char = '\u{E70E}';
    /// The same pointing down, while its menu is closed.
    pub const HIDDEN_ICONS_CLOSED: char = '\u{E70D}';
    pub const MICROPHONE: char = '\u{E720}';
    pub const CAMERA: char = '\u{E722}';
    pub const MOUSE: char = '\u{E962}';
    pub const HEADSET: char = '\u{E95B}';
    pub const BLUETOOTH: char = '\u{E702}';
    /// The bell of the Windows 11 notification center ("Ringer").
    pub const NOTIFICATIONS: char = '\u{EA8F}';
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    /// The circle at the left end: the menu like macOS's Apple menu.
    SystemMenu,
    AccessoryIndicator,
    QuickSettings,
    Notifications,
    /// The clock: the user's own target, or the notification center.
    Clock,
    /// The battery: power settings.
    Power,
    /// The Wi-Fi, Ethernet or offline icon: the list of networks.
    Network,
    Sound,
    Search,
    Clipboard,
    TaskView,
    Widgets,
    HiddenIcons,
    /// A notification-area icon pinned directly onto the menu bar.
    PinnedTray(u8),
    InputLanguage,
    Microphone,
    Camera,
    Bluetooth,
    /// The system monitor: Task Manager, which lists what uses each.
    SystemMonitor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuBarWidgets {
    pub island_style: IslandStyle,
    /// Keep the compact island visible even when nothing is active (`Config::island_always_visible`).
    pub island_always_visible: bool,
    /// Enable the temporary file shelf tab (`Config::island_shelf`).
    pub island_shelf: bool,
    /// Enable the focus timer tab (`Config::island_timer`).
    pub island_timer: bool,
    /// Enable the mini equalizer visualizer & artwork tint (`Config::island_music_visualizer`).
    pub island_music_visualizer: bool,
    /// Show clipboard toast pill on copy (`Config::island_clipboard_toast`).
    pub island_clipboard_toast: bool,
    /// Collapse into a click-through HUD strip in fullscreen (`Config::island_fullscreen_strip`).
    pub island_fullscreen_strip: bool,
    /// The notification bell at the right end (`Config::menu_bar_notifications`).
    pub notifications: bool,
    /// CPU, memory and network speed (`Config::menu_bar_system_monitor`).
    pub system_monitor: bool,
    /// A circle before the app's name (`Config::menu_bar_circle`).
    pub circle: bool,
    /// The circle opens a menu (`Config::menu_bar_circle_menu`).
    pub circle_menu: bool,
    /// What it looks like (`Config::menu_bar_icon`).
    pub icon: MenuBarIcon,
    /// It moves as its menu opens and closes
    /// (`Config::menu_bar_icon_animation`).
    pub icon_animation: bool,
    /// The tray arrow follows its menu (`Config::menu_bar_dynamic_arrow`).
    pub dynamic_arrow: bool,
    /// Show seconds in the clock (`Config::menu_bar_clock_seconds`).
    pub clock_seconds: bool,
    /// Show battery percentage inside the battery icon (`Config::menu_bar_battery_percentage`).
    pub battery_percentage: bool,
    /// Render pinned tray icons in monochrome (`Config::tray_icons_monochrome`).
    pub tray_monochrome: bool,
    /// Show the Clipboard Manager button (`Config::clipboard`).
    pub clipboard: bool,
}

impl Default for MenuBarWidgets {
    fn default() -> Self {
        Self {
            island_style: IslandStyle::Notch,
            island_always_visible: false,
            island_shelf: true,
            island_timer: true,
            island_music_visualizer: true,
            island_clipboard_toast: true,
            island_fullscreen_strip: false,
            notifications: false,
            system_monitor: false,
            circle: true,
            circle_menu: true,
            icon: MenuBarIcon::Ring,
            icon_animation: true,
            dynamic_arrow: true,
            clock_seconds: false,
            battery_percentage: false,
            tray_monochrome: false,
            clipboard: false,
        }
    }
}

/// One notification-area icon pinned onto the menu bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedTrayItem {
    pub id: String,
    pub image: Option<std::sync::Arc<muelle_shell::icons::IconImage>>,
}

/// Converts a premultiplied BGRA tray icon to monochrome/grayscale while
/// preserving internal contrast and readability on both dark and light bars.
fn monochrome_icon(
    image: &muelle_shell::icons::IconImage,
    light: bool,
) -> muelle_shell::icons::IconImage {
    let mut bgra = Vec::with_capacity(image.bgra.len());
    for &[b, g, r, a] in image.bgra.as_chunks::<4>().0 {
        if a == 0 {
            bgra.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        let af = f32::from(a);
        let rf = (f32::from(r) / af).min(1.0);
        let gf = (f32::from(g) / af).min(1.0);
        let bf = (f32::from(b) / af).min(1.0);
        let luma = 0.299 * rf + 0.587 * gf + 0.114 * bf;
        let mapped = if light {
            0.55 * luma
        } else {
            0.45 + 0.55 * luma
        };
        let c = (mapped * af).round().clamp(0.0, 255.0) as u8;
        bgra.extend_from_slice(&[c, c, c, a]);
    }
    muelle_shell::icons::IconImage {
        width: image.width,
        height: image.height,
        bgra,
    }
}

/// Network, volume and taskbar buttons, read only when Windows reports a change.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Status {
    bluetooth_on: bool,
    network: Network,
    volume: Option<Volume>,
    buttons: TaskbarButtons,
    privacy: Privacy,
    battery_percentage: bool,
}

/// What the bar was last drawn for.
#[derive(Clone, PartialEq)]
struct Look {
    accessories: [Option<AccessoryReading>; 2],
    /// The system monitor's lines (see `MenuBar::monitor_lines`) while on.
    monitor: Option<[String; 4]>,
    language: Language,
    screen: RECT,
    scale: f32,
    /// The theme's material; `light` and `glass` are its other two halves
    /// (see `appearance::Look`).
    material: Material,
    light: bool,
    /// See `system::transparency_enabled`.
    glass: bool,
    app_name: String,
    /// The app in front is on another display: its name shows dimmed here,
    /// as macOS does on the menu bars of the other displays.
    dim_app: bool,
    clock: String,
    /// The input language indicator, when more than one is installed.
    input: Option<String>,
    battery: Option<Battery>,
    status: Status,
    widgets: MenuBarWidgets,
    usage: Snapshot,
    usage_enabled: bool,
    active_providers: ActiveProviders,
    panel: Option<Island>,
    usage_refreshing: bool,
    track: Option<Track>,
    shelf_count: usize,
    shelf_page: usize,
    shelf_drag_active: bool,
    shelf_rev: u64,
    timer_active: bool,
    timer_action_picker: bool,
    timer_secs: u64,
    timer_rev: u64,
    clipboard_toast_id: Option<u64>,
    clipboard_rev: u64,
    /// The button whose panel is open: it shows pressed.
    held: Option<Action>,
    /// Windows' own tray flyout is open, opened from the arrow.
    windows_tray: bool,
    /// The file of the user's picture, while one is loaded.
    picture: Option<String>,
    /// Notification-area icons pinned onto the menu bar.
    pinned_tray: Vec<PinnedTrayItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AccessoryReading {
    kind: AccessoryKind,
    percent: Option<u8>,
}

/// How large each look of the icon is, in logical pixels.
const fn icon_side(icon: MenuBarIcon) -> f32 {
    match icon {
        MenuBarIcon::Ring => CIRCLE,
        MenuBarIcon::Windows => SQUARES,
        MenuBarIcon::Custom => PICTURE,
    }
}

const fn icon_time() -> TimeSpan {
    TimeSpan {
        Duration: ICON_MS * 10_000,
    }
}

/// Scales `visual` through `keys`: how far along, and how large.
fn animate_scale(c: &Compositor, visual: &Visual, keys: &[(f32, f32)]) -> Result<()> {
    let animation = c.CreateVector3KeyFrameAnimation()?;
    for &(at, scale) in keys {
        animation.InsertKeyFrame(at, Vector3::new(scale, scale, 1.0))?;
    }
    animation.SetDuration(icon_time())?;
    visual.StartAnimation(h!("Scale"), &animation)?;
    Ok(())
}

/// Takes `visual` out of whatever holds it, so it can go elsewhere.
fn detach(visual: &ContainerVisual) -> Result<()> {
    // A visual with no parent has nothing to be taken from.
    if let Ok(parent) = visual.Parent() {
        parent.Children()?.Remove(visual)?;
    }
    Ok(())
}

/// Behind a button whose panel is open.
const fn pressed_fill(light: bool) -> Color {
    if light {
        rgba(0, 0, 0, 30)
    } else {
        rgba(255, 255, 255, 50)
    }
}

/// The tray arrow: up as the taskbar's, or, while it follows its menu, down
/// until the menu is open.
const fn tray_arrow(follows: bool, open: bool) -> char {
    if follows && !open {
        glyph::HIDDEN_ICONS_CLOSED
    } else {
        glyph::HIDDEN_ICONS
    }
}

// Compare only visible readings: unrelated names/devices do not redraw the bar.
fn accessory_readings(snapshot: &AccessorySnapshot) -> [Option<AccessoryReading>; 2] {
    snapshot.compact().map(|device| {
        device.map(|device| AccessoryReading {
            kind: device.kind,
            percent: device.percent,
        })
    })
}

impl Look {
    fn popup_theme(&self) -> Theme {
        Theme::for_popup_look(appearance::Look {
            material: self.material,
            light: self.light,
            glass: self.glass,
        })
    }
    fn island_availability(&self) -> IslandAvailability {
        IslandAvailability {
            music: self.track.is_some(),
            usage: self.active_providers.count() > 0,
            volume: self.status.volume.is_some(),
            shelf: self.widgets.island_shelf,
            timer: self.widgets.island_timer,
            clipboard: self.widgets.clipboard,
            always_visible: self.widgets.island_always_visible,
        }
    }

    fn panel_tab_bar_height(&self) -> f32 {
        if self.widgets.island_style == IslandStyle::Bubble
            && self.island_availability().show_tab_bar(self.panel)
        {
            TAB_BAR_HEIGHT
        } else {
            0.0
        }
    }

    fn panel_content_height(&self) -> f32 {
        let base = match self.panel {
            Some(Island::Music | Island::Volume) => 180.0,
            Some(Island::Shelf) => {
                shelf::shelf_panel_height(self.shelf_count, self.shelf_drag_active)
            }
            Some(Island::Timer) => {
                if self.timer_action_picker {
                    timer::TIMER_PICKER_HEIGHT
                } else {
                    timer::TIMER_PANEL_HEIGHT
                }
            }
            Some(Island::Clipboard) => clipboard::CLIPBOARD_PANEL_HEIGHT,
            Some(Island::Usage) => {
                74.0 + Provider::ALL
                    .into_iter()
                    .filter(|provider| self.active_providers.has(*provider))
                    .map(|provider| usage_row_height(self.usage.get(provider)))
                    .sum::<f32>()
            }
            None => 0.0,
        };
        if base > 0.0 {
            base + self.panel_tab_bar_height()
        } else {
            0.0
        }
    }

    fn panel_height(&self) -> f32 {
        let natural = self.panel_content_height();
        if self.panel == Some(Island::Usage) {
            let available = (self.screen.bottom - self.screen.top) as f32 / self.scale
                - HEIGHT
                - PANEL_GAP
                - PANEL_SHADOW_MARGIN;
            natural.min(available.max(0.0))
        } else {
            natural
        }
    }
}

struct SeekGesture {
    span: Span,
    track: Track,
    fraction: f64,
    pending: Option<(u64, Instant)>,
}

impl SeekGesture {
    fn settled(&self, current: Option<&Track>, result: Option<bool>, now: Instant) -> bool {
        match result {
            None => false,
            Some(false) => true,
            Some(true) => self
                .track
                .timeline
                .zip(current.and_then(|track| track.timeline))
                .is_some_and(|(target, actual)| {
                    target
                        .preview(self.fraction)
                        .position_at(now)
                        .abs_diff(actual.position_at(now))
                        <= Duration::from_secs(3)
                }),
        }
    }
}

/// A retained, clipped body. Wheel/arrow input only changes its transform and
/// arrow opacity; no quota queries or redraws.
struct UsageViewport {
    content: ContainerVisual,
    maximum: f32,
    scale: f32,
    bounds: (f32, f32, f32, f32),
    up: SpriteVisual,
    down: SpriteVisual,
}

struct ExitAnimation {
    batch: CompositionScopedBatch,
    completed: i64,
}

/// Only these retained visuals move during a volume gesture. Album artwork,
/// track labels and the rest of the menu bar keep their existing visual tree.
struct VolumeControls {
    fill: CompositionRoundedRectangleGeometry,
    value: Option<SpriteVisual>,
    geometry: IslandGeometry,
    height: f32,
    width: f32,
    horizontal: bool,
    position_percent: Option<u8>,
    label_percent: u8,
}

/// Only the progress fill and time labels change while the popup is open.
struct ProgressControls {
    fill: CompositionRoundedRectangleGeometry,
    elapsed: SpriteVisual,
    total: SpriteVisual,
    geometry: IslandGeometry,
    width: f32,
    filled_px: f32,
    elapsed_seconds: Option<u64>,
    total_seconds: Option<u64>,
}

impl ProgressControls {
    fn paint(&mut self, gfx: &Gfx, timeline: media::Timeline, now: Instant) -> Result<()> {
        let position = timeline.position_at(now);
        let px = |v| self.geometry.px(v);
        let filled = (self.width
            * (position.as_secs_f64() / timeline.duration.as_secs_f64()) as f32)
            .clamp(0.0, self.width);
        if (filled - self.filled_px).abs() >= 0.25 {
            self.fill.SetSize(Vector2::new(filled, px(4.0)))?;
            self.fill
                .SetCornerRadius(Vector2::new(px(2.0).min(filled / 2.0), px(2.0)))?;
            self.filled_px = filled;
        }
        for (visual, cached, seconds, right) in [
            (
                &self.elapsed,
                &mut self.elapsed_seconds,
                position.as_secs(),
                false,
            ),
            (
                &self.total,
                &mut self.total_seconds,
                timeline.duration.as_secs(),
                true,
            ),
        ] {
            if *cached == Some(seconds) {
                continue;
            }
            let label = gfx.text_brush_sized(
                &media_time(seconds),
                self.geometry.scale,
                10.0,
                false,
                self.geometry.ink(),
            )?;
            visual.SetBrush(&label.brush.cast::<CompositionBrush>()?)?;
            visual.SetSize(Vector2::new(label.width, label.height))?;
            if right {
                visual.SetOffset(Vector3::new(
                    px(26.0) + self.width - label.width,
                    px(148.0),
                    0.0,
                ))?;
            }
            *cached = Some(seconds);
        }
        Ok(())
    }
}

impl VolumeControls {
    fn move_to(&mut self, percent: u8) -> Result<()> {
        if self.position_percent == Some(percent) {
            return Ok(());
        }
        let px = |v| self.geometry.px(v);
        if self.horizontal {
            let filled = (self.width * f32::from(percent) / 100.0).clamp(0.0, self.width);
            self.fill.SetSize(Vector2::new(filled, px(4.0)))?;
            self.fill
                .SetCornerRadius(Vector2::new(px(2.0).min(filled / 2.0), px(2.0)))?;
        } else {
            let filled = self.height * f32::from(percent) / 100.0;
            self.fill.SetSize(Vector2::new(px(4.0), filled))?;
            self.fill
                .SetOffset(Vector2::new(0.0, self.height - filled))?;
            self.fill
                .SetCornerRadius(Vector2::new(px(2.0), px(2.0).min(filled / 2.0)))?;
        }
        self.position_percent = Some(percent);
        Ok(())
    }

    fn paint(&mut self, gfx: &Gfx, percent: u8) -> Result<()> {
        self.move_to(percent)?;
        if self.label_percent != percent {
            if let Some(value) = &self.value {
                let label = gfx.text_brush_sized(
                    &format!("{percent}%"),
                    self.geometry.scale,
                    10.5,
                    false,
                    self.geometry.ink(),
                )?;
                value.SetBrush(&label.brush.cast::<CompositionBrush>()?)?;
                value.SetSize(Vector2::new(label.width, label.height))?;
                value.SetOffset(Vector3::new(
                    (self.geometry.width - label.width) / 2.0,
                    self.geometry.px(12.0),
                    0.0,
                ))?;
            }
            self.label_percent = percent;
        }
        Ok(())
    }
}

impl Drop for ExitAnimation {
    fn drop(&mut self) {
        let _ = self.batch.RemoveCompleted(self.completed);
    }
}

/// Widest the clock has been for the current scale and text shape (all digits
/// normalized), so even fallback fonts without OpenType `tnum` cannot shift
/// status icons to the left when seconds tick.
#[derive(Default)]
struct ClockWidthCache {
    scale: f32,
    shape: String,
    width: f32,
}

impl ClockWidthCache {
    fn stabilize(&mut self, scale: f32, clock: &str, width: f32) -> f32 {
        let shape: String = clock
            .chars()
            .map(|ch| if ch.is_numeric() { '0' } else { ch })
            .collect();
        if self.scale != scale || self.shape != shape {
            self.scale = scale;
            self.shape = shape;
            self.width = width;
        } else {
            self.width = self.width.max(width);
        }
        self.width
    }
}

/// Retained DirectComposition visual for the clock label so 1-second ticks can
/// repaint the clock surface in-place without rebuilding the entire visual tree.
struct RetainedClock {
    visual: SpriteVisual,
    right: f32,
    bar_height: f32,
    slot_width: f32,
}

pub struct MenuBar {
    bluetooth: Option<bluetooth::Monitor>,
    /// The volume slider while it shows, to fold it away when it goes.
    slider: Option<ContainerVisual>,
    /// The slider folding away, and the window height it still needs.
    folding: Option<(ContainerVisual, i32)>,
    /// The window in front when the volume slider opened: another coming
    /// to the front closes it, as it does the other menus.
    volume_front: isize,
    /// The button whose panel hangs from the bar, which stays on screen
    /// for it.
    held: Option<Action>,
    /// Windows' own tray flyout is open (see `follow_windows_tray`).
    windows_tray: bool,
    /// Notification-area icons currently pinned onto the menu bar.
    pinned_tray: Vec<PinnedTrayItem>,
    /// Whether the periodic poll for pinned tray icon updates is active.
    pinned_tray_timer: bool,
    /// The user's picture for the icon, with the file it came from.
    picture: Option<(String, muelle_shell::icons::IconImage)>,
    /// The middle of the icon, in window pixels, while it shows.
    icon_center: Option<(f32, f32)>,
    accessories: Option<accessories::Monitor>,
    accessories_enabled: bool,
    accessory_retry_at: Instant,
    /// The system monitor's counters, only while it samples (issue #64).
    monitor: Option<muelle_shell::monitor::Sampler>,
    monitor_reading: muelle_shell::monitor::Reading,
    /// Widest each monitor column has been at this scale: digits changing
    /// width must not shift the rest of the bar every two seconds.
    monitor_widths: (f32, [f32; 2]),
    /// Stable slot width for the clock at the current scale and text shape.
    clock_width: ClockWidthCache,
    /// Retained clock visual for O(1) in-place updates when only `look.clock` changes.
    retained_clock: Option<RetainedClock>,
    /// Last `(hour, minute)` observed by the clock timer, used to run full status
    /// maintenance once per minute while keeping per-second ticks on the fast path.
    last_clock_minute: Option<(u16, u16)>,
    hwnd: HWND,
    _target: DesktopWindowTarget,
    /// Stable parent: content refreshes must not restart reveal animations.
    surface: ContainerVisual,
    appbar: Option<AppBar>,
    app_name: String,
    look: Option<Look>,
    /// Clickable spans, in window pixels.
    zones: Vec<(f32, f32, Action)>,
    visible: bool,
    /// Whether the bar hides now, until the pointer reaches the top edge:
    /// always with "Automatically hide", and with "Intelligent" while the
    /// window in front reaches under it (`covered`).
    auto_hide: bool,
    /// The user's choice of hiding (`Config::menu_bar_auto_hide`).
    hide_setting: bool,
    /// Intelligent hiding (`Config::menu_bar_smart_hide`, issue #61): like
    /// the dock's, the bar hides only while the window in front reaches
    /// under it. It reserves no strip of the screen then, or each switch
    /// would resize every maximized window.
    smart: bool,
    /// The window in front reaches under the bar (see `set_covered`).
    covered: bool,
    /// With auto-hide on: the pointer is at the top edge, so the bar shows.
    revealed: bool,
    hide_until: Option<Instant>,
    animation_epoch: usize,
    exit_animation: Option<ExitAnimation>,
    /// Where the full bar goes on screen.
    bounds: RECT,
    status: Status,
    widgets: MenuBarWidgets,
    /// What the clock opens (`Config::menu_bar_clock_target`). Not drawn, so
    /// it lives outside `widgets` and changing it redraws nothing.
    clock_target: Option<String>,
    /// Scroll the mouse wheel over the menu bar to adjust volume (`Config::menu_bar_scroll_volume`).
    scroll_volume: bool,
    /// True while `Island::Volume` was opened by a wheel scroll and auto-hides after inactivity.
    volume_scroll_popup: bool,
    /// Sub-notch remainder for high-resolution scroll wheels.
    volume_wheel_remainder: i32,
    usage: Option<UsageMonitor>,
    /// Where each provider sits in the closed island, as screen x.
    usage_anchors: Vec<(Provider, i32)>,
    /// A moment for the crab, waiting for the dock (see `take_cue`).
    cue: Option<(mascot::Act, i32)>,
    /// Whether the network was up at the last reading (`None` before the
    /// first), since when it is down, and whether that was told.
    online: Option<bool>,
    offline_since: Option<Instant>,
    offline_told: bool,
    media: Option<media::Watch>,
    /// "Show what is playing": off, nothing listens to media sessions.
    media_enabled: bool,
    cover: Option<(
        Option<Arc<muelle_shell::icons::IconImage>>,
        CompositionSurfaceBrush,
    )>,
    volume_drag: Option<VolumeTrack>,
    seek_gesture: Option<SeekGesture>,
    suppress_seek_release: bool,
    pending_volume: Option<u8>,
    volume_target: Option<u8>,
    volume_controls: Option<VolumeControls>,
    progress_controls: Option<ProgressControls>,
    progress_timer: bool,
    visualizer: Option<VisualizerControls>,
    /// Current `VISUALIZER_TIMER` cadence in ms (`0` = off, `50` = active, `250` = silent idle).
    visualizer_timer_ms: u32,
    last_timeline: Option<(String, String, media::Timeline)>,
    usage_scroll: f32,
    usage_viewport: Option<UsageViewport>,
    suppress_volume_release: bool,
    panel: Option<Island>,
    last_tab: Option<Island>,
    shelf: FileShelf,
    shelf_page: usize,
    shelf_rev: u64,
    shelf_drag_files: Vec<String>,
    shelf_drag_active: bool,
    shelf_drag_opened: bool,
    shelf_drag_press: Option<(f32, f32, Vec<String>)>,
    focus_timer: muelle_core::timer::FocusTimer,
    focus_timer_armed: bool,
    timer_action_picker: bool,
    timer_app_target: Option<String>,
    timer_rev: u64,
    clipboard_entries: Vec<muelle_shell::clipboard::ClipEntry>,
    clipboard_toast: Option<ClipboardToast>,
    clipboard_last_id: Option<u64>,
    clipboard_rev: u64,
    pending_clipboard: Option<PendingClipboardAction>,
    visual_height: i32,
    triggers_span: Span,
    panel_span: Span,
    island_hits: Vec<IslandHit>,
    outside_click_hook: Option<HHOOK>,
    keyboard: Option<keyboard::MusicKeyboard>,
    /// Held for their callbacks; dropping them unsubscribes.
    _network: Option<NetworkWatch>,
    /// Hears when apps start or stop using the microphone or camera.
    privacy_watch: Option<RegistryWatch>,
    /// Windows' taskbar preferences, including the battery percentage.
    settings_watch: Option<RegistryWatch>,
    /// Search uses its own Windows preference key.
    search_watch: Option<RegistryWatch>,
    /// Energy saver on or off arrives as `WM_POWERBROADCAST`; glass follows.
    _saver_watch: Option<muelle_shell::power::SaverWatch>,
    audio: Option<AudioWatch>,
    /// Set on a copy of the bar for another display (see `create_mirror`):
    /// it draws what the primary bar reads and reads nothing itself.
    mirror: Option<Mirror>,
    /// The copies on the other displays, kept in step by `apply_look`.
    mirrors: Vec<MenuBar>,
    /// The display of the window in front, when known: the app name is
    /// dimmed on the bars of the other displays.
    active_display: Option<RECT>,
}

/// What a copy of the bar on another display needs of its own.
struct Mirror {
    /// The display it is on, as its screen rectangle.
    display: RECT,
    /// What it last drew, from the primary bar's look: redrawn as is when
    /// it shows again, without reading anything.
    source: Option<Look>,
}

/// What reaches a copy of the bar on another display (see `mirror_proc`).
pub enum MirrorEvent {
    /// Button down: a seek or volume drag may start.
    Press(f32, f32),
    /// Button up: ends a drag, or else is a click.
    Release(f32, f32),
    RightClick(f32, f32),
    MiddleClick(f32, f32),
    /// The mouse capture was lost during a drag.
    CaptureLost,
    PointerMoved(f32, f32),
    CheckPointer,
    FinishHide(Option<usize>),
    Scroll(POINT, i16),
    VolumeFlush,
    ProgressTick,
    /// The volume slider has folded back into the speaker.
    FoldDone,
    /// Time to look whether Windows' tray flyout is still open.
    TrayTick,
    VolumePopupTimeout,
    AppBarPosChanged,
    Dismiss,
}

/// The window of a copy of the bar on another display: the bar's gestures,
/// popups and hiding, as on the primary bar. No keyboard: the music popup's
/// Space shortcut is the primary bar's.
unsafe extern "system" fn mirror_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let at = || ((l.0 & 0xFFFF) as i16 as f32, (l.0 >> 16) as i16 as f32);
    let event = match msg {
        WM_CLOSE => MirrorEvent::Dismiss,
        WM_LBUTTONDOWN => {
            launcher::note_menu_bar_press();
            let (x, y) = at();
            MirrorEvent::Press(x, y)
        }
        WM_LBUTTONUP => {
            let (x, y) = at();
            MirrorEvent::Release(x, y)
        }
        WM_RBUTTONUP => {
            let (x, y) = at();
            MirrorEvent::RightClick(x, y)
        }
        WM_MBUTTONUP => {
            let (x, y) = at();
            MirrorEvent::MiddleClick(x, y)
        }
        WM_MOUSEMOVE => {
            let (x, y) = at();
            MirrorEvent::PointerMoved(x, y)
        }
        WM_MOUSELEAVE => MirrorEvent::CheckPointer,
        WM_MOUSEWHEEL => {
            let point = POINT {
                x: (l.0 & 0xFFFF) as i16 as i32,
                y: (l.0 >> 16) as i16 as i32,
            };
            if app::menu_bar_mirror_event(
                hwnd,
                MirrorEvent::Scroll(point, (w.0 >> 16) as u16 as i16),
            ) {
                return LRESULT(0);
            }
            return unsafe { DefWindowProcW(hwnd, msg, w, l) };
        }
        WM_TIMER if w.0 == POINTER_TIMER => MirrorEvent::CheckPointer,
        WM_TIMER if w.0 == HIDE_ANIMATION_TIMER => MirrorEvent::FinishHide(None),
        WM_TIMER if w.0 == VOLUME_TIMER => MirrorEvent::VolumeFlush,
        WM_TIMER if w.0 == VOLUME_POPUP_TIMER => MirrorEvent::VolumePopupTimeout,
        WM_TIMER if w.0 == PROGRESS_TIMER => MirrorEvent::ProgressTick,
        WM_TIMER if w.0 == FOLD_TIMER => MirrorEvent::FoldDone,
        WM_TIMER if w.0 == TRAY_TIMER => MirrorEvent::TrayTick,
        HIDE_ANIMATION_DONE => MirrorEvent::FinishHide(Some(w.0)),
        DISMISS_ISLAND => MirrorEvent::Dismiss,
        APPBAR_CALLBACK if w.0 == ABN_POSCHANGED => {
            // SAFETY: Posting to our own live window defers re-reservation to the message loop.
            unsafe {
                let _ = PostMessageW(Some(hwnd), APPBAR_RE_RESERVE, WPARAM(0), LPARAM(0));
            }
            return LRESULT(0);
        }
        APPBAR_RE_RESERVE => MirrorEvent::AppBarPosChanged,
        WM_CAPTURECHANGED => {
            // Avoid reentering the app borrow inside Set/ReleaseCapture.
            unsafe {
                let _ = PostMessageW(Some(hwnd), VOLUME_CAPTURE_LOST, WPARAM(0), LPARAM(0));
            }
            return LRESULT(0);
        }
        // A delayed notification must not cancel a newer drag.
        VOLUME_CAPTURE_LOST if unsafe { GetCapture() } != hwnd => MirrorEvent::CaptureLost,
        WM_NCHITTEST => return hit_test(hwnd, msg, w, l),
        WM_SETCURSOR => {
            // SAFETY: Keep the standard arrow throughout the bar.
            if let Ok(arrow) = unsafe { LoadCursorW(None, IDC_ARROW) } {
                unsafe { SetCursor(Some(arrow)) };
                return LRESULT(1);
            }
            return unsafe { DefWindowProcW(hwnd, msg, w, l) };
        }
        // SAFETY: Standard forwarding of unhandled messages.
        _ => return unsafe { DefWindowProcW(hwnd, msg, w, l) },
    };
    app::menu_bar_mirror_event(hwnd, event);
    LRESULT(0)
}

unsafe extern "system" fn bar_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            // Alt+F4 closes the focused popup, never the persistent bar window.
            app::menu_bar_dismiss_island();
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            app::menu_bar_music_key(w.0 as u16, l.0 as usize & (1 << 30) != 0);
            return LRESULT(0);
        }
        WM_CHAR if w.0 == 0x20 || w.0 == 0x1b => return LRESULT(0),
        WM_ACTIVATE if w.0 & 0xffff == 0 => {
            // Activation messages can arrive inside our own focus changes.
            // Defer the app borrow until SetForegroundWindow has returned.
            unsafe {
                let _ = PostMessageW(Some(hwnd), MUSIC_FOCUS_LOST, WPARAM(0), LPARAM(0));
            }
        }
        MUSIC_FOCUS_LOST => app::menu_bar_music_focus_lost(),
        WM_LBUTTONDOWN => {
            launcher::note_menu_bar_press();
            app::menu_bar_slider_press((l.0 & 0xFFFF) as i16 as f32, (l.0 >> 16) as i16 as f32);
        }
        WM_LBUTTONUP => {
            let x = (l.0 & 0xFFFF) as i16;
            let y = (l.0 >> 16) as i16;
            if !app::menu_bar_slider_release(Some((f32::from(x), f32::from(y)))) {
                app::menu_bar_clicked(f32::from(x), f32::from(y));
            }
        }
        WM_RBUTTONUP => {
            let x = (l.0 & 0xFFFF) as i16;
            let y = (l.0 >> 16) as i16;
            app::menu_bar_right_clicked(f32::from(x), f32::from(y));
        }
        WM_MBUTTONUP => {
            let x = (l.0 & 0xFFFF) as i16;
            let y = (l.0 >> 16) as i16;
            app::menu_bar_middle_clicked(f32::from(x), f32::from(y));
        }
        WM_MOUSEMOVE => {
            let x = (l.0 & 0xFFFF) as i16;
            let y = (l.0 >> 16) as i16;
            app::menu_bar_pointer_moved(f32::from(x), f32::from(y));
        }
        WM_MOUSELEAVE => app::menu_bar_check_pointer(),
        WM_MOUSEWHEEL => {
            let delta = (w.0 >> 16) as u16 as i16;
            let point = POINT {
                x: (l.0 & 0xFFFF) as i16 as i32,
                y: (l.0 >> 16) as i16 as i32,
            };
            if app::menu_bar_scrolled(point, delta) {
                return LRESULT(0);
            }
            return unsafe { DefWindowProcW(hwnd, msg, w, l) };
        }
        WM_TIMER if w.0 == CLOCK_TIMER => app::menu_bar_clock_tick(),
        WM_TIMER if w.0 == POINTER_TIMER => app::menu_bar_check_pointer(),
        WM_TIMER if w.0 == VOLUME_TIMER => app::menu_bar_volume_flush(),
        WM_TIMER if w.0 == VOLUME_POPUP_TIMER => app::menu_bar_volume_popup_timeout(),
        WM_TIMER if w.0 == PROGRESS_TIMER => app::menu_bar_progress_tick(),
        WM_TIMER if w.0 == MONITOR_TIMER => app::menu_bar_monitor_tick(),
        WM_TIMER if w.0 == TRAY_TIMER => app::menu_bar_tray_tick(),
        WM_TIMER if w.0 == PINNED_TRAY_TIMER => app::menu_bar_sync_pinned_tray(),
        WM_TIMER if w.0 == FOLD_TIMER => app::menu_bar_fold_done(),
        WM_TIMER if w.0 == FOCUS_TIMER => app::menu_bar_focus_timer_tick(),
        WM_TIMER if w.0 == VISUALIZER_TIMER => app::menu_bar_visualizer_tick(),
        WM_TIMER if w.0 == CLIPBOARD_TOAST_TIMER => app::menu_bar_clipboard_toast_timeout(),
        WM_CAPTURECHANGED => {
            // Avoid reentering the app borrow inside Set/ReleaseCapture.
            unsafe {
                let _ = PostMessageW(Some(hwnd), VOLUME_CAPTURE_LOST, WPARAM(0), LPARAM(0));
            }
        }
        VOLUME_CAPTURE_LOST => {
            // A delayed notification must not cancel a newer drag.
            if unsafe { GetCapture() } != hwnd {
                app::menu_bar_slider_release(None);
            }
        }
        WM_TIMER if w.0 == HIDE_ANIMATION_TIMER => app::menu_bar_finish_hide(None),
        HIDE_ANIMATION_DONE => app::menu_bar_finish_hide(Some(w.0)),
        DISMISS_ISLAND => app::menu_bar_dismiss_island(),
        REGISTRY_CHANGED => app::menu_bar_registry_changed(),
        ACCESSORIES_CHANGED => app::menu_bar_accessories_changed(),
        MEDIA_CHANGED => app::menu_bar_media_changed(),
        BLUETOOTH_CHANGED => app::menu_bar_bluetooth_changed(),
        AUDIO_CHANGED => {
            if !AUDIO_TICK_PENDING.swap(true, Ordering::Relaxed)
                && unsafe { PostMessageW(Some(hwnd), AUDIO_TICK, WPARAM(0), LPARAM(0)) }.is_err()
            {
                AUDIO_TICK_PENDING.store(false, Ordering::Relaxed);
            }
        }
        AUDIO_TICK => {
            AUDIO_TICK_PENDING.store(false, Ordering::Relaxed);
            app::menu_bar_audio_changed();
        }
        APPBAR_CALLBACK if w.0 == ABN_POSCHANGED => {
            // SAFETY: Posting to our own live window defers re-reservation to the message loop.
            unsafe {
                let _ = PostMessageW(Some(hwnd), APPBAR_RE_RESERVE, WPARAM(0), LPARAM(0));
            }
        }
        APPBAR_RE_RESERVE => app::menu_bar_appbar_pos_changed(),
        TIMER_APP_PICKED => app::menu_bar_timer_app_picked(),
        WM_SETCURSOR => {
            // SAFETY: Keep the standard arrow throughout the bar and popups.
            if let Ok(arrow) = unsafe { LoadCursorW(None, IDC_ARROW) } {
                unsafe { SetCursor(Some(arrow)) };
                return LRESULT(1);
            }
            return unsafe { DefWindowProcW(hwnd, msg, w, l) };
        }
        WM_NCHITTEST => return hit_test(hwnd, msg, w, l),
        // The minute changed, the charger was plugged or unplugged, the
        // network or volume changed, or a Windows setting (taskbar buttons).
        // Nothing the bar shows depends on the work area.
        WM_SETTINGCHANGE if w.0 == SPI_SETWORKAREA => {}
        // Some of these are sent while the dock is busy reserving space, and
        // updating then was dropped. From the message loop the dock is never
        // busy, and a burst of them makes a single update.
        // WM_TIMECHANGE: the clock or time zone was changed.
        WM_TIMER | WM_POWERBROADCAST | WM_TIMECHANGE | STATUS_CHANGED | USAGE_CHANGED
        | WM_SETTINGCHANGE => {
            if msg == WM_POWERBROADCAST && matches!(w.0, 7 | 18) {
                app::menu_bar_accessories_reset();
            }
            if msg == WM_POWERBROADCAST && w.0 == PBT_POWERSETTINGCHANGE as usize {
                // SAFETY: Windows owns the setting payload for this message.
                unsafe {
                    muelle_shell::power::power_setting_changed(l);
                }
            }
            if !TICK_PENDING.swap(true, Ordering::Relaxed) {
                // SAFETY: Posting to our own live window.
                if unsafe { PostMessageW(Some(hwnd), TICK, WPARAM(0), LPARAM(0)) }.is_err() {
                    TICK_PENDING.store(false, Ordering::Relaxed);
                }
            }
        }
        TICK => {
            TICK_PENDING.store(false, Ordering::Relaxed);
            app::menu_bar_tick();
        }
        // SAFETY: Standard forwarding of unhandled messages.
        _ => return unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
    LRESULT(0)
}

unsafe extern "system" fn outside_click_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0
        && matches!(
            w.0 as u32,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
        )
    {
        // SAFETY: Windows provides an MSLLHOOKSTRUCT for mouse hook actions.
        let point = unsafe { (*(l.0 as *const MSLLHOOKSTRUCT)).pt };
        // The bar whose popup is open, on whichever display.
        let window = ISLAND_HOOK_WINDOW.load(Ordering::Relaxed);
        if window != 0 && !hit_zones(window).keeps(point) {
            {
                // SAFETY: The window remains live until the hook is removed in Drop.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(window as *mut _)),
                        DISMISS_ISLAND,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }
    }
    // SAFETY: Never consume the click; the target application must receive it.
    unsafe { CallNextHookEx(None, code, w, l) }
}

pub(crate) const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color {
        A: a,
        R: r,
        G: g,
        B: b,
    }
}

pub(crate) fn add_visual(
    compositor: &Compositor,
    layers: &VisualCollection,
    brush: &CompositionBrush,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
) -> Result<SpriteVisual> {
    let visual = compositor.CreateSpriteVisual()?;
    visual.SetSize(Vector2 {
        X: width,
        Y: height,
    })?;
    visual.SetOffset(Vector3 {
        X: x.round(),
        Y: y.round(),
        Z: 0.0,
    })?;
    visual.SetBrush(brush)?;
    layers.InsertAtTop(&visual)?;
    Ok(visual)
}

#[expect(
    clippy::too_many_arguments,
    reason = "A rounded shape needs its rectangle, radius and two colors"
)]
pub(crate) fn add_rounded_box(
    compositor: &Compositor,
    layers: &VisualCollection,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radius: f32,
    fill: Color,
    border: Option<Color>,
) -> Result<()> {
    retained_rounded_box(
        compositor, layers, x, y, width, height, radius, fill, border,
    )
    .map(|_| ())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Same rectangle/color inputs as add_rounded_box; retain geometry for small UI updates"
)]
pub(crate) fn retained_rounded_box(
    compositor: &Compositor,
    layers: &VisualCollection,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radius: f32,
    fill: Color,
    border: Option<Color>,
) -> Result<(ShapeVisual, CompositionRoundedRectangleGeometry)> {
    let geometry = compositor.CreateRoundedRectangleGeometry()?;
    let inset = if border.is_some() { 0.5 } else { 0.0 };
    geometry.SetOffset(Vector2 { X: inset, Y: inset })?;
    geometry.SetSize(Vector2 {
        X: (width - inset * 2.0).max(0.0),
        Y: (height - inset * 2.0).max(0.0),
    })?;
    geometry.SetCornerRadius(Vector2 {
        X: radius.min(width / 2.0),
        Y: radius.min(height / 2.0),
    })?;
    let shape = compositor.CreateSpriteShapeWithGeometry(&geometry)?;
    shape.SetFillBrush(&compositor.CreateColorBrushWithColor(fill)?)?;
    if let Some(border) = border {
        shape.SetStrokeBrush(&compositor.CreateColorBrushWithColor(border)?)?;
        shape.SetStrokeThickness(1.0)?;
    }
    let visual = compositor.CreateShapeVisual()?;
    visual.SetSize(Vector2 {
        X: width,
        Y: height,
    })?;
    visual.SetOffset(Vector3 {
        X: x.round(),
        Y: y.round(),
        Z: 0.0,
    })?;
    visual.Shapes()?.Append(&shape)?;
    layers.InsertAtTop(&visual)?;
    Ok((visual, geometry))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Typography and placement are chosen together for panel labels"
)]
pub(crate) fn add_panel_text(
    gfx: &Gfx,
    layers: &VisualCollection,
    value: &str,
    x: f32,
    y: f32,
    scale: f32,
    font_size: f32,
    bold: bool,
    ink: Ink,
    opacity: f32,
) -> Result<LabelBrush> {
    let label = gfx.text_brush_sized(value, scale, font_size, bold, ink)?;
    add_visual(
        &gfx.compositor,
        layers,
        &label.brush.cast()?,
        x,
        y,
        label.width,
        label.height,
    )?
    .SetOpacity(opacity)?;
    Ok(label)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Right-aligned panel labels choose typography and placement together"
)]
pub(crate) fn add_panel_text_right(
    gfx: &Gfx,
    layers: &VisualCollection,
    value: &str,
    right: f32,
    y: f32,
    scale: f32,
    font_size: f32,
    bold: bool,
    ink: Ink,
    opacity: f32,
) -> Result<LabelBrush> {
    let label = gfx.text_brush_sized(value, scale, font_size, bold, ink)?;
    add_visual(
        &gfx.compositor,
        layers,
        &label.brush.cast()?,
        right - label.width,
        y,
        label.width,
        label.height,
    )?
    .SetOpacity(opacity)?;
    Ok(label)
}

impl MenuBar {
    pub fn create(
        gfx: &Gfx,
        usage_enabled: bool,
        media_enabled: bool,
        auto_hide: bool,
        widgets: MenuBarWidgets,
    ) -> Result<Self> {
        Self::new(gfx, usage_enabled, media_enabled, auto_hide, widgets, None)
    }

    /// A copy of the bar for `display`: its own window and reserved strip,
    /// drawn from the primary bar (see `follow`), with no watchers.
    fn create_mirror(
        gfx: &Gfx,
        display: RECT,
        auto_hide: bool,
        widgets: MenuBarWidgets,
    ) -> Result<Self> {
        let mirror = Mirror {
            display,
            source: None,
        };
        Self::new(gfx, false, false, auto_hide, widgets, Some(mirror))
    }

    fn new(
        gfx: &Gfx,
        usage_enabled: bool,
        media_enabled: bool,
        auto_hide: bool,
        widgets: MenuBarWidgets,
        mirror: Option<Mirror>,
    ) -> Result<Self> {
        let primary = mirror.is_none();
        let (class, procedure) = if primary {
            (
                w!("MuelleMenuBar"),
                bar_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
            )
        } else {
            (
                w!("MuelleMenuBarMirror"),
                mirror_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
            )
        };
        // SAFETY: Standard class registration and window creation on the UI
        // thread; the window is destroyed in `Drop`.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None)?;
            // Registering an existing class fails harmlessly.
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: class,
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                w!("Muelle"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            // Without this, the system backdrop brush appears black.
            let enable = BOOL::from(true);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_HOSTBACKDROPBRUSH,
                (&raw const enable).cast(),
                size_of::<BOOL>() as u32,
            );
            hwnd
        };
        let target = unsafe {
            // SAFETY: `hwnd` is the live window created above.
            gfx.compositor
                .cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(hwnd, true)?
        };
        // Our compositor owns the transition; do not combine it with DWM's
        // native show/hide effect, which can present a cached opaque frame.
        system::set_window_transitions(hwnd.0 as isize, false);
        let surface = gfx.compositor.CreateContainerVisual()?;
        target.SetRoot(&surface)?;
        let mut bar = Self {
            accessories: None,
            accessories_enabled: false,
            accessory_retry_at: Instant::now() + Duration::from_secs(60),
            monitor: None,
            monitor_reading: muelle_shell::monitor::Reading::default(),
            monitor_widths: (0.0, [0.0; 2]),
            clock_width: ClockWidthCache::default(),
            retained_clock: None,
            last_clock_minute: None,
            hwnd,
            _target: target,
            surface,
            appbar: AppBar::register(hwnd, APPBAR_CALLBACK),
            app_name: String::new(),
            look: None,
            zones: Vec::new(),
            visible: true,
            auto_hide,
            hide_setting: auto_hide,
            smart: false,
            covered: false,
            revealed: false,
            hide_until: None,
            animation_epoch: 0,
            exit_animation: None,
            bounds: RECT::default(),
            status: Status {
                bluetooth_on: false,
                network: Network::Offline,
                volume: None,
                buttons: TaskbarButtons::default(),
                privacy: Privacy::default(),
                battery_percentage: false,
            },
            widgets,
            clock_target: None,
            scroll_volume: true,
            volume_scroll_popup: false,
            volume_wheel_remainder: 0,
            usage: usage_enabled.then(|| UsageMonitor::new(hwnd.0 as isize, USAGE_CHANGED)),
            usage_anchors: Vec::new(),
            cue: None,
            online: None,
            offline_since: None,
            offline_told: false,
            media: media_enabled
                .then(|| media::Watch::start(hwnd, MEDIA_CHANGED))
                .flatten(),
            media_enabled,
            cover: None,
            volume_drag: None,
            seek_gesture: None,
            suppress_seek_release: false,
            pending_volume: None,
            volume_target: None,
            volume_controls: None,
            progress_controls: None,
            progress_timer: false,
            visualizer: None,
            visualizer_timer_ms: 0,
            last_timeline: None,
            usage_scroll: 0.0,
            usage_viewport: None,
            suppress_volume_release: false,
            panel: None,
            last_tab: None,
            shelf: if primary {
                FileShelf::load()
            } else {
                FileShelf::default()
            },
            shelf_page: 0,
            shelf_rev: 0,
            shelf_drag_files: Vec::new(),
            shelf_drag_active: false,
            shelf_drag_opened: false,
            shelf_drag_press: None,
            focus_timer: muelle_core::timer::FocusTimer::new(),
            focus_timer_armed: false,
            timer_action_picker: false,
            timer_app_target: None,
            timer_rev: 0,
            clipboard_entries: Vec::new(),
            clipboard_toast: None,
            clipboard_last_id: None,
            clipboard_rev: 0,
            pending_clipboard: None,
            visual_height: 0,
            triggers_span: Span::default(),
            panel_span: Span::default(),
            island_hits: Vec::new(),
            outside_click_hook: None,
            keyboard: None,
            bluetooth: primary
                .then(|| bluetooth::Monitor::new(hwnd.0 as isize, BLUETOOTH_CHANGED).ok())
                .flatten(),
            slider: None,
            folding: None,
            volume_front: 0,
            held: None,
            windows_tray: false,
            pinned_tray: Vec::new(),
            pinned_tray_timer: false,
            picture: None,
            icon_center: None,
            _network: primary
                .then(|| NetworkWatch::new(hwnd.0 as isize, STATUS_CHANGED))
                .flatten(),
            privacy_watch: primary
                .then(|| status::watch_privacy(hwnd.0 as isize, REGISTRY_CHANGED))
                .flatten(),
            settings_watch: primary
                .then(|| status::watch_taskbar_settings(hwnd.0 as isize, REGISTRY_CHANGED))
                .flatten(),
            search_watch: primary
                .then(|| status::watch_search_settings(hwnd.0 as isize, REGISTRY_CHANGED))
                .flatten(),
            _saver_watch: primary.then(|| muelle_shell::power::SaverWatch::new(hwnd.0 as isize)),
            audio: primary
                .then(|| AudioWatch::new(hwnd.0 as isize, AUDIO_CHANGED))
                .flatten(),
            mirror,
            mirrors: Vec::new(),
            active_display: None,
        };
        // A copy draws once the primary bar gives it something to draw.
        if primary {
            let target: IDropTarget = crate::drop::ShelfDropTarget.into();
            // SAFETY: `hwnd` is a live STA UI window; revoked in `Drop`.
            let _ = unsafe { RegisterDragDrop(hwnd, &target) };
            TICK_PENDING.store(false, Ordering::Relaxed);
            AUDIO_TICK_PENDING.store(false, Ordering::Relaxed);
            bar.update_status();
            bar.refresh(gfx)?;
            bar.schedule_next_clock_tick();
        }
        Ok(bar)
    }

    pub fn set_app_name(&mut self, gfx: &Gfx, name: &str) -> Result<()> {
        // The transient music popup is keyboard-active, not a new document
        // app. Keep the app name that was shown when the user opened it.
        if self
            .keyboard
            .as_ref()
            .is_some_and(keyboard::MusicKeyboard::owns_focus)
        {
            return Ok(());
        }
        if self.app_name == name {
            return Ok(());
        }
        name.clone_into(&mut self.app_name);
        self.refresh(gfx)
    }

    /// Hidden while an app is full screen.
    /// How tall the bar is at `scale`: the strip it keeps at the top of the
    /// primary display unless it hides itself. A side dock starts below it.
    pub fn strip_height(scale: f32) -> i32 {
        (HEIGHT * scale).round() as i32
    }

    pub fn set_visible(&mut self, visible: bool) -> Result<()> {
        if !visible {
            self.keyboard = None;
            self.cancel_progress();
            self.release_volume(None)?;
        }
        if self.visible == visible {
            return Ok(());
        }
        self.visible = visible;
        if !visible && self.auto_hide {
            self.revealed = false;
        }
        self.place()
    }

    pub fn set_auto_hide(&mut self, auto_hide: bool) -> Result<()> {
        for mirror in &mut self.mirrors {
            mirror.set_auto_hide(auto_hide)?;
        }
        if self.hide_setting == auto_hide {
            return Ok(());
        }
        self.hide_setting = auto_hide;
        self.apply_hiding()
    }

    /// Intelligent hiding on or off (see `smart`).
    pub fn set_smart_hide(&mut self, smart: bool) -> Result<()> {
        for mirror in &mut self.mirrors {
            mirror.set_smart_hide(smart)?;
        }
        if self.smart == smart {
            return Ok(());
        }
        self.smart = smart;
        self.apply_hiding()
    }

    /// A change of setting applies at once, without animation.
    fn apply_hiding(&mut self) -> Result<()> {
        self.auto_hide = self.hide_setting || (self.smart && self.covered);
        self.revealed = false;
        self.hide_until = None;
        // The reserved strip may change even when hiding does not.
        self.place()
    }

    /// Whether the bar keeps a strip of the screen for itself, so windows
    /// are maximized below it: only while it neither auto-hides nor hides
    /// intelligently.
    fn reserves(&self) -> bool {
        !self.hide_setting && !self.smart
    }

    /// Where the bar is on screen, shown or not.
    pub fn bounds(&self) -> RECT {
        self.bounds
    }

    /// The other displays that show a copy of the bar: copies for displays
    /// no longer listed go, new ones are made and drawn at once.
    pub fn set_displays(&mut self, gfx: &Gfx, displays: &[RECT]) -> Result<()> {
        self.mirrors.retain(|bar| {
            bar.mirror
                .as_ref()
                .is_some_and(|mirror| displays.contains(&mirror.display))
        });
        for &display in displays {
            if self.mirrors.iter().any(|bar| {
                bar.mirror
                    .as_ref()
                    .is_some_and(|mirror| mirror.display == display)
            }) {
                continue;
            }
            let mut bar = Self::create_mirror(gfx, display, self.hide_setting, self.widgets)?;
            bar.set_smart_hide(self.smart)?;
            bar.set_clock_target(self.clock_target.as_deref());
            bar.set_scroll_volume(self.scroll_volume);
            bar.visible = self.visible;
            bar.picture.clone_from(&self.picture);
            self.mirrors.push(bar);
        }
        // The name dims on the other displays only while there are some.
        self.refresh(gfx)
    }

    /// The display of the window in front changed: the app name dims on
    /// the bars of the others.
    pub fn set_active_display(&mut self, gfx: &Gfx, display: Option<RECT>) -> Result<()> {
        if self.active_display == display {
            return Ok(());
        }
        self.active_display = display;
        self.refresh(gfx)
    }

    /// The copies, with the display each is on.
    pub fn mirrors_mut(&mut self) -> impl Iterator<Item = (RECT, &mut MenuBar)> {
        self.mirrors.iter_mut().filter_map(|bar| {
            let display = bar.mirror.as_ref()?.display;
            Some((display, bar))
        })
    }

    /// This bar or its copy whose window is `hwnd`.
    pub fn bar_mut(&mut self, hwnd: isize) -> Option<&mut MenuBar> {
        if self.hwnd.0 as isize == hwnd {
            return Some(self);
        }
        self.mirrors
            .iter_mut()
            .find(|bar| bar.hwnd.0 as isize == hwnd)
    }

    /// The window this bar or copy is.
    pub fn window(&self) -> isize {
        self.hwnd.0 as isize
    }

    /// This bar, or the copy that `button`, on screen, belongs to.
    pub fn bar_at(&mut self, button: RECT) -> &mut MenuBar {
        let x = (button.left + button.right) / 2;
        let holds = |bounds: RECT| x >= bounds.left && x < bounds.right && button.top == bounds.top;
        match self.mirrors.iter().position(|bar| holds(bar.bounds)) {
            Some(index) => &mut self.mirrors[index],
            None => self,
        }
    }

    /// Runs `action` on this bar and on every copy of it.
    pub fn each_bar(&mut self, mut action: impl FnMut(&mut MenuBar) -> Result<()>) -> Result<()> {
        action(self)?;
        self.mirrors.iter_mut().try_for_each(action)
    }

    /// Closes the popup of this bar and of every copy, before a menu opens.
    pub fn dismiss_panels(&mut self, gfx: &Gfx) -> Result<()> {
        self.dismiss_island(gfx)?;
        for index in 0..self.mirrors.len() {
            if self.mirrors[index].panel.is_some() {
                self.lend(index, |bar| bar.dismiss_island(gfx))?;
            }
        }
        Ok(())
    }

    /// The strips the bar and its copies keep for themselves.
    pub fn reserved_strips(&self) -> Vec<RECT> {
        std::iter::once(self)
            .chain(&self.mirrors)
            .filter_map(MenuBar::reserved_strip)
            .collect()
    }

    /// Draws the primary bar's `look` on this copy's display.
    fn follow(&mut self, gfx: &Gfx, primary: &Look, active: Option<RECT>) -> Result<()> {
        let Some(mirror) = &mut self.mirror else {
            return Ok(());
        };
        let display = mirror.display;
        let Some(monitor) = system::monitor_at(POINT {
            x: display.left + (display.right - display.left) / 2,
            y: display.top + (display.bottom - display.top) / 2,
        }) else {
            return Ok(());
        };
        let mut look = primary.clone();
        look.screen = monitor.screen;
        look.scale = monitor.scale;
        // Its own popup, if open there, and its own pressed button.
        look.panel = self.panel;
        look.held = self.held;
        look.windows_tray = self.windows_tray;
        look.picture = self.picture.as_ref().map(|(file, _)| file.clone());
        self.widgets = look.widgets;
        look.dim_app = active.is_some_and(|active| active != display);
        mirror.source = Some(look.clone());
        // Whether there is a volume to slide, as on the primary bar.
        self.status = look.status;
        self.apply_look(gfx, look)
    }

    fn sync_mirrors(&mut self, gfx: &Gfx) {
        if self.mirrors.is_empty() {
            return;
        }
        let Some(look) = self.look.take() else {
            return;
        };
        let active = self.active_display;
        // One popup at a time: the primary bar's closes the copies'.
        let open_here = self.panel.is_some();
        for index in 0..self.mirrors.len() {
            let result = self.lend(index, |bar| {
                if open_here && bar.panel.is_some() {
                    bar.dismiss_island(gfx)?;
                }
                bar.follow(gfx, &look, active)
            });
            if let Err(error) = result {
                muelle_shell::log::line(&format!("barra superior en otra pantalla: {error:#}"));
            }
        }
        self.look = Some(look);
    }

    /// Runs `action` on the copy at `index` with the primary bar's player,
    /// volume and usage readers: its popups show and control the same ones,
    /// and nothing is read twice. They come back afterwards.
    fn lend<R>(&mut self, index: usize, action: impl FnOnce(&mut MenuBar) -> R) -> R {
        let bar = &mut self.mirrors[index];
        bar.media = self.media.take();
        bar.audio = self.audio.take();
        bar.usage = self.usage.take();
        let result = action(bar);
        self.media = bar.media.take();
        self.audio = bar.audio.take();
        self.usage = bar.usage.take();
        result
    }

    /// Runs `action` on this bar or its copy whose window is `hwnd`. One
    /// popup at a time: opening one closes any other bar's.
    pub fn with_bar<R>(
        &mut self,
        gfx: &Gfx,
        hwnd: isize,
        action: impl FnOnce(&mut MenuBar) -> Result<R>,
    ) -> Result<Option<R>> {
        let result = if self.hwnd.0 as isize == hwnd {
            action(self)?
        } else {
            let Some(index) = self
                .mirrors
                .iter()
                .position(|bar| bar.hwnd.0 as isize == hwnd)
            else {
                return Ok(None);
            };
            self.lend(index, action)?
        };
        self.close_other_panels(gfx, hwnd)?;
        Ok(Some(result))
    }

    /// Closes the popups of the bars other than `hwnd` once it has one open.
    fn close_other_panels(&mut self, gfx: &Gfx, hwnd: isize) -> Result<()> {
        let opened = std::iter::once(&*self)
            .chain(&self.mirrors)
            .any(|bar| bar.hwnd.0 as isize == hwnd && bar.panel.is_some());
        if !opened {
            return Ok(());
        }
        if self.hwnd.0 as isize != hwnd && self.panel.is_some() {
            self.dismiss_island(gfx)?;
        }
        for index in 0..self.mirrors.len() {
            if self.mirrors[index].hwnd.0 as isize != hwnd && self.mirrors[index].panel.is_some() {
                self.lend(index, |bar| bar.dismiss_island(gfx))?;
            }
        }
        Ok(())
    }

    /// Intelligent hiding: whether the window in front reaches under the
    /// bar. It slides away as when the pointer leaves an auto-hiding bar,
    /// unless the pointer is on it, and slides back once nothing covers it;
    /// meanwhile the top edge reveals it as usual.
    pub fn set_covered(&mut self, gfx: &Gfx, covered: bool) -> Result<()> {
        if self.covered == covered {
            return Ok(());
        }
        self.covered = covered;
        if !self.smart || self.hide_setting {
            return Ok(());
        }
        if covered {
            // It is on screen now: hide it the way a leaving pointer does.
            self.auto_hide = true;
            self.revealed = true;
            let mut point = POINT::default();
            // SAFETY: Read-only cursor query.
            let on_bar = unsafe { GetCursorPos(&mut point) }.is_ok()
                && point.x >= self.bounds.left
                && point.x < self.bounds.right
                && point.y >= self.bounds.top
                && point.y < self.bounds.bottom;
            if on_bar || self.panel.is_some() || self.volume_drag.is_some() {
                // In use: it goes once the pointer leaves, as usual.
                return self.place();
            }
            return self.hover(gfx, false);
        }
        let was_hidden = self.auto_hide && !self.revealed;
        self.auto_hide = false;
        self.revealed = false;
        self.hide_until = None;
        self.animation_epoch = self.animation_epoch.wrapping_add(1);
        self.exit_animation = None;
        self.place()?;
        if was_hidden && self.visible && system::animations_enabled() {
            // `place` showed it in its final state; slide it in from there.
            self.surface
                .SetOffset(Vector3::new(0.0, -self.reveal_lift(), 0.0))?;
            self.surface.SetOpacity(0.0)?;
            if let Err(error) = self.animate_visibility(gfx, true) {
                muelle_shell::log::line(&format!("animación de barra superior: {error:#}"));
                self.reset_surface()?;
            }
        }
        // Content is not refreshed while hidden.
        self.refresh(gfx)
    }

    pub fn set_usage_enabled(&mut self, gfx: &Gfx, enabled: bool) -> Result<()> {
        if self.usage.is_some() == enabled {
            return Ok(());
        }
        self.usage = enabled.then(|| UsageMonitor::new(self.hwnd.0 as isize, USAGE_CHANGED));
        self.refresh(gfx)
    }

    /// Shows or hides what is playing. Off, the media watch stops too, so
    /// nothing follows playback changes.
    pub fn set_media_enabled(&mut self, gfx: &Gfx, enabled: bool) -> Result<()> {
        if self.media_enabled == enabled {
            return Ok(());
        }
        self.media_enabled = enabled;
        self.media = enabled
            .then(|| media::Watch::start(self.hwnd, MEDIA_CHANGED))
            .flatten();
        self.refresh(gfx)
    }

    pub fn set_accessories_enabled(&mut self, gfx: &Gfx, enabled: bool) -> Result<()> {
        if self.accessories_enabled == enabled {
            return Ok(());
        }
        self.accessories_enabled = enabled;
        if enabled {
            self.restart_accessories(gfx)
        } else {
            self.accessories = None;
            self.refresh(gfx)
        }
    }

    pub fn accessories_changed(&mut self, gfx: &Gfx) -> Result<()> {
        if self.accessories_enabled && self.visible && (!self.auto_hide || self.revealed) {
            self.refresh(gfx)?;
        }
        Ok(())
    }

    pub fn restart_accessories(&mut self, gfx: &Gfx) -> Result<()> {
        // Resume/audio notifications and the minute tick must never start a
        // disabled reader, including after a previously enabled one failed.
        if !self.accessories_enabled {
            return Ok(());
        }
        self.accessory_retry_at = Instant::now() + Duration::from_secs(60);
        self.accessories = None;
        self.accessories = accessories::Monitor::new(
            self.hwnd.0 as isize,
            ACCESSORIES_CHANGED,
            self.visible && (!self.auto_hide || self.revealed),
        )
        .inspect_err(|error| eprintln!("muelle: accesorios: {error:#}"))
        .ok();
        self.refresh(gfx)
    }

    pub fn set_widgets(&mut self, gfx: &Gfx, widgets: MenuBarWidgets) -> Result<()> {
        if self.widgets == widgets {
            return Ok(());
        }
        let clock_changed = self.widgets.clock_seconds != widgets.clock_seconds;
        self.widgets = widgets;
        if clock_changed && self.mirror.is_none() {
            self.schedule_next_clock_tick();
        }
        self.refresh(gfx)
    }

    /// Forgets a slider that was folding away.
    fn end_fold(&mut self) {
        if self.folding.take().is_some() {
            // SAFETY: Our own timer.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), FOLD_TIMER);
            }
        }
    }

    /// The slider has folded away: the window goes back to the bar's height.
    pub fn finish_fold(&mut self) -> Result<()> {
        let Some((slider, _)) = &self.folding else {
            return Ok(());
        };
        detach(slider)?;
        self.end_fold();
        if self.panel_span.width() <= 0.0 {
            self.visual_height = self.bounds.bottom - self.bounds.top;
            self.place()?;
        }
        Ok(())
    }

    /// The volume slider under the speaker icon (issue #55).
    fn open_volume_panel(&mut self, gfx: &Gfx) -> Result<()> {
        self.panel = Some(Island::Volume);
        self.volume_front = muelle_shell::tracker::foreground_window();
        let mut track = TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: self.hwnd,
            dwHoverTime: 0,
        };
        // SAFETY: `track` describes our live window.
        unsafe { TrackMouseEvent(&mut track)? };
        self.refresh(gfx)
    }

    /// What clicking the clock opens; `None` for the notification center.
    pub fn set_clock_target(&mut self, target: Option<&str>) {
        for mirror in &mut self.mirrors {
            mirror.set_clock_target(target);
        }
        if self.clock_target.as_deref() != target {
            self.clock_target = target.map(str::to_owned);
        }
    }

    /// Whether scrolling the mouse wheel over the menu bar adjusts system volume.
    pub fn set_scroll_volume(&mut self, enabled: bool) {
        for mirror in &mut self.mirrors {
            mirror.set_scroll_volume(enabled);
        }
        if self.scroll_volume != enabled {
            self.scroll_volume = enabled;
            if !enabled {
                self.volume_wheel_remainder = 0;
            }
        }
    }

    /// The pointer reached the top edge or left the bar.
    pub fn hover(&mut self, gfx: &Gfx, inside: bool) -> Result<()> {
        // The volume slider is a menu: it stays until dismissed, and so does
        // the bar it hangs from.
        if !inside
            && (self.volume_drag.is_some() || self.seeking() || self.panel == Some(Island::Volume))
        {
            return Ok(());
        }
        if !inside && self.panel.take().is_some() {
            self.clear_volume_scroll_popup();
            self.refresh(gfx)?;
        }
        if !self.auto_hide || self.revealed == inside {
            return Ok(());
        }
        let was_hiding = self.hide_until.is_some();
        let animated = self.visible && system::animations_enabled();
        self.animation_epoch = self.animation_epoch.wrapping_add(1);
        self.exit_animation = None;
        self.revealed = inside;
        self.hide_until = (!inside && animated)
            .then(|| Instant::now() + Duration::from_millis(u64::from(HIDE_FALLBACK_MS)));
        if !animated {
            self.reset_surface()?;
        } else if inside && !was_hiding {
            self.surface
                .SetOffset(Vector3::new(0.0, -self.reveal_lift(), 0.0))?;
            self.surface.SetOpacity(0.0)?;
        }
        self.place()?;
        if animated && let Err(error) = self.animate_visibility(gfx, inside) {
            muelle_shell::log::line(&format!("animación de barra superior: {error:#}"));
            self.hide_until = None;
            self.reset_surface()?;
            self.place()?;
        }
        if inside {
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            // SAFETY: `track` is a valid structure with its size initialized.
            unsafe { TrackMouseEvent(&mut track)? };
        }
        self.refresh(gfx)
    }

    fn reveal_lift(&self) -> f32 {
        (self.bounds.bottom - self.bounds.top) as f32 * 0.3
    }

    fn animate_visibility(&mut self, gfx: &Gfx, shown: bool) -> Result<()> {
        let c = &gfx.compositor;
        let ease = if shown {
            c.CreateCubicBezierEasingFunction(Vector2::new(0.2, 0.8), Vector2::new(0.2, 1.0))?
        } else {
            c.CreateCubicBezierEasingFunction(Vector2::new(0.4, 0.0), Vector2::new(1.0, 1.0))?
        };
        let duration = TimeSpan {
            Duration: i64::from(if shown { REVEAL_MS } else { HIDE_MS }) * 10_000,
        };
        let slide = c.CreateScalarKeyFrameAnimation()?;
        slide.SetDuration(duration)?;
        slide.InsertExpressionKeyFrame(0.0, h!("this.StartingValue"))?;
        slide.InsertKeyFrameWithEasingFunction(
            1.0,
            if shown { 0.0 } else { -self.reveal_lift() },
            &ease,
        )?;
        let fade = c.CreateScalarKeyFrameAnimation()?;
        fade.SetDuration(duration)?;
        fade.InsertExpressionKeyFrame(0.0, h!("this.StartingValue"))?;
        fade.InsertKeyFrameWithEasingFunction(1.0, if shown { 1.0 } else { 0.0 }, &ease)?;
        let batch = (!shown)
            .then(|| c.CreateScopedBatch(CompositionBatchTypes::Animation))
            .transpose()?;
        let started = (|| -> Result<()> {
            self.surface.StartAnimation(h!("Offset.Y"), &slide)?;
            self.surface.StartAnimation(h!("Opacity"), &fade)?;
            Ok(())
        })();
        if let Some(batch) = batch {
            let window = self.hwnd.0 as isize;
            let epoch = self.animation_epoch;
            let completed = batch.Completed(&TypedEventHandler::new(move |_, _| {
                // SAFETY: Only scalar state is posted back to the UI thread.
                // A cancelled transition's already queued reply is ignored.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(window as *mut _)),
                        HIDE_ANIMATION_DONE,
                        WPARAM(epoch),
                        LPARAM(0),
                    );
                }
                Ok(())
            }));
            // Register before ending the scope. End it even on failure so
            // unrelated later animations cannot become part of this exit.
            let ended = batch.End();
            started?;
            ended?;
            let completed = completed?;
            self.exit_animation = Some(ExitAnimation { batch, completed });
        } else {
            started?;
        }
        Ok(())
    }

    fn park_surface(&self) -> Result<()> {
        self.surface.StopAnimation(h!("Offset.Y"))?;
        self.surface.StopAnimation(h!("Opacity"))?;
        self.surface
            .SetOffset(Vector3::new(0.0, -self.reveal_lift(), 0.0))?;
        self.surface.SetOpacity(0.0)?;
        Ok(())
    }

    fn reset_surface(&self) -> Result<()> {
        self.surface.StopAnimation(h!("Offset.Y"))?;
        self.surface.StopAnimation(h!("Opacity"))?;
        self.surface.SetOffset(Vector3::new(0.0, 0.0, 0.0))?;
        self.surface.SetOpacity(1.0)?;
        Ok(())
    }

    pub fn finish_hide(&mut self, gfx: &Gfx, completed_epoch: Option<usize>) -> Result<()> {
        let mut point = POINT::default();
        // SAFETY: Read-only cursor query before completing an exit transition.
        unsafe { GetCursorPos(&mut point)? };
        self.finish_hide_at(gfx, Instant::now(), point, completed_epoch)
    }

    fn finish_hide_at(
        &mut self,
        gfx: &Gfx,
        now: Instant,
        point: POINT,
        completed_epoch: Option<usize>,
    ) -> Result<()> {
        // A queued timer from a cancelled transition cannot hide a reopened bar.
        if completed_epoch.is_some_and(|epoch| epoch != self.animation_epoch) {
            return Ok(());
        }
        let Some(deadline) = self.hide_until else {
            return Ok(());
        };
        self.pointer_left_at(gfx, point)?;
        if self.hide_until.is_none() {
            return Ok(());
        }
        if completed_epoch.is_some() || now >= deadline {
            self.hide_until = None;
            self.exit_animation = None;
        }
        self.place()
    }

    /// A leave notification can already be queued when the hidden window is
    /// shown. Check the pointer rather than hiding a newly revealed bar on it.
    pub fn check_pointer(&mut self, gfx: &Gfx) -> Result<()> {
        if self.panel.is_some() {
            // SAFETY: Read-only Escape state; checked only while a popup is open.
            if unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x1B) } < 0 {
                return self.dismiss_island(gfx);
            }
        }
        if self.panel == Some(Island::Volume)
            && muelle_shell::tracker::foreground_window() != self.volume_front
        {
            return self.dismiss_island(gfx);
        }
        let mut point = POINT::default();
        // SAFETY: Read-only cursor query in the same DPI context as `bounds`.
        unsafe { GetCursorPos(&mut point)? };
        self.pointer_left_at(gfx, point)
    }

    fn pointer_left_at(&mut self, gfx: &Gfx, point: POINT) -> Result<()> {
        let x = (point.x - self.bounds.left) as f32;
        if self.seeking() {
            self.move_progress(x);
            if !primary_button_pressed() {
                self.release_progress(Some(x));
            }
            return self.progress_tick(gfx);
        }
        if let Some(span) = self.volume_drag {
            let coord = if span.horizontal.is_some() {
                (point.x - self.bounds.left) as f32
            } else {
                (point.y - self.bounds.top) as f32
            };
            self.queue_volume(span, coord);
            // A nonactivating background window may not receive mouse-up
            // outside its visible bounds. Reuse the existing popup pointer
            // check to finish the gesture without ever stealing app focus.
            let pressed = primary_button_pressed();
            if pressed {
                return self.paint_volume_preview(gfx);
            }
            self.release_volume(Some(coord))?;
        }
        if self.held.is_some() {
            return Ok(());
        }
        let within_bar = point.x >= self.bounds.left
            && point.x < self.bounds.right
            && point.y >= self.bounds.top
            && point.y < self.bounds.bottom;
        // Include the gap between the island and its popup so crossing it
        // does not close the popup before the pointer reaches its controls.
        let within_panel = self.panel.is_some()
            && x >= self.panel_span.left
            && x < self.panel_span.right
            && point.y >= self.bounds.bottom
            && point.y < hit_zones(self.hwnd.0 as isize).panel_bottom;
        if (within_bar || within_panel) && self.hide_until.is_some() {
            self.hover(gfx, true)?;
        } else if !within_bar && !within_panel {
            self.hover(gfx, false)?;
        }
        Ok(())
    }

    /// Leaving the island sideways still stays inside the full-width bar window.
    pub fn pointer_moved(&mut self, gfx: &Gfx, x: f32, y: f32) -> Result<()> {
        if self.seeking() {
            self.move_progress(x);
            return self.progress_tick(gfx);
        }
        if let Some(span) = self.volume_drag {
            let coord = if span.horizontal.is_some() { x } else { y };
            self.queue_volume(span, coord);
            return self.paint_volume_preview(gfx);
        }
        let bar_height = (self.bounds.bottom - self.bounds.top) as f32;
        if self.panel == Some(Island::Volume) && self.volume_scroll_popup {
            if y >= bar_height && x >= self.panel_span.left && x < self.panel_span.right {
                // Pointer entered the volume popup: switch to normal interactive lifetime.
                self.clear_volume_scroll_popup();
            } else if y >= bar_height {
                self.dismiss_island(gfx)?;
            }
            return self.hover(gfx, true);
        }
        let span = if y >= bar_height {
            self.panel_span
        } else {
            self.triggers_span
        };
        // The island's panels follow the pointer; the volume slider does not.
        let follows = self.panel.is_some_and(|panel| panel != Island::Volume);
        if follows && (x < span.left || x >= span.right) {
            self.dismiss_island(gfx)?;
        }
        self.hover(gfx, true)
    }

    pub fn dismiss_island(&mut self, gfx: &Gfx) -> Result<()> {
        self.clear_volume_scroll_popup();
        self.cancel_progress();
        self.release_volume(None)?;
        if self.panel.take().is_some() {
            self.refresh(gfx)?;
        }
        Ok(())
    }

    /// The strip of the screen the bar covers for good, if any: none while it
    /// auto-hides or is hidden for a full-screen app.
    pub fn reserved_strip(&self) -> Option<RECT> {
        (self.visible && self.reserves()).then_some(self.bounds)
    }

    /// Re-verifies this bar's AppBar reservation against the monitor's live
    /// work area and re-reserves if the shell dropped it (e.g. `ABN_POSCHANGED`).
    pub fn ensure_reserved(&mut self) {
        let bar_height = self.bounds.bottom - self.bounds.top;
        if bar_height <= 0 {
            return;
        }
        let strip = if self.reserves() { bar_height } else { 0 };
        if self.appbar.is_none() {
            self.appbar = AppBar::register(self.hwnd, APPBAR_CALLBACK);
        }
        if let Some(appbar) = &mut self.appbar {
            appbar.ensure_reserved(Edge::Top, self.bounds, strip);
        }
    }

    /// Re-verifies AppBar reservations for the primary bar and every mirror.
    pub fn re_reserve(&mut self) {
        self.ensure_reserved();
        for mirror in &mut self.mirrors {
            mirror.ensure_reserved();
        }
    }

    /// Positions the window and reserves (or frees) its strip of the screen.
    fn place(&mut self) -> Result<()> {
        self.sync_progress_watch();
        self.sync_visualizer_timer();
        let bounds = self.bounds;
        let bar_height = bounds.bottom - bounds.top;
        if bar_height <= 0 {
            return Ok(());
        }
        let hidden = self.auto_hide && !self.revealed;
        if !self.visible || !self.auto_hide {
            self.hide_until = None;
            self.exit_animation = None;
        }
        let on_screen = self.visible && (!hidden || self.hide_until.is_some());
        if let Some(monitor) = &self.accessories {
            monitor.set_visible(on_screen && !hidden);
        }
        self.sync_monitor(self.visible && !hidden);
        if !on_screen {
            // Keep the hidden tree transparent. Restoring opacity here races
            // HWND hiding and flashes its last opaque frame on the next show.
            self.park_surface()?;
        } else if !self.auto_hide {
            self.reset_surface()?;
        }
        // Hidden, the bar keeps no window on screen, not even a thin strip:
        // a strip along the top edge took the clicks meant for the close
        // button of maximized windows and for browser tabs. The edge watcher
        // watches the pointer instead.
        let show = if on_screen {
            SWP_SHOWWINDOW
        } else {
            SWP_HIDEWINDOW
        };
        // Position the window on its target monitor BEFORE reserving its AppBar
        // strip so newly created secondary-display mirrors are already on the
        // right display when Explorer negotiates `ABM_QUERYPOS` / `ABM_SETPOS`.
        // SAFETY: Our own live window.
        unsafe {
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                self.visual_height,
                SWP_NOACTIVATE | show,
            )?;
        }
        // An auto-hiding or intelligent bar leaves the whole screen to the
        // windows.
        let strip = if self.reserves() { bar_height } else { 0 };
        if self.appbar.is_none() {
            self.appbar = AppBar::register(self.hwnd, APPBAR_CALLBACK);
        }
        if let Some(appbar) = &mut self.appbar {
            appbar.reserve(Edge::Top, bounds, strip);
        }
        // SAFETY: Our own live window.
        unsafe {
            if on_screen && (self.auto_hide || self.panel.is_some()) {
                // TrackMouseEvent may report a leave immediately after showing
                // a window. Check real geometry while revealed, including if
                // no further WM_MOUSEMOVE reaches this window.
                let every = if self.panel == Some(Island::Volume) {
                    MENU_CHECK_MS
                } else {
                    POINTER_CHECK_MS
                };
                SetTimer(Some(self.hwnd), POINTER_TIMER, every, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), POINTER_TIMER);
            }
            let _ = KillTimer(Some(self.hwnd), HIDE_ANIMATION_TIMER);
            if let Some(deadline) = self.hide_until {
                let wait = deadline.saturating_duration_since(Instant::now());
                SetTimer(
                    Some(self.hwnd),
                    HIDE_ANIMATION_TIMER,
                    (wait.as_millis() as u32).max(1),
                    None,
                );
            }
        }
        edge_watch::set_menu_bar(self.hwnd, (self.visible && hidden).then_some(bounds));
        self.release_music_if_hidden();
        self.sync_outside_click_hook()
    }

    /// The edge watcher has verified the pointer's dwell on this bar.
    pub fn edge_rested(&mut self, gfx: &Gfx, point: POINT) -> Result<()> {
        if self.visible && self.auto_hide && !self.revealed {
            if muelle_shell::tracker::caption_button_at(point, self.bounds) {
                edge_watch::retry_on_move(edge_watch::Target::MenuBar(self.hwnd.0 as isize));
            } else {
                self.hover(gfx, true)?;
            }
        }
        Ok(())
    }

    fn sync_outside_click_hook(&mut self) -> Result<()> {
        let needed =
            self.panel_span.width() > 0.0 && self.visible && (!self.auto_hide || self.revealed);
        if needed && self.outside_click_hook.is_none() {
            // SAFETY: This process owns the hook procedure and installs the hook
            // only while the panel is visible.
            let module = unsafe { GetModuleHandleW(None)? };
            let hook = unsafe {
                SetWindowsHookExW(
                    WH_MOUSE_LL,
                    Some(outside_click_proc),
                    Some(module.into()),
                    0,
                )?
            };
            ISLAND_HOOK_WINDOW.store(self.hwnd.0 as isize, Ordering::Relaxed);
            self.outside_click_hook = Some(hook);
        } else if !needed && let Some(hook) = self.outside_click_hook {
            // SAFETY: This hook was installed by this MenuBar.
            unsafe { UnhookWindowsHookEx(hook)? };
            self.outside_click_hook = None;
            let _ = ISLAND_HOOK_WINDOW.compare_exchange(
                self.hwnd.0 as isize,
                0,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
        Ok(())
    }

    /// Privacy activity or the user's taskbar preferences changed.
    pub fn registry_changed(&mut self, gfx: &Gfx) -> Result<()> {
        if let Some(watch) = &mut self.privacy_watch {
            watch.arm();
        }
        if let Some(watch) = &mut self.settings_watch {
            watch.arm();
        }
        if let Some(watch) = &mut self.search_watch {
            watch.arm();
        }
        // Only reread registry-backed indicators. This event must not trigger
        // network/audio queries, provider scans or accessory discovery.
        self.status.buttons = status::taskbar_buttons();
        self.status.battery_percentage = status::battery_percentage_enabled();
        self.status.privacy = status::privacy();
        let Some(mut look) = self.look.clone() else {
            return self.refresh(gfx);
        };
        look.status = self.status;
        self.apply_look(gfx, look)
    }

    pub fn tick(&mut self, gfx: &Gfx) -> Result<()> {
        self.update_status();
        self.watch_network();
        let audio_changed = self
            .audio
            .as_ref()
            .is_some_and(AudioWatch::take_default_changed);
        let retry_due = Instant::now() >= self.accessory_retry_at
            && self.accessories.as_ref().is_none_or(|monitor| {
                monitor.snapshot().state == muelle_shell::accessories::State::Unavailable
            });
        if self.accessories_enabled
            && audio_changed
            && let Some(monitor) = &self.accessories
        {
            monitor.audio_changed();
        }
        self.schedule_next_clock_tick();
        if self.accessories_enabled && retry_due {
            self.restart_accessories(gfx)?;
        }
        self.refresh(gfx)
    }

    /// Ordinary audio notifications do not requery network, registry, providers
    /// or clock. Route changes only notify the accessory worker, preserving USB
    /// readings, discovery watchers and their query rate limits.
    pub fn audio_changed(&mut self, gfx: &Gfx) -> Result<()> {
        let volume = self.audio.as_mut().and_then(AudioWatch::volume);
        if self
            .audio
            .as_ref()
            .is_some_and(AudioWatch::take_default_changed)
            && self.accessories_enabled
            && let Some(monitor) = &self.accessories
        {
            monitor.audio_changed();
        }
        self.apply_volume_reading(gfx, volume)
    }

    fn apply_volume_reading(&mut self, gfx: &Gfx, volume: Option<Volume>) -> Result<()> {
        self.status.volume = volume;
        if let Some(look) = &self.look
            && same_volume_indicator(look.status.volume, volume)
        {
            if let Some(volume) = volume
                && let Some(controls) = &mut self.volume_controls
            {
                controls.paint(gfx, self.volume_target.unwrap_or(volume.percent))?;
            }
            if let Some(look) = &mut self.look {
                look.status.volume = volume;
            }
            return Ok(());
        }
        // Availability, mute and speaker-glyph changes affect layout, but do
        // not justify a new provider/process or system-status scan either.
        let Some(mut look) = self.look.clone() else {
            return self.refresh(gfx);
        };
        look.status.volume = volume;
        self.apply_look(gfx, look)
    }

    pub fn bluetooth_changed(&mut self, gfx: &Gfx) -> Result<()> {
        let on = self
            .bluetooth
            .as_ref()
            .is_some_and(bluetooth::Monitor::is_on);
        self.status.bluetooth_on = on;
        let Some(mut look) = self.look.clone() else {
            return self.refresh(gfx);
        };
        if look.status.bluetooth_on == on {
            return Ok(());
        }
        look.status.bluetooth_on = on;
        self.apply_look(gfx, look)
    }

    fn update_status(&mut self) {
        self.status = Status {
            bluetooth_on: self
                .bluetooth
                .as_ref()
                .is_some_and(bluetooth::Monitor::is_on),
            network: status::network(),
            volume: self.audio.as_mut().and_then(AudioWatch::volume),
            buttons: status::taskbar_buttons(),
            privacy: status::privacy(),
            battery_percentage: status::battery_percentage_enabled(),
        };
    }

    /// Fast-path clock tick. Within the same minute it only repaints the clock
    /// text (skipping registry/network/COM scans in `update_status()`). On minute
    /// boundaries it delegates to `tick()` so battery, network watch, and
    /// accessory retries keep running on a 1-minute cadence.
    pub fn clock_tick(&mut self, gfx: &Gfx) -> Result<()> {
        // SAFETY: Read-only local time query.
        let now: SYSTEMTIME = unsafe { GetLocalTime() };
        let minute = (now.wHour, now.wMinute);
        if self.last_clock_minute != Some(minute) {
            return self.tick(gfx);
        }
        self.schedule_next_clock_tick();
        let Some(mut look) = self.look.clone() else {
            return self.refresh(gfx);
        };
        look.clock = system::clock_text(self.widgets.clock_seconds);
        self.apply_look(gfx, look)
    }

    /// One wake-up per minute (or per second when seconds are shown), aligned
    /// to the clock boundary instead of polling.
    fn schedule_next_clock_tick(&mut self) {
        // SAFETY: Read-only query, then a timer on our own window (setting an
        // existing timer id replaces it).
        unsafe {
            let now: SYSTEMTIME = GetLocalTime();
            self.last_clock_minute = Some((now.wHour, now.wMinute));
            let delay =
                clock_tick_delay_ms(now.wSecond, now.wMilliseconds, self.widgets.clock_seconds);
            SetTimer(Some(self.hwnd), CLOCK_TIMER, delay, None);
        }
    }

    pub fn click(&mut self, gfx: &Gfx, x: f32, y: f32) -> Result<()> {
        if let Some(action) = self
            .island_hits
            .iter()
            .find(|hit| hit.at(x, y))
            .map(|hit| hit.action)
        {
            match action {
                IslandAction::Toggle(island) => {
                    if self.panel.is_none() {
                        let target = self
                            .last_tab
                            .filter(|&tab| {
                                self.look.as_ref().is_some_and(|look| {
                                    look.island_availability()
                                        .validate_open(Some(tab))
                                        .is_some()
                                })
                            })
                            .unwrap_or(island);
                        self.panel = Some(target);
                        if !matches!(target, Island::Volume) {
                            self.last_tab = Some(target);
                        }
                    } else {
                        self.panel = toggle_panel(self.panel, island);
                        if let Some(tab) = self.panel
                            && !matches!(tab, Island::Volume)
                        {
                            self.last_tab = Some(tab);
                        }
                    }
                    if self.panel.is_some() {
                        let mut track = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: self.hwnd,
                            dwHoverTime: 0,
                        };
                        // SAFETY: `track` describes our live window.
                        unsafe { TrackMouseEvent(&mut track)? };
                    }
                }
                IslandAction::SwitchTab(tab) => {
                    if self.panel != Some(tab) {
                        self.panel = Some(tab);
                    }
                    if !matches!(tab, Island::Volume) {
                        self.last_tab = Some(tab);
                    }
                }
                IslandAction::Refresh => {
                    if let Some(usage) = &mut self.usage {
                        usage.refresh(true);
                    }
                }
                IslandAction::Media(control) => {
                    if matches!(control, MediaControl::Previous | MediaControl::Next) {
                        self.cancel_progress();
                    }
                    if let Some(media) = &self.media
                        && let Some(track) = self.look.as_ref().and_then(|look| look.track.as_ref())
                    {
                        media.send(track, control);
                    }
                    return self.progress_tick(gfx);
                }
                IslandAction::Volume(_) | IslandAction::Seek(_) => return Ok(()), // Handled on press/drag.
                IslandAction::Mute => {
                    if let Some(audio) = &mut self.audio {
                        audio.toggle_mute()?;
                    }
                    return self.audio_changed(gfx);
                }
                IslandAction::ScrollUsage(direction) => {
                    self.scroll_usage(f32::from(direction) * 72.0)?;
                    return Ok(());
                }
                IslandAction::ShelfRemove(index) => {
                    if self.shelf.remove_at(index) {
                        self.shelf_page = self
                            .shelf_page
                            .min(shelf::max_page_offset(self.shelf.len()));
                        self.shelf_rev = self.shelf_rev.wrapping_add(1);
                    }
                }
                IslandAction::ShelfClear => {
                    if self.shelf.clear() {
                        self.shelf_page = 0;
                        self.shelf_rev = self.shelf_rev.wrapping_add(1);
                    }
                }
                IslandAction::ShelfPage(delta) => {
                    let max_offset = shelf::max_page_offset(self.shelf.len());
                    if delta < 0 {
                        self.shelf_page = self.shelf_page.saturating_sub(1);
                    } else {
                        self.shelf_page = (self.shelf_page + 1).min(max_offset);
                    }
                }
                IslandAction::ShelfDragItem(_) | IslandAction::ShelfDragAll => return Ok(()),
                IslandAction::TimerStartPause => {
                    self.focus_timer.start_or_pause(Instant::now());
                    self.timer_rev = self.timer_rev.wrapping_add(1);
                    self.sync_focus_timer();
                }
                IslandAction::TimerReset => {
                    self.focus_timer.reset();
                    self.timer_rev = self.timer_rev.wrapping_add(1);
                    self.sync_focus_timer();
                }
                IslandAction::TimerPreset(minutes) => {
                    self.focus_timer.set_preset(minutes);
                    self.timer_rev = self.timer_rev.wrapping_add(1);
                    self.sync_focus_timer();
                }
                IslandAction::TimerAddMinutes(minutes) => {
                    self.focus_timer.add_minutes(minutes, Instant::now());
                    self.timer_rev = self.timer_rev.wrapping_add(1);
                    self.sync_focus_timer();
                }
                IslandAction::TimerSnooze(minutes) => {
                    self.focus_timer.snooze(minutes, Instant::now());
                    self.timer_rev = self.timer_rev.wrapping_add(1);
                    self.sync_focus_timer();
                }
                IslandAction::TimerDone => {
                    self.focus_timer.acknowledge_finished();
                    self.timer_rev = self.timer_rev.wrapping_add(1);
                    self.sync_focus_timer();
                }
                IslandAction::TimerToggleMode => {
                    self.focus_timer.toggle_mode();
                    self.timer_rev = self.timer_rev.wrapping_add(1);
                    self.sync_focus_timer();
                }
                IslandAction::TimerToggleActionPicker => {
                    self.timer_action_picker = !self.timer_action_picker;
                    self.timer_rev = self.timer_rev.wrapping_add(1);
                }
                IslandAction::TimerSelectAction(action) => {
                    self.focus_timer.on_finish = action;
                    self.timer_action_picker = false;
                    self.timer_rev = self.timer_rev.wrapping_add(1);
                    if action == muelle_core::timer::TimerAction::OpenApp
                        && self.timer_app_target.is_none()
                    {
                        self.spawn_timer_app_picker();
                    }
                }
                IslandAction::TimerPickApp => {
                    self.focus_timer.on_finish = muelle_core::timer::TimerAction::OpenApp;
                    self.timer_rev = self.timer_rev.wrapping_add(1);
                    self.spawn_timer_app_picker();
                }
                IslandAction::TimerCancelAction => {
                    self.focus_timer.cancel_pending_action();
                    self.timer_rev = self.timer_rev.wrapping_add(1);
                    self.sync_focus_timer();
                }
                IslandAction::ClipboardPaste(id) => {
                    self.pending_clipboard = Some(PendingClipboardAction::Paste(id));
                    self.panel = None;
                }
                IslandAction::ClipboardOpenFull => {
                    self.pending_clipboard = Some(PendingClipboardAction::OpenFull);
                    self.panel = None;
                }
            }
            self.refresh(gfx)?;
            if matches!(
                action,
                IslandAction::Toggle(Island::Music) | IslandAction::SwitchTab(Island::Music)
            ) && self.mirror.is_none()
            {
                self.focus_music();
            }
            return Ok(());
        }
        if y >= (self.bounds.bottom - self.bounds.top) as f32 {
            return Ok(());
        }
        // A second click on the speaker closes its slider, as macOS does.
        let volume_was_open = self.panel == Some(Island::Volume);
        self.dismiss_island(gfx)?;
        let hit = self
            .zones
            .iter()
            .find(|(left, right, _)| x >= *left && x < *right);
        // Where a flyout opened from this item should hang: under its centre.
        let anchor = hit.map_or((0, 0), |(left, right, _)| {
            (
                self.bounds.left + ((left + right) / 2.0) as i32,
                self.bounds.bottom,
            )
        });
        match hit.map(|(_, _, action)| *action) {
            Some(Action::AccessoryIndicator) => {}
            // The dock opens it: it knows the apps that are running.
            Some(Action::SystemMenu) => {}
            // The dock opens Muelle's own, whose windows it owns; these
            // clicks come here only while Settings has those turned off.
            Some(Action::QuickSettings) => launcher::open_quick_settings(),
            Some(Action::Network) => launcher::open_network_list(),
            Some(Action::Notifications) => launcher::open_notifications(),
            Some(Action::Clock) => match &self.clock_target {
                // A target that no longer opens (an uninstalled app) falls
                // back to what the clock always opened.
                Some(target) if launcher::open(target).is_ok() => {}
                _ => launcher::open_notifications(),
            },
            Some(Action::Power) => launcher::open_power_settings(),
            // Without an output device there is nothing to slide: Windows'
            // own sound page says why.
            Some(Action::Sound) if self.status.volume.is_none() => launcher::open_sound(),
            Some(Action::Sound) => {
                if !volume_was_open {
                    self.open_volume_panel(gfx)?;
                }
            }
            Some(Action::Search) => crate::search_worker::open(),
            Some(Action::Clipboard) => {} // Handled by the dock app.
            Some(Action::TaskView) => launcher::open_task_view(),
            Some(Action::Widgets) => launcher::open_widgets(),
            Some(Action::Bluetooth) => launcher::open_bluetooth(),
            Some(Action::SystemMonitor) => {
                let _ = launcher::open("taskmgr.exe");
            }
            Some(Action::HiddenIcons) => {
                launcher::toggle_hidden_icons(anchor);
                self.follow_windows_tray(gfx)?;
            }
            Some(Action::PinnedTray(_)) => {} // Handled by the dock app.
            Some(Action::InputLanguage) => {} // Opened outside the app borrow.
            // Windows' own pages list which apps use each device.
            Some(Action::Microphone) => {
                let _ = launcher::open("ms-settings:privacy-microphone");
            }
            Some(Action::Camera) => {
                let _ = launcher::open("ms-settings:privacy-webcam");
            }
            None => {}
        }
        Ok(())
    }

    /// The circle, on screen, if `x`, `y` (window pixels) are on it and it
    /// opens its menu.
    pub fn system_menu_button(&self, x: f32, y: f32) -> Option<RECT> {
        self.button_at(Action::SystemMenu, x, y)
    }

    /// The clock, on screen, if `x`, `y` (window pixels) are on it.
    pub fn clock_button(&self, x: f32, y: f32) -> Option<RECT> {
        self.button_at(Action::Clock, x, y)
    }

    /// The clipboard icon, on screen, if `x`, `y` (window pixels) are on it.
    pub fn clipboard_button(&self, x: f32, y: f32) -> Option<RECT> {
        self.button_at(Action::Clipboard, x, y)
    }

    /// Shows the clock pressed while the calendar is open.
    pub fn set_calendar(&mut self, gfx: &Gfx, open: bool) -> Result<()> {
        self.hold(gfx, Action::Clock, open)
    }

    /// Shows the clipboard icon pressed while the clipboard popup is open.
    pub fn set_clipboard(&mut self, gfx: &Gfx, open: bool) -> Result<()> {
        self.hold(gfx, Action::Clipboard, open)
    }

    /// The middle of the icon on screen, where its menu springs from.
    pub fn system_menu_origin(&self) -> Option<POINT> {
        self.icon_center.map(|(x, y)| POINT {
            x: self.bounds.left + x.round() as i32,
            y: self.bounds.top + y.round() as i32,
        })
    }

    /// Reads the user's picture for the icon; `None`, or a file that is no
    /// longer acceptable, leaves the ring.
    pub fn set_picture(&mut self, gfx: &Gfx, file: Option<&str>) -> Result<()> {
        for mirror in &mut self.mirrors {
            mirror.set_picture(gfx, file)?;
        }
        if self.picture.as_ref().map(|(file, _)| file.as_str()) == file {
            return Ok(());
        }
        self.picture = file.and_then(|file| {
            muelle_shell::menu_icon::load(std::path::Path::new(file), PICTURE_PIXELS)
                .inspect_err(|problem| {
                    muelle_shell::log::line(&format!("icono de la barra: {problem:?}"));
                })
                .ok()
                .map(|image| (file.to_owned(), image))
        });
        self.refresh(gfx)
    }

    /// Shows the circle pressed while its menu is open.
    pub fn set_system_menu(&mut self, gfx: &Gfx, open: bool) -> Result<()> {
        self.hold(gfx, Action::SystemMenu, open)
    }

    /// The control center's button, on screen, if `x`, `y` (window pixels)
    /// are on it.
    pub fn control_center_button(&self, x: f32, y: f32) -> Option<RECT> {
        self.button_at(Action::QuickSettings, x, y)
    }

    /// The network icon, in the same way.
    pub fn network_button(&self, x: f32, y: f32) -> Option<RECT> {
        self.button_at(Action::Network, x, y)
    }

    /// The arrow for the notification area's icons, in the same way.
    pub fn tray_button(&self, x: f32, y: f32) -> Option<RECT> {
        self.button_at(Action::HiddenIcons, x, y)
    }

    /// Which pinned tray icon sits under `x`, `y` (window pixels), and its
    /// screen rectangle.
    pub fn pinned_tray_at(&self, x: f32, y: f32) -> Option<(usize, RECT)> {
        if y < 0.0 || y >= (self.bounds.bottom - self.bounds.top) as f32 {
            return None;
        }
        self.zones.iter().find_map(|&(left, right, action)| {
            if let Action::PinnedTray(index) = action
                && x >= left
                && x < right
            {
                Some((
                    usize::from(index),
                    RECT {
                        left: self.bounds.left + left.round() as i32,
                        top: self.bounds.top,
                        right: self.bounds.left + right.round() as i32,
                        bottom: self.bounds.bottom,
                    },
                ))
            } else {
                None
            }
        })
    }

    /// Updates the pinned notification-area icons shown beside the tray arrow.
    pub fn set_pinned_tray(
        &mut self,
        gfx: &Gfx,
        items: Vec<PinnedTrayItem>,
        poll: bool,
    ) -> Result<()> {
        if self.mirror.is_none() && poll != self.pinned_tray_timer {
            self.pinned_tray_timer = poll;
            // SAFETY: Timer on our own live window.
            unsafe {
                if poll {
                    SetTimer(Some(self.hwnd), PINNED_TRAY_TIMER, PINNED_TRAY_MS, None);
                } else {
                    let _ = KillTimer(Some(self.hwnd), PINNED_TRAY_TIMER);
                }
            }
        }
        if self.pinned_tray == items {
            return Ok(());
        }
        self.pinned_tray = items;
        self.refresh(gfx)
    }

    fn button_at(&self, wanted: Action, x: f32, y: f32) -> Option<RECT> {
        if y < 0.0 || y >= (self.bounds.bottom - self.bounds.top) as f32 {
            return None;
        }
        self.zones
            .iter()
            .find(|(left, right, action)| x >= *left && x < *right && *action == wanted)
            .map(|(left, right, _)| RECT {
                left: self.bounds.left + *left as i32,
                right: self.bounds.left + right.ceil() as i32,
                ..self.bounds
            })
    }

    /// Shows the button pressed while the control center is open, and keeps
    /// an auto-hiding bar on screen meanwhile.
    pub fn set_control_center(&mut self, gfx: &Gfx, open: bool) -> Result<()> {
        self.hold(gfx, Action::QuickSettings, open)
    }

    /// The same while the network icon's menu is open.
    pub fn set_network_menu(&mut self, gfx: &Gfx, open: bool) -> Result<()> {
        self.hold(gfx, Action::Network, open)
    }

    /// The same while the tray menu is open.
    pub fn set_tray_menu(&mut self, gfx: &Gfx, open: bool) -> Result<()> {
        self.hold(gfx, Action::HiddenIcons, open)
    }

    /// Keeps the arrow pointing up while Windows' own tray flyout is open.
    /// Windows does not say when it closes, so it is checked until it has.
    pub fn follow_windows_tray(&mut self, gfx: &Gfx) -> Result<()> {
        let open = self.widgets.dynamic_arrow && launcher::hidden_icons_showing();
        // SAFETY: A timer on our own window.
        unsafe {
            if open {
                SetTimer(Some(self.hwnd), TRAY_TIMER, TRAY_CHECK_MS, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), TRAY_TIMER);
            }
        }
        if self.windows_tray == open {
            return Ok(());
        }
        self.windows_tray = open;
        self.refresh(gfx)
    }

    fn hold(&mut self, gfx: &Gfx, button: Action, open: bool) -> Result<()> {
        let held = match self.held {
            _ if open => Some(button),
            Some(held) if held == button => None,
            other => other,
        };
        if self.held == held {
            return Ok(());
        }
        self.held = held;
        self.refresh(gfx)?;
        if !open && self.auto_hide && self.revealed {
            // The pointer may have left while the bar was being held.
            self.check_pointer(gfx)?;
        }
        Ok(())
    }

    pub fn input_switcher_anchor(&self, x: f32, y: f32) -> Option<POINT> {
        if y < 0.0 || y >= (self.bounds.bottom - self.bounds.top) as f32 {
            return None;
        }
        self.zones
            .iter()
            .find(|(left, right, action)| {
                x >= *left && x < *right && matches!(action, Action::InputLanguage)
            })
            .map(|(left, right, _)| POINT {
                x: self.bounds.left + ((left + right) * 0.5) as i32,
                y: self.bounds.bottom + 6,
            })
    }

    /// Renew the host sample without rebuilding an open island or its controls.
    pub fn refresh_backdrops(&self, gfx: &Gfx) -> Result<()> {
        gfx.refresh_backdrops(&self.surface)?;
        Ok(())
    }

    /// Redraws the bar if anything it shows has changed.
    pub fn refresh(&mut self, gfx: &Gfx) -> Result<()> {
        if let Some(mirror) = &self.mirror {
            return match mirror.source.clone() {
                Some(mut look) => {
                    look.panel = self.panel;
                    // And its own pressed button.
                    look.held = self.held;
                    look.windows_tray = self.windows_tray;
                    self.apply_look(gfx, look)
                }
                None => Ok(()),
            };
        }
        let Some(monitor) = system::primary_monitor() else {
            return Ok(());
        };
        let active_providers = if self.usage.is_some() {
            usage::active_providers()
        } else {
            ActiveProviders::default()
        };
        let track = self.media.as_ref().and_then(media::Watch::snapshot);
        self.panel = IslandAvailability {
            music: track.is_some(),
            usage: active_providers.any(),
            volume: self.status.volume.is_some(),
            shelf: self.widgets.island_shelf,
            timer: self.widgets.island_timer,
            clipboard: self.widgets.clipboard,
            ..Default::default()
        }
        .validate_open(self.panel);
        if self.panel == Some(Island::Shelf) {
            self.shelf.refresh_existence();
        }
        if !active_providers.any() {
            if let Some(usage) = &mut self.usage {
                usage.mark_inactive();
            }
        } else if self.visible
            && (!self.auto_hide || self.revealed)
            && let Some(usage) = &mut self.usage
        {
            usage.refresh(false);
        }
        let appearance = appearance::menu_bar();
        let look = Look {
            accessories: self.accessories.as_ref().map_or([None, None], |monitor| {
                accessory_readings(&monitor.snapshot())
            }),
            monitor: self.monitor_lines(),
            language: strings::language(),
            screen: monitor.screen,
            scale: monitor.scale,
            material: appearance.material,
            light: appearance.light,
            glass: appearance.glass,
            app_name: self.app_name.clone(),
            dim_app: !self.mirrors.is_empty()
                && self
                    .active_display
                    .is_some_and(|display| display != monitor.screen),
            clock: system::clock_text(self.widgets.clock_seconds),
            input: system::input_language(),
            battery: system::battery(),
            status: self.status,
            widgets: self.widgets,
            usage: self
                .usage
                .as_ref()
                .map_or_else(Snapshot::default, UsageMonitor::snapshot),
            usage_enabled: self.usage.is_some() && active_providers.any(),
            active_providers,
            panel: self.panel,
            usage_refreshing: self.usage.as_ref().is_some_and(UsageMonitor::is_refreshing),
            track,
            shelf_count: self.shelf.len(),
            shelf_page: self.shelf_page,
            shelf_drag_active: self.shelf_drag_active,
            shelf_rev: self.shelf_rev,
            timer_active: self.focus_timer.is_active(),
            timer_action_picker: self.timer_action_picker,
            timer_secs: self.focus_timer.remaining(Instant::now()).as_secs(),
            timer_rev: self.timer_rev,
            clipboard_toast_id: self.clipboard_toast.as_ref().map(|t| t.id),
            clipboard_rev: self.clipboard_rev,
            held: self.held,
            windows_tray: self.windows_tray,
            picture: self.picture.as_ref().map(|(file, _)| file.clone()),
            pinned_tray: self.pinned_tray.clone(),
        };
        self.apply_look(gfx, look)
    }

    /// Samples only while the monitor is on and the bar shows; a hidden or
    /// auto-hidden bar costs nothing (issue #64).
    fn sync_monitor(&mut self, shown: bool) {
        // A copy shows the primary bar's readings.
        let wanted = self.widgets.system_monitor && shown && self.mirror.is_none();
        if wanted == self.monitor.is_some() {
            return;
        }
        if wanted {
            let mut sampler = muelle_shell::monitor::Sampler::default();
            // Memory reads at once; CPU and network keep their last values
            // until the first sample, half a second later.
            self.monitor_reading.memory = sampler.sample().memory;
            self.monitor = Some(sampler);
            // SAFETY: A timer on our own window.
            unsafe {
                SetTimer(Some(self.hwnd), MONITOR_TIMER, MONITOR_FIRST_MS, None);
            }
        } else {
            self.monitor = None;
            // SAFETY: A timer on our own window.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), MONITOR_TIMER);
            }
        }
    }

    /// A new sample of the system monitor; redraws if what it shows changed.
    pub fn monitor_tick(&mut self, gfx: &Gfx) -> Result<()> {
        let Some(sampler) = &mut self.monitor else {
            return Ok(());
        };
        self.monitor_reading = sampler.sample();
        // SAFETY: A timer on our own window; after the first sample, the
        // regular interval.
        unsafe {
            SetTimer(Some(self.hwnd), MONITOR_TIMER, MONITOR_EVERY_MS, None);
        }
        let Some(mut look) = self.look.clone() else {
            return self.refresh(gfx);
        };
        look.monitor = self.monitor_lines();
        self.apply_look(gfx, look)
    }

    /// CPU and memory, then upload and download, as the bar shows them.
    fn monitor_lines(&self) -> Option<[String; 4]> {
        if !self.widgets.system_monitor {
            return None;
        }
        let reading = self.monitor_reading;
        let comma = matches!(
            strings::language(),
            Language::Es | Language::Fr | Language::Pt
        );
        let share = |label: &str, value: Option<u8>| {
            value.map_or_else(|| format!("{label} —"), |value| format!("{label} {value}%"))
        };
        let speed = |arrow: char, value: Option<u64>| {
            value.map_or_else(
                || format!("{arrow} —"),
                |value| {
                    format!(
                        "{arrow} {}",
                        muelle_shell::monitor::format_rate(value, comma)
                    )
                },
            )
        };
        Some([
            share("CPU", reading.cpu),
            share("RAM", reading.memory),
            speed('↑', reading.up),
            speed('↓', reading.down),
        ])
    }

    /// Track changes only need to update the contents of the island.
    pub fn media_changed(&mut self, gfx: &Gfx) -> Result<()> {
        let Some(mut look) = self.look.clone() else {
            return self.refresh(gfx);
        };
        let track = self.media.as_ref().and_then(media::Watch::snapshot);
        let timeline_only = look
            .track
            .as_ref()
            .zip(track.as_ref())
            .is_some_and(|(old, new)| {
                old.same_content(new) && old.timeline.is_some() == new.timeline.is_some()
            });
        look.track = track;
        if timeline_only {
            self.look = Some(look);
            return self.progress_tick(gfx);
        }
        self.panel = IslandAvailability {
            music: look.track.is_some(),
            usage: look.usage_enabled,
            volume: look.status.volume.is_some(),
            shelf: look.widgets.island_shelf,
            timer: look.widgets.island_timer,
            clipboard: look.widgets.clipboard,
            ..Default::default()
        }
        .validate_open(self.panel);
        look.panel = self.panel;
        self.apply_look(gfx, look)
    }

    fn apply_look(&mut self, gfx: &Gfx, mut look: Look) -> Result<()> {
        look.active_providers = look.usage.visible_providers(look.active_providers);
        look.usage_enabled &= look.active_providers.any();
        self.panel = IslandAvailability {
            music: look.track.is_some(),
            usage: look.usage_enabled,
            volume: look.status.volume.is_some(),
            shelf: look.widgets.island_shelf,
            timer: look.widgets.island_timer,
            clipboard: look.widgets.clipboard,
            ..Default::default()
        }
        .validate_open(look.panel);
        look.panel = self.panel;
        if look.panel != Some(Island::Usage) {
            self.usage_scroll = 0.0;
        }
        let moved = self
            .look
            .as_ref()
            .is_some_and(|old| old.screen != look.screen || old.scale != look.scale);
        if !matches!(look.panel, Some(Island::Music | Island::Volume)) || moved {
            self.release_volume(None)?;
        }
        if look.panel != Some(Island::Music)
            || moved
            || self.seek_gesture.as_ref().is_some_and(|gesture| {
                look.track
                    .as_ref()
                    .is_none_or(|track| !track.same_seek_target(&gesture.track))
            })
        {
            self.cancel_progress();
        }
        if self.look.as_ref() == Some(&look) {
            self.sync_mirrors(gfx);
            return Ok(());
        }
        if self.try_update_clock_in_place(gfx, &mut look)? {
            self.look = Some(look);
            self.sync_mirrors(gfx);
            return Ok(());
        }
        let moment = self
            .look
            .as_ref()
            .and_then(|old| usage_moment(&old.usage, &look.usage, &look.active_providers));
        self.build(gfx, &look)?;
        // A crowded bar can have no room even for a compact trigger. Do not
        // keep a ghost popup that reappears by itself when space returns.
        if look.panel.is_some() && self.panel_span.width() <= 0.0 {
            self.panel = None;
            look.panel = None;
            self.build(gfx, &look)?;
        }
        self.look = Some(look);
        self.sync_mirrors(gfx);
        self.progress_tick(gfx)?;
        if let Some((provider, act)) = moment
            && let Some(&(_, x)) = self.usage_anchors.iter().find(|(p, _)| *p == provider)
        {
            self.cue = Some((act, x));
        }
        Ok(())
    }

    /// A moment worth the crab, found by the last update: the act and the
    /// screen x of the provider in the island. Taken once.
    /// The moment waiting for the mascot, with the point under the bar
    /// where it happens, or `None` when the bar does not show now.
    pub fn take_cue(&mut self) -> Option<(mascot::Act, Option<POINT>)> {
        let (act, x) = self.cue.take()?;
        Some((
            act,
            self.shown().then_some(POINT {
                x,
                y: self.bounds.bottom,
            }),
        ))
    }

    /// Whether the bar is on screen now.
    fn shown(&self) -> bool {
        self.visible && (!self.auto_hide || self.revealed)
    }

    /// The point under a status icon, while the bar shows: its centre and
    /// the bar's bottom edge, in screen pixels.
    fn anchor(&self, item: Action) -> Option<POINT> {
        if !self.shown() {
            return None;
        }
        let (left, right, _) = self.zones.iter().find(|(_, _, action)| *action == item)?;
        Some(POINT {
            x: self.bounds.left + ((left + right) / 2.0) as i32,
            y: self.bounds.bottom,
        })
    }

    /// Under the battery icon, for the battery's moments.
    pub fn battery_anchor(&self) -> Option<POINT> {
        self.anchor(Action::Power)
    }

    /// The network lost for a few seconds, or back after that: a moment
    /// under the network icon (see `take_cue`). Brief drops say nothing;
    /// the first reading is only the starting point.
    fn watch_network(&mut self) {
        let online = !matches!(self.status.network, Network::Offline);
        let before = self.online.replace(online);
        if online {
            if self.offline_told {
                self.network_cue(mascot::Act::Online);
            }
            self.offline_since = None;
            self.offline_told = false;
            // SAFETY: A timer on our own window.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), NETWORK_TIMER);
            }
            return;
        }
        if before == Some(true) {
            self.offline_since = Some(Instant::now());
            // Fires a tick, which reads the network again.
            // SAFETY: A timer on our own window.
            unsafe {
                SetTimer(
                    Some(self.hwnd),
                    NETWORK_TIMER,
                    OFFLINE_GRACE.as_millis() as u32,
                    None,
                );
            }
        } else if !self.offline_told
            && self
                .offline_since
                .is_some_and(|since| since.elapsed() + Duration::from_millis(250) >= OFFLINE_GRACE)
        {
            self.offline_told = true;
            // SAFETY: A timer on our own window.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), NETWORK_TIMER);
            }
            self.network_cue(mascot::Act::Offline);
        }
    }

    fn network_cue(&mut self, act: mascot::Act) {
        let x = self
            .zones
            .iter()
            .find(|(_, _, action)| *action == Action::Network)
            .map_or(
                self.bounds.left + (self.bounds.right - self.bounds.left) / 2,
                |(left, right, _)| self.bounds.left + ((left + right) / 2.0) as i32,
            );
        self.cue = Some((act, x));
    }

    /// The icon before the app's name, `side` pixels square, as it is while
    /// its menu is `open` or closed; if it `moves`, it gets there from the
    /// other state. The ring fills, Windows' squares turn, and all dip.
    fn menu_icon(
        &self,
        gfx: &Gfx,
        look: &Look,
        shown: MenuBarIcon,
        side: f32,
        open: bool,
        moves: bool,
    ) -> Result<ContainerVisual> {
        let c = &gfx.compositor;
        let scale = look.scale;
        let ink = if look.light {
            rgba(0, 0, 0, 220)
        } else {
            rgba(255, 255, 255, 240)
        };
        let middle = Vector3::new(side / 2.0, side / 2.0, 0.0);
        let icon = c.CreateContainerVisual()?;
        icon.SetSize(Vector2::new(side, side))?;
        icon.SetCenterPoint(middle)?;
        let parts = icon.Children()?;
        match shown {
            MenuBarIcon::Windows => {
                let gap = (SQUARES_GAP * scale).round().max(1.0);
                let square = ((side - gap) / 2.0).floor();
                for column in 0..2u8 {
                    for row in 0..2u8 {
                        add_rounded_box(
                            c,
                            &parts,
                            f32::from(column) * (square + gap),
                            f32::from(row) * (square + gap),
                            square,
                            square,
                            0.0,
                            ink,
                            None,
                        )?;
                    }
                }
                // A quarter turn lands on the same squares.
                if moves {
                    let turn = c.CreateScalarKeyFrameAnimation()?;
                    turn.InsertKeyFrame(0.0, if open { 0.0 } else { 90.0 })?;
                    turn.InsertKeyFrame(1.0, if open { 90.0 } else { 0.0 })?;
                    turn.SetDuration(icon_time())?;
                    icon.StartAnimation(h!("RotationAngleInDegrees"), &turn)?;
                }
            }
            MenuBarIcon::Custom => {
                if let Some((_, image)) = &self.picture {
                    let brush = gfx.icon_brush(image, side as u32)?;
                    add_visual(c, &parts, &brush.cast()?, 0.0, 0.0, side, side)?;
                }
            }
            MenuBarIcon::Ring => {
                let line = CIRCLE_LINE * scale;
                let (ring, outline) = retained_rounded_box(
                    c,
                    &parts,
                    0.0,
                    0.0,
                    side,
                    side,
                    side / 2.0,
                    rgba(0, 0, 0, 0),
                    Some(ink),
                )?;
                // A line thicker than a border's, kept inside the circle.
                outline.SetOffset(Vector2::new(line / 2.0, line / 2.0))?;
                outline.SetSize(Vector2::new(side - line, side - line))?;
                outline.SetCornerRadius(Vector2::new((side - line) / 2.0, (side - line) / 2.0))?;
                ring.Shapes()?
                    .GetAt(0)?
                    .cast::<CompositionSpriteShape>()?
                    .SetStrokeThickness(line)?;
                // Solid while open: a disc that grows from its middle.
                let (disc, _) =
                    retained_rounded_box(c, &parts, 0.0, 0.0, side, side, side / 2.0, ink, None)?;
                disc.SetCenterPoint(middle)?;
                let rest = if open { 1.0 } else { 0.0 };
                disc.SetScale(Vector3::new(rest, rest, 1.0))?;
                if moves {
                    animate_scale(c, &disc.cast()?, &[(0.0, 1.0 - rest), (1.0, rest)])?;
                }
            }
        }
        if moves {
            animate_scale(c, &icon.cast()?, &[(0.0, 1.0), (0.4, ICON_DIP), (1.0, 1.0)])?;
        }
        Ok(icon)
    }

    /// Updates only the retained clock `SpriteVisual` when `look` differs from
    /// `self.look` solely in `clock` and the stabilized clock slot width is
    /// unchanged. Returns `Ok(false)` to fall back to a full `build()`.
    fn try_update_clock_in_place(&mut self, gfx: &Gfx, look: &mut Look) -> Result<bool> {
        let clock_only = self.look.as_mut().is_some_and(|old| {
            if old.clock == look.clock {
                return false;
            }
            std::mem::swap(&mut old.clock, &mut look.clock);
            let same = *old == *look;
            std::mem::swap(&mut old.clock, &mut look.clock);
            same
        });
        if !clock_only {
            return Ok(false);
        }
        let Some(retained) = &self.retained_clock else {
            return Ok(false);
        };
        let ink = if look.light { Ink::Dark } else { Ink::Light };
        let brush = gfx.text_brush_tabular(&look.clock, look.scale, false, ink)?;
        let new_slot = self
            .clock_width
            .stabilize(look.scale, &look.clock, brush.width);
        if (new_slot - retained.slot_width).abs() > f32::EPSILON {
            return Ok(false);
        }
        let visual_left = retained.right - brush.width;
        retained.visual.SetSize(Vector2 {
            X: brush.width,
            Y: brush.height,
        })?;
        retained.visual.SetOffset(Vector3 {
            X: visual_left.round(),
            Y: ((retained.bar_height - brush.height) / 2.0).round(),
            Z: 0.0,
        })?;
        retained.visual.SetBrush(&brush.brush)?;
        Ok(true)
    }

    fn build(&mut self, gfx: &Gfx, look: &Look) -> Result<()> {
        let c = &gfx.compositor;
        let scale = look.scale;
        let px = |logical: f32| (logical * scale).round();
        let screen = look.screen;
        let (width, height) = ((screen.right - screen.left) as f32, px(HEIGHT));
        let expanded_notch = look.widgets.island_style == IslandStyle::Notch
            && matches!(
                look.panel,
                Some(
                    Island::Music
                        | Island::Shelf
                        | Island::Timer
                        | Island::Clipboard
                        | Island::Usage
                )
            );
        let panel_bottom =
            height + if expanded_notch { 0.0 } else { px(PANEL_GAP) } + px(look.panel_height());
        let visual_height = if look.panel.is_some() {
            panel_bottom + px(PANEL_SHADOW_MARGIN)
        } else {
            height
        };
        let ink = if look.light { Ink::Dark } else { Ink::Light };

        let root = c.CreateContainerVisual()?;
        root.SetSize(Vector2 {
            X: width,
            Y: visual_height,
        })?;
        let layers = root.Children()?;
        // Without transparency the bar is solid, as macOS draws it with
        // "Reduce transparency".
        let fills = Theme::for_bar(appearance::Look {
            material: look.material,
            light: look.light,
            glass: look.glass,
        })
        .fills(gfx)?;
        for brush in &fills {
            let fill = c.CreateSpriteVisual()?;
            fill.SetSize(Vector2 {
                X: width,
                Y: height,
            })?;
            fill.SetBrush(brush)?;
            layers.InsertAtTop(&fill)?;
        }

        let place = |layers: &windows::UI::Composition::VisualCollection,
                     item: &LabelBrush,
                     left: f32|
         -> Result<SpriteVisual> {
            let visual = c.CreateSpriteVisual()?;
            visual.SetSize(Vector2 {
                X: item.width,
                Y: item.height,
            })?;
            visual.SetOffset(Vector3 {
                X: left.round(),
                Y: ((height - item.height) / 2.0).round(),
                Z: 0.0,
            })?;
            visual.SetBrush(&item.brush)?;
            layers.InsertAtTop(&visual)?;
            Ok(visual)
        };

        self.zones.clear();
        self.retained_clock = None;
        let mut left_end = px(SIDE_MARGIN);
        // The right edge of the icon, while it shows.
        let mut icon_end = None;
        self.icon_center = None;
        if look.widgets.circle {
            let shown = if look.widgets.icon == MenuBarIcon::Custom && self.picture.is_none() {
                MenuBarIcon::Ring
            } else {
                look.widgets.icon
            };
            let side = px(icon_side(shown));
            if look.held == Some(Action::SystemMenu) {
                let inset = px(8.0);
                add_rounded_box(
                    c,
                    &layers,
                    left_end - inset,
                    px(3.0),
                    side + inset * 2.0,
                    height - px(6.0),
                    (height - px(6.0)) / 2.0,
                    pressed_fill(look.light),
                    None,
                )?;
            }
            let open = look.held == Some(Action::SystemMenu);
            let was_open = self
                .look
                .as_ref()
                .is_some_and(|old| old.held == Some(Action::SystemMenu));
            let moves =
                open != was_open && look.widgets.icon_animation && system::animations_enabled();
            let top = ((height - side) / 2.0).round();
            let icon = self.menu_icon(gfx, look, shown, side, open, moves)?;
            icon.SetOffset(Vector3::new(left_end, top, 0.0))?;
            layers.InsertAtTop(&icon)?;
            self.icon_center = Some((left_end + side / 2.0, top + side / 2.0));
            left_end += side;
            icon_end = Some(left_end);
            if !look.app_name.is_empty() {
                left_end += px(CIRCLE_GAP);
            }
        }
        if !look.app_name.is_empty() {
            let name = gfx.text_brush_fitted(
                &look.app_name,
                scale,
                13.0,
                true,
                ink,
                px(220.0).min(width * 0.22),
            )?;
            let visual = place(&layers, &name, left_end)?;
            if look.dim_app {
                visual.SetOpacity(0.45)?;
            }
            left_end += name.width;
        }

        // Right side, from the edge inward.
        let slop = px(HIT_SLOP);
        let mut right = width - px(SIDE_MARGIN);
        let status = look.status;
        let symbol = |layers: &[(char, f32)]| gfx.glyph_brush(layers, scale, ink);
        let mut items: Vec<(LabelBrush, Action)> = Vec::new();
        // The notification bell, when chosen, takes the very end of the bar.
        if look.widgets.notifications {
            items.push((
                symbol(&[(glyph::NOTIFICATIONS, 1.0)])?,
                Action::Notifications,
            ));
        }
        let clock_brush = gfx.text_brush_tabular(&look.clock, scale, false, ink)?;
        let clock_slot_width = self
            .clock_width
            .stabilize(scale, &look.clock, clock_brush.width);
        items.push((clock_brush, Action::Clock));
        items.push((gfx.control_center_brush(scale, ink)?, Action::QuickSettings));
        // Privacy indicators, as the Windows tray shows them: something is
        // using the microphone or camera right now.
        let privacy = status.privacy;
        for (on, glyph, action) in [
            (privacy.microphone, glyph::MICROPHONE, Action::Microphone),
            (privacy.camera, glyph::CAMERA, Action::Camera),
        ] {
            if on {
                items.push((symbol(&[(glyph, 1.0)])?, action));
            }
        }
        if status.buttons.search {
            items.push((symbol(&[(glyph::SEARCH, 1.0)])?, Action::Search));
        }
        if look.widgets.clipboard {
            items.push((symbol(&[(glyph::CLIPBOARD, 1.0)])?, Action::Clipboard));
        }
        if status.bluetooth_on {
            items.push((symbol(&[(glyph::BLUETOOTH, 1.0)])?, Action::Bluetooth));
        }
        // The control center already opens all of quick settings: the network
        // icon goes straight to the list of networks (issue #55).
        match status.network {
            Network::Wifi { bars, has_internet } => {
                items.push((
                    gfx.wifi_brush(bars, has_internet, scale, ink)?,
                    Action::Network,
                ));
            }
            Network::Ethernet => {
                items.push((symbol(&[(glyph::ETHERNET, 1.0)])?, Action::Network));
            }
            Network::Offline => {
                items.push((symbol(&[(glyph::OFFLINE, 1.0)])?, Action::Network));
            }
        }
        if let Some(volume) = status.volume {
            let speaker = if volume.muted {
                glyph::MUTE
            } else {
                glyph::VOLUME[usize::from(volume.level.min(3))]
            };
            items.push((symbol(&[(speaker, 1.0)])?, Action::Sound));
        }
        let mut battery_label = None;
        if let Some(battery) = look.battery {
            let inline_percent = look.widgets.battery_percentage;
            if !inline_percent && status.battery_percentage {
                battery_label = Some((
                    items.len(),
                    gfx.text_brush(&format!("{}%", battery.percent), scale, false, ink)?,
                ));
            }
            items.push((
                gfx.battery_brush(
                    battery.percent,
                    battery.charging,
                    battery.saver,
                    inline_percent,
                    scale,
                    ink,
                )?,
                Action::Power,
            ));
        }
        let mut accessory_labels = Vec::new();
        for device in look.accessories.into_iter().flatten().rev() {
            let value = device
                .percent
                .map_or_else(|| "—".to_owned(), |percent| format!("{percent}%"));
            accessory_labels.push((items.len(), gfx.text_brush(&value, scale, false, ink)?));
            let icon = match device.kind {
                AccessoryKind::Mouse => glyph::MOUSE,
                AccessoryKind::Headset => glyph::HEADSET,
            };
            items.push((symbol(&[(icon, 1.0)])?, Action::AccessoryIndicator));
        }
        if let Some(language) = &look.input {
            items.push((
                gfx.text_brush(language, scale, false, ink)?,
                Action::InputLanguage,
            ));
        }
        // The notification area (antivirus, OneDrive, apps in the background)
        // lives only in the hidden taskbar; this arrow opens its menu.
        let arrow = tray_arrow(
            look.widgets.dynamic_arrow,
            look.held == Some(Action::HiddenIcons) || look.windows_tray,
        );
        items.push((symbol(&[(arrow, 1.0)])?, Action::HiddenIcons));
        let pinned_side = px(PINNED_TRAY_ICON).round().max(1.0);
        for (index, pinned) in look
            .pinned_tray
            .iter()
            .take(MAX_PINNED_TRAY)
            .enumerate()
            .rev()
        {
            let brush = if let Some(image) = &pinned.image {
                let tinted = look
                    .widgets
                    .tray_monochrome
                    .then(|| monochrome_icon(image, look.light));
                let surface = gfx.image_surface(tinted.as_ref().unwrap_or(image))?;
                let brush = c.CreateSurfaceBrushWithSurface(&surface)?;
                LabelBrush {
                    brush,
                    width: pinned_side,
                    height: pinned_side,
                }
            } else {
                symbol(&[('\u{ECAA}', 0.9)])?
            };
            items.push((brush, Action::PinnedTray(index as u8)));
        }
        if status.buttons.task_view {
            items.push((symbol(&[(glyph::TASK_VIEW, 1.0)])?, Action::TaskView));
        }
        if status.buttons.widgets {
            items.push((symbol(&[(glyph::WIDGETS, 1.0)])?, Action::Widgets));
        }
        let mut speaker = None;
        for (index, (item, action)) in items.iter().enumerate() {
            let zone_right = right;
            if let Some((_, label)) = battery_label
                .iter()
                .chain(accessory_labels.iter())
                .find(|(item_index, _)| *item_index == index)
            {
                right -= label.width;
                place(&layers, label, right)?;
                right -= px(6.0);
            }
            let slot_width = if *action == Action::Clock {
                clock_slot_width
            } else {
                item.width
            };
            let left = right - slot_width;
            if matches!(*action, Action::PinnedTray(_)) && left < left_end + px(24.0) {
                continue;
            }
            let open = *action == Action::Sound && look.panel == Some(Island::Volume);
            if look.held == Some(*action) || open {
                // As macOS marks the item whose panel is open.
                let inset = px(8.0);
                add_rounded_box(
                    c,
                    &layers,
                    left - inset,
                    px(3.0),
                    slot_width + inset * 2.0,
                    height - px(6.0),
                    (height - px(6.0)) / 2.0,
                    pressed_fill(look.light),
                    None,
                )?;
            }
            let visual_left = right - item.width;
            let visual = place(&layers, item, visual_left)?;
            if *action == Action::Clock {
                self.retained_clock = Some(RetainedClock {
                    visual,
                    right,
                    bar_height: height,
                    slot_width: clock_slot_width,
                });
            }
            if *action == Action::Sound {
                speaker = Some((left, left + item.width));
            }
            // The battery icon and its percentage form one control.
            // Accessory readings are passive status indicators, not controls.
            if *action != Action::AccessoryIndicator {
                self.zones.push((left - slop, zone_right + slop, *action));
            }
            right = left - px(ITEM_GAP);
        }

        // From the screen's edge, as macOS's Apple menu, so a flick of the
        // pointer into the corner finds it.
        if let Some(end) = icon_end.filter(|_| look.widgets.circle_menu) {
            self.zones.push((0.0, end + slop, Action::SystemMenu));
        }

        // The system monitor (issue #64), left of the status icons: two
        // small stacked columns, CPU over memory, then upload over download.
        if let Some(lines) = &look.monitor {
            let brushes = lines
                .iter()
                .map(|line| gfx.text_brush_sized(line, scale, MONITOR_FONT, false, ink))
                .collect::<Result<Vec<_>>>()?;
            if self.monitor_widths.0 != scale {
                self.monitor_widths = (scale, [0.0; 2]);
            }
            for (column, pair) in brushes.chunks(2).enumerate() {
                let widest = pair.iter().map(|brush| brush.width).fold(0.0, f32::max);
                self.monitor_widths.1[column] = self.monitor_widths.1[column].max(widest);
            }
            let widths = self.monitor_widths.1;
            let zone_right = right;
            let mut left = right;
            for column in [1, 0] {
                left -= widths[column];
                for (row, brush) in brushes[column * 2..column * 2 + 2].iter().enumerate() {
                    let top = if row == 0 {
                        height / 2.0 - brush.height + px(MONITOR_TUCK)
                    } else {
                        height / 2.0 - px(MONITOR_TUCK)
                    };
                    let visual = c.CreateSpriteVisual()?;
                    visual.SetSize(Vector2 {
                        X: brush.width,
                        Y: brush.height,
                    })?;
                    visual.SetOffset(Vector3 {
                        X: left.round(),
                        Y: top.round(),
                        Z: 0.0,
                    })?;
                    visual.SetBrush(&brush.brush)?;
                    layers.InsertAtTop(&visual)?;
                }
                if column == 1 {
                    left -= px(MONITOR_COLUMN_GAP);
                }
            }
            self.zones
                .push((left - slop, zone_right + slop, Action::SystemMonitor));
            right = left - px(ITEM_GAP);
        }

        self.island_hits.clear();
        self.volume_controls = None;
        self.progress_controls = None;
        self.visualizer = None;
        self.usage_viewport = None;
        self.triggers_span = Span::default();
        self.panel_span = Span::default();
        self.draw_island(gfx, look, &layers, width, height, left_end, right)?;
        let speaker_zone = speaker.filter(|_| look.panel == Some(Island::Volume));
        let previous = self.slider.take();
        let was_open = self
            .look
            .as_ref()
            .is_some_and(|old| old.panel == Some(Island::Volume));
        let moves = system::animations_enabled();
        if let Some((left, right)) = speaker_zone
            && look.status.volume.is_some()
        {
            let span = volume_span_under((left + right) / 2.0, width, look.scale);
            let geometry = island_geometry(span, height + px(PANEL_GAP), look);
            let theme = look.popup_theme();
            // What the slider hangs in, so that it moves as one.
            let slider = c.CreateContainerVisual()?;
            slider.SetSize(Vector2::new(width, visual_height))?;
            let content = popup_surface(
                gfx,
                theme,
                &slider.Children()?,
                geometry,
                px(look.panel_height()),
                span.width() / 2.0,
            )?;
            self.draw_volume_capsule(gfx, &content, geometry)?;
            layers.InsertAtTop(&slider)?;
            self.panel_span = span;
            self.end_fold();
            if moves && !was_open {
                // Out of the speaker, as the menus spring from their buttons.
                slider.SetCenterPoint(Vector3::new((left + right) / 2.0, height / 2.0, 0.0))?;
                menu::animate_spring(&slider, true)?;
            }
            self.slider = Some(slider);
        } else if let Some(slider) = previous.filter(|_| moves && look.panel.is_none()) {
            detach(&slider)?;
            menu::animate_spring(&slider, false)?;
            layers.InsertAtTop(&slider)?;
            self.folding = Some((slider, self.visual_height));
            // SAFETY: A timer on our own window.
            unsafe {
                SetTimer(Some(self.hwnd), FOLD_TIMER, menu::FOLD_MS, None);
            }
        } else if look.panel.is_some() {
            self.end_fold();
        } else if let Some((slider, _)) = &self.folding {
            // Redrawn midway: it carries on folding.
            detach(slider)?;
            layers.InsertAtTop(slider)?;
        }
        // While the slider is open, a click on the speaker reaches the bar
        // (to close it) instead of dismissing it first from the hook.
        let (speaker_left, speaker_right) = speaker_zone.unwrap_or_default();
        if let Some(drag) = self.volume_drag {
            let new_span = self.island_hits.iter().find_map(|hit| match hit.action {
                IslandAction::Volume(span) => Some(span),
                _ => None,
            });
            if new_span != Some(drag) {
                self.release_volume(None)?;
            }
        }
        if let Some(gesture) = &self.seek_gesture
            && !self
                .island_hits
                .iter()
                .any(|hit| matches!(hit.action, IslandAction::Seek(span) if span == gesture.span))
        {
            self.cancel_progress();
        }
        self.surface.SetSize(Vector2 {
            X: width,
            Y: visual_height,
        })?;
        let contents = self.surface.Children()?;
        contents.RemoveAll()?;
        contents.InsertAtTop(&root)?;
        self.visual_height = if self.panel_span.width() > 0.0 {
            visual_height as i32
        } else if let Some((_, folding)) = &self.folding {
            // Room to be seen leaving; clicks already pass through it.
            *folding
        } else {
            height as i32
        };
        self.bounds = RECT {
            bottom: screen.top + height as i32,
            ..screen
        };
        let clickable_height = if self.panel_span.width() > 0.0 {
            panel_bottom
        } else {
            height
        };
        let span = |left: f32, right: f32| (screen.left + left as i32, screen.left + right as i32);
        set_hit_zones(
            self.hwnd.0 as isize,
            Some(HitZones {
                bar_top: screen.top,
                bar_bottom: screen.top + height as i32,
                triggers: span(self.triggers_span.left, self.triggers_span.right),
                panel: span(self.panel_span.left, self.panel_span.right),
                panel_bottom: screen.top + clickable_height as i32,
                speaker: span(speaker_left, speaker_right),
            }),
        );
        self.place()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "The island is laid out between the measured bar items"
    )]
    fn draw_island(
        &mut self,
        gfx: &Gfx,
        look: &Look,
        layers: &VisualCollection,
        width: f32,
        bar_height: f32,
        left_end: f32,
        right_start: f32,
    ) -> Result<()> {
        let px = |logical: f32| (logical * look.scale).round();
        let style = look.widgets.island_style;
        let cover = if let Some(track) = &look.track {
            let cached =
                self.cover
                    .as_ref()
                    .is_some_and(|(source, _)| match (source, &track.artwork) {
                        (Some(old), Some(new)) => Arc::ptr_eq(old, new),
                        (None, None) => true,
                        _ => false,
                    });
            if !cached {
                self.cover = media::artwork(track)
                    .map(|image| {
                        let surface = gfx.image_surface(image)?;
                        Ok::<_, anyhow::Error>((
                            track.artwork.clone(),
                            gfx.compositor.CreateSurfaceBrushWithSurface(&surface)?,
                        ))
                    })
                    .transpose()?;
            }
            self.cover.as_ref().map(|(_, brush)| brush.clone())
        } else {
            self.cover = None;
            None
        };
        let prepared_music = if style == IslandStyle::Bubble
            && let Some(track) = &look.track
        {
            Some(prepare_bubble_music(
                gfx,
                look.scale,
                look.light,
                track,
                look.widgets.island_music_visualizer,
            )?)
        } else {
            None
        };
        let triggers = match style {
            IslandStyle::Notch => trigger_layout(
                Span {
                    left: left_end + px(8.0),
                    right: right_start - px(8.0),
                },
                width / 2.0,
                look.scale,
                look.track.is_some(),
                look.active_providers.count(),
            ),
            IslandStyle::Bubble => bubble_trigger_layout(
                Span {
                    left: left_end + px(8.0),
                    right: right_start,
                },
                look.scale,
                prepared_music.as_ref().map(|music| music.width),
                look.active_providers.count(),
            ),
        };
        let [(_, music), (_, usage)] = triggers;
        let show_shelf_badge =
            look.widgets.island_shelf && (look.shelf_count > 0 || look.shelf_drag_active);
        let show_timer_badge = look.widgets.island_timer && look.timer_active;
        let expanded_tabs = look.island_availability().expanded_tabs();

        // Unified NotchPixel-style expansion: when `IslandStyle::Notch` is expanded,
        // the notch itself grows seamlessly from y = 0 (curved top ears + rounded bottom)
        // instead of detaching into a separate floating popup below the bar.
        if style == IslandStyle::Notch
            && let Some(
                kind @ (Island::Music
                | Island::Shelf
                | Island::Timer
                | Island::Clipboard
                | Island::Usage),
            ) = look.panel
        {
            let desired = px(match kind {
                Island::Shelf => 460.0,
                Island::Timer | Island::Clipboard => 430.0,
                Island::Music => 400.0,
                Island::Usage | Island::Volume => ISLAND_EXPANDED_WIDTH,
            });
            let notch_w = desired.min(width);
            let notch_left = ((width - notch_w) / 2.0)
                .clamp(0.0, (width - notch_w).max(0.0))
                .round();
            let notch_span = Span {
                left: notch_left,
                right: notch_left + notch_w,
            };
            self.panel_span = notch_span;
            let active_span = self.panel_span;
            self.triggers_span = active_span;
            let panel_h = px(look.panel_height());
            let total_h = bar_height + panel_h;
            let notch_geo = island_geometry(active_span, 0.0, look);
            let surface = island_surface(gfx, look, layers, notch_geo, total_h)?;
            island::draw_notch_tab_bar(
                gfx,
                &surface,
                notch_geo,
                bar_height,
                kind,
                &expanded_tabs,
                &mut self.island_hits,
            )?;

            let body_geo = island_geometry(active_span, bar_height, look);
            let body_container = gfx.compositor.CreateContainerVisual()?;
            body_container.SetOffset(Vector3::new(0.0, bar_height, 0.0))?;
            body_container.SetSize(Vector2::new(active_span.width(), panel_h))?;
            surface.InsertAtTop(&body_container)?;
            let body_layers = body_container.Children()?;

            match kind {
                Island::Shelf => {
                    shelf::draw_shelf_panel(
                        gfx,
                        &body_layers,
                        body_geo,
                        panel_h,
                        self.shelf.entries(),
                        look.shelf_page,
                        look.shelf_drag_active,
                        &mut self.island_hits,
                    )?;
                }
                Island::Timer => {
                    timer::draw_timer_panel(
                        gfx,
                        &body_layers,
                        body_geo,
                        &self.focus_timer,
                        look.timer_action_picker,
                        self.timer_app_target.as_deref(),
                        Instant::now(),
                        &mut self.island_hits,
                    )?;
                }
                Island::Clipboard => {
                    clipboard::draw_clipboard_panel(
                        gfx,
                        &body_layers,
                        body_geo,
                        &self.clipboard_entries,
                        &mut self.island_hits,
                    )?;
                }
                Island::Music => {
                    if let Some(track) = &look.track {
                        self.draw_player(gfx, &body_layers, body_geo, track, cover.as_ref())?;
                        self.draw_inline_volume(gfx, &body_layers, body_geo)?;
                    }
                }
                Island::Usage => {
                    let providers = island_providers(look);
                    self.draw_usage_panel(gfx, &body_layers, body_geo, panel_h, look, &providers)?;
                }
                Island::Volume => {}
            }
            return Ok(());
        }
        // Priority #2 (Alert/Toast): temporary 1.8s clipboard copy toast pill on collapsed Island.
        if look.panel.is_none()
            && look.widgets.island_clipboard_toast
            && let Some(toast) = &self.clipboard_toast
        {
            let bounds = Span {
                left: left_end + px(8.0),
                right: match style {
                    IslandStyle::Notch => right_start - px(8.0),
                    IslandStyle::Bubble => right_start,
                },
            };
            let toast_w = px(match style {
                IslandStyle::Notch => 164.0,
                IslandStyle::Bubble => 142.0,
            })
            .min(bounds.width());
            if toast_w >= px(64.0) {
                let left = match style {
                    IslandStyle::Notch => (width / 2.0 - toast_w / 2.0)
                        .clamp(bounds.left, (bounds.right - toast_w).max(bounds.left))
                        .round(),
                    IslandStyle::Bubble => (bounds.right - toast_w).max(bounds.left).round(),
                };
                let toast_span = Span {
                    left,
                    right: left + toast_w,
                };
                self.triggers_span = toast_span;
                let geo = island_geometry(toast_span, 0.0, look);
                let (compact, compact_height) = match style {
                    IslandStyle::Notch => (
                        island_surface(gfx, look, layers, geo, bar_height)?,
                        bar_height,
                    ),
                    IslandStyle::Bubble => bubble_surface(gfx, look, layers, geo, bar_height)?,
                };
                clipboard::draw_compact_toast(gfx, &compact, geo, compact_height, toast)?;
                self.island_hits.push(IslandHit {
                    bounds: (toast_span.left, 0.0, toast_span.right, bar_height),
                    action: IslandAction::Toggle(Island::Clipboard),
                });
                return Ok(());
            }
        }
        let (Some(first), Some(last)) = (music.or(usage), usage.or(music)) else {
            let need_pill = show_timer_badge
                || show_shelf_badge
                || look.widgets.island_always_visible
                || matches!(
                    look.panel,
                    Some(Island::Shelf | Island::Timer | Island::Clipboard)
                );
            if need_pill {
                let bounds = Span {
                    left: left_end + px(8.0),
                    right: match style {
                        IslandStyle::Notch => right_start - px(8.0),
                        IslandStyle::Bubble => right_start,
                    },
                };
                let pill_w = px(match style {
                    IslandStyle::Notch => {
                        if show_timer_badge {
                            112.0
                        } else {
                            IDLE_NOTCH_WIDTH
                        }
                    }
                    IslandStyle::Bubble => {
                        if show_timer_badge {
                            76.0
                        } else if show_shelf_badge {
                            58.0
                        } else {
                            IDLE_BUBBLE_WIDTH
                        }
                    }
                });
                if bounds.width() >= pill_w {
                    let left = match style {
                        IslandStyle::Notch => (width / 2.0 - pill_w / 2.0)
                            .clamp(bounds.left, (bounds.right - pill_w).max(bounds.left))
                            .round(),
                        IslandStyle::Bubble => (bounds.right - pill_w).max(bounds.left).round(),
                    };
                    let pill_span = Span {
                        left,
                        right: left + pill_w,
                    };
                    self.triggers_span = pill_span;
                    let geometry = island_geometry(pill_span, 0.0, look);
                    let (compact, compact_height) = match style {
                        IslandStyle::Notch => (
                            island_surface(gfx, look, layers, geometry, bar_height)?,
                            bar_height,
                        ),
                        IslandStyle::Bubble => {
                            bubble_surface(gfx, look, layers, geometry, bar_height)?
                        }
                    };
                    if show_timer_badge {
                        timer::draw_compact_timer(
                            gfx,
                            &compact,
                            geometry,
                            compact_height,
                            0.0,
                            &self.focus_timer,
                            Instant::now(),
                        )?;
                        self.island_hits.push(IslandHit {
                            bounds: (pill_span.left, 0.0, pill_span.right, bar_height),
                            action: IslandAction::Toggle(Island::Timer),
                        });
                    } else if show_shelf_badge {
                        shelf::draw_compact_shelf(
                            gfx,
                            &compact,
                            geometry,
                            compact_height,
                            look.shelf_count,
                            look.shelf_drag_active,
                        )?;
                        self.island_hits.push(IslandHit {
                            bounds: (pill_span.left, 0.0, pill_span.right, bar_height),
                            action: IslandAction::Toggle(Island::Shelf),
                        });
                    } else {
                        island::draw_idle_pill(gfx, &compact, geometry, compact_height)?;
                        let fallback_tab = if look.widgets.island_shelf {
                            Some(Island::Shelf)
                        } else if look.widgets.island_timer {
                            Some(Island::Timer)
                        } else {
                            None
                        };
                        if let Some(tab) = fallback_tab {
                            self.island_hits.push(IslandHit {
                                bounds: (pill_span.left, 0.0, pill_span.right, bar_height),
                                action: IslandAction::Toggle(tab),
                            });
                        }
                    }
                    if look.panel == Some(Island::Shelf) {
                        self.draw_shelf_expanded(
                            gfx,
                            look,
                            layers,
                            width,
                            bar_height,
                            pill_span,
                            &expanded_tabs,
                        )?;
                    } else if look.panel == Some(Island::Timer) {
                        self.draw_timer_expanded(
                            gfx,
                            look,
                            layers,
                            width,
                            bar_height,
                            pill_span,
                            &expanded_tabs,
                        )?;
                    } else if look.panel == Some(Island::Clipboard) {
                        self.draw_clipboard_expanded(
                            gfx,
                            look,
                            layers,
                            width,
                            bar_height,
                            pill_span,
                            &expanded_tabs,
                        )?;
                    }
                }
            }
            return Ok(());
        };
        let right_limit = match style {
            IslandStyle::Notch => right_start - px(8.0),
            IslandStyle::Bubble => right_start,
        };
        let mut cursor_right = last.right;
        let timer_segment = if show_timer_badge {
            let seg_w = px(if style == IslandStyle::Notch && !show_shelf_badge {
                92.0
            } else {
                78.0
            });
            let gap = px(6.0);
            if cursor_right + gap + seg_w <= right_limit {
                let seg = Span {
                    left: cursor_right + gap,
                    right: cursor_right + gap + seg_w,
                };
                cursor_right = seg.right;
                Some(seg)
            } else {
                None
            }
        } else {
            None
        };
        let shelf_segment = if show_shelf_badge {
            let seg_w = px(54.0);
            let gap = px(6.0);
            if cursor_right + gap + seg_w <= right_limit {
                let seg = Span {
                    left: cursor_right + gap,
                    right: cursor_right + gap + seg_w,
                };
                cursor_right = seg.right;
                Some(seg)
            } else {
                None
            }
        } else {
            None
        };
        self.triggers_span = Span {
            left: first.left,
            right: cursor_right,
        };
        let geometry = island_geometry(self.triggers_span, 0.0, look);
        let (compact, compact_height, divider_inset) = match style {
            IslandStyle::Notch => (
                island_surface(gfx, look, layers, geometry, bar_height)?,
                bar_height,
                px(7.0),
            ),
            IslandStyle::Bubble => {
                let (surface, pill_height) =
                    bubble_surface(gfx, look, layers, geometry, bar_height)?;
                (surface, pill_height, px(5.0))
            }
        };
        let divider = music
            .zip(usage)
            .map(|(music, usage)| ((music.right + usage.left) / 2.0).round());
        let c = &gfx.compositor;
        if let Some(x) = divider {
            add_visual(
                c,
                &compact,
                &c.CreateColorBrushWithColor(geometry.border())?.cast()?,
                x - self.triggers_span.left,
                divider_inset,
                px(1.0).max(1.0),
                (compact_height - 2.0 * divider_inset).max(1.0),
            )?;
        }
        if let Some(seg) = timer_segment {
            let sep_x = ((last.right + seg.left) / 2.0).round();
            add_visual(
                c,
                &compact,
                &c.CreateColorBrushWithColor(geometry.border())?.cast()?,
                sep_x - self.triggers_span.left,
                divider_inset,
                px(1.0).max(1.0),
                (compact_height - 2.0 * divider_inset).max(1.0),
            )?;
            let seg_geo = island_geometry(seg, 0.0, look);
            let seg_vis = c.CreateContainerVisual()?;
            seg_vis.SetSize(Vector2::new(seg_geo.width, compact_height))?;
            seg_vis.SetOffset(Vector3::new(seg.left - self.triggers_span.left, 0.0, 0.0))?;
            let seg_content = seg_vis.Children()?;
            compact.InsertAtTop(&seg_vis)?;
            let right_inset = if style == IslandStyle::Notch && shelf_segment.is_none() {
                px(14.0)
            } else {
                0.0
            };
            timer::draw_compact_timer(
                gfx,
                &seg_content,
                seg_geo,
                compact_height,
                right_inset,
                &self.focus_timer,
                Instant::now(),
            )?;
            self.island_hits.push(IslandHit {
                bounds: (sep_x, 0.0, seg.right, bar_height),
                action: IslandAction::Toggle(Island::Timer),
            });
        }
        if let Some(seg) = shelf_segment {
            let prev_right = timer_segment.map_or(last.right, |t| t.right);
            let sep_x = ((prev_right + seg.left) / 2.0).round();
            add_visual(
                c,
                &compact,
                &c.CreateColorBrushWithColor(geometry.border())?.cast()?,
                sep_x - self.triggers_span.left,
                divider_inset,
                px(1.0).max(1.0),
                (compact_height - 2.0 * divider_inset).max(1.0),
            )?;
            let seg_geo = island_geometry(seg, 0.0, look);
            let seg_vis = c.CreateContainerVisual()?;
            seg_vis.SetSize(Vector2::new(seg_geo.width, compact_height))?;
            seg_vis.SetOffset(Vector3::new(seg.left - self.triggers_span.left, 0.0, 0.0))?;
            let seg_content = seg_vis.Children()?;
            compact.InsertAtTop(&seg_vis)?;
            shelf::draw_compact_shelf(
                gfx,
                &seg_content,
                seg_geo,
                compact_height,
                look.shelf_count,
                look.shelf_drag_active,
            )?;
            self.island_hits.push(IslandHit {
                bounds: (sep_x, 0.0, seg.right, bar_height),
                action: IslandAction::Toggle(Island::Shelf),
            });
        }
        let providers = island_providers(look);
        for (kind, span) in triggers {
            let Some(span) = span else {
                continue;
            };
            let geometry = island_geometry(span, 0.0, look);
            let segment = c.CreateContainerVisual()?;
            segment.SetSize(Vector2::new(geometry.width, compact_height))?;
            segment.SetOffset(Vector3::new(span.left - self.triggers_span.left, 0.0, 0.0))?;
            let content = segment.Children()?;
            compact.InsertAtTop(&segment)?;
            match kind {
                Island::Music => {
                    if let Some(track) = &look.track {
                        match style {
                            IslandStyle::Notch => {
                                self.visualizer = draw_compact_player(
                                    gfx,
                                    &content,
                                    geometry,
                                    geometry.width,
                                    compact_height,
                                    track,
                                    cover.as_ref(),
                                    look.widgets.island_music_visualizer,
                                )?;
                            }
                            IslandStyle::Bubble => {
                                if let Some(prepared) = &prepared_music {
                                    self.visualizer = draw_bubble_player(
                                        gfx,
                                        &content,
                                        geometry,
                                        compact_height,
                                        track,
                                        prepared,
                                        cover.as_ref(),
                                        look.widgets.island_music_visualizer,
                                    )?;
                                }
                            }
                        }
                    }
                }
                Island::Shelf | Island::Timer | Island::Clipboard | Island::Volume => {}
                Island::Usage => {
                    let anchors = match style {
                        IslandStyle::Notch => {
                            draw_compact_usage(gfx, &content, geometry, compact_height, &providers)?
                        }
                        IslandStyle::Bubble => {
                            draw_bubble_usage(gfx, &content, geometry, compact_height, &providers)?
                        }
                    };
                    self.usage_anchors = anchors
                        .into_iter()
                        .map(|(provider, x)| (provider, look.screen.left + (span.left + x) as i32))
                        .collect();
                }
            }
            let (left, right) = match kind {
                Island::Music => (span.left, divider.unwrap_or(span.right)),
                Island::Usage => (divider.unwrap_or(span.left), span.right),
                Island::Shelf | Island::Timer | Island::Clipboard | Island::Volume => {
                    (span.left, span.right)
                }
            };
            self.island_hits.push(IslandHit {
                bounds: (left, 0.0, right, bar_height),
                action: IslandAction::Toggle(kind),
            });
            if look.panel != Some(kind) {
                continue;
            }
            let desired = px(match kind {
                Island::Music | Island::Shelf | Island::Timer | Island::Clipboard => 360.0,
                Island::Usage | Island::Volume => ISLAND_EXPANDED_WIDTH,
            });
            self.panel_span = match style {
                IslandStyle::Notch => panel_span(span, width, desired),
                IslandStyle::Bubble => bubble_panel_span(self.triggers_span, width, desired),
            };
            let volume_span = if kind == Island::Music && look.status.volume.is_some() {
                let (music, volume) = volume_popover_layout(self.panel_span, width, look.scale);
                self.panel_span = music;
                Some(volume)
            } else {
                None
            };
            let geometry = island_geometry(self.panel_span, bar_height + px(PANEL_GAP), look);
            let height = px(look.panel_height());
            let theme = look.popup_theme();
            let content = popup_surface(gfx, theme, layers, geometry, height, px(PANEL_RADIUS))?;
            let tab_offset = island::draw_tab_bar(
                gfx,
                &content,
                geometry,
                kind,
                &expanded_tabs,
                &mut self.island_hits,
            )?;
            let body_geometry = IslandGeometry {
                top: geometry.top + tab_offset,
                ..geometry
            };
            let body_height = (height - tab_offset).max(0.0);
            let body_layers = if tab_offset > 0.0 {
                let container = c.CreateContainerVisual()?;
                container.SetOffset(Vector3::new(0.0, tab_offset, 0.0))?;
                container.SetSize(Vector2::new(geometry.width, body_height))?;
                content.InsertAtTop(&container)?;
                container.Children()?
            } else {
                content
            };
            match kind {
                Island::Music => {
                    if let Some(track) = &look.track {
                        self.draw_player(gfx, &body_layers, body_geometry, track, cover.as_ref())?;
                    }
                    if let Some(span) = volume_span {
                        let volume_geometry = island_geometry(span, geometry.top, look);
                        let volume_content = popup_surface(
                            gfx,
                            theme,
                            layers,
                            volume_geometry,
                            height,
                            span.width() / 2.0,
                        )?;
                        self.draw_volume_capsule(gfx, &volume_content, volume_geometry)?;
                        // Keep the small bridge between surfaces interactive,
                        // so moving towards the volume does not dismiss it.
                        self.panel_span.left = self.panel_span.left.min(span.left);
                        self.panel_span.right = self.panel_span.right.max(span.right);
                    }
                }
                Island::Usage => self.draw_usage_panel(
                    gfx,
                    &body_layers,
                    body_geometry,
                    body_height,
                    look,
                    &providers,
                )?,
                Island::Shelf | Island::Timer | Island::Clipboard | Island::Volume => {}
            }
        }
        if look.panel == Some(Island::Shelf) {
            let anchor = shelf_segment.unwrap_or(self.triggers_span);
            self.draw_shelf_expanded(gfx, look, layers, width, bar_height, anchor, &expanded_tabs)?;
        } else if look.panel == Some(Island::Timer) {
            let anchor = timer_segment.unwrap_or(self.triggers_span);
            self.draw_timer_expanded(gfx, look, layers, width, bar_height, anchor, &expanded_tabs)?;
        } else if look.panel == Some(Island::Clipboard) {
            self.draw_clipboard_expanded(
                gfx,
                look,
                layers,
                width,
                bar_height,
                self.triggers_span,
                &expanded_tabs,
            )?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_clipboard_expanded(
        &mut self,
        gfx: &Gfx,
        look: &Look,
        layers: &VisualCollection,
        width: f32,
        bar_height: f32,
        anchor: Span,
        expanded_tabs: &[Island],
    ) -> Result<()> {
        let px = |logical: f32| (logical * look.scale).round();
        let desired = px(380.0);
        self.panel_span = match look.widgets.island_style {
            IslandStyle::Notch => panel_span(anchor, width, desired),
            IslandStyle::Bubble => bubble_panel_span(self.triggers_span, width, desired),
        };
        let geometry = island_geometry(self.panel_span, bar_height + px(PANEL_GAP), look);
        let height = px(look.panel_height());
        let theme = look.popup_theme();
        let content = popup_surface(gfx, theme, layers, geometry, height, px(PANEL_RADIUS))?;
        let tab_offset = island::draw_tab_bar(
            gfx,
            &content,
            geometry,
            Island::Clipboard,
            expanded_tabs,
            &mut self.island_hits,
        )?;
        let body_geometry = IslandGeometry {
            top: geometry.top + tab_offset,
            ..geometry
        };
        let body_height = (height - tab_offset).max(0.0);
        let body_layers = if tab_offset > 0.0 {
            let container = gfx.compositor.CreateContainerVisual()?;
            container.SetOffset(Vector3::new(0.0, tab_offset, 0.0))?;
            container.SetSize(Vector2::new(geometry.width, body_height))?;
            content.InsertAtTop(&container)?;
            container.Children()?
        } else {
            content
        };
        clipboard::draw_clipboard_panel(
            gfx,
            &body_layers,
            body_geometry,
            &self.clipboard_entries,
            &mut self.island_hits,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_timer_expanded(
        &mut self,
        gfx: &Gfx,
        look: &Look,
        layers: &VisualCollection,
        width: f32,
        bar_height: f32,
        anchor: Span,
        expanded_tabs: &[Island],
    ) -> Result<()> {
        let px = |logical: f32| (logical * look.scale).round();
        let desired = px(380.0);
        self.panel_span = match look.widgets.island_style {
            IslandStyle::Notch => panel_span(anchor, width, desired),
            IslandStyle::Bubble => bubble_panel_span(self.triggers_span, width, desired),
        };
        let geometry = island_geometry(self.panel_span, bar_height + px(PANEL_GAP), look);
        let height = px(look.panel_height());
        let theme = look.popup_theme();
        let content = popup_surface(gfx, theme, layers, geometry, height, px(PANEL_RADIUS))?;
        let tab_offset = island::draw_tab_bar(
            gfx,
            &content,
            geometry,
            Island::Timer,
            expanded_tabs,
            &mut self.island_hits,
        )?;
        let body_geometry = IslandGeometry {
            top: geometry.top + tab_offset,
            ..geometry
        };
        let body_height = (height - tab_offset).max(0.0);
        let body_layers = if tab_offset > 0.0 {
            let container = gfx.compositor.CreateContainerVisual()?;
            container.SetOffset(Vector3::new(0.0, tab_offset, 0.0))?;
            container.SetSize(Vector2::new(geometry.width, body_height))?;
            content.InsertAtTop(&container)?;
            container.Children()?
        } else {
            content
        };
        timer::draw_timer_panel(
            gfx,
            &body_layers,
            body_geometry,
            &self.focus_timer,
            look.timer_action_picker,
            self.timer_app_target.as_deref(),
            Instant::now(),
            &mut self.island_hits,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_shelf_expanded(
        &mut self,
        gfx: &Gfx,
        look: &Look,
        layers: &VisualCollection,
        width: f32,
        bar_height: f32,
        anchor: Span,
        expanded_tabs: &[Island],
    ) -> Result<()> {
        let px = |logical: f32| (logical * look.scale).round();
        let desired = px(360.0);
        self.panel_span = match look.widgets.island_style {
            IslandStyle::Notch => panel_span(anchor, width, desired),
            IslandStyle::Bubble => bubble_panel_span(self.triggers_span, width, desired),
        };
        let geometry = island_geometry(self.panel_span, bar_height + px(PANEL_GAP), look);
        let height = px(look.panel_height());
        let theme = look.popup_theme();
        let content = popup_surface(gfx, theme, layers, geometry, height, px(PANEL_RADIUS))?;
        let tab_offset = island::draw_tab_bar(
            gfx,
            &content,
            geometry,
            Island::Shelf,
            expanded_tabs,
            &mut self.island_hits,
        )?;
        let body_geometry = IslandGeometry {
            top: geometry.top + tab_offset,
            ..geometry
        };
        let body_height = (height - tab_offset).max(0.0);
        let body_layers = if tab_offset > 0.0 {
            let container = gfx.compositor.CreateContainerVisual()?;
            container.SetOffset(Vector3::new(0.0, tab_offset, 0.0))?;
            container.SetSize(Vector2::new(geometry.width, body_height))?;
            content.InsertAtTop(&container)?;
            container.Children()?
        } else {
            content
        };
        shelf::draw_shelf_panel(
            gfx,
            &body_layers,
            body_geometry,
            body_height,
            self.shelf.entries(),
            look.shelf_page,
            look.shelf_drag_active,
            &mut self.island_hits,
        )
    }

    fn draw_usage_panel(
        &mut self,
        gfx: &Gfx,
        content: &VisualCollection,
        geometry: IslandGeometry,
        island_height: f32,
        look: &Look,
        providers: &[IslandProvider<'_>],
    ) -> Result<()> {
        let c = &gfx.compositor;
        let scale = geometry.scale;
        let px = |v| geometry.px(v);
        let island_width = geometry.width;
        let ink = geometry.ink();
        let title = strings::text();
        add_panel_text(
            gfx,
            content,
            title.usage_title,
            px(28.0),
            px(15.0),
            scale,
            13.0,
            true,
            ink,
            0.94,
        )?;
        let button_text = if look.usage_refreshing {
            title.usage_refreshing
        } else {
            title.usage_refresh
        };
        let button_label = gfx.text_brush_sized(button_text, scale, 11.5, true, ink)?;
        let button_width = button_label.width + px(20.0);
        let button_height = px(27.0);
        let button_left = island_width - px(23.0) - button_width;
        let button_top = px(8.0);
        add_rounded_box(
            c,
            content,
            button_left,
            button_top,
            button_width,
            button_height,
            px(13.5),
            geometry.control_fill(),
            Some(geometry.border()),
        )?;
        add_visual(
            c,
            content,
            &button_label.brush.cast()?,
            button_left + px(10.0),
            button_top + (button_height - button_label.height) / 2.0,
            button_label.width,
            button_label.height,
        )?;
        if !look.usage_refreshing {
            self.island_hits.push(geometry.hit(
                button_left,
                button_top,
                button_width,
                button_height,
                IslandAction::Refresh,
            ));
        }
        let body_top = px(42.0);
        let body_height = (island_height - body_top - px(26.0)).max(0.0);
        let content_height =
            px((look.panel_content_height() - look.panel_tab_bar_height() - 68.0).max(0.0));
        let maximum = ((content_height - body_height) / scale).max(0.0);
        self.usage_scroll = self.usage_scroll.clamp(0.0, maximum);
        let viewport = c.CreateContainerVisual()?;
        viewport.SetOffset(Vector3::new(0.0, body_top, 0.0))?;
        viewport.SetSize(Vector2::new(island_width, body_height))?;
        viewport.SetClip(&c.CreateInsetClip()?)?;
        let body = c.CreateContainerVisual()?;
        body.SetSize(Vector2::new(island_width, content_height))?;
        body.SetOffset(Vector3::new(0.0, -px(self.usage_scroll), 0.0))?;
        viewport.Children()?.InsertAtTop(&body)?;
        content.InsertAtTop(&viewport)?;
        let rows = body.Children()?;
        let mut row_top = 6.0;
        for (provider, usage, accent) in providers {
            let y = px(row_top);
            row_top += usage_row_height(usage);
            let inset = px(23.0);
            add_visual(
                c,
                &rows,
                &c.CreateColorBrushWithColor(geometry.border())?.cast()?,
                inset,
                y - px(6.0),
                island_width - 2.0 * inset,
                1.0,
            )?;
            draw_usage_row(
                gfx,
                &rows,
                *provider,
                usage,
                *accent,
                scale,
                look.light,
                island_width,
                y,
            )?;
        }
        let bounds = (
            geometry.left,
            geometry.top + body_top,
            geometry.left + island_width,
            geometry.top + body_top + body_height,
        );
        if maximum > 0.0 {
            let [up, down] = [
                ('\u{E70E}', body_top + px(2.0), -1),
                ('\u{E70D}', body_top + body_height - px(22.0), 1),
            ]
            .map(|(symbol, top, direction)| -> Result<SpriteVisual> {
                let label = gfx.glyph_brush(&[(symbol, 1.0)], scale * 0.7, ink)?;
                let visual = add_visual(
                    c,
                    content,
                    &label.brush.cast()?,
                    island_width - px(22.0) + (px(18.0) - label.width) / 2.0,
                    top + (px(20.0) - label.height) / 2.0,
                    label.width,
                    label.height,
                )?;
                self.island_hits.push(geometry.hit(
                    island_width - px(22.0),
                    top,
                    px(18.0),
                    px(20.0),
                    IslandAction::ScrollUsage(direction),
                ));
                Ok(visual)
            });
            self.usage_viewport = Some(UsageViewport {
                content: body,
                maximum,
                scale,
                bounds,
                up: up?,
                down: down?,
            });
            self.position_usage_body()?;
        }
        let newest_age = providers
            .iter()
            .filter_map(|provider| provider.1.age_minutes())
            .min();
        if let Some(minutes) = newest_age {
            let status = format!("{} {minutes} min", title.usage_updated);
            let label = gfx.text_brush_sized(&status, scale, 11.0, false, ink)?;
            add_visual(
                c,
                content,
                &label.brush.cast()?,
                (island_width - label.width) / 2.0,
                island_height - px(21.0),
                label.width,
                label.height,
            )?
            .SetOpacity(0.53)?;
        }
        Ok(())
    }

    fn draw_player(
        &mut self,
        gfx: &Gfx,
        layers: &VisualCollection,
        geometry: IslandGeometry,
        track: &Track,
        cover: Option<&CompositionSurfaceBrush>,
    ) -> Result<()> {
        let px = |v| geometry.px(v);
        let c = &gfx.compositor;
        let ink = geometry.ink();
        add_panel_text(
            gfx,
            layers,
            strings::text().media_title,
            px(26.0),
            px(15.0),
            geometry.scale,
            12.5,
            true,
            ink,
            0.88,
        )?;
        let chevron = gfx.glyph_brush(&[('', 0.72)], geometry.scale, ink)?;
        let x = geometry.width - px(22.0) - chevron.width;
        add_visual(
            c,
            layers,
            &chevron.brush.cast()?,
            x,
            (px(46.0) - chevron.height) / 2.0,
            chevron.width,
            chevron.height,
        )?;
        self.island_hits.push(geometry.hit(
            x - px(6.0),
            px(7.0),
            chevron.width + px(12.0),
            px(32.0),
            IslandAction::Toggle(Island::Music),
        ));
        let accent = track_accent_color(track, geometry.light);
        let tile = px(40.0);
        let cover_x = px(25.0);
        let cover_y = px(42.0);
        if let Some(cover) = cover {
            // Subtle accent glow halo behind the 40px album cover.
            add_rounded_box(
                c,
                layers,
                cover_x - px(2.0),
                cover_y - px(2.0),
                tile + px(4.0),
                tile + px(4.0),
                px(10.0),
                rgba(
                    accent.R,
                    accent.G,
                    accent.B,
                    if geometry.light { 42 } else { 56 },
                ),
                Some(rgba(accent.R, accent.G, accent.B, 110)),
            )?;
            let cover_visual = add_visual(c, layers, &cover.cast()?, cover_x, cover_y, tile, tile)?;
            let clip_geo = c.CreateRoundedRectangleGeometry()?;
            clip_geo.SetSize(Vector2::new(tile, tile))?;
            clip_geo.SetCornerRadius(Vector2::new(px(8.0), px(8.0)))?;
            cover_visual.SetClip(&c.CreateGeometricClipWithGeometry(&clip_geo)?)?;
        }
        let text_x = cover_x + tile + px(11.0);
        let available = (geometry.width - text_x - px(24.0)).max(px(60.0));
        let title = gfx.text_brush_fitted(
            track_title(track),
            geometry.scale,
            13.0,
            true,
            ink,
            available,
        )?;
        let title_y = if track.artist.trim().is_empty() {
            cover_y + (tile - title.height) / 2.0
        } else {
            cover_y + px(3.0)
        };
        add_visual(
            c,
            layers,
            &title.brush.cast()?,
            text_x,
            title_y,
            title.width,
            title.height,
        )?;
        if !track.artist.trim().is_empty() {
            let artist =
                gfx.text_brush_fitted(&track.artist, geometry.scale, 11.0, false, ink, available)?;
            add_visual(
                c,
                layers,
                &artist.brush.cast()?,
                text_x,
                cover_y + px(21.0),
                artist.width,
                artist.height,
            )?
            .SetOpacity(0.69)?;
        }
        let center = geometry.width / 2.0;
        for (control, glyph, enabled, offset) in [
            (MediaControl::Previous, '\u{E892}', track.previous, -44.0),
            (
                MediaControl::PlayPause,
                if track.playing {
                    '\u{E769}'
                } else {
                    '\u{E768}'
                },
                track.toggle,
                0.0,
            ),
            (MediaControl::Next, '\u{E893}', track.next, 44.0),
        ] {
            let size = px(34.0);
            let x = center + px(offset) - size / 2.0;
            let y = px(91.0);
            let main = matches!(control, MediaControl::PlayPause);
            if main {
                add_rounded_box(
                    c,
                    layers,
                    x,
                    y,
                    size,
                    size,
                    size / 2.0,
                    rgba(
                        accent.R,
                        accent.G,
                        accent.B,
                        if geometry.light { 38 } else { 52 },
                    ),
                    Some(rgba(accent.R, accent.G, accent.B, 115)),
                )?;
            }
            let symbol = gfx.glyph_brush(&[(glyph, 1.0)], geometry.scale, ink)?;
            add_visual(
                c,
                layers,
                &symbol.brush.cast()?,
                x + (size - symbol.width) / 2.0,
                y + (size - symbol.height) / 2.0,
                symbol.width,
                symbol.height,
            )?
            .SetOpacity(if enabled { 1.0 } else { 0.30 })?;
            if enabled {
                self.island_hits
                    .push(geometry.hit(x, y, size, size, IslandAction::Media(control)));
            }
        }
        self.draw_progress(gfx, layers, geometry, track)?;
        Ok(())
    }

    fn draw_volume_capsule(
        &mut self,
        gfx: &Gfx,
        layers: &VisualCollection,
        geometry: IslandGeometry,
    ) -> Result<()> {
        let px = |v| geometry.px(v);
        let c = &gfx.compositor;
        let ink = geometry.ink();
        if let Some(volume) = self.status.volume {
            let symbol = if volume.muted {
                glyph::MUTE
            } else {
                glyph::VOLUME[volume.level.min(3) as usize]
            };
            let label = gfx.glyph_brush(&[(symbol, 1.0)], geometry.scale, ink)?;
            add_visual(
                c,
                layers,
                &label.brush.cast()?,
                (geometry.width - label.width) / 2.0,
                px(155.0) - label.height / 2.0,
                label.width,
                label.height,
            )?;
            self.island_hits.push(geometry.hit(
                (geometry.width - px(28.0)) / 2.0,
                px(141.0),
                px(28.0),
                px(28.0),
                IslandAction::Mute,
            ));
            let left = (geometry.width - px(4.0)) / 2.0;
            let top = px(34.0);
            let height = px(96.0);
            let percent = self.volume_target.unwrap_or(volume.percent);
            add_rounded_box(
                c,
                layers,
                left,
                top,
                px(4.0),
                height,
                px(2.0),
                geometry.control_fill(),
                None,
            )?;
            let (_, fill) = retained_rounded_box(
                c,
                layers,
                left,
                top,
                px(4.0),
                height,
                px(2.0),
                if geometry.light {
                    rgba(40, 48, 58, 220)
                } else {
                    rgba(240, 244, 250, 235)
                },
                None,
            )?;
            let label =
                gfx.text_brush_sized(&format!("{percent}%"), geometry.scale, 10.5, false, ink)?;
            let value = add_visual(
                c,
                layers,
                &label.brush.cast()?,
                (geometry.width - label.width) / 2.0,
                px(12.0),
                label.width,
                label.height,
            )?;
            value.SetOpacity(0.8)?;
            let mut controls = VolumeControls {
                fill,
                value: Some(value),
                geometry,
                height,
                width: 0.0,
                horizontal: false,
                position_percent: None,
                label_percent: percent,
            };
            controls.move_to(percent)?;
            self.volume_controls = Some(controls);
            self.island_hits.push(geometry.hit(
                (geometry.width - px(28.0)) / 2.0,
                top - px(8.0),
                px(28.0),
                height + px(16.0),
                IslandAction::Volume(VolumeTrack {
                    center_x: geometry.left + geometry.width / 2.0,
                    top: geometry.top + top,
                    bottom: geometry.top + top + height,
                    horizontal: None,
                }),
            ));
        }
        Ok(())
    }

    /// Inline speaker icon + horizontal volume bar centered on the bottom row
    /// of the Music player between the elapsed and total timestamps.
    fn draw_inline_volume(
        &mut self,
        gfx: &Gfx,
        layers: &VisualCollection,
        geometry: IslandGeometry,
    ) -> Result<()> {
        let Some(volume) = self.status.volume else {
            return Ok(());
        };
        let px = |v| geometry.px(v);
        let c = &gfx.compositor;
        let ink = geometry.ink();
        let percent = self.volume_target.unwrap_or(volume.percent);
        let glyph = if volume.muted || percent == 0 {
            '\u{E74F}'
        } else {
            '\u{E767}'
        };
        let icon = gfx.glyph_brush(&[(glyph, 0.86)], geometry.scale, ink)?;
        let gap = px(8.0);
        let bar_w = px(96.0).min((geometry.width - px(160.0)).max(px(48.0)));
        let total_w = icon.width + gap + bar_w;
        let start_x = ((geometry.width - total_w) / 2.0).round();
        let row_mid_y = px(155.0);

        add_visual(
            c,
            layers,
            &icon.brush.cast()?,
            start_x,
            row_mid_y - icon.height / 2.0,
            icon.width,
            icon.height,
        )?
        .SetOpacity(if volume.muted { 0.45 } else { 0.82 })?;
        self.island_hits.push(geometry.hit(
            start_x - px(4.0),
            row_mid_y - px(9.0),
            icon.width + px(8.0),
            px(20.0),
            IslandAction::Mute,
        ));

        let bar_x = start_x + icon.width + gap;
        let bar_y = row_mid_y - px(2.0);
        add_rounded_box(
            c,
            layers,
            bar_x,
            bar_y,
            bar_w,
            px(4.0),
            px(2.0),
            geometry.control_fill(),
            None,
        )?;
        let (_, fill) = retained_rounded_box(
            c,
            layers,
            bar_x,
            bar_y,
            bar_w,
            px(4.0),
            px(2.0),
            if geometry.light {
                rgba(40, 48, 58, 225)
            } else {
                rgba(244, 246, 250, 240)
            },
            None,
        )?;
        let mut controls = VolumeControls {
            fill,
            value: None,
            geometry,
            height: px(4.0),
            width: bar_w,
            horizontal: true,
            position_percent: None,
            label_percent: percent,
        };
        controls.move_to(percent)?;
        self.volume_controls = Some(controls);
        self.island_hits.push(geometry.hit(
            bar_x - px(4.0),
            row_mid_y - px(9.0),
            bar_w + px(8.0),
            px(20.0),
            IslandAction::Volume(VolumeTrack {
                center_x: geometry.left + bar_x + bar_w / 2.0,
                top: geometry.top + bar_y,
                bottom: geometry.top + bar_y + px(4.0),
                horizontal: Some(Span {
                    left: geometry.left + bar_x,
                    right: geometry.left + bar_x + bar_w,
                }),
            }),
        ));
        Ok(())
    }

    fn draw_progress(
        &mut self,
        gfx: &Gfx,
        layers: &VisualCollection,
        geometry: IslandGeometry,
        track: &Track,
    ) -> Result<()> {
        let px = |v| geometry.px(v);
        let c = &gfx.compositor;
        let width = (geometry.width - px(52.0)).max(px(1.0));
        let timeline = match track.timeline {
            Some(tl) => {
                self.last_timeline = Some((track.title.clone(), track.artist.clone(), tl));
                Some(tl)
            }
            None => self
                .last_timeline
                .as_ref()
                .filter(|(title, artist, _)| title == &track.title && artist == &track.artist)
                .map(|(_, _, tl)| *tl),
        };
        let Some(timeline) = timeline else {
            let text = if self.status.volume.is_some() {
                strings::text().media_no_progress
            } else {
                strings::text().media_no_output
            };
            let label =
                gfx.text_brush_fitted(text, geometry.scale, 11.0, false, geometry.ink(), width)?;
            add_visual(
                c,
                layers,
                &label.brush.cast()?,
                px(26.0),
                px(135.0),
                label.width,
                label.height,
            )?
            .SetOpacity(0.55)?;
            return Ok(());
        };
        if timeline.seekable() {
            self.island_hits.push(geometry.hit(
                px(26.0),
                px(130.0),
                width,
                px(15.0),
                IslandAction::Seek(Span {
                    left: geometry.left + px(26.0),
                    right: geometry.left + px(26.0) + width,
                }),
            ));
        }
        add_rounded_box(
            c,
            layers,
            px(26.0),
            px(139.0),
            width,
            px(4.0),
            px(2.0),
            geometry.control_fill(),
            None,
        )?;
        let now = Instant::now();
        let position = timeline.position_at(now);
        let filled = (width * (position.as_secs_f64() / timeline.duration.as_secs_f64()) as f32)
            .clamp(0.0, width);
        let fill_color = track_accent_color(track, geometry.light);
        let (_, fill) = retained_rounded_box(
            c,
            layers,
            px(26.0),
            px(139.0),
            width,
            px(4.0),
            px(2.0),
            fill_color,
            None,
        )?;
        fill.SetSize(Vector2::new(filled, px(4.0)))?;
        fill.SetCornerRadius(Vector2::new(px(2.0).min(filled / 2.0), px(2.0)))?;
        let elapsed_secs = position.as_secs();
        let total_secs = timeline.duration.as_secs();
        let elapsed_label = gfx.text_brush_sized(
            &media_time(elapsed_secs),
            geometry.scale,
            10.0,
            false,
            geometry.ink(),
        )?;
        let total_label = gfx.text_brush_sized(
            &media_time(total_secs),
            geometry.scale,
            10.0,
            false,
            geometry.ink(),
        )?;
        let elapsed = add_visual(
            c,
            layers,
            &elapsed_label.brush.cast()?,
            px(26.0),
            px(148.0),
            elapsed_label.width,
            elapsed_label.height,
        )?;
        let total = add_visual(
            c,
            layers,
            &total_label.brush.cast()?,
            px(26.0) + width - total_label.width,
            px(148.0),
            total_label.width,
            total_label.height,
        )?;
        elapsed.SetOpacity(0.6)?;
        total.SetOpacity(0.6)?;
        let controls = ProgressControls {
            fill,
            elapsed,
            total,
            geometry,
            width,
            filled_px: filled,
            elapsed_seconds: Some(elapsed_secs),
            total_seconds: Some(total_secs),
        };
        self.progress_controls = Some(controls);
        Ok(())
    }

    fn sync_progress_watch(&mut self) {
        let shown = self.music_popup_shown() || self.mirrors.iter().any(MenuBar::music_popup_shown);
        if let Some(media) = &self.media {
            media.show_progress(shown);
        }
        let ticking = shown
            && self.progress_controls.is_some()
            && (self
                .seek_gesture
                .as_ref()
                .is_some_and(|gesture| gesture.pending.is_some())
                || self
                    .look
                    .as_ref()
                    .and_then(|look| look.track.as_ref())
                    .and_then(|track| track.timeline)
                    .is_some_and(|timeline| timeline.advancing(Instant::now())));
        if ticking != self.progress_timer {
            // This timer only advances cached position/time labels while the
            // player popup is visible. No API calls, artwork reads or polling.
            unsafe {
                self.progress_timer = if ticking {
                    SetTimer(Some(self.hwnd), PROGRESS_TIMER, 1000, None) != 0
                } else {
                    let _ = KillTimer(Some(self.hwnd), PROGRESS_TIMER);
                    false
                };
            }
        }
    }

    /// Whether this bar shows the music popup now.
    fn music_popup_shown(&self) -> bool {
        self.panel == Some(Island::Music) && self.visible && (!self.auto_hide || self.revealed)
    }

    fn sync_visualizer_timer(&mut self) {
        let playing = self
            .look
            .as_ref()
            .and_then(|look| look.track.as_ref())
            .is_some_and(|track| track.playing);
        let active = self.visualizer.is_some()
            && self.widgets.island_music_visualizer
            && playing
            && self.visible
            && (!self.auto_hide || self.revealed);
        let desired_ms = if !active {
            0
        } else if self.visualizer.as_ref().is_some_and(|viz| viz.is_idle()) {
            250
        } else {
            50
        };
        if desired_ms != self.visualizer_timer_ms {
            // SAFETY: Arms/re-paces/kills timer on our live window ONLY while music plays & is visible.
            unsafe {
                self.visualizer_timer_ms = if desired_ms > 0 {
                    if SetTimer(Some(self.hwnd), VISUALIZER_TIMER, desired_ms, None) != 0 {
                        desired_ms
                    } else {
                        0
                    }
                } else {
                    let _ = KillTimer(Some(self.hwnd), VISUALIZER_TIMER);
                    0
                };
            }
        }
        if !playing && let Some(viz) = &mut self.visualizer {
            let _ = viz.update(0.0, false);
        }
    }

    pub fn visualizer_tick(&mut self) -> Result<f32> {
        let playing = self
            .look
            .as_ref()
            .and_then(|look| look.track.as_ref())
            .is_some_and(|track| track.playing);
        if !playing || !self.widgets.island_music_visualizer {
            self.sync_visualizer_timer();
            return Ok(0.0);
        }
        let peak = self.audio.as_ref().map_or(0.0, AudioWatch::peak_level);
        if let Some(viz) = &mut self.visualizer {
            viz.update(peak, true)?;
        }
        self.sync_visualizer_timer();
        Ok(peak)
    }

    pub fn track_accent(&self) -> Option<(u8, u8, u8)> {
        self.look
            .as_ref()
            .and_then(|look| look.track.as_ref())
            .and_then(|track| track.accent)
    }

    pub fn set_clipboard_entries(
        &mut self,
        gfx: &Gfx,
        entries: Vec<muelle_shell::clipboard::ClipEntry>,
        allow_toast: bool,
    ) -> Result<()> {
        let newest = entries.first();
        let newest_id = newest.map(|e| e.id);
        let is_new = newest_id.is_some() && newest_id != self.clipboard_last_id;
        self.clipboard_last_id = newest_id;
        self.clipboard_entries = entries;
        self.clipboard_rev = self.clipboard_rev.wrapping_add(1);

        if allow_toast
            && is_new
            && self.widgets.island_clipboard_toast
            && self.panel.is_none()
            && let Some(entry) = self.clipboard_entries.first()
        {
            self.clipboard_toast = Some(clipboard::toast_from_entry(entry));
            // SAFETY: Arms a 1.8s one-shot toast dismissal timer on our own window.
            unsafe {
                SetTimer(
                    Some(self.hwnd),
                    CLIPBOARD_TOAST_TIMER,
                    CLIPBOARD_TOAST_MS,
                    None,
                );
            }
        }
        if self.panel == Some(Island::Clipboard) || self.clipboard_toast.is_some() {
            self.refresh(gfx)?;
        }
        Ok(())
    }

    pub fn clipboard_toast_timeout(&mut self, gfx: &Gfx) -> Result<()> {
        // SAFETY: Kills our own one-shot toast timer.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), CLIPBOARD_TOAST_TIMER);
        }
        if self.clipboard_toast.take().is_some() {
            self.refresh(gfx)?;
        }
        Ok(())
    }

    pub fn take_pending_clipboard(&mut self) -> Option<PendingClipboardAction> {
        self.pending_clipboard.take()
    }

    fn sync_focus_timer(&mut self) {
        let running = self.focus_timer.is_running();
        if running != self.focus_timer_armed {
            // SAFETY: Arms/kills a 1 Hz timer on our own live window only while counting down.
            unsafe {
                self.focus_timer_armed = if running {
                    SetTimer(Some(self.hwnd), FOCUS_TIMER, 1000, None) != 0
                } else {
                    let _ = KillTimer(Some(self.hwnd), FOCUS_TIMER);
                    false
                };
            }
        }
    }

    pub fn set_timer_app_target(&mut self, target: Option<&str>) {
        self.timer_app_target = target.map(str::to_owned);
    }

    pub fn apply_picked_timer_app(&mut self, gfx: &Gfx, path: String) -> Result<()> {
        self.timer_app_target = Some(path);
        self.focus_timer.on_finish = muelle_core::timer::TimerAction::OpenApp;
        self.timer_action_picker = false;
        self.timer_rev = self.timer_rev.wrapping_add(1);
        self.refresh(gfx)
    }

    fn spawn_timer_app_picker(&self) {
        let hwnd = self.hwnd.0 as isize;
        let current = self.timer_app_target.clone();
        let _ = std::thread::Builder::new()
            .name("timer-app-picker".into())
            .spawn(move || {
                if let Some(chosen) =
                    muelle_shell::folder::pick_file(0, current.as_deref(), "Apps", "All files")
                {
                    if let Ok(mut slot) = PICKED_TIMER_APP.lock() {
                        *slot = Some(chosen);
                    }
                    // SAFETY: Posts a notification to the live MenuBar window.
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(hwnd as *mut _)),
                            TIMER_APP_PICKED,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            });
    }

    pub fn focus_timer_tick(&mut self, gfx: &Gfx) -> Result<()> {
        use muelle_core::timer::{TimerAction, TimerEvent};
        let event = self.focus_timer.tick(Instant::now());
        self.sync_focus_timer();
        self.timer_rev = self.timer_rev.wrapping_add(1);
        match event {
            TimerEvent::None => {}
            TimerEvent::GraceStarted(_) => {
                // Auto-expand with prominent Cancel button without stealing focus.
                self.panel = Some(Island::Timer);
                self.last_tab = Some(Island::Timer);
                muelle_shell::session::beep();
            }
            TimerEvent::Execute(action) => {
                self.panel = Some(Island::Timer);
                self.last_tab = Some(Island::Timer);
                let center_x = (self.bounds.left + self.bounds.right) / 2;
                self.cue = Some((mascot::Act::Fresh, center_x));
                match action {
                    TimerAction::Notify => {}
                    TimerAction::Beep => muelle_shell::session::beep(),
                    TimerAction::PauseMedia => {
                        if let Some(media) = &self.media
                            && let Some(track) =
                                self.look.as_ref().and_then(|look| look.track.as_ref())
                            && track.playing
                        {
                            media.send(track, MediaControl::PlayPause);
                        }
                    }
                    TimerAction::MuteAudio => {
                        if let Some(audio) = &mut self.audio
                            && self.status.volume.is_some_and(|v| !v.muted)
                        {
                            let _ = audio.toggle_mute();
                        }
                    }
                    TimerAction::LockScreen => {
                        let _ = muelle_shell::session::lock();
                    }
                    TimerAction::OpenApp => {
                        if let Some(target) = &self.timer_app_target {
                            let _ = launcher::open(target);
                        }
                    }
                    TimerAction::Sleep => {
                        let _ = muelle_shell::session::sleep();
                    }
                    TimerAction::Hibernate => {
                        let _ = muelle_shell::session::hibernate();
                    }
                    TimerAction::SignOut => {
                        let _ = muelle_shell::session::sign_out();
                    }
                    TimerAction::Restart => {
                        let _ = muelle_shell::session::restart();
                    }
                    TimerAction::ShutDown => {
                        let _ = muelle_shell::session::shut_down();
                    }
                }
            }
        }
        self.refresh(gfx)
    }

    pub fn press_shelf_drag(&mut self, x: f32, y: f32) -> bool {
        self.shelf_drag_press = None;
        let action = self
            .island_hits
            .iter()
            .find(|hit| hit.at(x, y))
            .map(|hit| hit.action);
        let paths = match action {
            Some(IslandAction::ShelfDragItem(index)) => {
                self.shelf.path_at(index).into_iter().collect::<Vec<_>>()
            }
            Some(IslandAction::ShelfDragAll) => self.shelf.existing_paths(),
            _ => return false,
        };
        if paths.is_empty() {
            return false;
        }
        self.shelf_drag_press = Some((x, y, paths));
        true
    }

    pub fn take_ready_shelf_drag(&mut self, x: f32, y: f32) -> Option<Vec<String>> {
        let (ox, oy, _) = self.shelf_drag_press.as_ref()?;
        let dx = x - *ox;
        let dy = y - *oy;
        if dx * dx + dy * dy >= 25.0 {
            self.shelf_drag_press.take().map(|(_, _, paths)| paths)
        } else {
            None
        }
    }

    pub fn cancel_shelf_drag(&mut self) {
        self.shelf_drag_press = None;
    }

    pub fn shelf_drag_enter(&mut self, gfx: &Gfx, files: Vec<String>) -> Result<DROPEFFECT> {
        if !self.widgets.island_shelf || files.is_empty() {
            return Ok(DROPEFFECT_NONE);
        }
        self.shelf_drag_files = files;
        self.shelf_drag_active = true;
        if self.panel != Some(Island::Shelf) {
            self.shelf_drag_opened = true;
            self.panel = Some(Island::Shelf);
        }
        self.refresh(gfx)?;
        Ok(DROPEFFECT_COPY)
    }

    pub fn shelf_drag_over(&self) -> DROPEFFECT {
        if self.widgets.island_shelf && self.shelf_drag_active {
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        }
    }

    pub fn shelf_drag_leave(&mut self, gfx: &Gfx) -> Result<()> {
        if !self.shelf_drag_active {
            return Ok(());
        }
        self.shelf_drag_active = false;
        self.shelf_drag_files.clear();
        if self.shelf_drag_opened {
            self.shelf_drag_opened = false;
            if self.panel == Some(Island::Shelf) {
                self.panel = None;
            }
        }
        self.refresh(gfx)
    }

    pub fn shelf_drop(&mut self, gfx: &Gfx) -> Result<DROPEFFECT> {
        let files = std::mem::take(&mut self.shelf_drag_files);
        self.shelf_drag_active = false;
        self.shelf_drag_opened = false;
        if !self.widgets.island_shelf || files.is_empty() {
            self.refresh(gfx)?;
            return Ok(DROPEFFECT_NONE);
        }
        let added = self.shelf.add_paths(&files);
        if added > 0 {
            self.shelf_rev = self.shelf_rev.wrapping_add(1);
        }
        self.panel = Some(Island::Shelf);
        self.last_tab = Some(Island::Shelf);
        self.refresh(gfx)?;
        Ok(DROPEFFECT_COPY)
    }

    pub fn progress_tick(&mut self, gfx: &Gfx) -> Result<()> {
        let stale = self.seek_gesture.as_ref().is_some_and(|gesture| {
            self.look
                .as_ref()
                .and_then(|look| look.track.as_ref())
                .is_none_or(|track| !track.same_seek_target(&gesture.track))
                || gesture.pending.is_some_and(|(serial, until)| {
                    Instant::now() >= until
                        || self.media.as_ref().is_none_or(|watch| {
                            gesture.settled(
                                self.look.as_ref().and_then(|look| look.track.as_ref()),
                                watch.seek_result(serial),
                                Instant::now(),
                            )
                        })
                })
        });
        if stale {
            self.cancel_progress();
        }
        if let Some(timeline) = self
            .look
            .as_ref()
            .and_then(|look| look.track.as_ref())
            .and_then(|track| track.timeline)
            && let Some(controls) = &mut self.progress_controls
        {
            let preview = self
                .seek_gesture
                .as_ref()
                .and_then(|gesture| {
                    gesture
                        .track
                        .timeline
                        .map(|timeline| timeline.preview(gesture.fraction))
                })
                .unwrap_or(timeline);
            controls.paint(gfx, preview, Instant::now())?;
        }
        self.sync_progress_watch();
        Ok(())
    }

    fn seeking(&self) -> bool {
        self.seek_gesture
            .as_ref()
            .is_some_and(|gesture| gesture.pending.is_none())
    }
    pub fn press_progress(&mut self, gfx: &Gfx, x: f32, y: f32) -> Result<bool> {
        self.suppress_seek_release = false;
        let Some(span) = self.island_hits.iter().find_map(|hit| match hit.action {
            IslandAction::Seek(span) if hit.at(x, y) => Some(span),
            _ => None,
        }) else {
            return Ok(false);
        };
        let Some(mut track) = self
            .look
            .as_ref()
            .and_then(|look| look.track.as_ref())
            .cloned()
        else {
            return Ok(false);
        };
        if track.timeline.is_none()
            && let Some((_, _, tl)) = &self
                .last_timeline
                .as_ref()
                .filter(|(title, artist, _)| title == &track.title && artist == &track.artist)
        {
            track.timeline = Some(*tl);
        }
        if !track.seekable() {
            return Ok(false);
        }
        let Some(fraction) = span.fraction(x) else {
            return Ok(false);
        };
        self.release_volume(None)?;
        self.seek_gesture = Some(SeekGesture {
            span,
            track,
            fraction,
            pending: None,
        });
        unsafe {
            SetCapture(self.hwnd);
        }
        self.progress_tick(gfx)?;
        Ok(true)
    }
    fn move_progress(&mut self, x: f32) {
        if let Some(gesture) = &mut self.seek_gesture
            && gesture.pending.is_none()
            && let Some(fraction) = gesture.span.fraction(x)
        {
            gesture.fraction = fraction;
        }
    }
    pub fn release_progress(&mut self, x: Option<f32>) -> bool {
        if !self.seeking() {
            return x.is_some() && std::mem::take(&mut self.suppress_seek_release);
        }
        if let Some(x) = x {
            self.move_progress(x);
        }
        let gesture = self.seek_gesture.take();
        self.suppress_seek_release = true;
        // Clear the gesture before ReleaseCapture can notify its owner.
        unsafe {
            if GetCapture() == self.hwnd {
                let _ = ReleaseCapture();
            }
        }
        if x.is_some_and(f32::is_finite)
            && let Some(mut gesture) = gesture
            && self
                .look
                .as_ref()
                .and_then(|look| look.track.as_ref())
                .is_some_and(|track| track.same_seek_target(&gesture.track))
            && let Some(serial) = self
                .media
                .as_ref()
                .and_then(|watch| watch.seek(&gesture.track, gesture.fraction))
        {
            gesture.pending = Some((serial, Instant::now() + Duration::from_secs(5)));
            self.seek_gesture = Some(gesture);
        }
        true
    }
    fn cancel_progress(&mut self) {
        self.release_progress(None);
        self.seek_gesture = None;
    }

    pub fn press_volume(&mut self, gfx: &Gfx, x: f32, y: f32) -> Result<()> {
        self.suppress_volume_release = false;
        let Some(hit) = self
            .island_hits
            .iter()
            .find(|hit| hit.at(x, y) && matches!(hit.action, IslandAction::Volume(_)))
        else {
            return Ok(());
        };
        let IslandAction::Volume(span) = hit.action else {
            return Ok(());
        };
        self.volume_drag = Some(span);
        // SAFETY: Capture only for a live slider drag, never to activate the bar.
        unsafe {
            SetCapture(self.hwnd);
        }
        self.clear_volume_scroll_popup();
        let coord = if span.horizontal.is_some() { x } else { y };
        self.queue_volume(span, coord);
        self.paint_volume_preview(gfx)
    }

    pub fn scroll_at(&mut self, gfx: &Gfx, point: POINT, delta: i16) -> Result<bool> {
        if !self.visible || (self.auto_hide && !self.revealed) || delta == 0 {
            return Ok(false);
        }
        let (x, y) = (
            (point.x - self.bounds.left) as f32,
            (point.y - self.bounds.top) as f32,
        );
        if let Some(current) = self.panel
            && let Some(look) = &self.look
            && look.island_availability().show_tab_bar(Some(current))
        {
            let bar_h = (self.bounds.bottom - self.bounds.top) as f32;
            let (tab_top, tab_bottom) = match look.widgets.island_style {
                IslandStyle::Notch => (0.0, bar_h),
                IslandStyle::Bubble => {
                    let top = bar_h + (PANEL_GAP * look.scale).round();
                    (top, top + (TAB_BAR_HEIGHT * look.scale).round())
                }
            };
            if x >= self.panel_span.left
                && x < self.panel_span.right
                && y >= tab_top
                && y < tab_bottom
                && let Some(next) = look
                    .island_availability()
                    .adjacent_tab(current, if delta < 0 { 1 } else { -1 })
            {
                self.panel = Some(next);
                self.last_tab = Some(next);
                self.refresh(gfx)?;
                if next == Island::Music && self.mirror.is_none() {
                    self.focus_music();
                }
                return Ok(true);
            }
        }
        if let Some(viewport) = &self.usage_viewport {
            let (left, top, right, bottom) = viewport.bounds;
            if x >= left && x < right && y >= top && y < bottom {
                return self.scroll_usage(-f32::from(delta) / 120.0 * 48.0);
            }
        }
        let in_bar = point.x >= self.bounds.left
            && point.x < self.bounds.right
            && point.y >= self.bounds.top
            && point.y < self.bounds.bottom;
        let in_panel_body = point.y >= self.bounds.bottom
            && point.y < hit_zones(self.hwnd.0 as isize).panel_bottom
            && x >= self.panel_span.left
            && x < self.panel_span.right;
        if self.panel == Some(Island::Timer) && in_panel_body {
            self.focus_timer
                .adjust_minutes(if delta > 0 { 1 } else { -1 });
            self.timer_rev = self.timer_rev.wrapping_add(1);
            self.refresh(gfx)?;
            return Ok(true);
        }
        let in_volume_panel = self.panel == Some(Island::Volume) && in_panel_body;
        let in_music_panel = self.panel == Some(Island::Music) && in_panel_body;
        if !in_music_panel && !self.scroll_volume {
            return Ok(false);
        }
        if !in_bar && !in_volume_panel && !in_music_panel {
            return Ok(false);
        }
        let current = self
            .status
            .volume
            .or_else(|| self.audio.as_mut().and_then(AudioWatch::volume));
        let Some(current) = current else {
            return Ok(false);
        };
        let Some(next) = stepped_volume_percent(
            current.percent,
            &mut self.volume_wheel_remainder,
            delta,
            VOLUME_SCROLL_STEP,
        ) else {
            return Ok(true);
        };
        if let Some(audio) = &mut self.audio
            && let Err(error) = audio.set_percent(next)
        {
            muelle_shell::log::line(&format!("ajustar volumen: {error:#}"));
            return Ok(true);
        }
        let updated = Volume {
            muted: next == 0 && current.muted,
            level: volume_level(next),
            percent: next,
        };
        self.status.volume = Some(updated);
        if let Some(mirror) = &mut self.mirror
            && let Some(source) = &mut mirror.source
        {
            source.status.volume = Some(updated);
        }
        if !matches!(self.panel, Some(Island::Volume | Island::Music)) {
            self.volume_scroll_popup = true;
            self.open_volume_panel(gfx)?;
        } else {
            self.apply_volume_reading(gfx, Some(updated))?;
        }
        if self.volume_scroll_popup {
            // SAFETY: Auto-hide timer on our own live window.
            unsafe {
                SetTimer(
                    Some(self.hwnd),
                    VOLUME_POPUP_TIMER,
                    VOLUME_POPUP_AUTO_HIDE_MS,
                    None,
                );
            }
        }
        Ok(true)
    }

    pub fn volume_popup_timeout(&mut self, gfx: &Gfx) -> Result<()> {
        let was_scroll_popup = self.volume_scroll_popup;
        self.clear_volume_scroll_popup();
        if was_scroll_popup && self.panel == Some(Island::Volume) && self.volume_drag.is_none() {
            self.dismiss_island(gfx)?;
        }
        Ok(())
    }

    fn clear_volume_scroll_popup(&mut self) {
        if self.volume_scroll_popup {
            self.volume_scroll_popup = false;
            // SAFETY: Our own short-lived scroll popup timer.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), VOLUME_POPUP_TIMER);
            }
        }
    }

    fn scroll_usage(&mut self, delta: f32) -> Result<bool> {
        let Some(viewport) = &self.usage_viewport else {
            return Ok(false);
        };
        let next = (self.usage_scroll + delta).clamp(0.0, viewport.maximum);
        if next != self.usage_scroll {
            self.usage_scroll = next;
            self.position_usage_body()?;
        }
        Ok(true)
    }

    fn position_usage_body(&mut self) -> Result<()> {
        let Some(viewport) = &self.usage_viewport else {
            return Ok(());
        };
        let offset = (self.usage_scroll * viewport.scale).round();
        viewport
            .content
            .SetOffset(Vector3::new(0.0, -offset, 0.0))?;
        viewport
            .up
            .SetOpacity(if self.usage_scroll > 0.0 { 0.8 } else { 0.22 })?;
        viewport
            .down
            .SetOpacity(if self.usage_scroll < viewport.maximum {
                0.8
            } else {
                0.22
            })?;
        Ok(())
    }

    fn paint_volume_preview(&mut self, gfx: &Gfx) -> Result<()> {
        if let Some(percent) = self.volume_target
            && let Some(controls) = &mut self.volume_controls
        {
            controls.paint(gfx, percent)?;
        }
        Ok(())
    }

    fn queue_volume(&mut self, span: VolumeTrack, y: f32) {
        let percent = volume_percent(span, y);
        self.volume_target = Some(percent);
        if let Some(controls) = &mut self.volume_controls {
            // Optimistic GPU-only feedback is independent of endpoint latency.
            // Audio writes still proceed if device loss interrupts this paint;
            // the existing graphics heartbeat owns recovery.
            let _ = controls.move_to(percent);
        }
        if self.pending_volume == Some(percent)
            || (self.pending_volume.is_none()
                && self
                    .status
                    .volume
                    .is_some_and(|v| v.percent == percent && !v.muted))
        {
            return;
        }
        let arm = self.pending_volume.is_none();
        self.pending_volume = Some(percent);
        if arm {
            // At most 30 endpoint writes/second during dragging; no idle timer.
            unsafe {
                SetTimer(Some(self.hwnd), VOLUME_TIMER, 33, None);
            }
        }
    }

    pub fn flush_volume(&mut self) -> Result<()> {
        // SAFETY: Our own short-lived drag timer.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), VOLUME_TIMER);
        }
        if let Some(percent) = self.pending_volume.take()
            && let Some(audio) = &mut self.audio
        {
            audio.set_percent(percent)?;
        }
        Ok(())
    }

    pub fn release_volume_at(&mut self, point: Option<(f32, f32)>) -> Result<bool> {
        let coord = point.map(|(x, y)| {
            if self
                .volume_drag
                .is_some_and(|span| span.horizontal.is_some())
            {
                x
            } else {
                y
            }
        });
        self.release_volume(coord)
    }

    pub fn release_volume(&mut self, y: Option<f32>) -> Result<bool> {
        let Some(span) = self.volume_drag.take() else {
            return Ok(y.is_some() && std::mem::take(&mut self.suppress_volume_release));
        };
        self.suppress_volume_release = true;
        if let Some(y) = y {
            self.queue_volume(span, y);
        }
        // Clear state first: ReleaseCapture posts a capture-lost notification.
        unsafe {
            if GetCapture() == self.hwnd {
                let _ = ReleaseCapture();
            }
        }
        if let Err(error) = self.flush_volume() {
            muelle_shell::log::line(&format!("ajustar volumen: {error:#}"));
        }
        self.volume_target = None;
        Ok(true)
    }
}

fn clock_tick_delay_ms(seconds: u16, millis: u16, show_seconds: bool) -> u32 {
    if show_seconds {
        1_000 - u32::from(millis).min(999) + 20
    } else {
        let elapsed = u32::from(seconds) * 1000 + u32::from(millis);
        60_000 - elapsed.min(59_900) + 50
    }
}

fn stepped_volume_percent(current: u8, remainder: &mut i32, delta: i16, step: i32) -> Option<u8> {
    const WHEEL_DELTA: i32 = 120;
    let total = *remainder + i32::from(delta);
    let notches = total / WHEEL_DELTA;
    *remainder = total % WHEEL_DELTA;
    if notches == 0 {
        return None;
    }
    Some((i32::from(current) + notches * step).clamp(0, 100) as u8)
}

fn volume_level(percent: u8) -> u8 {
    match percent {
        0 => 0,
        1..=33 => 1,
        34..=66 => 2,
        _ => 3,
    }
}

fn primary_button_pressed() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON};
    unsafe {
        let primary = if GetSystemMetrics(SM_SWAPBUTTON) == 0 {
            0x01
        } else {
            0x02
        };
        windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(primary) < 0
    }
}

fn volume_percent(span: VolumeTrack, coord: f32) -> u8 {
    if let Some(horizontal) = span.horizontal {
        return horizontal
            .fraction(coord)
            .map_or(0, |f| (f * 100.0).round() as u8);
    }
    let height = span.bottom - span.top;
    if height <= 0.0 || !coord.is_finite() {
        return 0;
    }
    (((span.bottom - coord) / height).clamp(0.0, 1.0) * 100.0).round() as u8
}

/// The volume capsule centred under the speaker icon at `center`, kept on
/// screen.
fn volume_span_under(center: f32, width: f32, scale: f32) -> Span {
    let px = |value: f32| (value * scale).round();
    let capsule = px(44.0);
    let margin = px(8.0);
    let left = (center - capsule / 2.0)
        .round()
        .clamp(margin, (width - margin - capsule).max(margin));
    Span {
        left,
        right: left + capsule,
    }
}

/// Prefer the player's right edge, then its left. On narrow displays reserve
/// space for the capsule instead of covering the progress or playback buttons.
fn volume_popover_layout(panel: Span, width: f32, scale: f32) -> (Span, Span) {
    let px = |value: f32| (value * scale).round();
    let margin = px(12.0).min(width / 10.0);
    let available = (width - margin * 2.0).max(0.0);
    let capsule = px(44.0).min(available / 3.0);
    let gap = px(8.0).min(available / 10.0);
    let player_width = panel.width().min((available - capsule - gap).max(0.0));
    let mut left = panel
        .left
        .clamp(margin, (width - margin - player_width).max(margin));
    let volume_left = if left + player_width + gap + capsule <= width - margin {
        left + player_width + gap
    } else if left - gap - capsule >= margin {
        left - gap - capsule
    } else {
        left = (width - margin - player_width - gap - capsule).max(margin);
        left + player_width + gap
    };
    (
        Span {
            left,
            right: left + player_width,
        },
        Span {
            left: volume_left,
            right: volume_left + capsule,
        },
    )
}

fn media_time(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

fn same_volume_indicator(old: Option<Volume>, new: Option<Volume>) -> bool {
    old.map(|v| (v.level, v.muted)) == new.map(|v| (v.level, v.muted))
}

fn island_geometry(span: Span, top: f32, look: &Look) -> IslandGeometry {
    IslandGeometry::from_parts(span, top, look.scale, look.light)
}

#[cfg(test)]
fn available_panel(open: Option<Island>, music: bool, usage: bool, volume: bool) -> Option<Island> {
    IslandAvailability {
        music,
        usage,
        volume,
        ..Default::default()
    }
    .validate_open(open)
}

fn trigger_layout(
    bounds: Span,
    center: f32,
    scale: f32,
    music: bool,
    providers: usize,
) -> [(Island, Option<Span>); 2] {
    let px = |v: f32| (v * scale).round();
    let mut result = [(Island::Music, None), (Island::Usage, None)];
    let gap = if music && providers > 0 { px(8.0) } else { 0.0 };
    let music_width = if music { px(214.0) } else { 0.0 };
    let usage_width = match providers {
        0 => 0.0,
        1 => px(ISLAND_SINGLE_WIDTH),
        count => px(134.0 * count as f32),
    };
    let total = music_width + usage_width;
    let available = (bounds.width() - gap).min(total);
    if total == 0.0 || available < px(if gap > 0.0 { 85.0 } else { 42.0 }) {
        return result;
    }
    let music_width = if gap > 0.0 {
        (available * music_width / total)
            .round()
            .clamp(px(42.0), available - px(42.0))
    } else if music {
        available
    } else {
        0.0
    };
    let left = (center - (available + gap) / 2.0)
        .clamp(
            bounds.left,
            (bounds.right - available - gap).max(bounds.left),
        )
        .round();
    if music {
        result[0].1 = Some(Span {
            left,
            right: left + music_width,
        });
    }
    if providers > 0 {
        result[1].1 = Some(Span {
            left: left + music_width + gap,
            right: left + available + gap,
        });
    }
    result
}

fn bubble_trigger_layout(
    bounds: Span,
    scale: f32,
    music_width: Option<f32>,
    providers: usize,
) -> [(Island, Option<Span>); 2] {
    let px = |v: f32| (v * scale).round();
    let mut result = [(Island::Music, None), (Island::Usage, None)];
    let music = music_width.is_some();
    let gap = if music && providers > 0 { px(8.0) } else { 0.0 };
    let music_width = music_width
        .map(|width| width.clamp(px(36.0), px(BUBBLE_MUSIC_WIDTH)))
        .unwrap_or(0.0);
    let usage_width = if providers > 0 {
        px(BUBBLE_USAGE_PADDING + BUBBLE_PROVIDER_WIDTH * providers as f32)
    } else {
        0.0
    };
    let total = music_width + usage_width;
    let available = (bounds.width() - gap).min(total);
    if total == 0.0 || available < px(if gap > 0.0 { 72.0 } else { 36.0 }) {
        return result;
    }
    let music_width = if gap > 0.0 {
        (available * music_width / total)
            .round()
            .clamp(px(36.0), available - px(36.0))
    } else if music {
        available
    } else {
        0.0
    };
    let left = (bounds.right - available - gap).max(bounds.left).round();
    if music {
        result[0].1 = Some(Span {
            left,
            right: left + music_width,
        });
    }
    if providers > 0 {
        result[1].1 = Some(Span {
            left: left + music_width + gap,
            right: left + available + gap,
        });
    }
    result
}

fn panel_span(trigger: Span, screen_width: f32, desired: f32) -> Span {
    let width = desired.max(trigger.width()).min(screen_width);
    let left = ((trigger.left + trigger.right - width) / 2.0)
        .clamp(0.0, screen_width - width)
        .round();
    Span {
        left,
        right: left + width,
    }
}

fn bubble_panel_span(anchor: Span, screen_width: f32, desired: f32) -> Span {
    let width = desired.max(anchor.width()).min(screen_width);
    let left = (anchor.right - width)
        .clamp(0.0, screen_width - width)
        .round();
    Span {
        left,
        right: left + width,
    }
}

fn island_providers(look: &Look) -> Vec<IslandProvider<'_>> {
    build_island_providers(look.active_providers, &look.usage)
}

fn popup_surface(
    gfx: &Gfx,
    theme: Theme,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    height: f32,
    radius: f32,
) -> Result<VisualCollection> {
    let c = &gfx.compositor;
    let size = Vector2::new(geometry.width, height);
    let panel = theme.panel(gfx, size, radius, geometry.scale)?;
    let popup = c.CreateContainerVisual()?;
    popup.SetSize(size)?;
    popup.SetOffset(Vector3::new(geometry.left.round(), geometry.top, 0.0))?;
    let children = popup.Children()?;
    let mask = c.CreateNineGridBrush()?;
    mask.SetSource(&gfx.rounded_mask(radius)?)?;
    mask.SetInsets(radius.ceil() + 1.0)?;
    children.InsertAtTop(&island_shadow(c, &mask.cast()?, size, geometry)?)?;
    children.InsertAtTop(&panel)?;
    layers.InsertAtTop(&popup)?;
    Ok(children)
}

fn island_shadow(
    c: &Compositor,
    mask: &CompositionBrush,
    size: Vector2,
    geometry: IslandGeometry,
) -> Result<SpriteVisual> {
    let shadow = c.CreateDropShadow()?;
    shadow.SetMask(mask)?;
    shadow.SetBlurRadius(geometry.px(12.0))?;
    shadow.SetOffset(Vector3::new(0.0, geometry.px(5.0), 0.0))?;
    shadow.SetColor(rgba(0, 0, 0, 92))?;
    let host = c.CreateSpriteVisual()?;
    host.SetSize(size)?;
    host.SetShadow(&shadow)?;
    Ok(host)
}

fn island_surface(
    gfx: &Gfx,
    look: &Look,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    island_height: f32,
) -> Result<VisualCollection> {
    let c = &gfx.compositor;
    let px = |v| geometry.px(v);
    let island_left = geometry.left;
    let island_width = geometry.width;
    let scale = geometry.scale;
    let size = Vector2::new(island_width, island_height);
    let island = c.CreateContainerVisual()?;
    island.SetSize(size)?;
    island.SetOffset(Vector3::new(island_left.round(), 0.0, 0.0))?;
    let content = island.Children()?;
    let silhouette = gfx.island_mask(island_width, island_height, scale)?;
    content.InsertAtTop(&island_shadow(c, &silhouette.cast()?, size, geometry)?)?;

    let tint = match (look.light, look.glass) {
        (true, true) => rgba(247, 249, 252, 243),
        (false, true) => rgba(7, 9, 13, 242),
        (true, false) => rgba(247, 249, 252, 255),
        (false, false) => rgba(10, 12, 17, 255),
    };
    if look.glass {
        // The backdrop cannot be used as a mask-brush source. Inset its
        // rounded clip so it stays entirely inside the curved silhouette.
        let inset = (12.0 * scale)
            .min(island_width / 5.0)
            .min(island_height / 2.0);
        let glass_width = island_width - inset * 2.0;
        let glass = c.CreateContainerVisual()?;
        glass.SetSize(Vector2 {
            X: glass_width,
            Y: island_height,
        })?;
        glass.SetOffset(Vector3 {
            X: inset,
            Y: 0.0,
            Z: 0.0,
        })?;
        let outline = c.CreateRoundedRectangleGeometry()?;
        let lift = px(22.0);
        outline.SetSize(Vector2 {
            X: glass_width,
            Y: island_height + lift,
        })?;
        outline.SetOffset(Vector2 { X: 0.0, Y: -lift })?;
        outline.SetCornerRadius(Vector2 { X: lift, Y: lift })?;
        glass.SetClip(&c.CreateGeometricClipWithGeometry(&outline)?)?;
        add_visual(
            c,
            &glass.Children()?,
            &c.CreateHostBackdropBrush()?.cast()?,
            0.0,
            0.0,
            glass_width,
            island_height,
        )?;
        content.InsertAtTop(&glass)?;
    }
    let masked = c.CreateMaskBrush()?;
    masked.SetSource(&c.CreateColorBrushWithColor(tint)?)?;
    masked.SetMask(&silhouette)?;
    add_visual(
        c,
        &content,
        &masked.cast()?,
        0.0,
        0.0,
        island_width,
        island_height,
    )?;

    layers.InsertAtTop(&island)?;
    Ok(content)
}

fn bubble_surface(
    gfx: &Gfx,
    look: &Look,
    layers: &VisualCollection,
    geometry: IslandGeometry,
    bar_height: f32,
) -> Result<(VisualCollection, f32)> {
    let c = &gfx.compositor;
    let inset_y = geometry.px(BUBBLE_VERTICAL_INSET);
    let pill_height = (bar_height - 2.0 * inset_y).max(1.0);
    let radius = pill_height / 2.0;
    let size = Vector2::new(geometry.width, pill_height);
    let bubble = c.CreateContainerVisual()?;
    bubble.SetSize(size)?;
    bubble.SetOffset(Vector3::new(geometry.left.round(), inset_y, 0.0))?;
    let content = bubble.Children()?;

    let tint = match (look.light, look.glass) {
        (true, true) => rgba(247, 249, 252, 243),
        (false, true) => rgba(7, 9, 13, 242),
        (true, false) => rgba(247, 249, 252, 255),
        (false, false) => rgba(10, 12, 17, 255),
    };
    if look.glass {
        let glass = c.CreateContainerVisual()?;
        glass.SetSize(size)?;
        let outline = c.CreateRoundedRectangleGeometry()?;
        outline.SetSize(size)?;
        outline.SetCornerRadius(Vector2 {
            X: radius,
            Y: radius,
        })?;
        glass.SetClip(&c.CreateGeometricClipWithGeometry(&outline)?)?;
        add_visual(
            c,
            &glass.Children()?,
            &c.CreateHostBackdropBrush()?.cast()?,
            0.0,
            0.0,
            geometry.width,
            pill_height,
        )?;
        content.InsertAtTop(&glass)?;
    }
    add_rounded_box(
        c,
        &content,
        0.0,
        0.0,
        geometry.width,
        pill_height,
        radius,
        tint,
        None,
    )?;

    layers.InsertAtTop(&bubble)?;
    Ok((content, pill_height))
}

/// Draws the providers in the closed island and returns where each one's
/// figure sits (its centre, from the segment's left edge), for the crab.
/// The moment an AI plan's figure crosses a line worth showing, comparing
/// the previous update with this one: a limit reset to 0 % (after being in
/// use), past 90 %, or at 100 %. Nothing on the first figures after starting,
/// which have nothing to compare with.
fn usage_moment(
    old: &usage::Snapshot,
    new: &usage::Snapshot,
    active: &ActiveProviders,
) -> Option<(Provider, mascot::Act)> {
    Provider::ALL
        .into_iter()
        .filter(|p| active.has(*p))
        .find_map(|provider| {
            let previous = old.get(provider);
            let current = new.get(provider);
            if previous.state != State::Ready || current.state != State::Ready {
                return None;
            }
            let before_window = previous.main_window()?;
            let now_window = current.main_window()?;
            if before_window.minutes != now_window.minutes
                || before_window.label != now_window.label
            {
                return None;
            }
            if let (Some(before), Some(now)) = (previous.fetched_at, current.fetched_at)
                && now <= before
            {
                return None;
            }
            let before = before_window.used_percent;
            let now = now_window.used_percent;
            let act = if now >= 100 && before < 100 {
                mascot::Act::Exhausted
            } else if now >= 90 && before < 90 {
                mascot::Act::Nervous
            } else if now <= 1 && before >= 20 {
                mascot::Act::Fresh
            } else {
                return None;
            };
            Some((provider, act))
        })
}

impl Drop for MenuBar {
    fn drop(&mut self) {
        self.keyboard = None;
        self.cancel_progress();
        self.search_watch = None;
        self.settings_watch = None;
        self.privacy_watch = None;
        self.bluetooth = None;
        self.accessories = None;
        self.exit_animation = None;
        self.media = None;
        let _ = ISLAND_HOOK_WINDOW.compare_exchange(
            self.hwnd.0 as isize,
            0,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
        set_hit_zones(self.hwnd.0 as isize, None);
        edge_watch::set_menu_bar(self.hwnd, None);
        if let Some(hook) = self.outside_click_hook.take() {
            // SAFETY: Do not leave a callback pointing at a destroyed window.
            unsafe {
                let _ = UnhookWindowsHookEx(hook);
            }
        }
        // Give the reserved strip back before the window goes away.
        self.appbar = None;
        if self.focus_timer_armed {
            // SAFETY: Kills our own focus timer before destroying the window.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), FOCUS_TIMER);
            }
        }
        if self.visualizer_timer_ms > 0 {
            // SAFETY: Kills our own visualizer timer before destroying the window.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), VISUALIZER_TIMER);
            }
        }
        if self.clipboard_toast.is_some() {
            // SAFETY: Kills our own clipboard toast timer before destroying the window.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), CLIPBOARD_TOAST_TIMER);
            }
        }
        if self.mirror.is_none() {
            TICK_PENDING.store(false, Ordering::Relaxed);
            AUDIO_TICK_PENDING.store(false, Ordering::Relaxed);
        }
        // SAFETY: Our own window, destroyed once.
        if self.mirror.is_none() {
            // SAFETY: Revokes the `IDropTarget` registered in `MenuBar::new`.
            unsafe {
                let _ = RevokeDragDrop(self.hwnd);
            }
        }
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(test)]
mod island_tests {
    use super::*;
    use crate::{island::ISLAND_ROW_HEIGHT, usage::ProviderUsage};

    #[test]
    fn each_bar_keeps_its_own_popup_clicks() {
        let laptop = HitZones {
            bar_top: 0,
            bar_bottom: 35,
            triggers: (700, 1200),
            panel: (650, 1250),
            panel_bottom: 400,
            speaker: (0, 0),
        };
        let monitor = HitZones {
            bar_top: 0,
            bar_bottom: 28,
            triggers: (2650, 3050),
            panel: (2600, 3100),
            panel_bottom: 330,
            speaker: (3600, 3620),
        };
        set_hit_zones(1, Some(laptop));
        set_hit_zones(2, Some(monitor));
        let at = |x, y| POINT { x, y };
        // In each bar's island, popup or speaker; not in the other's.
        assert!(hit_zones(1).keeps(at(900, 10)));
        assert!(hit_zones(1).keeps(at(900, 200)));
        assert!(!hit_zones(1).keeps(at(2800, 10)));
        assert!(hit_zones(2).keeps(at(2800, 200)));
        assert!(hit_zones(2).keeps(at(3610, 10)));
        assert!(!hit_zones(2).keeps(at(2800, 340)));
        // Below a bar and beside its popup, the pointer goes through.
        assert!(hit_zones(2).passes(2000, 30));
        assert!(!hit_zones(2).passes(2800, 30));
        assert!(!hit_zones(1).passes(500, 30));
        set_hit_zones(2, None);
        assert!(!hit_zones(2).keeps(at(2800, 10)));
        set_hit_zones(1, None);
    }

    #[test]
    fn progress_coordinates_clamp_outside_the_track_and_ignore_invalid_input() {
        let span = Span {
            left: 20.0,
            right: 220.0,
        };
        assert_eq!(span.fraction(20.0), Some(0.0));
        assert_eq!(span.fraction(120.0), Some(0.5));
        assert_eq!(span.fraction(220.0), Some(1.0));
        assert_eq!(span.fraction(-100.0), Some(0.0));
        assert_eq!(span.fraction(500.0), Some(1.0));
        assert_eq!(span.fraction(f32::NAN), None);
        assert_eq!(Span::default().fraction(0.0), None);
    }

    #[test]
    fn accepted_seek_keeps_its_preview_until_the_player_updates_its_timeline() {
        let track = Track::test_fixture();
        let gesture = SeekGesture {
            span: Span {
                left: 0.0,
                right: 100.0,
            },
            track: track.clone(),
            fraction: 0.8,
            pending: None,
        };
        assert!(!gesture.settled(Some(&track), None, Instant::now()));
        assert!(!gesture.settled(Some(&track), Some(true), Instant::now()));
        assert!(gesture.settled(Some(&track), Some(false), Instant::now()));
        let mut confirmed = track;
        confirmed.timeline = confirmed.timeline.map(|timeline| timeline.preview(0.8));
        assert!(gesture.settled(Some(&confirmed), Some(true), Instant::now()));
    }

    #[test]
    #[ignore = "Hidden compositor fixture; synthetic media, no player commands or capture"]
    fn native_progress_gesture_previews_commits_and_cancels_without_player_io() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, false, true, MenuBarWidgets::default())?;
        bar.set_visible(false)?;
        bar.audio = None;
        let track = Track::test_fixture();
        bar.media = Some(media::Watch::test_snapshot(track.clone()));
        let mut look = bar.look.clone().context("look")?;
        look.panel = Some(Island::Music);
        look.track = Some(track.clone());
        bar.build(&gfx, &look)?;
        bar.look = Some(look);
        bar.panel = Some(Island::Music);
        let span = bar
            .island_hits
            .iter()
            .find_map(|hit| match hit.action {
                IslandAction::Seek(span) => Some(span),
                _ => None,
            })
            .context("seek hit area")?;
        // Inject only test state; never capture the user's mouse or contact a player.
        bar.seek_gesture = Some(SeekGesture {
            span,
            track: track.clone(),
            fraction: 0.0,
            pending: None,
        });
        bar.move_progress(span.left + span.width() / 2.0);
        bar.progress_tick(&gfx)?;
        assert_eq!(
            bar.progress_controls
                .as_ref()
                .context("progress")?
                .elapsed_seconds,
            Some(120)
        );
        assert!(bar.release_progress(Some(span.right)));
        assert!(
            bar.seek_gesture
                .as_ref()
                .is_some_and(|gesture| gesture.pending.is_some())
        );
        bar.progress_tick(&gfx)?;
        assert_eq!(
            bar.progress_controls
                .as_ref()
                .context("progress")?
                .elapsed_seconds,
            Some(240)
        );
        // A pending result cannot leave a stuck preview, including on pause/rejection.
        if let Some(gesture) = &mut bar.seek_gesture {
            gesture.pending = Some((1, Instant::now()));
        }
        bar.progress_tick(&gfx)?;
        assert!(bar.seek_gesture.is_none());
        bar.seek_gesture = Some(SeekGesture {
            span,
            track,
            fraction: 0.7,
            pending: None,
        });
        assert!(bar.release_progress(None)); // Lost capture / Escape never commits.
        assert!(bar.seek_gesture.is_none());
        assert!(bar.release_progress(Some(span.left))); // Consume late mouse-up.
        assert!(!bar.release_progress(Some(span.left)));
        bar.set_visible(false)?;
        Ok(())
    }

    #[test]
    #[ignore = "Hidden compositor fixture; synthetic preferences, no Windows settings writes"]
    fn native_status_items_follow_windows_preferences_without_overrides() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, false, true, MenuBarWidgets::default())?;
        bar.set_visible(false)?;
        let mut look = bar.look.clone().context("initial look")?;
        look.screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        look.battery = Some(Battery {
            percent: 75,
            charging: false,
            saver: false,
        });
        look.accessories = [None, None];
        look.status.bluetooth_on = false;
        let mut battery_width = [0.0; 2];
        for mask in 0..16 {
            look.status.buttons = TaskbarButtons {
                search: mask & 1 != 0,
                task_view: mask & 2 != 0,
                widgets: mask & 4 != 0,
            };
            look.status.battery_percentage = mask & 8 != 0;
            bar.apply_look(&gfx, look.clone())?;
            for (action, on) in [
                (Action::Search, look.status.buttons.search),
                (Action::TaskView, look.status.buttons.task_view),
                (Action::Widgets, look.status.buttons.widgets),
            ] {
                assert_eq!(
                    bar.zones.iter().filter(|(_, _, a)| *a == action).count(),
                    usize::from(on)
                );
            }
            // The battery is the one Power zone. Its percentage must add
            // label width, without introducing another clickable control.
            let mut power = bar.zones.iter().filter(|(_, _, a)| *a == Action::Power);
            let battery = power.next().context("battery zone")?;
            assert!(power.next().is_none());
            battery_width[usize::from(look.status.battery_percentage)] = battery.1 - battery.0;
        }
        assert!(battery_width[1] > battery_width[0]);
        // No phantom battery or percentage on a desktop without a battery.
        look.battery = None;
        bar.apply_look(&gfx, look)?;
        let count = |action: Action| bar.zones.iter().filter(|(_, _, a)| *a == action).count();
        // Only the control center opens all of quick settings; the network
        // icon has its own list (issue #55).
        assert_eq!(count(Action::QuickSettings), 1);
        assert_eq!(count(Action::Network), 1);
        assert_eq!(count(Action::Power), 0);

        // The native registry handler reads the real Windows values without
        // replacing the media/provider snapshot or resetting the clock timer.
        bar.registry_changed(&gfx)?;
        let current = bar.look.as_ref().context("updated look")?;
        assert!(current.status.buttons == status::taskbar_buttons());
        assert_eq!(
            current.status.battery_percentage,
            status::battery_percentage_enabled()
        );
        Ok(())
    }

    #[test]
    #[ignore = "Hidden compositor fixture; synthetic preferences, nothing is opened"]
    fn native_notification_bell_takes_the_right_end_only_when_chosen() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, false, true, MenuBarWidgets::default())?;
        bar.set_visible(false)?;
        let mut look = bar.look.clone().context("initial look")?;
        look.screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        for notifications in [false, true, false] {
            look.widgets.notifications = notifications;
            bar.apply_look(&gfx, look.clone())?;
            // Zones are pushed from the right edge inward.
            let order: Vec<Action> = bar.zones.iter().map(|(_, _, a)| *a).collect();
            let expected: &[Action] = if notifications {
                &[Action::Notifications, Action::Clock, Action::QuickSettings]
            } else {
                &[Action::Clock, Action::QuickSettings]
            };
            assert_eq!(order.get(..expected.len()), Some(expected));
            assert_eq!(
                order
                    .iter()
                    .filter(|a| **a == Action::Notifications)
                    .count(),
                usize::from(notifications)
            );
        }
        // The clock target is not drawn: choosing one keeps the same look.
        let drawn = bar.look.clone();
        bar.set_clock_target(Some("ms-clock:"));
        assert_eq!(bar.clock_target.as_deref(), Some("ms-clock:"));
        assert!(bar.look == drawn);
        bar.set_clock_target(None);
        assert_eq!(bar.clock_target, None);
        Ok(())
    }

    #[test]
    #[ignore = "Hidden compositor fixture; synthetic network states"]
    fn native_network_moments_wait_out_brief_drops_and_tell_once() -> Result<()> {
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, false, false, MenuBarWidgets::default())?;
        bar.set_visible(false)?;
        bar.cue = None;
        bar.online = None;
        let act = |bar: &mut MenuBar| bar.cue.take().map(|(act, _)| act);
        // The first reading is only the starting point.
        bar.status.network = Network::Ethernet;
        bar.watch_network();
        assert_eq!(act(&mut bar), None);
        // A brief drop says nothing.
        bar.status.network = Network::Offline;
        bar.watch_network();
        assert_eq!(act(&mut bar), None);
        bar.status.network = Network::Ethernet;
        bar.watch_network();
        assert_eq!(act(&mut bar), None);
        // Down for the grace period: told once.
        bar.status.network = Network::Offline;
        bar.watch_network();
        bar.offline_since = Some(Instant::now() - OFFLINE_GRACE);
        bar.watch_network();
        assert_eq!(act(&mut bar), Some(mascot::Act::Offline));
        bar.watch_network();
        assert_eq!(act(&mut bar), None);
        // Back: relief, also once.
        bar.status.network = Network::Ethernet;
        bar.watch_network();
        assert_eq!(act(&mut bar), Some(mascot::Act::Online));
        bar.watch_network();
        assert_eq!(act(&mut bar), None);
        // A hidden bar hands the moment over without a point (the dock's).
        bar.cue = Some((mascot::Act::Online, 10));
        assert!(bar.take_cue().is_some_and(|(_, point)| point.is_none()));
        Ok(())
    }

    #[test]
    #[ignore = "Hidden compositor fixture; synthetic coverage changes"]
    fn native_intelligent_bar_hides_only_while_covered_and_reserves_nothing() -> Result<()> {
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, false, false, MenuBarWidgets::default())?;
        bar.set_visible(false)?;
        bar.set_visible(true)?;
        assert!(bar.reserved_strip().is_some());
        bar.set_smart_hide(true)?;
        // Intelligent: shown, but maximized windows get the whole screen.
        assert!(!bar.auto_hide && bar.reserved_strip().is_none());
        bar.set_covered(&gfx, true)?;
        assert!(bar.auto_hide);
        bar.set_covered(&gfx, false)?;
        assert!(!bar.auto_hide && !bar.revealed && bar.hide_until.is_none());
        // Automatically hide wins: coverage changes nothing.
        bar.set_auto_hide(true)?;
        bar.set_covered(&gfx, true)?;
        assert!(bar.auto_hide);
        bar.set_covered(&gfx, false)?;
        assert!(bar.auto_hide);
        // Back to intelligent while covered: hidden at once.
        bar.set_covered(&gfx, true)?;
        bar.set_auto_hide(false)?;
        assert!(bar.auto_hide);
        // Always visible: reserves its strip again and shows.
        bar.set_smart_hide(false)?;
        assert!(!bar.auto_hide && bar.reserved_strip().is_some());
        bar.set_visible(false)?;
        Ok(())
    }

    #[test]
    #[ignore = "Hidden compositor fixture; synthetic monitor readings"]
    fn native_system_monitor_keeps_its_place_and_samples_only_while_shown() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let widgets = MenuBarWidgets {
            system_monitor: true,
            ..MenuBarWidgets::default()
        };
        let mut bar = MenuBar::create(&gfx, false, false, false, widgets)?;
        bar.set_visible(false)?;
        // Hidden, nothing is sampled.
        assert!(bar.monitor.is_none());
        let mut look = bar.look.clone().context("initial look")?;
        look.screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let lines = |cpu: &str, down: &str| {
            [
                format!("CPU {cpu}"),
                "RAM 48%".to_owned(),
                "↑ 12 KB/s".to_owned(),
                format!("↓ {down}"),
            ]
        };
        let zone = |bar: &MenuBar| {
            bar.zones
                .iter()
                .find(|(_, _, action)| *action == Action::SystemMonitor)
                .map(|(left, right, _)| (*left, *right))
        };
        look.monitor = None;
        bar.apply_look(&gfx, look.clone())?;
        assert_eq!(zone(&bar), None);
        look.monitor = Some(lines("5%", "0 KB/s"));
        bar.apply_look(&gfx, look.clone())?;
        let narrow = zone(&bar).context("monitor zone")?;
        // The last zone pushed is the leftmost: the monitor sits left of
        // every status icon.
        assert_eq!(
            bar.zones.last().map(|(_, _, action)| *action),
            Some(Action::SystemMonitor)
        );
        look.monitor = Some(lines("100%", "35,5 MB/s"));
        bar.apply_look(&gfx, look.clone())?;
        let wide = zone(&bar).context("monitor zone")?;
        assert!(wide.0 < narrow.0 && wide.1 == narrow.1);
        // Narrower digits again: the columns keep their widest size, so the
        // rest of the bar does not shift back and forth.
        look.monitor = Some(lines("5%", "0 KB/s"));
        bar.apply_look(&gfx, look)?;
        assert_eq!(zone(&bar), Some(wide));
        Ok(())
    }

    #[test]
    #[ignore = "Hidden compositor fixture; synthetic volume, no audio writes"]
    fn native_volume_slider_hangs_under_the_speaker_while_there_is_an_output() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        // SAFETY: All composition objects stay on this test's STA thread.
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, false, true, MenuBarWidgets::default())?;
        bar.set_visible(false)?;
        bar.audio = None;
        let volume = Volume {
            muted: false,
            level: 2,
            percent: 40,
        };
        bar.status.volume = Some(volume);
        let mut look = bar.look.clone().context("initial look")?;
        look.screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        look.track = None;
        look.status.volume = Some(volume);
        look.panel = Some(Island::Volume);
        bar.apply_look(&gfx, look.clone())?;
        assert_eq!(bar.panel, Some(Island::Volume));
        let (speaker_left, speaker_right, _) = *bar
            .zones
            .iter()
            .find(|(_, _, action)| *action == Action::Sound)
            .context("speaker zone")?;
        // The capsule hangs centred under the speaker, with its slider and mute.
        let center = (bar.panel_span.left + bar.panel_span.right) / 2.0;
        assert!(bar.panel_span.width() > 0.0);
        assert!(center > speaker_left && center < speaker_right);
        assert!(
            bar.island_hits
                .iter()
                .any(|hit| matches!(hit.action, IslandAction::Volume(_)))
        );
        assert!(
            bar.island_hits
                .iter()
                .any(|hit| matches!(hit.action, IslandAction::Mute))
        );
        assert!(bar.volume_controls.is_some());
        // Without an output there is nothing to slide: the panel closes.
        look.status.volume = None;
        bar.apply_look(&gfx, look.clone())?;
        assert_eq!(bar.panel, None);
        assert_eq!(bar.panel_span.width(), 0.0);

        // Through a real click on the speaker: it opens, a second one closes.
        // Clicks redraw from the real screen, so lay the bar out from it too.
        bar.status.volume = Some(volume);
        bar.refresh(&gfx)?;
        let (left, right, _) = *bar
            .zones
            .iter()
            .find(|(_, _, action)| *action == Action::Sound)
            .context("speaker zone")?;
        let x = (left + right) / 2.0;
        bar.click(&gfx, x, 10.0)?;
        assert_eq!(bar.panel, Some(Island::Volume));
        assert!(bar.panel_span.width() > 0.0);
        // Windows follows a click with a move: resting on the speaker, or
        // going down to the slider, keeps it open.
        bar.pointer_moved(&gfx, x, 10.0)?;
        let below = (bar.bounds.bottom - bar.bounds.top) as f32 + 4.0;
        bar.pointer_moved(&gfx, x, below)?;
        assert_eq!(bar.panel, Some(Island::Volume));
        bar.click(&gfx, x, 10.0)?;
        assert_eq!(bar.panel, None);
        // The pointer may go anywhere: it stays, as the other menus do.
        bar.click(&gfx, x, 10.0)?;
        assert_eq!(bar.panel, Some(Island::Volume));
        bar.pointer_moved(&gfx, (x - 300.0).max(0.0), 10.0)?;
        bar.pointer_moved(&gfx, (x - 300.0).max(0.0), below + 400.0)?;
        bar.hover(&gfx, false)?;
        assert_eq!(bar.panel, Some(Island::Volume));
        // Another app coming to the front closes it.
        bar.volume_front = bar.volume_front.wrapping_add(1);
        bar.check_pointer(&gfx)?;
        assert_eq!(bar.panel, None);
        // So does what a click elsewhere sends.
        bar.click(&gfx, x, 10.0)?;
        let open = bar.visual_height;
        bar.dismiss_island(&gfx)?;
        assert_eq!(bar.panel, None);
        // It takes no more clicks, but is seen folding back into the speaker
        // before the window shrinks to the bar.
        assert_eq!(bar.panel_span.width(), 0.0);
        let moves = system::animations_enabled();
        assert_eq!(bar.folding.is_some(), moves);
        assert_eq!(bar.visual_height == open, moves);
        bar.finish_fold()?;
        assert!(bar.folding.is_none());
        assert_eq!(bar.visual_height, bar.bounds.bottom - bar.bounds.top);
        // Opened again while folding, the new one takes over.
        bar.click(&gfx, x, 10.0)?;
        bar.dismiss_island(&gfx)?;
        bar.click(&gfx, x, 10.0)?;
        assert!(bar.folding.is_none() && bar.slider.is_some());
        Ok(())
    }

    #[test]
    #[ignore = "Hidden compositor fixture; synthetic Bluetooth states, no hardware changes"]
    fn native_bluetooth_indicator_appears_only_for_an_enabled_system_radio() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, false, true, MenuBarWidgets::default())?;
        bar.set_visible(false)?;
        bar.bluetooth = None;
        let mut look = bar.look.clone().context("initial look")?;
        look.screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        for on in [false, true, false] {
            look.status.bluetooth_on = on;
            bar.status.bluetooth_on = on;
            bar.apply_look(&gfx, look.clone())?;
            assert_eq!(
                bar.zones
                    .iter()
                    .filter(|(_, _, action)| *action == Action::Bluetooth)
                    .count(),
                usize::from(on)
            );
        }
        // The native event handler updates the cached Look instead of running
        // provider/process scans or re-reading unrelated Windows preferences.
        look.status.bluetooth_on = true;
        bar.apply_look(&gfx, look)?;
        bar.bluetooth_changed(&gfx)?;
        assert!(
            !bar.zones
                .iter()
                .any(|(_, _, action)| *action == Action::Bluetooth)
        );
        Ok(())
    }

    #[test]
    #[ignore = "Native popup layout/input regression; hidden window, no audio writes"]
    fn native_popup_overflow_and_layout_changes_keep_input_in_sync() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        // SAFETY: All composition objects stay on this test's STA thread.
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, false, true, MenuBarWidgets::default())?;
        bar.set_visible(false)?;
        bar.audio = None;
        let mut look = bar.look.clone().context("initial look")?;
        look.screen = RECT {
            left: -1920,
            top: -768,
            right: 0,
            bottom: 0,
        };
        look.track = None;
        look.panel = Some(Island::Usage);
        look.usage_enabled = true;
        look.active_providers.0.fill(true);
        for provider in Provider::ALL {
            look.usage.providers[provider as usize] = ProviderUsage {
                state: State::Ready,
                windows: [300, 10_080]
                    .into_iter()
                    .map(|minutes| usage::Window {
                        label: None,
                        minutes,
                        used_percent: 30,
                        resets_at: None,
                    })
                    .collect(),
                fetched_at: Some(std::time::SystemTime::now()),
            };
        }
        let opencode = &mut look.usage.providers[Provider::OpenCode as usize];
        opencode.windows.push(usage::Window {
            label: None,
            minutes: 43_200,
            used_percent: 10,
            resets_at: None,
        });
        for style in [IslandStyle::Notch, IslandStyle::Bubble] {
            look.widgets.island_style = style;
            for scale in [1.0, 1.5, 2.0] {
                look.scale = scale;
                for light in [false, true] {
                    look.light = light;
                    bar.usage_scroll = 0.0;
                    bar.build(&gfx, &look)?;
                    assert!(bar.visual_height <= 769, "popup must fit a 768 px display");
                    if scale == 1.0 {
                        assert!(bar.usage_viewport.is_none());
                        continue;
                    }
                    let viewport = bar
                        .usage_viewport
                        .as_ref()
                        .context("overflow needs a viewport")?;
                    let bounds = viewport.bounds;
                    let maximum = viewport.maximum;
                    assert!(maximum > 0.0);
                    let body = viewport.content.clone();
                    let down = viewport.down.clone();
                    let root = bar.surface.Children()?.First()?.Current()?;
                    for _ in 0..20 {
                        assert!(bar.scroll_usage(48.0)?);
                    }
                    assert_eq!(bar.surface.Children()?.First()?.Current()?, root);
                    assert_eq!(bar.usage_scroll, maximum);
                    assert_eq!(body.Offset()?.Y, -(maximum * scale).round());
                    assert_eq!(down.Opacity()?, 0.22);
                    let up = bar
                        .island_hits
                        .iter()
                        .find(|hit| matches!(hit.action, IslandAction::ScrollUsage(-1)))
                        .context("scroll up button")?;
                    let (left, top, right, bottom) = up.bounds;
                    assert!(
                        left >= bounds.0
                            && top >= bounds.1
                            && right <= bounds.2
                            && bottom <= bounds.3
                    );
                    bar.click(&gfx, (left + right) / 2.0, (top + bottom) / 2.0)?;
                    assert!(bar.usage_scroll < maximum);
                    assert_eq!(bar.surface.Children()?.First()?.Current()?, root);
                    assert!(bar.scroll_usage(-10_000.0)?);
                    assert_eq!(bar.usage_scroll, 0.0);
                }
            }
        }
        // A busy refresh is not another active input target.
        look.usage_refreshing = true;
        bar.build(&gfx, &look)?;
        assert!(
            !bar.island_hits
                .iter()
                .any(|hit| matches!(hit.action, IslandAction::Refresh))
        );
        look.usage_refreshing = false;
        bar.scroll_usage(10_000.0)?;
        look.active_providers.0.fill(false);
        look.active_providers.0[Provider::Codex as usize] = true;
        bar.build(&gfx, &look)?;
        assert_eq!(bar.usage_scroll, 0.0); // A refresh that removes rows clamps the offset.
        assert!(bar.usage_viewport.is_none());

        look.panel = Some(Island::Music);
        look.track = Some(Track::test_fixture());
        bar.panel = look.panel;
        bar.status.volume = Some(Volume {
            level: 2,
            muted: false,
            percent: 50,
        });
        look.status = bar.status;
        bar.apply_look(&gfx, look.clone())?;
        bar.apply_volume_reading(
            &gfx,
            Some(Volume {
                level: 0,
                muted: true,
                percent: 0,
            }),
        )?;
        // Mute/glyph changes render the current snapshot; a full refresh would
        // replace this monitor and scan live processes/system status again.
        assert!(
            bar.look
                .as_ref()
                .is_some_and(|current| current.screen == look.screen
                    && current.status.volume.is_some_and(|volume| volume.muted))
        );
        let span = bar
            .island_hits
            .iter()
            .find_map(|hit| match hit.action {
                IslandAction::Volume(span) => Some(span),
                _ => None,
            })
            .context("slider")?;
        bar.volume_drag = Some(span); // Never capture the user's mouse in a test.
        bar.queue_volume(span, span.top);
        look.scale = 1.5;
        bar.apply_look(&gfx, look.clone())?;
        assert!(
            bar.volume_drag.is_none()
                && bar.pending_volume.is_none()
                && bar.volume_target.is_none()
        );
        assert!(bar.release_volume(Some(span.bottom))?); // Late up must not activate another button.
        let span = bar
            .island_hits
            .iter()
            .find_map(|hit| match hit.action {
                IslandAction::Volume(span) => Some(span),
                _ => None,
            })
            .context("new slider")?;
        bar.volume_drag = Some(span);
        bar.queue_volume(span, span.bottom);
        // Move the capsule by changing its anchor style, without changing the
        // monitor/DPI. A provider count can now leave the capsule in place.
        look.widgets.island_style = IslandStyle::Notch;
        bar.apply_look(&gfx, look.clone())?;
        assert!(bar.volume_drag.is_none() && bar.pending_volume.is_none());

        // A trigger that cannot fit must not leave a latent open popup.
        look.screen.right = look.screen.left + 160;
        bar.apply_look(&gfx, look.clone())?;
        assert!(bar.panel.is_none() && bar.look.as_ref().is_some_and(|look| look.panel.is_none()));
        let mut wide = bar.look.clone().context("crowded look")?;
        wide.screen.right = wide.screen.left + 1920;
        bar.apply_look(&gfx, wide)?;
        assert!(bar.panel_span.width() <= 0.0 && bar.usage_viewport.is_none());
        Ok(())
    }

    #[test]
    fn vertical_volume_coordinates_increase_upwards_and_clamp_at_both_ends() {
        let span = VolumeTrack {
            center_x: 200.0,
            top: 100.0,
            bottom: 300.0,
            horizontal: None,
        };
        for (y, expected) in [
            (-100.0, 100),
            (100.0, 100),
            (200.0, 50),
            (299.0, 1),
            (300.0, 0),
            (500.0, 0),
            (f32::NAN, 0),
            (f32::INFINITY, 0),
        ] {
            assert_eq!(volume_percent(span, y), expected);
        }
        assert_eq!(volume_percent(VolumeTrack::default(), 1.0), 0);
    }

    #[test]
    fn volume_capsule_stays_beside_the_player_and_inside_each_screen_edge() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for (left, right, width) in [
                (12.0, 372.0, 800.0),
                (428.0, 788.0, 800.0),
                (220.0, 580.0, 800.0),
                (12.0, 380.0, 392.0),
            ] {
                let (music, capsule) = volume_popover_layout(
                    Span {
                        left: left * scale,
                        right: right * scale,
                    },
                    width * scale,
                    scale,
                );
                assert!(music.left >= 0.0 && capsule.left >= 0.0);
                assert!(music.right <= width * scale && capsule.right <= width * scale);
                assert!(
                    music.right < capsule.left || capsule.right < music.left,
                    "never cover playback controls"
                );
                assert!(music.width() > capsule.width());
            }
        }
        let panel = Span {
            left: 428.0,
            right: 788.0,
        };
        let (music, capsule) = volume_popover_layout(panel, 800.0, 1.0);
        assert!(music == panel && capsule.right < music.left);
    }

    #[test]
    fn playback_timestamps_include_hours_without_affecting_short_tracks() {
        for (seconds, expected) in [
            (0, "0:00"),
            (65, "1:05"),
            (3599, "59:59"),
            (3600, "1:00:00"),
            (3661, "1:01:01"),
        ] {
            assert_eq!(media_time(seconds), expected);
        }
    }

    #[test]
    fn percentage_changes_keep_the_same_indicator_but_mute_and_device_changes_do_not() {
        let volume = Volume {
            level: 2,
            muted: false,
            percent: 40,
        };
        assert!(same_volume_indicator(
            Some(volume),
            Some(Volume {
                percent: 60,
                ..volume
            })
        ));
        assert!(!same_volume_indicator(
            Some(volume),
            Some(Volume {
                muted: true,
                ..volume
            })
        ));
        assert!(!same_volume_indicator(
            Some(volume),
            Some(Volume { level: 3, ..volume })
        ));
        assert!(!same_volume_indicator(Some(volume), None));
        assert!(!same_volume_indicator(None, Some(volume)));
    }

    #[test]
    #[ignore = "Native compositor coverage; hidden test window, no audio writes"]
    fn native_music_artwork_and_volume_fit_both_styles_and_release_drag_state() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, false, true, MenuBarWidgets::default())?;
        bar.set_visible(false)?;
        bar.audio = None; // This fixture can never change the user's audio.
        bar.status.volume = Some(Volume {
            level: 2,
            muted: false,
            percent: 42,
        });
        let mut look = bar.look.clone().context("initial look")?;
        look.status = bar.status;
        look.panel = Some(Island::Music);
        look.track = Some(Track::test_fixture());
        for style in [IslandStyle::Notch, IslandStyle::Bubble] {
            look.widgets.island_style = style;
            for scale in [1.0, 1.25, 1.5, 2.0] {
                look.scale = scale;
                for (material, light, glass) in Material::ALL.into_iter().flat_map(|material| {
                    [(true, true), (false, true), (true, false), (false, false)]
                        .into_iter()
                        .map(move |(light, glass)| (material, light, glass))
                }) {
                    look.material = material;
                    look.light = light;
                    look.glass = glass;
                    bar.build(&gfx, &look)?;
                    assert!(bar.cover.is_some());
                    assert!(bar.progress_controls.is_some());
                    let capsule = bar
                        .volume_controls
                        .as_ref()
                        .context("volume capsule should be visible with the player")?
                        .geometry;
                    let progress = bar.progress_controls.as_ref().context("progress")?;
                    assert_eq!(
                        progress.width,
                        progress.geometry.width - progress.geometry.px(52.0),
                        "the progress track keeps only a balanced right inset"
                    );
                    assert!(
                        progress.geometry.left + progress.geometry.width <= capsule.left
                            || progress.geometry.left >= capsule.left + capsule.width,
                        "the volume capsule stays beside the player"
                    );
                    let brush = bar.cover.as_ref().context("missing cover")?.1.clone();
                    bar.build(&gfx, &look)?;
                    assert_eq!(bar.cover.as_ref().context("cached cover")?.1, brush);
                    let volume = bar
                        .island_hits
                        .iter()
                        .find(|hit| matches!(hit.action, IslandAction::Volume(_)))
                        .context("missing volume hit")?;
                    let (left, top, right, bottom) = volume.bounds;
                    assert!(left >= bar.panel_span.left && right <= bar.panel_span.right);
                    assert!(
                        top >= HEIGHT * scale
                            && bottom <= (HEIGHT + PANEL_GAP + look.panel_height()) * scale + 1.0
                    );
                    let geometry = bar
                        .volume_controls
                        .as_ref()
                        .context("volume controls")?
                        .geometry;
                    // Click the visible speaker's centre, not merely somewhere
                    // inside an independently specified hit rectangle.
                    let speaker = bar
                        .island_hits
                        .iter()
                        .find(|hit| {
                            hit.at(
                                geometry.left + geometry.width / 2.0,
                                geometry.top + geometry.px(155.0),
                            )
                        })
                        .context("speaker has no hit target")?;
                    assert!(matches!(speaker.action, IslandAction::Mute));
                    let slider = bar
                        .island_hits
                        .iter()
                        .find(|hit| hit.at((left + right) / 2.0, geometry.top + geometry.px(82.0)))
                        .context("slider has no hit target")?;
                    assert!(matches!(slider.action, IslandAction::Volume(_)));
                }
            }
        }
        // Commit the synthetic player to input/cache state after the layout
        // matrix. build() alone does not update the open panel or cached Look.
        bar.apply_look(&gfx, look.clone())?;
        let image = Arc::new(muelle_shell::icons::IconImage {
            width: 8,
            height: 8,
            bgra: [20, 40, 80, 255].repeat(64),
        });
        look.track.as_mut().context("track")?.artwork = Some(image.clone());
        bar.build(&gfx, &look)?;
        assert!(
            bar.cover
                .as_ref()
                .and_then(|(source, _)| source.as_ref())
                .is_some_and(|source| Arc::ptr_eq(source, &image))
        );
        // Compare the old full redraw path with retained updates without ever
        // writing the real audio endpoint. Tree identity is the regression
        // assertion; timings are informational, not a flaky speed threshold.
        let started = Instant::now();
        for step in 0..64 {
            bar.status.volume = Some(Volume {
                level: 2,
                muted: false,
                percent: 40 + step % 20,
            });
            look.status = bar.status;
            bar.build(&gfx, &look)?;
        }
        let full_redraw = started.elapsed();
        bar.look = Some(look.clone());
        let root = bar.surface.Children()?.First()?.Current()?;
        let mut update = look.track.clone().context("track for progress update")?;
        update.timeline = Track::test_fixture().timeline;
        bar.media = Some(media::Watch::test_snapshot(update));
        bar.media_changed(&gfx)?;
        assert_eq!(
            bar.surface.Children()?.First()?.Current()?,
            root,
            "position events retain the visual tree"
        );
        bar.visible = true; // The native window stays hidden throughout the fixture.
        bar.revealed = true;
        bar.sync_progress_watch();
        assert!(bar.progress_timer);
        bar.visible = false;
        bar.sync_progress_watch();
        assert!(
            !bar.progress_timer,
            "hidden popups must have no progress timer"
        );
        let started = Instant::now();
        for step in 0..64 {
            bar.apply_volume_reading(
                &gfx,
                Some(Volume {
                    level: 2,
                    muted: false,
                    percent: 40 + step % 20,
                }),
            )?;
            assert_eq!(bar.surface.Children()?.First()?.Current()?, root);
            assert_eq!(
                bar.volume_controls
                    .as_ref()
                    .context("retained volume")?
                    .label_percent,
                40 + step % 20
            );
        }
        eprintln!(
            "64 volume updates: full redraw {:?}, retained {:?} (no audio writes)",
            full_redraw,
            started.elapsed()
        );
        let span = VolumeTrack {
            center_x: 200.0,
            top: 100.0,
            bottom: 300.0,
            horizontal: None,
        };
        bar.volume_drag = Some(span); // No SetCapture in a test.
        bar.queue_volume(span, 260.0);
        bar.pointer_moved(&gfx, 999.0, 140.0)?;
        let player = bar.surface.Children()?.First()?.Current()?;
        bar.refresh_backdrops(&gfx)?;
        assert_eq!(bar.surface.Children()?.First()?.Current()?, player);
        assert!(bar.volume_drag.is_some());
        assert_eq!(bar.pending_volume, Some(80));
        assert_eq!(
            bar.volume_controls
                .as_ref()
                .context("immediate percentage")?
                .label_percent,
            80
        );
        assert_eq!(
            bar.volume_controls
                .as_ref()
                .context("immediate fill")?
                .position_percent,
            Some(80)
        );
        let controls = bar.volume_controls.as_ref().context("vertical fill")?;
        assert!((controls.fill.Size()?.Y - controls.height * 0.8).abs() < 0.01);
        assert!(
            (controls.fill.Offset()?.Y + controls.fill.Size()?.Y - controls.height).abs() < 0.01,
            "fill stays attached to the bottom"
        );
        let value = controls.value.as_ref().context("volume label visual")?;
        let label = value.Size()?;
        assert!((value.Offset()?.X + label.X / 2.0 - controls.geometry.width / 2.0).abs() < 0.01);
        // An endpoint acknowledgement must not drag the fill backwards while
        // a newer pointer target is still waiting for its coalesced write.
        bar.apply_volume_reading(
            &gfx,
            Some(Volume {
                level: 2,
                muted: false,
                percent: 50,
            }),
        )?;
        assert_eq!(
            bar.volume_controls
                .as_ref()
                .context("optimistic fill")?
                .position_percent,
            Some(80)
        );
        assert_eq!(bar.surface.Children()?.First()?.Current()?, root);
        assert!(bar.release_volume(Some(300.0))?);
        assert!(bar.pending_volume.is_none() && bar.volume_drag.is_none());
        assert!(!bar.release_volume(None)?);
        assert!(bar.release_volume(Some(200.0))?); // Late up after capture loss/timer.
        assert!(!bar.release_volume(Some(200.0))?);
        bar.status.volume = None;
        look.status = bar.status;
        // Wallpaper/DWM changes renew only the host sample. Cached content and
        // the open music popup remain intact when the theme itself is unchanged.
        bar.look = Some(look.clone());
        let previous_material = bar.surface.Children()?.First()?.Current()?;
        bar.refresh_backdrops(&gfx)?;
        assert!(bar.look.as_ref() == Some(&look));
        bar.apply_look(&gfx, look.clone())?;
        assert_eq!(
            bar.surface.Children()?.First()?.Current()?,
            previous_material
        );
        bar.build(&gfx, &look)?;
        assert!(
            !bar.island_hits
                .iter()
                .any(|hit| matches!(hit.action, IslandAction::Volume(_) | IslandAction::Mute))
        );
        look.track.as_mut().context("track")?.timeline = None;
        bar.apply_look(&gfx, look)?;
        assert!(bar.progress_controls.is_none() && !bar.progress_timer);
        Ok(())
    }

    #[test]
    #[ignore = "Requires Windows composition; hidden window and no provider requests"]
    fn opencode_only_measured_go_appears_in_both_island_styles() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        // SAFETY: The dispatcher and hidden composition objects belong to this thread.
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, false, true, MenuBarWidgets::default())?;
        bar.set_visible(false)?;
        let mut look = bar.look.clone().context("initial look")?;
        look.track = None;
        look.active_providers = ActiveProviders::default();
        look.active_providers.0[Provider::OpenCode as usize] = true;
        // Yesterday's saved quota is not evidence that Codex is running now.
        look.usage.providers[Provider::Codex as usize] = ProviderUsage {
            state: State::Ready,
            windows: vec![usage::Window {
                label: None,
                minutes: 300,
                used_percent: 42,
                resets_at: None,
            }],
            fetched_at: Some(std::time::SystemTime::now() - Duration::from_secs(24 * 60 * 60)),
        };
        let quota: Vec<_> = [300, 10_080, 43_200]
            .into_iter()
            .map(|minutes| usage::Window {
                label: None,
                minutes,
                used_percent: 15,
                resets_at: Some(chrono::Utc::now() + chrono::Duration::hours(2)),
            })
            .collect();
        for style in [IslandStyle::Notch, IslandStyle::Bubble] {
            look.widgets.island_style = style;
            for scale in [1.0, 1.25, 1.5, 2.0] {
                look.scale = scale;
                for (light, glass) in [(true, true), (false, true), (true, false), (false, false)] {
                    look.light = light;
                    look.glass = glass;
                    look.panel = Some(Island::Usage);
                    look.usage_enabled = true;
                    look.usage.providers[Provider::OpenCode as usize] = ProviderUsage::default();
                    bar.apply_look(&gfx, look.clone())?;
                    assert!(bar.island_hits.is_empty() && bar.panel.is_none());
                    assert_eq!(bar.triggers_span.width(), 0.0);
                    look.usage.providers[Provider::OpenCode as usize] = ProviderUsage {
                        state: State::Ready,
                        windows: quota.clone(),
                        fetched_at: Some(std::time::SystemTime::now()),
                    };
                    bar.apply_look(&gfx, look.clone())?;
                    let current = bar.look.as_ref().context("rendered Go")?;
                    let providers = island_providers(current);
                    assert_eq!(providers.len(), 1);
                    assert!(providers.iter().all(|entry| entry.0 == Provider::OpenCode));
                    assert_eq!(
                        current.panel_content_height(),
                        74.0 + ISLAND_ROW_HEIGHT + 26.0
                    );
                    assert!(bar.panel_span.width() > 0.0);
                    assert!(
                        bar.island_hits
                            .iter()
                            .any(|hit| matches!(hit.action, IslandAction::Toggle(Island::Usage)))
                    );
                    assert!(
                        bar.island_hits
                            .iter()
                            .any(|hit| matches!(hit.action, IslandAction::Refresh))
                    );
                }
            }
        }
        // Removing Go credentials/quota closes its open popup and removes the trigger.
        look.usage.providers[Provider::OpenCode as usize] = ProviderUsage {
            state: State::SignIn,
            ..ProviderUsage::default()
        };
        bar.apply_look(&gfx, look)?;
        assert!(bar.panel.is_none() && bar.panel_span.width() == 0.0);
        assert!(bar.island_hits.is_empty() && bar.usage_viewport.is_none());
        Ok(())
    }

    #[test]
    #[ignore = "Requires Windows desktop composition; keeps the bar hidden"]
    fn accessory_opt_out_blocks_startup_resume_and_retry() -> Result<()> {
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, true, true, MenuBarWidgets::default())?;
        bar.set_visible(false)?;
        assert!(!bar.accessories_enabled && bar.accessories.is_none());
        bar.restart_accessories(&gfx)?;
        bar.tick(&gfx)?;
        assert!(bar.accessories.is_none());
        bar.set_accessories_enabled(&gfx, true)?;
        assert!(bar.accessories.is_some());
        bar.set_accessories_enabled(&gfx, false)?;
        bar.accessory_retry_at = Instant::now() - Duration::from_secs(1);
        bar.restart_accessories(&gfx)?;
        bar.tick(&gfx)?;
        assert!(!bar.accessories_enabled && bar.accessories.is_none());
        assert!(
            bar.look
                .as_ref()
                .is_some_and(|look| look.accessories == [None, None])
        );
        Ok(())
    }

    #[test]
    fn accessory_status_ignores_hidden_metadata_and_hides_incomplete_readings() {
        use muelle_shell::accessories::{Device, State};
        let mut snapshot = AccessorySnapshot {
            state: State::Ready,
            ..Default::default()
        };
        assert_eq!(accessory_readings(&snapshot), [None, None]);
        snapshot.devices = vec![
            Device {
                id: "mouse".into(),
                name: "Mouse".into(),
                kind: AccessoryKind::Mouse,
                percent: Some(0),
                conflicting: false,
                active_audio: false,
            },
            Device {
                id: "headset".into(),
                name: "Headset".into(),
                kind: AccessoryKind::Headset,
                percent: None,
                conflicting: false,
                active_audio: true,
            },
        ];
        let before = accessory_readings(&snapshot);
        assert!(before[0].is_some_and(|reading| reading.percent == Some(0)));
        assert!(before[1].is_some_and(|reading| reading.percent.is_none()));
        snapshot.devices[0].name = "New name".into();
        assert!(accessory_readings(&snapshot) == before);
        for state in [State::Loading, State::Unavailable] {
            snapshot.state = state;
            assert_eq!(accessory_readings(&snapshot), [None, None]);
        }
    }

    #[test]
    #[ignore = "Requires Windows desktop composition; keeps the test bar hidden"]
    fn accessory_indicators_render_without_controls_or_popups() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, true, true, MenuBarWidgets::default())?;
        bar.set_visible(false)?;
        bar.accessories = None;
        let mut look = bar.look.clone().context("missing initial menu bar")?;
        look.track = None;
        for (scale, material) in [1.0, 1.25, 1.5, 2.0].into_iter().zip(Material::ALL) {
            for light in [true, false] {
                for glass in [true, false] {
                    look.scale = scale;
                    look.material = material;
                    look.light = light;
                    look.glass = glass;
                    look.accessories = [None, None];
                    bar.build(&gfx, &look)?;
                    let root: ContainerVisual =
                        bar.surface.Children()?.First()?.Current()?.cast()?;
                    let empty_visuals = root.Children()?.Count()?;
                    let controls = bar.zones.len();
                    look.accessories = [
                        Some(AccessoryReading {
                            kind: AccessoryKind::Mouse,
                            percent: Some(76),
                        }),
                        Some(AccessoryReading {
                            kind: AccessoryKind::Headset,
                            percent: Some(58),
                        }),
                    ];
                    bar.build(&gfx, &look)?;
                    let root: ContainerVisual =
                        bar.surface.Children()?.First()?.Current()?.cast()?;
                    assert_eq!(root.Children()?.Count()?, empty_visuals + 4);
                    assert_eq!(bar.zones.len(), controls);
                    assert!(bar.island_hits.is_empty());
                    assert!(bar.outside_click_hook.is_none());
                    assert_eq!(bar.panel, None);
                }
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "Requires Windows desktop composition"]
    fn changing_ui_language_redraws_unchanged_menu_bar_content() -> Result<()> {
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        struct RestoreLanguage(Language);
        impl Drop for RestoreLanguage {
            fn drop(&mut self) {
                strings::set_language(self.0);
            }
        }
        let _restore = RestoreLanguage(strings::language());
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        strings::set_language(Language::Es);
        let mut bar = MenuBar::create(&gfx, false, true, true, MenuBarWidgets::default())?;
        assert!(
            bar.look
                .as_ref()
                .is_some_and(|look| look.language == Language::Es)
        );
        for language in [
            Language::En,
            Language::Fr,
            Language::Zh,
            Language::Hi,
            Language::Ar,
            Language::Bn,
            Language::Pt,
            Language::Es,
        ] {
            let previous = bar.surface.Children()?.First()?.Current()?;
            strings::set_language(language);
            bar.refresh(&gfx)?;
            assert_ne!(
                previous,
                bar.surface.Children()?.First()?.Current()?,
                "translation-only changes must rebuild the content"
            );
            assert!(
                bar.look
                    .as_ref()
                    .is_some_and(|look| look.language == language)
            );
            // Exercise Windows shaping/font fallback and compact surface bounds,
            // including mixed Arabic + Latin text and Hindi/Bengali conjuncts.
            for text in [
                strings::text().usage_title,
                strings::text().media_title,
                strings::text().usage_claude_sign_in,
            ] {
                let label = gfx.text_brush_fitted(text, 1.0, 13.0, false, Ink::Dark, 160.0)?;
                assert!(label.width > 0.0 && label.width <= 160.0);
                assert!(label.height > 0.0 && label.height < 100.0);
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "Requires Windows desktop composition"]
    fn auto_hidden_bar_can_reveal_and_hide_repeatedly() -> Result<()> {
        use windows::Win32::{
            System::WinRT::{
                CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
                DispatcherQueueOptions,
            },
            UI::WindowsAndMessaging::IsWindowVisible,
        };
        // SAFETY: The dispatcher and bar belong to this test thread.
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, true, true, MenuBarWidgets::default())?;
        assert!(
            !unsafe { IsWindowVisible(bar.hwnd) }.as_bool(),
            "auto-hide must apply before the first frame"
        );
        bar.set_auto_hide(true)?;
        for _ in 0..3 {
            assert!(!unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
            assert_eq!(
                bar.surface.Opacity()?,
                0.0,
                "hidden content must stay transparent"
            );
            let point = POINT {
                x: (bar.bounds.left + bar.bounds.right) / 2,
                y: bar.bounds.top,
            };
            bar.edge_rested(&gfx, point)?;
            assert!(unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
            // A queued leave from before the reveal must not hide it while
            // the pointer is still at the edge, including its first pixel.
            bar.pointer_left_at(&gfx, point)?;
            assert!(unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
            let surface = bar.surface.clone();
            bar.set_app_name(&gfx, "Muelle regression test")?;
            assert_eq!(
                bar.surface, surface,
                "redraws must preserve the animation parent"
            );
            let outside = POINT {
                y: bar.bounds.bottom,
                ..point
            };
            bar.pointer_left_at(&gfx, outside)?;
            if bar.hide_until.is_some() {
                // Returning during the exit cancels it. Its already queued
                // completion must not close the bar after that reversal.
                bar.pointer_left_at(&gfx, point)?;
                let old_epoch = bar.animation_epoch;
                bar.finish_hide_at(
                    &gfx,
                    Instant::now() + Duration::from_secs(1),
                    outside,
                    Some(old_epoch.wrapping_sub(1)),
                )?;
                assert!(unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
                bar.pointer_left_at(&gfx, outside)?;
                // An old completion must also be ignored during a newer exit.
                bar.finish_hide_at(
                    &gfx,
                    Instant::now() + Duration::from_secs(1),
                    outside,
                    Some(old_epoch),
                )?;
                assert!(unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
                let epoch = bar.animation_epoch;
                bar.finish_hide_at(&gfx, Instant::now(), outside, None)?;
                assert!(unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
                bar.finish_hide_at(&gfx, Instant::now(), outside, Some(epoch))?;
            }
        }
        assert!(!unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
        bar.set_auto_hide(false)?;
        assert!(unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
        bar.set_auto_hide(true)?;
        assert!(!unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
        bar.edge_rested(
            &gfx,
            POINT {
                x: bar.bounds.right / 2,
                y: bar.bounds.top,
            },
        )?;
        bar.set_visible(false)?;
        assert!(!unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
        assert!(bar.hide_until.is_none());
        bar.set_visible(true)?;
        assert!(!unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
        Ok(())
    }

    #[test]
    #[ignore = "Requires Windows desktop composition; runs visible transitions"]
    fn compositor_completion_hides_only_the_current_exit() -> Result<()> {
        use windows::Win32::{
            System::WinRT::{
                CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
                DispatcherQueueOptions,
            },
            UI::WindowsAndMessaging::{
                DispatchMessageW, IsWindowVisible, MSG, PM_REMOVE, PeekMessageW,
            },
        };
        // SAFETY: The dispatcher, queue, window and compositor are test-owned.
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, true, true, MenuBarWidgets::default())?;
        bar.set_app_name(&gfx, "Muelle animation test")?;
        bar.set_auto_hide(true)?;
        let inside = POINT {
            x: bar.bounds.left + 100,
            y: bar.bounds.top,
        };
        let outside = POINT {
            y: bar.bounds.bottom + 50,
            ..inside
        };
        let pump = |bar: &mut MenuBar, duration: Duration, point: POINT| -> Result<usize> {
            let until = Instant::now() + duration;
            let mut completions = 0;
            let mut msg = MSG::default();
            while Instant::now() < until {
                // Pump the dispatcher so real compositor completion events run.
                // Pointer state is deterministic; no mouse input is injected.
                while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                    if msg.hwnd == bar.hwnd && msg.message == HIDE_ANIMATION_DONE {
                        completions += 1;
                        bar.finish_hide_at(&gfx, Instant::now(), point, Some(msg.wParam.0))?;
                    } else if msg.hwnd == bar.hwnd
                        && msg.message == WM_TIMER
                        && msg.wParam.0 == HIDE_ANIMATION_TIMER
                    {
                        bar.finish_hide_at(&gfx, Instant::now(), point, None)?;
                    } else {
                        unsafe { DispatchMessageW(&msg) };
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(completions)
        };
        pump(&mut bar, Duration::from_millis(300), outside)?;
        for _ in 0..3 {
            bar.hover(&gfx, true)?;
            pump(&mut bar, Duration::from_millis(500), inside)?;
            assert!(unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
            bar.hover(&gfx, false)?;
            if system::animations_enabled() {
                assert!(unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
            }
            let completions = pump(&mut bar, Duration::from_millis(500), outside)?;
            if system::animations_enabled() {
                assert_eq!(completions, 1, "exit must complete through the compositor");
            }
            assert!(!unsafe { IsWindowVisible(bar.hwnd) }.as_bool());
            assert_eq!(bar.surface.Opacity()?, 0.0);
        }
        Ok(())
    }

    #[test]
    fn clicking_usage_replaces_music_and_clicking_again_closes_it() {
        let open = toggle_panel(Some(Island::Music), Island::Usage);
        assert_eq!(open, Some(Island::Usage));
        assert_eq!(toggle_panel(open, Island::Usage), None);
    }

    #[test]
    fn usage_panel_covers_the_last_provider_even_when_the_trigger_is_wide() {
        let screen = 1920.0;
        let triggers = trigger_layout(
            Span {
                left: 210.0,
                right: 1540.0,
            },
            screen / 2.0,
            1.25,
            true,
            5,
        );
        let Some(usage) = triggers[1].1 else {
            panic!("Usage trigger should fit");
        };
        let panel = panel_span(usage, screen, 550.0);
        assert!(panel.left <= usage.left && panel.right >= usage.right);
    }

    #[test]
    fn narrow_bar_still_gives_each_trigger_its_own_clickable_span() {
        let bounds = Span {
            left: 200.0,
            right: 390.0,
        };
        let [(_, Some(music)), (_, Some(usage))] = trigger_layout(bounds, 300.0, 1.5, true, 3)
        else {
            panic!("Both triggers should fit");
        };
        assert!(
            music.left >= bounds.left && music.right < usage.left && usage.right <= bounds.right
        );
    }

    #[test]
    fn bubble_layout_aligns_to_right_status_edge_and_stays_compact() {
        let bounds = Span {
            left: 210.0,
            right: 1420.0,
        };
        let [(_, Some(short_music)), (_, Some(short_usage))] =
            bubble_trigger_layout(bounds, 1.0, Some(92.0), 2)
        else {
            panic!("Both bubble segments should fit");
        };
        let [(_, Some(long_music)), (_, Some(long_usage))] =
            bubble_trigger_layout(bounds, 1.0, Some(240.0), 2)
        else {
            panic!("Both bubble segments should fit");
        };
        assert_eq!(short_usage.right, bounds.right);
        assert_eq!(long_usage.right, bounds.right);
        assert!(short_music.width() < long_music.width());
        assert_eq!(long_music.width(), BUBBLE_MUSIC_WIDTH);
        assert!(short_music.left >= bounds.left && short_music.right < short_usage.left);

        let short_bubble = Span {
            left: short_music.left,
            right: short_usage.right,
        };
        let long_bubble = Span {
            left: long_music.left,
            right: long_usage.right,
        };
        let short_panel = bubble_panel_span(short_bubble, 1920.0, 360.0);
        let long_panel = bubble_panel_span(long_bubble, 1920.0, 360.0);
        assert_eq!(short_panel.left, long_panel.left);
        assert_eq!(short_panel.right, long_panel.right);
    }

    #[test]
    fn losing_a_session_closes_its_panel_without_opening_the_other() {
        assert_eq!(
            available_panel(Some(Island::Music), false, true, true),
            None
        );
        assert_eq!(
            available_panel(Some(Island::Usage), true, false, true),
            None
        );
        // The volume slider closes when there is no output to set.
        assert_eq!(
            available_panel(Some(Island::Volume), true, true, false),
            None
        );
        assert_eq!(
            available_panel(Some(Island::Volume), false, false, true),
            Some(Island::Volume)
        );
    }

    #[test]
    #[ignore = "Requires Windows desktop composition"]
    fn popup_surface_builds_in_both_themes_with_and_without_transparency() -> Result<()> {
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };

        // SAFETY: The controller initializes the test thread's own queue.
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        for (light, glass) in [(true, true), (false, true), (true, false), (false, false)] {
            let root = gfx.compositor.CreateContainerVisual()?;
            let theme = Theme::for_popup_look(appearance::Look {
                material: Material::Standard,
                light,
                glass,
            });
            let geometry = IslandGeometry {
                left: 90.0,
                top: HEIGHT + PANEL_GAP,
                width: 360.0,
                scale: 1.0,
                light,
            };
            popup_surface(
                &gfx,
                theme,
                &root.Children()?,
                geometry,
                136.0,
                geometry.px(PANEL_RADIUS),
            )?;
        }
        Ok(())
    }

    #[test]
    #[ignore = "Creates the real menu bar window"]
    fn native_the_icon_builds_in_every_look_and_opens_its_menu() -> Result<()> {
        use anyhow::Context;
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        };
        // SAFETY: The controller initializes the test thread's own queue.
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let gfx = Gfx::new()?;
        let mut bar = MenuBar::create(&gfx, false, false, false, MenuBarWidgets::default())?;
        bar.picture = Some((
            "picture".into(),
            muelle_shell::icons::IconImage {
                width: 1,
                height: 1,
                bgra: vec![255; 4],
            },
        ));
        for icon in [MenuBarIcon::Ring, MenuBarIcon::Windows, MenuBarIcon::Custom] {
            bar.set_widgets(
                &gfx,
                MenuBarWidgets {
                    icon,
                    ..MenuBarWidgets::default()
                },
            )?;
            for open in [true, false] {
                bar.set_system_menu(&gfx, open)?;
            }
            let (_, right, _) = bar
                .zones
                .iter()
                .find(|(_, _, action)| *action == Action::SystemMenu)
                .context("the icon opens its menu")?;
            assert!(*right >= icon_side(icon));
            assert!(bar.system_menu_origin().is_some());
        }
        Ok(())
    }

    #[test]
    fn the_tray_arrow_points_down_until_its_menu_opens() {
        assert_eq!(tray_arrow(true, false), glyph::HIDDEN_ICONS_CLOSED);
        assert_eq!(tray_arrow(true, true), glyph::HIDDEN_ICONS);
        // Off, it is the taskbar's.
        assert_eq!(tray_arrow(false, false), glyph::HIDDEN_ICONS);
        assert_eq!(tray_arrow(false, true), glyph::HIDDEN_ICONS);
    }

    #[test]
    fn monochrome_icon_preserves_alpha_and_contrast_on_both_themes() {
        let src = muelle_shell::icons::IconImage {
            width: 3,
            height: 1,
            // Transparent, opaque red (BGRA), opaque white (BGRA)
            bgra: vec![0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255],
        };
        let dark_bar = monochrome_icon(&src, false);
        assert_eq!(&dark_bar.bgra[0..4], &[0, 0, 0, 0]);
        assert_eq!(dark_bar.bgra[4], dark_bar.bgra[5]);
        assert_eq!(dark_bar.bgra[5], dark_bar.bgra[6]);
        assert_eq!(dark_bar.bgra[7], 255);
        assert!(dark_bar.bgra[4] > 100 && dark_bar.bgra[4] < dark_bar.bgra[8]);
        assert_eq!(&dark_bar.bgra[8..12], &[255, 255, 255, 255]);

        let light_bar = monochrome_icon(&src, true);
        assert_eq!(&light_bar.bgra[0..4], &[0, 0, 0, 0]);
        assert!(light_bar.bgra[4] < light_bar.bgra[8] && light_bar.bgra[8] < 160);
    }
}

#[cfg(test)]
mod mascot_tests {
    use super::*;
    use crate::usage::{ProviderUsage, Snapshot, State, Window};

    fn at(percent: Option<u8>) -> Snapshot {
        let mut snapshot = Snapshot::default();
        if let Some(percent) = percent {
            snapshot.providers[Provider::Claude as usize] = ProviderUsage {
                state: State::Ready,
                windows: vec![Window {
                    label: None,
                    minutes: 300,
                    used_percent: percent,
                    resets_at: None,
                }],
                fetched_at: None,
            };
        }
        snapshot
    }

    fn moment(before: Option<u8>, now: Option<u8>) -> Option<mascot::Act> {
        let mut active = ActiveProviders::default();
        active.0[Provider::Claude as usize] = true;
        usage_moment(&at(before), &at(now), &active).map(|(_, act)| act)
    }

    #[test]
    fn usage_moment_should_fire_only_when_a_line_is_crossed() {
        assert_eq!(moment(Some(60), Some(0)), Some(mascot::Act::Fresh));
        assert_eq!(moment(Some(85), Some(91)), Some(mascot::Act::Nervous));
        assert_eq!(moment(Some(95), Some(100)), Some(mascot::Act::Exhausted));
        // Straight to 100 is "exhausted", not "nervous".
        assert_eq!(moment(Some(50), Some(100)), Some(mascot::Act::Exhausted));
        // Staying above a line, a small reset, or the first figure: nothing.
        assert_eq!(moment(Some(92), Some(95)), None);
        assert_eq!(moment(Some(10), Some(0)), None);
        assert_eq!(moment(None, Some(0)), None);
        assert_eq!(moment(None, Some(100)), None);
    }

    #[test]
    fn usage_moment_ignores_failed_reads_and_different_quota_windows() {
        let before = at(Some(95));
        let mut after = at(Some(0));
        let mut active = ActiveProviders::default();
        active.0[Provider::Claude as usize] = true;
        after.providers[Provider::Claude as usize].windows[0].minutes = 10080;
        assert!(usage_moment(&before, &after, &active).is_none());
        after.providers[Provider::Claude as usize].windows[0].minutes = 300;
        after.providers[Provider::Claude as usize].state = State::Unavailable;
        assert!(usage_moment(&before, &after, &active).is_none());
    }

    #[test]
    fn usage_moment_ignores_out_of_order_measurements() {
        let mut before = at(Some(95));
        let mut after = at(Some(0));
        let mut active = ActiveProviders::default();
        active.0[Provider::Claude as usize] = true;
        let now = std::time::SystemTime::now();
        before.providers[Provider::Claude as usize].fetched_at = Some(now);
        after.providers[Provider::Claude as usize].fetched_at =
            now.checked_sub(std::time::Duration::from_secs(60));
        assert!(usage_moment(&before, &after, &active).is_none());
    }

    #[test]
    fn clock_tick_delay_aligns_to_second_or_minute_boundary() {
        assert_eq!(clock_tick_delay_ms(12, 250, true), 770);
        assert_eq!(clock_tick_delay_ms(59, 999, true), 21);
        assert_eq!(clock_tick_delay_ms(0, 0, false), 60_050);
        assert_eq!(clock_tick_delay_ms(30, 500, false), 29_550);
        assert_eq!(clock_tick_delay_ms(59, 999, false), 150);
    }

    #[test]
    fn stepped_volume_percent_steps_by_two_and_clamps() {
        let mut rem = 0;
        assert_eq!(stepped_volume_percent(50, &mut rem, 120, 2), Some(52));
        assert_eq!(rem, 0);
        assert_eq!(stepped_volume_percent(52, &mut rem, -120, 2), Some(50));
        assert_eq!(stepped_volume_percent(99, &mut rem, 120, 2), Some(100));
        assert_eq!(stepped_volume_percent(1, &mut rem, -120, 2), Some(0));
        // High-resolution wheel accumulates until a full notch is reached.
        assert_eq!(stepped_volume_percent(50, &mut rem, 40, 2), None);
        assert_eq!(stepped_volume_percent(50, &mut rem, 40, 2), None);
        assert_eq!(stepped_volume_percent(50, &mut rem, 40, 2), Some(52));
        assert_eq!(rem, 0);
    }

    #[test]
    fn volume_level_maps_percent_to_speaker_glyph_steps() {
        assert_eq!(volume_level(0), 0);
        assert_eq!(volume_level(1), 1);
        assert_eq!(volume_level(33), 1);
        assert_eq!(volume_level(34), 2);
        assert_eq!(volume_level(66), 2);
        assert_eq!(volume_level(67), 3);
        assert_eq!(volume_level(100), 3);
    }

    #[test]
    fn clock_width_cache_holds_peak_for_same_shape_and_resets_on_format_or_scale_change() {
        let mut cache = ClockWidthCache::default();
        assert_eq!(cache.stabilize(1.0, "Sun 29 Nov  13:53:48", 120.0), 120.0);
        // Narrower digits in the same shape keep the peak width.
        assert_eq!(cache.stabilize(1.0, "Sun 29 Nov  13:53:11", 116.0), 120.0);
        // Wider digits expand the slot.
        assert_eq!(cache.stabilize(1.0, "Sun 29 Nov  13:53:88", 122.0), 122.0);
        // Toggling seconds off changes the shape and shrinks back.
        assert_eq!(cache.stabilize(1.0, "Sun 29 Nov  13:53", 102.0), 102.0);
        // Changing DPI scale resets the cached width.
        assert_eq!(cache.stabilize(1.5, "Sun 29 Nov  13:53", 153.0), 153.0);
        // Changing the date resets the cached width.
        assert_eq!(cache.stabilize(1.5, "Mon 30 Nov  00:00", 150.0), 150.0);
    }
}
