//! Genie animation: a window flies into the dock when minimized and back out
//! when restored from the dock.
//!
//! Windows cannot deform another app's window, Windows 11 ignores the shell's
//! minimize-target hint, and a minimized window can no longer be captured. So,
//! to minimize:
//!
//! 1. one live DWM thumbnail is shown exactly where the window was (nothing
//!    changes on screen);
//! 2. at the same moment a worker thread copies that rectangle from the
//!    screen: a snapshot, as macOS also uses for its genie;
//! 3. the snapshot becomes one composition surface shared by thin horizontal
//!    strips (plain composition visuals) that follow the genie curves
//!    (`muelle_core::genie`), and they start flying at once;
//! 4. the stand-in stays under them for two more frames: composition commits
//!    asynchronously while DWM drops a thumbnail on the very next frame, and
//!    removing it at once left a frame with neither, a visible flash.
//!
//! The stand-in goes up before the dock even knows where the window will land
//! (`Flight::start`, then `Flight::aim`): the window has already vanished, and
//! every millisecond until the stand-in shows is a flash of the desktop.
//!
//! Until the strips move, the window just sits there, and that pause reads as
//! lag. It is the screen copy, 30-80 ms that GDI takes whatever the size, so
//! nothing else waits on it: no frames are counted before it, and none after.
//! Waiting two frames on each side used to add up to about 200 ms.
//!
//! The dock does not move the strips itself. Each strip gets two expression
//! animations (offset and scale) that read two shared values, `bend` and
//! `shift`, and those two are keyframe animations: the system compositor runs
//! the whole flight on its own thread at the display's refresh rate. Placing
//! ~300 strips from the UI thread every frame was measured at 8-10 ms a frame
//! and made the compositor skip every other refresh.
//!
//! To restore, the same strips play backwards from a quarter-size copy of that
//! snapshot (a [`Snapshot`], kept while the window is minimized), and the real
//! window is restored underneath once they reach full size. A window that was
//! not minimized with the genie has no snapshot and restores without it.
//!
//! Many DWM thumbnails instead of a snapshot were measured and rejected: DWM
//! drops frames beyond about 16 of them (plan section 8).
//!
//! On a dock at the left or right edge the genie runs the same way, in a
//! frame turned a quarter ([`Turn`]): the window flows "down" into the slot
//! in that frame, which the overlay shows turned toward the dock. The copy
//! of the window is turned to match on the capture worker. A pure rotation,
//! never a mirror, so its pixels stay as they were.
//!
//! Everything lives on a transparent overlay window that exists only while
//! the animation runs. The system's own minimize animation must already be
//! off for the window (see `App::calm_windows`): it starts before the dock
//! hears about the minimize and cannot be cancelled afterwards.

use std::{
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, TryRecvError, channel},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use muelle_core::{
    frame::DockEdge,
    genie::{Edges, Genie},
};
use muelle_shell::{icons::IconImage, screen, tracker};
use windows::{
    Foundation::TimeSpan,
    UI::Composition::{
        CompositionDrawingSurface, CompositionPropertySet, CompositionStretch, ContainerVisual,
        Desktop::DesktopWindowTarget, SpriteVisual,
    },
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM},
        Graphics::Dwm::{
            DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE,
            DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE, DwmFlush, DwmQueryThumbnailSourceSize,
            DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
        },
        System::{LibraryLoader::GetModuleHandleW, WinRT::Composition::ICompositorDesktopInterop},
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GetClassNameW, HWND_TOPMOST, IsIconic,
            RegisterClassW, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
            SetWindowPos, ShowWindow, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
            WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
            WS_POPUP,
        },
    },
    core::{HSTRING, Interface, h, w},
};
use windows_numerics::{Matrix3x2, Matrix4x4, Vector2, Vector3};

use crate::gfx::Gfx;

/// Screen rows per strip: the edge of the funnel steps by at most a few pixels.
const STRIP_ROWS: u32 = 3;
const MAX_STRIPS: u32 = 400;
/// Samples of the bend and slide curves handed to the compositor, which
/// interpolates between them at the display's refresh rate.
const KEYFRAMES: u32 = 30;
/// Extra source rows each strip draws below itself. Strips sit at fractional
/// positions while they fly; overlapping the next one (same pixels) leaves no
/// seam between their antialiased edges.
const OVERLAP_ROWS: f32 = 1.0;
/// Frames a minimize waits to learn its dock slot before giving up.
const FRAMES_TO_AIM: u32 = 2;
/// Frames the strips and the stand-in overlap before the stand-in goes.
const HANDOVER_FRAMES: u32 = 2;
/// Minimum overlap duration so high-refresh displays also wait for the
/// compositor to present the first strip frame before dropping the stand-in.
const HANDOVER_MIN_DURATION: Duration = Duration::from_millis(35);
/// The dock's own thumbnail fades in over the last part of the animation.
const LANDING_START: f32 = 0.8;
/// How long the last frame of a restore stays opaque after the real window is
/// no longer iconic, so the app finishes its wake-up repaint.
const SETTLE: Duration = Duration::from_millis(100);
/// Windows 11 File Explorer (`CabinetWClass`) hosts a WinUI 3 XAML Islands
/// command bar/toolbar that takes longer to re-layout after `SW_RESTORE`.
const SETTLE_EXPLORER: Duration = Duration::from_millis(280);
/// Brief cross-fade out of the restore overlay so any subtle active/Mica tint
/// difference blends smoothly instead of snapping.
const RESTORE_FADE: Duration = Duration::from_millis(120);
/// Orbital window-switch animation: 200 ms split arc + Z-order swap + 200 ms return arc (400 ms total).
const SWITCH_HALF: Duration = Duration::from_millis(200);
/// Short tail fade after the target window lands at 1:1.
const SWITCH_FADE: Duration = Duration::from_millis(50);
/// Upper bound on waiting for the restored window to leave the iconic state.
const SETTLE_MAX: Duration = Duration::from_millis(550);
/// Abandon a stalled screen copy instead of keeping its overlay and frame loop alive.
const CAPTURE_TIMEOUT: Duration = Duration::from_millis(750);
/// Maximum time a click-through `t = 0` overlay stays armed waiting for a
/// custom title-bar minimize button to actually minimize its window.
const ARMED_TIMEOUT: Duration = Duration::from_millis(150);
const FLIGHT_TIMEOUT: Duration = Duration::from_secs(3);
static CAPTURE_BUSY: AtomicBool = AtomicBool::new(false);

/// The display, direction and stacking chosen before an animation is visible.
pub struct Placement {
    pub screen: RECT,
    pub edge: DockEdge,
    /// App-icon animations pass behind the Dock; separate thumbnails can fly over it.
    pub behind: Option<HWND>,
}

fn show_overlay(overlay: HWND, behind: Option<HWND>) -> windows::core::Result<()> {
    // SAFETY: Our own overlay. Showing and stacking are one operation: showing
    // at the top first can expose a full-window copy over the Dock for a frame.
    unsafe {
        SetWindowPos(
            overlay,
            Some(behind.unwrap_or(HWND_TOPMOST)),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    }
}

struct CapturePermit;

impl CapturePermit {
    fn acquire() -> Option<Self> {
        CAPTURE_BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for CapturePermit {
    fn drop(&mut self) {
        CAPTURE_BUSY.store(false, Ordering::Release);
    }
}

/// What a minimized window looked like, to fly it back out of the dock.
/// Stored LZ4-compressed in RAM so full-resolution restores don't hold
/// multi-megabyte raw BGRA buffers while windows stay minimized.
pub struct Snapshot {
    width: u32,
    height: u32,
    /// LZ4 block-compressed BGRA pixels, turned for the dock's edge at the time (see [`Turn`]).
    bgra_lz4: Box<[u8]>,
    /// Where the window was, in screen coordinates.
    window: RECT,
    edge: DockEdge,
}

impl Snapshot {
    fn compress(image: &IconImage, window: RECT, edge: DockEdge) -> Self {
        let compressed = lz4_flex::block::compress(&image.bgra).into_boxed_slice();
        Self {
            width: image.width,
            height: image.height,
            bgra_lz4: compressed,
            window,
            edge,
        }
    }

    fn decompress(&self) -> Option<IconImage> {
        let len = (self.width as usize)
            .checked_mul(self.height as usize)?
            .checked_mul(4)?;
        let bgra = lz4_flex::block::decompress(&self.bgra_lz4, len).ok()?;
        Some(IconImage {
            width: self.width,
            height: self.height,
            bgra,
        })
    }

    /// Width of the window divided by its height.
    pub fn aspect(&self) -> f32 {
        let window = self.window;
        (window.right - window.left) as f32 / (window.bottom - window.top).max(1) as f32
    }
}

/// The genie's frame on a dock at the left or right edge: the overlay
/// (`width` x `height` screen pixels) turned a quarter, so the window flows
/// toward the dock as it flows down toward a bottom dock.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Turn {
    edge: DockEdge,
    width: f32,
    height: f32,
}

impl Turn {
    fn new(edge: DockEdge, screen: RECT) -> Self {
        Self {
            edge,
            width: (screen.right - screen.left) as f32,
            height: (screen.bottom - screen.top) as f32,
        }
    }

    /// The frame's size: the overlay's, turned on the sides.
    fn size(self) -> (f32, f32) {
        if self.edge.is_vertical() {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }

    /// Overlay-local edges in the frame.
    fn edges(self, local: Edges) -> Edges {
        match self.edge {
            DockEdge::Bottom => local,
            // Frame x runs down the screen, frame y toward the left edge.
            DockEdge::Left => Edges {
                left: local.top,
                right: local.bottom,
                top: self.width - local.right,
                bottom: self.width - local.left,
            },
            // Frame x runs up the screen, frame y toward the right edge.
            DockEdge::Right => Edges {
                left: self.height - local.bottom,
                right: self.height - local.top,
                top: local.left,
                bottom: local.right,
            },
        }
    }

    /// The frame shown in the overlay (row vectors, as Composition).
    fn matrix(self) -> Option<Matrix4x4> {
        let (m11, m12, m21, m22, m41, m42) = match self.edge {
            DockEdge::Bottom => return None,
            DockEdge::Left => (0.0, 1.0, -1.0, 0.0, self.width, 0.0),
            DockEdge::Right => (0.0, -1.0, 1.0, 0.0, 0.0, self.height),
        };
        Some(Matrix4x4 {
            M11: m11,
            M12: m12,
            M21: m21,
            M22: m22,
            M33: 1.0,
            M41: m41,
            M42: m42,
            M44: 1.0,
            ..Matrix4x4::default()
        })
    }

    /// Turns the overlay's root into the frame. Its size becomes the
    /// frame's, or the clip at the slot would cut the turned strips off.
    fn apply(self, root: &ContainerVisual) -> Result<()> {
        if let Some(matrix) = self.matrix() {
            let (width, height) = self.size();
            root.SetRelativeSizeAdjustment(Vector2 { X: 0.0, Y: 0.0 })?;
            root.SetSize(Vector2 {
                X: width,
                Y: height,
            })?;
            root.SetTransformMatrix(matrix)?;
        }
        Ok(())
    }

    /// A copy of the window as it reads in the frame.
    fn image(self, image: IconImage) -> IconImage {
        if !self.edge.is_vertical() {
            return image;
        }
        let (w, h) = (image.width as usize, image.height as usize);
        let mut bgra = vec![0u8; w * h * 4];
        // In the frame the image is `h` wide and `w` tall.
        for fy in 0..w {
            for fx in 0..h {
                let (x, y) = match self.edge {
                    DockEdge::Left => (w - 1 - fy, fx),
                    _ => (fy, h - 1 - fx),
                };
                let from = (y * w + x) * 4;
                let to = (fy * h + fx) * 4;
                bgra[to..to + 4].copy_from_slice(&image.bgra[from..from + 4]);
            }
        }
        IconImage {
            width: image.height,
            height: image.width,
            bgra,
        }
    }
}

struct Piece {
    visual: SpriteVisual,
    /// First source row and row count, in snapshot pixels.
    top: f32,
    rows: f32,
}

struct Captured {
    image: IconImage,
}

enum Phase {
    /// Static `t = 0` click-through overlay waiting briefly for a custom
    /// title-bar minimize click to actually hide the window before launching.
    Armed {
        started: Instant,
        drive: CompositionPropertySet,
    },
    /// The stand-in thumbnail is on screen while a worker copies the screen.
    Standing {
        thumbnail: isize,
        frames: u32,
        shot: Receiver<Option<Captured>>,
        started: Instant,
    },
    Flying {
        start: Instant,
        /// Kept alive: the strips' animations read it.
        _drive: CompositionPropertySet,
        /// The stand-in of a minimize and the frames it has overlapped the
        /// strips, until they are certainly on screen.
        stand_in: Option<(isize, u32)>,
    },
    /// A restore has reached full size and waits for the real window to
    /// un-minimize and finish repainting underneath the 1:1 overlay, then
    /// cross-fades the overlay out.
    Settling {
        started: Instant,
        unminimized_at: Option<Instant>,
        fade_started: Option<(Instant, Duration)>,
    },
    /// Two-phase orbital swap when switching between non-minimized windows:
    /// foreground arcs left/back while background arcs right/forward, swapping
    /// Z-order at the midpoint.
    Swapping {
        started: Instant,
        swapped: bool,
        fg: SpriteVisual,
        bg: Option<SpriteVisual>,
        fg_origin: Vector3,
        bg_origin: Option<Vector3>,
        fade_started: Option<Instant>,
    },
}

pub struct Flight {
    /// The window being minimized or restored.
    pub hwnd: isize,
    created_at: Instant,
    /// How long the flight lasts (Settings → Genie speed).
    seconds: f32,
    foreground: isize,
    overlay: HWND,
    /// The window under the overlay that holds a minimize's stand-in.
    stand: Option<HWND>,
    /// Kept alive: it owns the overlay's visual tree.
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    /// The monitor the overlay covers.
    screen: RECT,
    /// The frame the genie runs in, and the window's screen rectangle.
    turn: Turn,
    source: RECT,
    genie: Genie,
    /// The dock slot is known (a minimize learns it a little after it starts).
    aimed: bool,
    phase: Phase,
    /// Out of the dock instead of into it.
    restoring: bool,
    /// The real window still has to be restored (restore flights only).
    restore_pending: bool,
    /// Reduced restore pixels prepared on the capture worker.
    captured: Option<(IconImage, RECT)>,
    /// Shared GPU surface kept for restore flights so `Settling` can swap the
    /// overlapping strips for a single flat sprite before fading out.
    settle_surface: Option<CompositionDrawingSurface>,
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: Standard forwarding; the overlay handles no messages itself.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn intersect(a: RECT, b: RECT) -> RECT {
    RECT {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    }
}

fn is_empty(rect: RECT) -> bool {
    rect.right <= rect.left || rect.bottom <= rect.top
}

/// Averages each 2×2 block of pixels into one.
#[cfg(test)]
fn halved(image: &IconImage) -> IconImage {
    let (width, height) = ((image.width / 2).max(1), (image.height / 2).max(1));
    let stride = image.width as usize * 4;
    let mut bgra = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height as usize {
        // The last row or column of a one-pixel-wide image pairs with itself.
        let upper = (y * 2).min(image.height as usize - 1) * stride;
        let lower = (y * 2 + 1).min(image.height as usize - 1) * stride;
        for x in 0..width as usize {
            let left = (x * 2).min(image.width as usize - 1) * 4;
            let right = (x * 2 + 1).min(image.width as usize - 1) * 4;
            for channel in 0..4 {
                let sum = u16::from(image.bgra[upper + left + channel])
                    + u16::from(image.bgra[upper + right + channel])
                    + u16::from(image.bgra[lower + left + channel])
                    + u16::from(image.bgra[lower + right + channel]);
                bgra.push((sum / 4) as u8);
            }
        }
    }
    IconImage {
        width,
        height,
        bgra,
    }
}

/// A transparent, click-through window that covers `screen` during a flight.
fn create_window(screen: RECT) -> Option<HWND> {
    static CLASS: OnceLock<bool> = OnceLock::new();
    let class = w!("MuelleFlight");
    // SAFETY: Standard class registration and window creation on the UI
    // thread; the window is destroyed here on failure, or by `Flight::drop`.
    unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        CLASS.get_or_init(|| {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(overlay_proc),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            }) != 0
        });
        CreateWindowExW(
            WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_NOREDIRECTIONBITMAP
                | WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE,
            class,
            w!(""),
            WS_POPUP,
            screen.left,
            screen.top,
            screen.right - screen.left,
            screen.bottom - screen.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .ok()
    }
}

/// The window the strips are drawn on, with the root of its visual tree.
fn create_overlay(gfx: &Gfx, screen: RECT) -> Option<(HWND, DesktopWindowTarget, ContainerVisual)> {
    let overlay = create_window(screen)?;
    // SAFETY: `overlay` is the live window created above; it is destroyed
    // here on failure, or by `Flight::drop`.
    unsafe {
        let tree = || -> Result<(DesktopWindowTarget, ContainerVisual)> {
            let target = gfx
                .compositor
                .cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(overlay, true)?;
            let root = gfx.compositor.CreateContainerVisual()?;
            root.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;
            target.SetRoot(&root)?;
            Ok((target, root))
        };
        match tree() {
            Ok((target, root)) => Some((overlay, target, root)),
            Err(_) => {
                let _ = DestroyWindow(overlay);
                None
            }
        }
    }
}

/// Cuts `image` into the strips of a window `window_height` screen pixels tall,
/// returning both the strips and the shared GPU drawing surface.
fn cut(
    gfx: &Gfx,
    root: &ContainerVisual,
    image: &IconImage,
    window_height: u32,
) -> Result<(Vec<Piece>, CompositionDrawingSurface)> {
    let surface = gfx.image_surface(image)?;
    let count = (window_height / STRIP_ROWS).clamp(1, MAX_STRIPS);
    // A full-size image is cut on whole rows, so the first frame matches the
    // screen exactly; a reduced one on fractions, so every strip is stretched
    // by the same amount.
    let exact = image.height == window_height;
    let row = |index: u32| {
        let row = index as f32 * image.height as f32 / count as f32;
        if exact { row.floor() } else { row }
    };
    let compositor = &gfx.compositor;
    let children = root.Children()?;
    let pieces = (0..count)
        .map(|index| {
            let (top, rows) = (row(index), row(index + 1) - row(index));
            let brush = compositor.CreateSurfaceBrushWithSurface(&surface)?;
            brush.SetStretch(CompositionStretch::None)?;
            brush.SetHorizontalAlignmentRatio(0.0)?;
            brush.SetVerticalAlignmentRatio(0.0)?;
            // Bring this strip's first row to the top of the visual.
            brush.SetTransformMatrix(Matrix3x2::translation(0.0, -top))?;
            // The visual has the strip's natural size; its animated scale
            // squeezes it into place. Clamp the last strip so OVERLAP_ROWS
            // never overhangs past the bottom edge of the window.
            let visual = compositor.CreateSpriteVisual()?;
            visual.SetSize(Vector2 {
                X: image.width as f32,
                Y: (rows + OVERLAP_ROWS).min((image.height as f32 - top).max(rows)),
            })?;
            visual.SetBrush(&brush)?;
            children.InsertAtTop(&visual)?;
            Ok(Piece { visual, top, rows })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((pieces, surface))
}

/// Replaces the overlapping flight strips with a single flat 1:1 sprite so
/// `fade_out` during `Settling` never alpha-blends overlapping strip seams.
fn flatten_for_settle(
    gfx: &Gfx,
    root: &ContainerVisual,
    surface: &CompositionDrawingSurface,
    window: Edges,
) -> Result<()> {
    let brush = gfx.compositor.CreateSurfaceBrushWithSurface(surface)?;
    brush.SetStretch(CompositionStretch::Fill)?;
    let visual = gfx.compositor.CreateSpriteVisual()?;
    visual.SetOffset(Vector3::new(window.left, window.top, 0.0))?;
    visual.SetSize(Vector2::new(
        (window.right - window.left).max(1.0),
        (window.bottom - window.top).max(1.0),
    ))?;
    visual.SetBrush(&brush)?;
    let children = root.Children()?;
    children.RemoveAll()?;
    children.InsertAtTop(&visual)?;
    Ok(())
}

/// Hands the flight to the compositor: every strip follows `genie` for the
/// flight's duration, into the slot or (`reverse`) out of it.
///
/// The expressions are `Genie::frame` written for the compositor: a strip's
/// top is its resting row plus `shift`, its bottom stops at the slot, and its
/// sides follow the cosine funnel scaled by `bend`.
/// Ties every strip to two shared values, `bend` and `shift`, set to the
/// first frame of the flight (the window, or the slot when `reverse`); the
/// strips stay still until [`launch`] animates those values.
fn bind(
    gfx: &Gfx,
    genie: &Genie,
    pieces: &[Piece],
    image: (f32, f32),
    reverse: bool,
) -> Result<CompositionPropertySet> {
    let compositor = &gfx.compositor;
    let (window, slot) = (genie.window, genie.slot);
    let at = |progress: f32| {
        if reverse {
            1.0 - Genie::restore_ease(progress)
        } else {
            progress
        }
    };
    let t0 = at(0.0);
    let near0 = window.bottom + (slot.bottom - window.bottom) * Genie::near_t(t0);
    let far0 = window.top + (slot.top - window.top) * Genie::far_t(t0);

    let drive = compositor.CreatePropertySet()?;
    drive.InsertScalar(h!("near"), near0)?;
    drive.InsertScalar(h!("far"), far0)?;
    drive.InsertScalar(h!("bend"), Genie::bend(t0))?;
    drive.InsertScalar(h!("floor"), Genie::floor(t0))?;

    // Quintic S-curve funnel walls matching `Genie::sides` (elastic near/far stretch).
    let c = format!(
        "Clamp(((d.far + (d.near - d.far) * mid - ({top:.3})) / {span:.3} - 0.08) / 0.76, 0, 1)",
        top = window.top,
        span = (slot.top - window.top).max(1.0),
    );
    let smooth_u = format!("(Pow({c}, 3) * ({c} * (6 * {c} - 15) + 10))");
    let pinch = format!("(d.bend * Max({smooth_u}, d.floor))");
    let offset = format!(
        "Vector3(({left:.3}) + ({shrink:.3}) * {pinch}, d.far + (d.near - d.far) * a, 0)",
        left = window.left,
        shrink = slot.left - window.left,
    );
    let scale = format!(
        "Vector3((({width:.3}) + ({narrow:.3}) * {pinch}) / {source:.3}, Max((d.near - d.far) * frac, 0) / rows, 1)",
        width = window.right - window.left,
        narrow = (slot.right - slot.left) - (window.right - window.left),
        source = image.0,
    );
    let offset = compositor.CreateExpressionAnimationWithExpression(&HSTRING::from(offset))?;
    let scale = compositor.CreateExpressionAnimationWithExpression(&HSTRING::from(scale))?;
    offset.SetReferenceParameter(h!("d"), &drive)?;
    scale.SetReferenceParameter(h!("d"), &drive)?;

    for piece in pieces {
        let a = piece.top / image.1;
        let frac = piece.rows / image.1;
        let mid = a + 0.5 * frac;
        // Each start takes a copy of the animation with these values.
        offset.SetScalarParameter(h!("a"), a)?;
        offset.SetScalarParameter(h!("mid"), mid)?;
        scale.SetScalarParameter(h!("mid"), mid)?;
        scale.SetScalarParameter(h!("frac"), frac)?;
        scale.SetScalarParameter(h!("rows"), piece.rows)?;
        piece.visual.StartAnimation(h!("Offset"), &offset)?;
        piece.visual.StartAnimation(h!("Scale"), &scale)?;
    }
    Ok(drive)
}

/// Starts the flight bound by [`bind`]: the compositor animates `near`, `far`,
/// `bend`, `floor` and `root`'s opacity for `seconds` at the display's refresh rate.
fn launch(
    gfx: &Gfx,
    root: &ContainerVisual,
    genie: &Genie,
    drive: &CompositionPropertySet,
    reverse: bool,
    seconds: f32,
) -> Result<()> {
    let compositor = &gfx.compositor;
    let (window, slot) = (genie.window, genie.slot);
    let at = |progress: f32| {
        if reverse {
            1.0 - Genie::restore_ease(progress)
        } else {
            progress
        }
    };
    let linear = compositor.CreateLinearEasingFunction()?;
    let duration = TimeSpan {
        Duration: (seconds * 1e7) as i64,
    };
    let animate = |name: &HSTRING, curve: fn(f32) -> f32, from: f32, to: f32| -> Result<()> {
        let animation = compositor.CreateScalarKeyFrameAnimation()?;
        animation.SetDuration(duration)?;
        for step in 0..=KEYFRAMES {
            let progress = step as f32 / KEYFRAMES as f32;
            let value = from + (to - from) * curve(at(progress));
            animation.InsertKeyFrameWithEasingFunction(progress, value, &linear)?;
        }
        drive.StartAnimation(name, &animation)?;
        Ok(())
    };
    let win_h = window.bottom - window.top;
    let near_anim = compositor.CreateScalarKeyFrameAnimation()?;
    near_anim.SetDuration(duration)?;
    let far_anim = compositor.CreateScalarKeyFrameAnimation()?;
    far_anim.SetDuration(duration)?;
    for step in 0..=KEYFRAMES {
        let progress = step as f32 / KEYFRAMES as f32;
        let t = at(progress);
        let far = window.top + (slot.top - window.top) * Genie::far_t(t);
        let mut near = window.bottom + (slot.bottom - window.bottom) * Genie::near_t(t);
        if reverse {
            near = near.min(far + win_h);
        }
        far_anim.InsertKeyFrameWithEasingFunction(progress, far, &linear)?;
        near_anim.InsertKeyFrameWithEasingFunction(progress, near, &linear)?;
    }
    drive.StartAnimation(h!("far"), &far_anim)?;
    drive.StartAnimation(h!("near"), &near_anim)?;
    animate(h!("bend"), Genie::bend, 0.0, 1.0)?;
    animate(h!("floor"), Genie::floor, 0.0, 1.0)?;

    let opacity = compositor.CreateScalarKeyFrameAnimation()?;
    opacity.SetDuration(duration)?;
    for step in 0..=KEYFRAMES {
        let progress = step as f32 / KEYFRAMES as f32;
        opacity.InsertKeyFrameWithEasingFunction(
            progress,
            Genie::opacity(at(progress)),
            &linear,
        )?;
    }
    root.StartAnimation(h!("Opacity"), &opacity)?;
    Ok(())
}

fn is_explorer_window(hwnd: HWND) -> bool {
    let mut class = [0u16; 32];
    // SAFETY: Read-only class name query into a stack buffer.
    let len = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
    const CABINET: &[u16] = &[
        b'C' as u16,
        b'a' as u16,
        b'b' as u16,
        b'i' as u16,
        b'n' as u16,
        b'e' as u16,
        b't' as u16,
        b'W' as u16,
        b'C' as u16,
        b'l' as u16,
        b'a' as u16,
        b's' as u16,
        b's' as u16,
    ];
    len == CABINET.len() && &class[..len] == CABINET
}

/// Smoothly fades out the restore overlay so subtle Mica/active-titlebar
/// differences blend instead of snapping.
fn fade_out(gfx: &Gfx, root: &ContainerVisual, duration: Duration) -> Result<()> {
    let compositor = &gfx.compositor;
    let easing = compositor
        .CreateCubicBezierEasingFunction(Vector2::new(0.42, 0.0), Vector2::new(0.58, 1.0))?;
    let animation = compositor.CreateScalarKeyFrameAnimation()?;
    animation.SetDuration(TimeSpan {
        Duration: (duration.as_secs_f64() * 1e7) as i64,
    })?;
    animation.InsertKeyFrame(0.0, 1.0)?;
    animation.InsertKeyFrameWithEasingFunction(1.0, 0.0, &easing)?;
    root.StartAnimation(h!("Opacity"), &animation)?;
    Ok(())
}

/// Animates `visual`'s Offset, Scale and Opacity over `duration` with a cubic bezier curve.
#[expect(
    clippy::too_many_arguments,
    reason = "One visual transition is its start/end offset, scale, opacity, timing and easing"
)]
fn animate_swap_visual(
    gfx: &Gfx,
    visual: &SpriteVisual,
    from_offset: Option<Vector3>,
    to_offset: Vector3,
    from_scale: Option<f32>,
    to_scale: f32,
    from_opacity: Option<f32>,
    to_opacity: f32,
    duration: Duration,
    bezier: (Vector2, Vector2),
) -> Result<()> {
    let c = &gfx.compositor;
    let easing = c.CreateCubicBezierEasingFunction(bezier.0, bezier.1)?;
    let span = TimeSpan {
        Duration: (duration.as_secs_f64() * 1e7) as i64,
    };

    let offset = c.CreateVector3KeyFrameAnimation()?;
    offset.SetDuration(span)?;
    if let Some(from) = from_offset {
        offset.InsertKeyFrame(0.0, from)?;
    } else {
        offset.InsertExpressionKeyFrame(0.0, h!("this.StartingValue"))?;
    }
    offset.InsertKeyFrameWithEasingFunction(1.0, to_offset, &easing)?;
    visual.StartAnimation(h!("Offset"), &offset)?;

    let scale = c.CreateVector3KeyFrameAnimation()?;
    scale.SetDuration(span)?;
    if let Some(from) = from_scale {
        scale.InsertKeyFrame(0.0, Vector3::new(from, from, 1.0))?;
    } else {
        scale.InsertExpressionKeyFrame(0.0, h!("this.StartingValue"))?;
    }
    scale.InsertKeyFrameWithEasingFunction(1.0, Vector3::new(to_scale, to_scale, 1.0), &easing)?;
    visual.StartAnimation(h!("Scale"), &scale)?;

    let opacity = c.CreateScalarKeyFrameAnimation()?;
    opacity.SetDuration(span)?;
    if let Some(from) = from_opacity {
        opacity.InsertKeyFrame(0.0, from)?;
    } else {
        opacity.InsertExpressionKeyFrame(0.0, h!("this.StartingValue"))?;
    }
    opacity.InsertKeyFrameWithEasingFunction(1.0, to_opacity, &easing)?;
    visual.StartAnimation(h!("Opacity"), &opacity)?;
    Ok(())
}

fn make_window_sprite(
    gfx: &Gfx,
    image: &IconImage,
    visible: RECT,
    screen: RECT,
) -> Result<(SpriteVisual, Vector3)> {
    let surface = gfx.image_surface(image)?;
    let brush = gfx.compositor.CreateSurfaceBrushWithSurface(&surface)?;
    brush.SetStretch(CompositionStretch::Fill)?;
    let visual = gfx.compositor.CreateSpriteVisual()?;
    let width = (visible.right - visible.left) as f32;
    let height = (visible.bottom - visible.top) as f32;
    let origin = Vector3::new(
        (visible.left - screen.left) as f32,
        (visible.top - screen.top) as f32,
        0.0,
    );
    visual.SetOffset(origin)?;
    visual.SetSize(Vector2::new(width, height))?;
    visual.SetCenterPoint(Vector3::new(width / 2.0, height / 2.0, 0.0))?;
    visual.SetBrush(&brush)?;
    Ok((visual, origin))
}

/// Nothing is drawn below the slot: strips vanish as they enter it.
fn clip_at_slot(gfx: &Gfx, root: &ContainerVisual, genie: &Genie, turn: Turn) -> Result<()> {
    let below = turn.size().1 - genie.slot.bottom;
    let clip = gfx
        .compositor
        .CreateInsetClipWithInsets(0.0, 0.0, 0.0, below.max(0.0))?;
    root.SetClip(&clip)?;
    Ok(())
}

fn local(rect: RECT, screen: RECT) -> Edges {
    Edges {
        left: (rect.left - screen.left) as f32,
        top: (rect.top - screen.top) as f32,
        right: (rect.right - screen.left) as f32,
        bottom: (rect.bottom - screen.top) as f32,
    }
}

/// Computes `(rcSource, rcDestination)` for `DwmUpdateThumbnailProperties` so
/// the stand-in always draws the exact visible pixels 1:1 into non-negative
/// coordinates inside `stand` (avoiding DWM clamping/scaling on negative
/// maximized borders).
fn thumbnail_rects(from: RECT, visible: RECT, screen: RECT, thumb_size: SIZE) -> (RECT, RECT) {
    let dest = RECT {
        left: visible.left - screen.left,
        top: visible.top - screen.top,
        right: visible.right - screen.left,
        bottom: visible.bottom - screen.top,
    };
    let from_w = (from.right - from.left).max(1);
    let from_h = (from.bottom - from.top).max(1);
    let vis_w = (visible.right - visible.left).max(1);
    let vis_h = (visible.bottom - visible.top).max(1);
    let src = if thumb_size.cx <= 0 || thumb_size.cy <= 0 {
        RECT {
            left: (visible.left - from.left).max(0),
            top: (visible.top - from.top).max(0),
            right: (visible.right - from.left).max(1),
            bottom: (visible.bottom - from.top).max(1),
        }
    } else if (thumb_size.cx - vis_w).abs() <= 2 && (thumb_size.cy - vis_h).abs() <= 2 {
        // DWM already cropped invisible borders from this window's thumbnail surface.
        RECT {
            left: 0,
            top: 0,
            right: thumb_size.cx,
            bottom: thumb_size.cy,
        }
    } else if thumb_size.cx == from_w && thumb_size.cy == from_h {
        // Standard Win32/DWM window: thumbnail surface matches GetWindowRect.
        RECT {
            left: (visible.left - from.left).clamp(0, thumb_size.cx),
            top: (visible.top - from.top).clamp(0, thumb_size.cy),
            right: (visible.right - from.left).clamp(0, thumb_size.cx),
            bottom: (visible.bottom - from.top).clamp(0, thumb_size.cy),
        }
    } else {
        // Scale proportionally if DWM reports a DPI-scaled source surface.
        let sx = f64::from(thumb_size.cx) / f64::from(from_w);
        let sy = f64::from(thumb_size.cy) / f64::from(from_h);
        RECT {
            left: ((f64::from(visible.left - from.left) * sx).round() as i32)
                .clamp(0, thumb_size.cx),
            top: ((f64::from(visible.top - from.top) * sy).round() as i32).clamp(0, thumb_size.cy),
            right: ((f64::from(visible.right - from.left) * sx).round() as i32)
                .clamp(0, thumb_size.cx),
            bottom: ((f64::from(visible.bottom - from.top) * sy).round() as i32)
                .clamp(0, thumb_size.cy),
        }
    };
    (src, dest)
}

impl Flight {
    /// Puts up the stand-in of a window that is being minimized, where it was
    /// (`from`, a screen rectangle; `screen` is the monitor the overlay
    /// covers). The flight takes off once [`Flight::aim`] gives it its slot.
    ///
    /// `from` is the whole window, invisible borders included, where its live
    /// thumbnail goes; `frame` is the part that showed on screen, which the
    /// genie copies and flies (the work area for a maximized window, so no
    /// strip of the menu bar or desktop around it comes along).
    pub fn start(
        gfx: &Gfx,
        hwnd: isize,
        from: RECT,
        frame: RECT,
        placement: Placement,
        seconds: f32,
    ) -> Option<Self> {
        let Placement {
            screen,
            edge,
            behind,
        } = placement;
        let turn = Turn::new(edge, screen);
        // A timed-out GDI call cannot be cancelled safely. Keep at most one
        // outstanding copy, including a worker whose overlay was abandoned.
        let capture_permit = CapturePermit::acquire()?;
        // Only what is on screen can be copied from it.
        let visible = intersect(frame, screen);
        if is_empty(visible) {
            return None;
        }
        // The stand-in has a window of its own, under the strips: DWM draws a
        // thumbnail over everything else in its window, and there it would
        // hide the first frames of the flight.
        let stand = create_window(screen)?;
        let Some((overlay, target, root)) = create_overlay(gfx, screen) else {
            // SAFETY: Our own window, destroyed once.
            unsafe {
                let _ = DestroyWindow(stand);
            }
            return None;
        };
        if turn.apply(&root).is_err() {
            // SAFETY: Our own windows, destroyed once.
            unsafe {
                let _ = DestroyWindow(stand);
                let _ = DestroyWindow(overlay);
            }
            return None;
        }
        // SAFETY: Both are the live windows created above; they are destroyed
        // here on failure, or by `Drop`.
        let thumbnail = unsafe {
            let Ok(thumbnail) = DwmRegisterThumbnail(stand, HWND(hwnd as *mut _)) else {
                let _ = DestroyWindow(stand);
                let _ = DestroyWindow(overlay);
                return None;
            };
            let thumb_size = DwmQueryThumbnailSourceSize(thumbnail).unwrap_or_default();
            let (rc_source, rc_destination) = thumbnail_rects(from, visible, screen, thumb_size);
            // The stand-in: exact visible pixels at exact screen coordinates.
            let properties = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTSOURCE
                    | DWM_TNP_RECTDESTINATION
                    | DWM_TNP_VISIBLE
                    | DWM_TNP_OPACITY
                    | DWM_TNP_SOURCECLIENTAREAONLY,
                rcSource: rc_source,
                rcDestination: rc_destination,
                opacity: 255,
                fVisible: true.into(),
                fSourceClientAreaOnly: false.into(),
            };
            let _ = DwmUpdateThumbnailProperties(thumbnail, &properties);
            let _ = show_overlay(overlay, behind);
            let _ = SetWindowPos(
                stand,
                Some(overlay),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            thumbnail
        };
        // Copying the screen takes 30-80 ms however small the rectangle, so it
        // runs on a worker from the first moment instead of holding the dock.
        // Wait for one DWM frame so the stand-in thumbnail is composed before
        // GDI reads the screen, preventing a blank-desktop capture.
        let (sender, shot) = channel();
        let capture = thread::Builder::new()
            .name("muelle-capture".into())
            .spawn(move || {
                let _permit = capture_permit;
                // SAFETY: Synchronizes with the next DWM composition frame.
                unsafe {
                    let _ = DwmFlush();
                }
                let shot = screen::capture(visible).map(|image| Captured {
                    image: turn.image(image),
                });
                let _ = sender.send(shot);
            });
        if capture.is_err() {
            // SAFETY: These resources were created for this failed flight.
            unsafe {
                let _ = DwmUnregisterThumbnail(thumbnail);
                let _ = DestroyWindow(stand);
                let _ = DestroyWindow(overlay);
            }
            return None;
        }
        let window = turn.edges(local(visible, screen));
        Some(Self {
            hwnd,
            created_at: Instant::now(),
            seconds,
            foreground: tracker::foreground_window(),
            overlay,
            stand: Some(stand),
            _target: target,
            root,
            screen,
            turn,
            source: visible,
            // Until `aim`, the slot is the window itself.
            genie: Genie {
                window,
                slot: window,
            },
            aimed: false,
            phase: Phase::Standing {
                thumbnail,
                frames: 0,
                shot,
                started: Instant::now(),
            },
            restoring: false,
            restore_pending: false,
            captured: None,
            settle_surface: None,
        })
    }

    /// Starts a minimize flight from a pre-captured `IconImage` (allowing
    /// occluded/partially-visible windows captured via `PrintWindow` to fly in
    /// parallel during `Win+D`).
    #[expect(
        clippy::too_many_arguments,
        reason = "Mirrors start_captured with pre-captured pixels and optional DWM flush"
    )]
    pub fn start_captured_image(
        gfx: &Gfx,
        hwnd: isize,
        raw: IconImage,
        frame: RECT,
        slot: RECT,
        placement: Placement,
        seconds: f32,
        flush_dwm: bool,
    ) -> Option<Self> {
        Self::create_captured(
            gfx, hwnd, raw, frame, slot, placement, seconds, flush_dwm, false,
        )
    }

    /// Presents the `t = 0` strips without launching yet (`Phase::Armed`), so a
    /// custom title-bar minimize click has zero flicker and silently cancels if
    /// the window does not minimize.
    #[expect(
        clippy::too_many_arguments,
        reason = "Mirrors start_captured_image in armed standby mode"
    )]
    pub fn arm_captured_image(
        gfx: &Gfx,
        hwnd: isize,
        raw: IconImage,
        frame: RECT,
        slot: RECT,
        placement: Placement,
        seconds: f32,
    ) -> Option<Self> {
        Self::create_captured(gfx, hwnd, raw, frame, slot, placement, seconds, true, true)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Shared builder for immediate and armed captured flights"
    )]
    fn create_captured(
        gfx: &Gfx,
        hwnd: isize,
        raw: IconImage,
        frame: RECT,
        slot: RECT,
        placement: Placement,
        seconds: f32,
        flush_dwm: bool,
        armed: bool,
    ) -> Option<Self> {
        let Placement {
            screen,
            edge,
            behind,
        } = placement;
        let visible = intersect(frame, screen);
        if is_empty(visible) {
            return None;
        }
        let turn = Turn::new(edge, screen);
        let image = turn.image(raw);
        let (overlay, target, root) = create_overlay(gfx, screen)?;
        let genie = Genie {
            window: turn.edges(local(visible, screen)),
            slot: turn.edges(local(slot, screen)),
        };
        let size = (image.width as f32, image.height as f32);
        let drive = turn
            .apply(&root)
            .and_then(|()| clip_at_slot(gfx, &root, &genie, turn))
            .and_then(|()| cut(gfx, &root, &image, image.height))
            .and_then(|(pieces, _)| bind(gfx, &genie, &pieces, size, false));
        let Ok(drive) = drive else {
            // SAFETY: Our own window, destroyed once.
            unsafe {
                let _ = DestroyWindow(overlay);
            }
            return None;
        };
        if show_overlay(overlay, behind).is_err() {
            // SAFETY: Our own window, destroyed once.
            unsafe {
                let _ = DestroyWindow(overlay);
            }
            return None;
        }
        if flush_dwm {
            // Two DWM frames ensure DirectComposition has committed and presented
            // the t=0 strips even on high-refresh displays before the real window hides.
            // SAFETY: Synchronizes with DWM composition frames.
            unsafe {
                let _ = DwmFlush();
                let _ = DwmFlush();
            }
        }
        let phase = if armed {
            Phase::Armed {
                started: Instant::now(),
                drive,
            }
        } else {
            if launch(gfx, &root, &genie, &drive, false, seconds).is_err() {
                // SAFETY: Our own window, destroyed once.
                unsafe {
                    let _ = DestroyWindow(overlay);
                }
                return None;
            }
            Phase::Flying {
                start: Instant::now(),
                _drive: drive,
                stand_in: None,
            }
        };
        Some(Self {
            hwnd,
            created_at: Instant::now(),
            seconds,
            foreground: tracker::foreground_window(),
            overlay,
            stand: None,
            _target: target,
            root,
            screen,
            turn,
            source: visible,
            genie,
            aimed: true,
            phase,
            restoring: false,
            restore_pending: false,
            captured: Some((image, visible)),
            settle_surface: None,
        })
    }

    /// Flies a minimized window out of its dock slot (`slot`, a screen
    /// rectangle) back to where `snapshot` was taken. The caller restores the
    /// real window when [`Flight::take_restore`] says so.
    pub fn restore(
        gfx: &Gfx,
        hwnd: isize,
        snapshot: &Snapshot,
        slot: RECT,
        placement: Placement,
        seconds: f32,
    ) -> Option<Self> {
        let Placement {
            screen,
            edge,
            behind,
        } = placement;
        // A copy turned for another edge (the dock moved meanwhile) would
        // fly sideways: the window just comes back.
        let source = intersect(snapshot.window, screen);
        if is_empty(source) || snapshot.edge != edge {
            return None;
        }
        let image = snapshot.decompress()?;
        let turn = Turn::new(edge, screen);
        let (overlay, target, root) = create_overlay(gfx, screen)?;
        let genie = Genie {
            window: turn.edges(local(source, screen)),
            slot: turn.edges(local(slot, screen)),
        };
        let height = (genie.window.bottom - genie.window.top) as u32;
        let size = (image.width as f32, image.height as f32);
        let setup = turn
            .apply(&root)
            .and_then(|()| clip_at_slot(gfx, &root, &genie, turn))
            .and_then(|()| cut(gfx, &root, &image, height))
            .and_then(|(pieces, surface)| {
                let drive = bind(gfx, &genie, &pieces, size, true)?;
                launch(gfx, &root, &genie, &drive, true, seconds)?;
                Ok((drive, surface))
            });
        let Ok((drive, surface)) = setup else {
            // SAFETY: Our own window, destroyed once.
            unsafe {
                let _ = DestroyWindow(overlay);
            }
            return None;
        };
        let flight = Self {
            hwnd,
            created_at: Instant::now(),
            seconds,
            foreground: tracker::foreground_window(),
            overlay,
            stand: None,
            _target: target,
            root,
            screen,
            turn,
            source,
            genie,
            aimed: true,
            phase: Phase::Flying {
                start: Instant::now(),
                _drive: drive,
                stand_in: None,
            },
            restoring: true,
            restore_pending: true,
            captured: None,
            settle_surface: Some(surface),
        };
        show_overlay(flight.overlay, behind).ok()?;
        Some(flight)
    }

    /// Orbital depth-swap animation (400 ms) when switching between two
    /// non-minimized windows: the current foreground window arcs left/behind
    /// while the target background window arcs right/forward, swapping Z-order
    /// at the 200 ms midpoint.
    pub fn switch_window(
        gfx: &Gfx,
        fg_frame: RECT,
        bg_hwnd: isize,
        bg_frame: RECT,
        placement: Placement,
    ) -> Option<Self> {
        let Placement {
            screen,
            edge,
            behind,
        } = placement;
        let fg_visible = intersect(fg_frame, screen);
        let bg_visible = intersect(bg_frame, screen);
        if is_empty(fg_visible) || is_empty(bg_visible) {
            return None;
        }
        let fg_image = screen::capture(fg_visible)?;
        let bg_image = screen::capture_window(bg_hwnd, bg_visible);
        let (overlay, target, root) = create_overlay(gfx, screen)?;
        type WindowSprite = (SpriteVisual, Vector3);
        let setup = || -> Result<(WindowSprite, Option<WindowSprite>)> {
            let children = root.Children()?;
            let bg = match bg_image {
                Some(ref image) => {
                    let (visual, origin) = make_window_sprite(gfx, image, bg_visible, screen)?;
                    children.InsertAtTop(&visual)?;
                    Some((visual, origin))
                }
                None => None,
            };
            let fg = make_window_sprite(gfx, &fg_image, fg_visible, screen)?;
            children.InsertAtTop(&fg.0)?;
            Ok((fg, bg))
        };
        let Ok(((fg, fg_origin), bg)) = setup() else {
            // SAFETY: Our own window, destroyed once.
            unsafe {
                let _ = DestroyWindow(overlay);
            }
            return None;
        };
        if show_overlay(overlay, behind).is_err() {
            // SAFETY: Our own window, destroyed once.
            unsafe {
                let _ = DestroyWindow(overlay);
            }
            return None;
        }
        // Present the captured foreground on screen before the target window rises underneath.
        // SAFETY: Synchronizes with the next DWM composition frame.
        unsafe {
            let _ = DwmFlush();
        }
        let arc_x = ((screen.right - screen.left) as f32 * 0.16).clamp(140.0, 320.0);
        let arc_y = 24.0;
        let phase1_bezier = (Vector2::new(0.42, 0.0), Vector2::new(0.58, 1.0));
        let fg_mid = Vector3::new(fg_origin.X - arc_x, fg_origin.Y + arc_y, 0.0);
        let phase1 = animate_swap_visual(
            gfx,
            &fg,
            Some(fg_origin),
            fg_mid,
            Some(1.0),
            0.84,
            Some(1.0),
            0.88,
            SWITCH_HALF,
            phase1_bezier,
        )
        .and_then(|()| {
            if let Some((ref bg_visual, bg_origin)) = bg {
                let bg_mid = Vector3::new(bg_origin.X + arc_x, bg_origin.Y - arc_y, 0.0);
                animate_swap_visual(
                    gfx,
                    bg_visual,
                    Some(bg_origin),
                    bg_mid,
                    Some(0.88),
                    0.95,
                    Some(0.88),
                    1.0,
                    SWITCH_HALF,
                    phase1_bezier,
                )?;
            }
            Ok(())
        });
        if phase1.is_err() {
            // SAFETY: Our own window, destroyed once.
            unsafe {
                let _ = DestroyWindow(overlay);
            }
            return None;
        }
        let (bg_visual, bg_origin) = match bg {
            Some((visual, origin)) => (Some(visual), Some(origin)),
            None => (None, None),
        };
        let now = Instant::now();
        let turn = Turn::new(edge, screen);
        let window = turn.edges(local(bg_visible, screen));
        Some(Self {
            hwnd: bg_hwnd,
            created_at: now,
            seconds: (SWITCH_HALF * 2).as_secs_f32(),
            foreground: tracker::foreground_window(),
            overlay,
            stand: None,
            _target: target,
            root,
            screen,
            turn,
            source: bg_visible,
            genie: Genie {
                window,
                slot: window,
            },
            aimed: true,
            phase: Phase::Swapping {
                started: now,
                swapped: false,
                fg,
                bg: bg_visual,
                fg_origin,
                bg_origin,
                fade_started: None,
            },
            restoring: false,
            restore_pending: false,
            captured: None,
            settle_surface: None,
        })
    }

    /// Advances the animation; returns `false` once it has finished (or cannot go on).
    pub fn step(&mut self, gfx: &Gfx, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.created_at);
        if elapsed >= FLIGHT_TIMEOUT
            || (matches!(self.phase, Phase::Standing { .. }) && elapsed >= CAPTURE_TIMEOUT)
        {
            self.restore_pending = false;
            return false;
        }
        match &mut self.phase {
            Phase::Armed { started, .. } => {
                // SAFETY: Read-only window iconic state query.
                let iconic = unsafe { IsIconic(HWND(self.hwnd as *mut _)).as_bool() };
                if iconic {
                    return self.launch_armed(gfx, now);
                }
                now.saturating_duration_since(*started) < ARMED_TIMEOUT
            }
            Phase::Standing {
                thumbnail,
                frames,
                shot,
                started,
            } => {
                if now.saturating_duration_since(*started) >= CAPTURE_TIMEOUT {
                    return false;
                }
                *frames += 1;
                // No slot to fly to: the window just stays minimized.
                if !self.aimed {
                    return *frames <= FRAMES_TO_AIM;
                }
                let image = match shot.try_recv() {
                    Ok(Some(image)) => image,
                    Err(TryRecvError::Empty) => return true,
                    Ok(None) | Err(TryRecvError::Disconnected) => return false,
                };
                let thumbnail = *thumbnail;
                let Ok(drive) = self.take_off(gfx, image) else {
                    return false;
                };
                // The clock starts now, so copying the screen does not eat
                // the animation.
                self.phase = Phase::Flying {
                    start: Instant::now(),
                    _drive: drive,
                    stand_in: Some((thumbnail, 0)),
                };
                true
            }
            // The compositor is flying the strips; only the end is ours.
            Phase::Flying {
                start, stand_in, ..
            } => {
                if let Some((thumbnail, frames)) = stand_in {
                    *frames += 1;
                    if *frames > HANDOVER_FRAMES
                        && now.saturating_duration_since(*start) >= HANDOVER_MIN_DURATION
                    {
                        // The strips are on screen by now: the stand-in can go.
                        // SAFETY: `thumbnail` came from DwmRegisterThumbnail and is released once.
                        unsafe {
                            let _ = DwmUnregisterThumbnail(*thumbnail);
                            if let Some(stand) = self.stand {
                                let _ = ShowWindow(stand, SW_HIDE);
                            }
                        }
                        *stand_in = None;
                    }
                }
                let elapsed = now.saturating_duration_since(*start);
                if elapsed < Duration::from_secs_f32(self.seconds) {
                    return true;
                }
                if !self.restoring {
                    return false;
                }
                let _ = self.root.SetClip(None);
                if let Some(surface) = self.settle_surface.take() {
                    let _ = flatten_for_settle(gfx, &self.root, &surface, self.genie.window);
                }
                self.phase = Phase::Settling {
                    started: now,
                    unminimized_at: None,
                    fade_started: None,
                };
                true
            }
            Phase::Settling {
                started,
                unminimized_at,
                fade_started,
            } => {
                if let Some((fading, duration)) = *fade_started {
                    return now.saturating_duration_since(fading) < duration;
                }
                let timed_out = now.saturating_duration_since(*started) >= SETTLE_MAX;
                if !timed_out {
                    let iconic = unsafe { IsIconic(HWND(self.hwnd as *mut _)).as_bool() };
                    if iconic {
                        return true;
                    }
                    let since = *unminimized_at.get_or_insert(now);
                    let settle = if is_explorer_window(HWND(self.hwnd as *mut _)) {
                        SETTLE_EXPLORER
                    } else {
                        SETTLE
                    };
                    if now.saturating_duration_since(since) < settle {
                        return true;
                    }
                }
                if fade_out(gfx, &self.root, RESTORE_FADE).is_ok() {
                    *fade_started = Some((now, RESTORE_FADE));
                    true
                } else {
                    false
                }
            }
            Phase::Swapping {
                started,
                swapped,
                fg,
                bg,
                fg_origin,
                bg_origin,
                fade_started,
            } => {
                if let Some(fading) = *fade_started {
                    return now.saturating_duration_since(fading) < SWITCH_FADE;
                }
                let elapsed = now.saturating_duration_since(*started);
                if !*swapped {
                    if elapsed < SWITCH_HALF {
                        return true;
                    }
                    *swapped = true;
                    let phase2_bezier = (Vector2::new(0.22, 0.85), Vector2::new(0.36, 1.0));
                    if let (Some(bg_visual), Some(bg_pos)) = (bg.as_ref(), *bg_origin) {
                        if let Ok(children) = self.root.Children() {
                            let _ = children.Remove(bg_visual);
                            let _ = children.InsertAtTop(bg_visual);
                        }
                        if animate_swap_visual(
                            gfx,
                            bg_visual,
                            None,
                            bg_pos,
                            None,
                            1.0,
                            None,
                            1.0,
                            SWITCH_HALF,
                            phase2_bezier,
                        )
                        .is_err()
                        {
                            return false;
                        }
                    }
                    if animate_swap_visual(
                        gfx,
                        fg,
                        None,
                        *fg_origin,
                        None,
                        0.92,
                        None,
                        0.0,
                        SWITCH_HALF,
                        phase2_bezier,
                    )
                    .is_err()
                    {
                        return false;
                    }
                    return true;
                }
                if elapsed < SWITCH_HALF * 2 {
                    return true;
                }
                if fade_out(gfx, &self.root, SWITCH_FADE).is_ok() {
                    *fade_started = Some(now);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Gives a minimize its dock slot (a screen rectangle).
    pub fn aim(&mut self, gfx: &Gfx, slot: RECT) {
        self.genie.slot = self.turn.edges(local(slot, self.screen));
        self.aimed = true;
        // Without the clip the flight still works; strips would only show a
        // little below the slot.
        let _ = clip_at_slot(gfx, &self.root, &self.genie, self.turn);
    }

    /// Puts the flight right under `dock` in the z-order, so a window flying
    /// into (or out of) an app icon passes behind the dock's glass instead
    /// of over it. The stand-in window stays just under the strips.
    pub fn tuck_under(&self, dock: HWND) {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        // SAFETY: Reorders our own live windows; nothing else changes.
        unsafe {
            let _ = SetWindowPos(self.overlay, Some(dock), 0, 0, 0, 0, flags);
            if let Some(stand) = self.stand {
                let _ = SetWindowPos(stand, Some(self.overlay), 0, 0, 0, 0, flags);
            }
        }
    }

    #[must_use]
    pub fn needs_aim(&self) -> bool {
        !self.aimed
    }

    /// A delayed restore belongs to the original activation request. Once
    /// another app wins the foreground, the overlay and request are stale.
    pub fn is_current(&self, foreground: isize) -> bool {
        activation_is_current(self.restoring, self.foreground, self.hwnd, foreground)
    }

    /// `true` while this flight is flying a window out of the dock.
    #[must_use]
    pub fn is_restoring(&self) -> bool {
        self.restoring
    }

    /// Launches an `Armed` minimize flight immediately when the window starts
    /// minimizing. Returns `true` if this flight was armed and launched.
    pub fn launch_armed(&mut self, gfx: &Gfx, now: Instant) -> bool {
        if !matches!(self.phase, Phase::Armed { .. }) {
            return false;
        }
        let prev = std::mem::replace(
            &mut self.phase,
            Phase::Settling {
                started: now,
                unminimized_at: None,
                fade_started: None,
            },
        );
        if let Phase::Armed { drive, .. } = prev
            && launch(gfx, &self.root, &self.genie, &drive, false, self.seconds).is_ok()
        {
            self.phase = Phase::Flying {
                start: now,
                _drive: drive,
                stand_in: None,
            };
            return true;
        }
        false
    }

    /// `true` once a restore flight has landed and is only fading out its overlay.
    #[must_use]
    pub fn is_settling(&self) -> bool {
        matches!(self.phase, Phase::Settling { .. })
    }

    /// Width of the flying window divided by its height, on screen.
    #[must_use]
    pub fn aspect(&self) -> f32 {
        let window = self.source;
        (window.right - window.left) as f32 / (window.bottom - window.top).max(1) as f32
    }

    /// `true`, once, when the real window has to be restored: the restore
    /// animation has reached full size, or has ended early.
    pub fn take_restore(&mut self, finished: bool) -> bool {
        let due = finished || matches!(self.phase, Phase::Settling { .. });
        due && std::mem::take(&mut self.restore_pending)
    }

    /// The snapshot of a window that has just been minimized, to restore it
    /// with the genie later.
    pub fn take_snapshot_for_restore(&mut self) -> Option<Snapshot> {
        if matches!(self.phase, Phase::Armed { .. }) {
            return None;
        }
        let edge = self.turn.edge;
        self.captured
            .take()
            .map(|(image, window)| Snapshot::compress(&image, window, edge))
    }

    /// Opacity (0..=255) of the dock's own thumbnail for this window: it
    /// fades in as the genie lands, and out as it takes off.
    pub fn landing_opacity(&self, now: Instant) -> u8 {
        let Phase::Flying { start, .. } = &self.phase else {
            return 0;
        };
        let elapsed = now.saturating_duration_since(*start).as_secs_f32() / self.seconds;
        let t = if self.restoring {
            1.0 - elapsed
        } else {
            elapsed
        };
        (((t - LANDING_START) / (1.0 - LANDING_START)).clamp(0.0, 1.0) * 255.0) as u8
    }

    /// Cuts the copy of the window (`image`) into strips, ties them to the
    /// genie and starts it.
    fn take_off(&mut self, gfx: &Gfx, captured: Captured) -> Result<CompositionPropertySet> {
        let Captured { image } = captured;
        let window = self.source;
        let (pieces, _) = cut(gfx, &self.root, &image, image.height)?;
        let size = (image.width as f32, image.height as f32);
        let drive = bind(gfx, &self.genie, &pieces, size, false)?;
        launch(gfx, &self.root, &self.genie, &drive, false, self.seconds)?;
        self.captured = Some((image, window));
        Ok(drive)
    }
}

fn activation_is_current(
    restoring: bool,
    requested_from: isize,
    target: isize,
    foreground: isize,
) -> bool {
    // Minimization normally hands focus to the next app. Only a delayed
    // restoration could steal focus back and must be cancelled on that switch.
    !restoring || foreground == 0 || foreground == requested_from || foreground == target
}

impl Drop for Flight {
    fn drop(&mut self) {
        // SAFETY: The handles were created in `start` or `restore` and are
        // released once.
        unsafe {
            if let Phase::Standing { thumbnail, .. }
            | Phase::Flying {
                stand_in: Some((thumbnail, _)),
                ..
            } = &self.phase
            {
                let thumbnail = *thumbnail;
                let _ = DwmUnregisterThumbnail(thumbnail);
            }
            if let Some(stand) = self.stand {
                let _ = DestroyWindow(stand);
            }
            let _ = DestroyWindow(self.overlay);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edges(left: f32, top: f32, right: f32, bottom: f32) -> Edges {
        Edges {
            left,
            top,
            right,
            bottom,
        }
    }

    /// The frame shown through `matrix` puts every point back where it was
    /// on screen, and the slot (at the dock) is "below" the window in it.
    #[test]
    fn a_turned_frame_maps_back_to_the_screen_and_flows_toward_the_dock() {
        let screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let window = edges(600.0, 200.0, 1400.0, 800.0);
        for (edge, slot) in [
            (DockEdge::Left, edges(20.0, 500.0, 70.0, 550.0)),
            (DockEdge::Right, edges(1850.0, 500.0, 1900.0, 550.0)),
        ] {
            let turn = Turn::new(edge, screen);
            let m = turn.matrix().unwrap_or_default();
            let show =
                |x: f32, y: f32| (x * m.M11 + y * m.M21 + m.M41, x * m.M12 + y * m.M22 + m.M42);
            let frame = turn.edges(window);
            // Two opposite corners land on two opposite corners of the window.
            let corners = [show(frame.left, frame.top), show(frame.right, frame.bottom)];
            for (x, y) in corners {
                assert!(x == window.left || x == window.right, "{edge:?} {x}");
                assert!(y == window.top || y == window.bottom, "{edge:?} {y}");
            }
            let slot = turn.edges(slot);
            assert!(
                slot.top > frame.bottom,
                "{edge:?}: the slot is beyond the window"
            );
            let (width, height) = turn.size();
            assert!(frame.right <= width && slot.bottom <= height);
        }
    }

    #[test]
    fn a_turned_copy_keeps_every_pixel_once() {
        // 3x2 image, each pixel's blue channel its index.
        let image = IconImage {
            width: 3,
            height: 2,
            bgra: (0..6u8).flat_map(|i| [i, 0, 0, 255]).collect(),
        };
        let screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        for edge in [DockEdge::Left, DockEdge::Right] {
            let turned = Turn::new(edge, screen).image(image.clone());
            assert_eq!((turned.width, turned.height), (2, 3));
            let mut seen: Vec<u8> = turned.bgra.chunks(4).map(|px| px[0]).collect();
            seen.sort_unstable();
            assert_eq!(seen, vec![0, 1, 2, 3, 4, 5]);
        }
        let same = Turn::new(DockEdge::Bottom, screen).image(image.clone());
        assert_eq!(same, image);
    }

    #[test]
    fn minimizing_keeps_its_capture_when_focus_passes_to_the_next_window() {
        assert!(activation_is_current(false, 10, 10, 20));
    }

    #[test]
    fn thumbnail_rects_crop_invisible_borders_and_keep_destination_non_negative() {
        let screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let from = RECT {
            left: -8,
            top: 20,
            right: 1928,
            bottom: 1088,
        };
        let visible = RECT {
            left: 0,
            top: 28,
            right: 1920,
            bottom: 1080,
        };
        let (src, dest) = thumbnail_rects(from, visible, screen, SIZE { cx: 1936, cy: 1068 });
        assert_eq!(
            src,
            RECT {
                left: 8,
                top: 8,
                right: 1928,
                bottom: 1060,
            }
        );
        assert_eq!(dest, visible);

        // When DWM reports the already-cropped visible surface size.
        let (src_uwp, dest_uwp) =
            thumbnail_rects(from, visible, screen, SIZE { cx: 1920, cy: 1052 });
        assert_eq!(
            src_uwp,
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1052,
            }
        );
        assert_eq!(dest_uwp, visible);
    }

    #[test]
    fn restoring_cannot_take_focus_back_after_the_user_switches_apps() {
        assert!(!activation_is_current(true, 10, 30, 20));
        assert!(activation_is_current(true, 10, 30, 10));
        assert!(activation_is_current(true, 10, 30, 30));
        assert!(activation_is_current(true, 10, 30, 0));
    }

    #[test]
    fn restore_pixels_average_each_block_and_keep_alpha() {
        let image = IconImage {
            width: 2,
            height: 2,
            bgra: vec![
                0, 10, 20, 255, 20, 30, 40, 255, 40, 50, 60, 255, 60, 70, 80, 255,
            ],
        };
        let reduced = halved(&image);
        assert_eq!((reduced.width, reduced.height), (1, 1));
        assert_eq!(reduced.bgra, [30, 40, 50, 255]);
    }

    #[test]
    fn restore_pixels_accept_a_single_pixel_window() {
        let image = IconImage {
            width: 1,
            height: 1,
            bgra: vec![1, 2, 3, 255],
        };
        assert_eq!(halved(&image), image);
    }

    #[test]
    fn stalled_capture_keeps_its_slot_until_the_worker_finishes() {
        let first = CapturePermit::acquire();
        assert!(first.is_some());
        assert!(CapturePermit::acquire().is_none());
        drop(first);
        assert!(CapturePermit::acquire().is_some());
    }

    #[test]
    fn snapshot_lz4_round_trip_is_lossless_and_compact() {
        let (width, height) = (1920u32, 956u32);
        let mut bgra = vec![0u8; (width * height * 4) as usize];
        // Synthetic desktop window: solid dark background with a lighter title bar and horizontal rules.
        for y in 0..height as usize {
            let shade: u8 = if y < 40 {
                48
            } else if y % 32 == 0 {
                64
            } else {
                28
            };
            let row = y * width as usize * 4;
            for x in 0..width as usize {
                let px = row + x * 4;
                bgra[px] = shade;
                bgra[px + 1] = shade;
                bgra[px + 2] = shade;
                bgra[px + 3] = 255;
            }
        }
        let raw_len = bgra.len();
        let original = IconImage {
            width,
            height,
            bgra,
        };
        let window = RECT {
            left: 0,
            top: 35,
            right: width as i32,
            bottom: 35 + height as i32,
        };
        let snapshot = Snapshot::compress(&original, window, DockEdge::Bottom);
        assert!(
            snapshot.bgra_lz4.len() < raw_len / 10,
            "expected >10x compression on UI frame, got {} / {} bytes",
            snapshot.bgra_lz4.len(),
            raw_len
        );
        let restored = snapshot.decompress();
        assert_eq!(restored, Some(original));
    }
}

#[cfg(test)]
mod native_tests {
    use super::*;
    use windows::Win32::{
        System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        },
        UI::WindowsAndMessaging::{
            GW_HWNDPREV, GetForegroundWindow, GetWindow, IsWindow, IsWindowVisible,
            SW_SHOWNOACTIVATE, ShowWindow, WS_OVERLAPPEDWINDOW,
        },
    };

    struct Source(HWND);
    impl Drop for Source {
        fn drop(&mut self) {
            // SAFETY: This test owns the HWND.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    #[test]
    #[ignore = "Offscreen test-owned stacking only; no live app, capture or focus changes"]
    fn native_first_presentation_stacks_the_flight_below_the_dock() -> Result<()> {
        let create = || -> windows::core::Result<Source> {
            // SAFETY: Small offscreen windows; nothing is activated.
            unsafe {
                CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    w!("Muelle flight stacking regression"),
                    WS_POPUP,
                    -32000,
                    -32000,
                    1,
                    1,
                    None,
                    None,
                    None,
                    None,
                )
                .map(Source)
            }
        };
        let dock = create()?;
        let overlay = create()?;
        let foreground = unsafe { GetForegroundWindow() };
        show_overlay(dock.0, None)?;
        assert!(!unsafe { IsWindowVisible(overlay.0) }.as_bool());
        show_overlay(overlay.0, Some(dock.0))?;
        assert!(unsafe { IsWindowVisible(overlay.0) }.as_bool());
        assert_eq!(unsafe { GetWindow(overlay.0, GW_HWNDPREV) }?, dock.0);
        // The separate-minimized-thumbnail policy can still fly above the Dock.
        // Other topmost system windows can sit between them: compare order,
        // not adjacency, when moving the overlay to the top of that band.
        show_overlay(overlay.0, None)?;
        let mut previous = dock.0;
        let mut overlay_above = false;
        for _ in 0..512 {
            let Ok(next) = (unsafe { GetWindow(previous, GW_HWNDPREV) }) else {
                break;
            };
            if next == overlay.0 {
                overlay_above = true;
                break;
            }
            previous = next;
        }
        assert!(overlay_above);
        assert_eq!(unsafe { GetForegroundWindow() }, foreground);
        Ok(())
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and DWM"]
    fn native_stalled_capture_should_release_overlays_without_late_restore() -> Result<()> {
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?
        };
        let source = Source(unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("Muelle animation test"),
                WS_OVERLAPPEDWINDOW,
                10,
                10,
                240,
                160,
                None,
                None,
                None,
                None,
            )?
        });
        unsafe {
            let _ = ShowWindow(source.0, SW_SHOWNOACTIVATE);
        }
        let gfx = Gfx::new()?;
        let screen = RECT {
            left: 0,
            top: 0,
            right: 640,
            bottom: 480,
        };
        let from = RECT {
            left: 10,
            top: 10,
            right: 250,
            bottom: 170,
        };
        let mut flight = Flight::start(
            &gfx,
            source.0.0 as isize,
            from,
            from,
            Placement {
                screen,
                edge: DockEdge::Bottom,
                behind: None,
            },
            0.5,
        )
        .ok_or_else(|| anyhow::anyhow!("could not create the native animation"))?;
        let overlay = flight.overlay;
        let stand = flight.stand;
        let unrelated = if flight.foreground != 123 { 123 } else { 124 };
        assert!(
            !flight.is_current(unrelated),
            "switching apps invalidates the animation"
        );
        // Replace the graphics worker with one that never delivers a result.
        let (_sender, stalled) = channel();
        if let Phase::Standing { shot, .. } = &mut flight.phase {
            *shot = stalled;
        }
        flight.aim(
            &gfx,
            RECT {
                left: 300,
                top: 400,
                right: 340,
                bottom: 440,
            },
        );
        flight.created_at = Instant::now() - CAPTURE_TIMEOUT;
        flight.restore_pending = true;
        assert!(!flight.step(&gfx, Instant::now()));
        assert!(
            !flight.take_restore(true),
            "timing out must not reactivate a stale target"
        );
        drop(flight);
        assert!(!unsafe { IsWindow(Some(overlay)) }.as_bool());
        if let Some(stand) = stand {
            assert!(!unsafe { IsWindow(Some(stand)) }.as_bool());
        }
        Ok(())
    }
}
