//! Per-pixel layered-window genie funnel renderer.
//!
//! Draws every horizontal row of the curved genie funnel from a mipmapped window
//! snapshot into a single `WS_EX_LAYERED` window via `UpdateLayeredWindowIndirect`.
//! Runs on a dedicated high-priority thread synchronized to DWM composition
//! timing (`DwmGetCompositionTimingInfo` + `DwmFlush`).

use std::{
    cell::Cell,
    collections::HashSet,
    mem::size_of,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use muelle_core::genie::Genie;
use muelle_shell::icons::IconImage;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::{
            Dwm::{DWM_TIMING_INFO, DwmFlush, DwmGetCompositionTimingInfo},
            Gdi::{
                AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
                CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
                HBITMAP, HDC, HGDIOBJ, SelectObject,
            },
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
            Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST},
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HTTRANSPARENT,
            IsIconic, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SW_RESTORE, SW_SHOWNOACTIVATE,
            SetForegroundWindow, ShowWindow, SwitchToThisWindow, TranslateMessage, ULW_ALPHA,
            UPDATELAYEREDWINDOWINFO, UpdateLayeredWindowIndirect, WM_NCHITTEST, WNDCLASSW,
            WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
            WS_POPUP,
        },
    },
    core::w,
};

/// Maximum cached snapshots kept for restoring minimized windows.
const SNAPSHOT_CACHE: usize = 4;
/// Freeze hold after `SW_RESTORE` before fading out the landed funnel.
const RESTORE_HOLD: Duration = Duration::from_millis(100);
/// Smooth fade-out duration after `RESTORE_HOLD`.
const RESTORE_FADE: Duration = Duration::from_millis(120);

/// Screen rectangle in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rf {
    l: f32,
    t: f32,
    r: f32,
    b: f32,
}

impl Rf {
    fn from_rect(r: RECT) -> Self {
        Self {
            l: r.left as f32,
            t: r.top as f32,
            r: r.right as f32,
            b: r.bottom as f32,
        }
    }

    fn flip(self) -> Self {
        Self {
            l: self.l,
            t: -self.b,
            r: self.r,
            b: -self.t,
        }
    }
}

fn smootherstep(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    x * x * x * (x * (6.0 * x - 15.0) + 10.0)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Funnel geometry solved for progress `p` (0 = full window, 1 = inside icon).
#[derive(Clone, Copy, Debug)]
struct Shape {
    flipped: bool,
    w: Rf,
    i: Rf,
    near: f32,
    far: f32,
    bend: f32,
    floor: f32,
}

impl Shape {
    fn at(win: Rf, icon: Rf, p: f32, restoring: bool) -> Self {
        let flipped = (icon.t + icon.b) < (win.t + win.b);
        let (w, i) = if flipped {
            (win.flip(), icon.flip())
        } else {
            (win, icon)
        };
        let far = lerp(w.t, i.t, Genie::far_t(p));
        let mut near = lerp(w.b, i.b, Genie::near_t(p));
        if restoring {
            // Keep restore height monotonic: never stretch past the real window
            // height and snap back at the bottom edge.
            near = near.min(far + (w.b - w.t));
        }
        Self {
            flipped,
            w,
            i,
            near,
            far,
            bend: Genie::bend(p),
            floor: Genie::floor(p),
        }
    }

    fn pinch(&self, a: f32) -> f32 {
        let span = (self.i.t - self.w.t).max(1.0);
        let u = smootherstep(((lerp(self.far, self.near, a) - self.w.t) / span - 0.08) / 0.76);
        self.bend * u.max(self.floor)
    }
}

fn span(shape: &Shape) -> Option<(f32, f32)> {
    if shape.near - shape.far < 0.5 {
        return None;
    }
    Some(if shape.flipped {
        (-shape.near, -shape.far)
    } else {
        (shape.far, shape.near)
    })
}

fn row_of(shape: &Shape, y: f32) -> Option<(f32, f32, f32)> {
    let (near, far) = (shape.near, shape.far);
    let y = if shape.flipped { -y } else { y };
    if near - far < 0.5 {
        return None;
    }
    let a = (y - far) / (near - far);
    if !(0.0..=1.0).contains(&a) {
        return None;
    }
    let pinch = shape.pinch(a);
    let (w, i) = (shape.w, shape.i);
    let l = w.l + (i.l - w.l) * pinch;
    let r = w.r + (i.r - w.r) * pinch;
    Some((if shape.flipped { 1.0 - a } else { a }, l, r))
}

struct Level {
    w: usize,
    h: usize,
    px: Vec<u32>,
}

struct Snap {
    levels: Vec<Level>,
    window: RECT,
}

impl Snap {
    fn from_image(image: &IconImage, window: RECT) -> Self {
        let (w, h) = (image.width as usize, image.height as usize);
        let px: Vec<u32> = image
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| u32::from_le_bytes([p[0], p[1], p[2], 255]))
            .collect();
        let mut levels = vec![Level { w, h, px }];
        while let Some(next) = levels.last().filter(|l| l.w >= 16 && l.h >= 16).map(half) {
            levels.push(next);
        }
        Self { levels, window }
    }

    fn aspect(&self) -> f32 {
        (self.window.right - self.window.left) as f32
            / (self.window.bottom - self.window.top).max(1) as f32
    }
}

fn half(l: &Level) -> Level {
    let (w, h) = (l.w / 2, l.h / 2);
    let mut px = Vec::with_capacity(w * h);
    for y in 0..h {
        let a = &l.px[2 * y * l.w..][..l.w];
        let b = &l.px[(2 * y + 1) * l.w..][..l.w];
        for x in 0..w {
            let q = [a[2 * x], a[2 * x + 1], b[2 * x], b[2 * x + 1]];
            let lo: u32 = q.iter().map(|p| p & 0x00FF_00FF).sum();
            let hi: u32 = q.iter().map(|p| (p >> 8) & 0x00FF_00FF).sum();
            px.push(((lo >> 2) & 0x00FF_00FF) | (((hi >> 2) & 0x00FF_00FF) << 8));
        }
    }
    Level { w, h, px }
}

#[inline]
fn mix(a: u32, b: u32, f: u32) -> u32 {
    let g = 256 - f;
    let lo = ((a & 0x00FF_00FF) * g + (b & 0x00FF_00FF) * f) >> 8;
    let hi = ((a >> 8) & 0x00FF_00FF) * g + ((b >> 8) & 0x00FF_00FF) * f;
    (lo & 0x00FF_00FF) | (hi & 0xFF00_FF00)
}

#[inline]
fn premultiply(px: u32, a: f32) -> u32 {
    let k = (a * 256.0) as u32;
    let ch = |shift: u32| ((((px >> shift) & 0xFF) * k) >> 8) << shift;
    ch(24) | ch(16) | ch(8) | ch(0)
}

static SNAPS: Mutex<Vec<(isize, Arc<Snap>)>> = Mutex::new(Vec::new());
static BUSY: OnceLock<Mutex<HashSet<isize>>> = OnceLock::new();

fn busy_set() -> &'static Mutex<HashSet<isize>> {
    BUSY.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Returns `true` if any funnel animation is currently running.
pub fn busy() -> bool {
    busy_set().lock().is_ok_and(|g| !g.is_empty())
}

/// Returns `true` if a funnel animation is currently running for `hwnd`.
pub fn is_busy(hwnd: isize) -> bool {
    busy_set().lock().is_ok_and(|g| g.contains(&hwnd))
}

/// Returns the cached window aspect ratio for `hwnd` if a funnel snapshot exists.
pub fn snapshot_aspect(hwnd: isize) -> Option<f32> {
    let cache = SNAPS.lock().ok()?;
    cache
        .iter()
        .find(|(h, _)| *h == hwnd)
        .map(|(_, s)| s.aspect())
}

/// Drops cached snapshots for windows that are no longer minimized.
pub fn retain_minimized(minimized: &[isize]) {
    if let Ok(mut cache) = SNAPS.lock() {
        cache.retain(|(h, _)| minimized.contains(h) || is_busy(*h));
    }
}

fn remember(hwnd: isize, snap: Arc<Snap>) {
    if let Ok(mut cache) = SNAPS.lock() {
        cache.retain(|(h, _)| *h != hwnd);
        cache.push((hwnd, snap));
        if cache.len() > SNAPSHOT_CACHE {
            cache.remove(0);
        }
    }
}

fn take_snapshot(hwnd: isize) -> Option<Arc<Snap>> {
    let mut cache = SNAPS.lock().ok()?;
    let pos = cache.iter().position(|(h, _)| *h == hwnd)?;
    Some(cache.remove(pos).1)
}

unsafe extern "system" fn funnel_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        return LRESULT(HTTRANSPARENT as isize);
    }
    // SAFETY: Standard Win32 default message handling.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn register_class() -> bool {
    static CLASS: OnceLock<bool> = OnceLock::new();
    *CLASS.get_or_init(|| {
        // SAFETY: Registers the click-through layered window class once.
        unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(funnel_proc),
                hInstance: instance.into(),
                lpszClassName: w!("MuelleGenieFunnel"),
                ..Default::default()
            }) != 0
        }
    })
}

struct Dib {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
}

impl Dib {
    fn new(w: i32, h: i32) -> Option<Self> {
        // SAFETY: Every GDI handle is released on failure or in `Drop`.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let Ok(bmp) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                let _ = DeleteDC(dc);
                return None;
            };
            if bits.is_null() {
                let _ = DeleteObject(bmp.into());
                let _ = DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bmp.into());
            Some(Self {
                dc,
                bmp,
                old,
                bits: bits.cast::<u32>(),
            })
        }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        // SAFETY: Handles were created in `Dib::new` and are released once.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

struct Funnel {
    hwnd: HWND,
    dib: Dib,
    origin: (i32, i32),
    size: (i32, i32),
    win: Rf,
    icon: Rf,
    snap: Arc<Snap>,
    drawn: Cell<(i32, i32)>,
}

impl Funnel {
    fn new(win: Rf, icon: Rf, snap: Arc<Snap>) -> Option<Self> {
        if !register_class() {
            return None;
        }
        let (l, t) = (
            win.l.min(icon.l).floor() as i32,
            win.t.min(icon.t).floor() as i32,
        );
        let (r, b) = (
            win.r.max(icon.r).ceil() as i32,
            win.b.max(icon.b).ceil() as i32,
        );
        let (w, h) = (r - l, b - t);
        if w <= 0 || h <= 0 {
            return None;
        }
        let dib = Dib::new(w, h)?;
        // SAFETY: Standard layered overlay window created and destroyed on the animation thread.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None).ok()?;
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TRANSPARENT,
                w!("MuelleGenieFunnel"),
                w!(""),
                WS_POPUP,
                l,
                t,
                w,
                h,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .ok()?
        };
        Some(Self {
            hwnd,
            dib,
            origin: (l, t),
            size: (w, h),
            win,
            icon,
            snap,
            drawn: Cell::new((0, h)),
        })
    }

    fn show(&self) {
        // SAFETY: Shows our own layered window without activating and waits one DWM frame.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            let _ = DwmFlush();
        }
    }

    fn frame(&self, p: f32, restoring: bool) {
        let (w, h) = self.size;
        let (ox, oy) = (self.origin.0 as f32, self.origin.1 as f32);
        // SAFETY: `self.dib.bits` points to `w * h` u32 pixels owned by `self.dib`.
        let buf = unsafe { std::slice::from_raw_parts_mut(self.dib.bits, (w * h) as usize) };
        let (prev_t, prev_b) = self.drawn.get();
        let shape = Shape::at(self.win, self.icon, p, restoring);
        let snap: &Snap = &self.snap;
        let base = &snap.levels[0];
        let span_y = span(&shape);
        let (draw_t, draw_b) = span_y.map_or((0, 0), |(t, b)| {
            (
                ((t - oy).floor() as i32).max(0),
                ((b - oy).ceil() as i32).min(h),
            )
        });
        let (lo, hi) = (prev_t.max(0).min(draw_t), prev_b.min(h).max(draw_b));

        let do_row = |row: i32, line: &mut [u32]| -> bool {
            if row >= prev_t && row < prev_b {
                line.fill(0);
            }
            let Some((span_t, span_b)) = span_y else {
                return false;
            };
            if row < draw_t || row >= draw_b {
                return false;
            }
            let y = oy + row as f32;
            let cover_y = ((y + 1.0).min(span_b) - y.max(span_t)).clamp(0.0, 1.0);
            if cover_y <= 0.0 {
                return false;
            }
            let Some((v, l, r)) = row_of(&shape, (y + 0.5).clamp(span_t + 1e-3, span_b - 1e-3))
            else {
                return false;
            };
            let (l, r) = (l - ox, r - ox);
            if r - l < 0.25 {
                return false;
            }
            let squeeze = (base.w as f32 / (r - l)).max(base.h as f32 / (span_b - span_t));
            draw_row(snap, line, v, l, r, squeeze, cover_y);
            true
        };

        let (top, bottom) = if hi > lo {
            let rows = (hi - lo) as usize;
            let threads = workers().min(rows * w as usize / 150_000).max(1);
            let per = rows.div_ceil(threads);
            let band = &mut buf[(lo * w) as usize..(hi * w) as usize];
            let run = |first: i32, chunk: &mut [u32]| {
                let (mut t, mut b) = (h, 0);
                for (k, line) in chunk.chunks_exact_mut(w as usize).enumerate() {
                    let row = first + k as i32;
                    if do_row(row, line) {
                        t = t.min(row);
                        b = b.max(row + 1);
                    }
                }
                (t, b)
            };
            if threads == 1 {
                run(lo, band)
            } else {
                std::thread::scope(|s| {
                    let jobs: Vec<_> = band
                        .chunks_mut(per * w as usize)
                        .enumerate()
                        .map(|(i, chunk)| {
                            let run = &run;
                            s.spawn(move || run(lo + (i * per) as i32, chunk))
                        })
                        .collect();
                    jobs.into_iter()
                        .filter_map(|j| j.join().ok())
                        .fold((h, 0), |(t, b), (ct, cb)| (t.min(ct), b.max(cb)))
                })
            }
        } else {
            (h, 0)
        };

        self.drawn.set((top, bottom.max(top)));
        let dirty = RECT {
            left: 0,
            top: prev_t.min(top).max(0),
            right: w,
            bottom: prev_b.max(bottom).min(h),
        };
        let alpha = (Genie::opacity(p) * 255.0).round() as u8;
        self.present(alpha, (dirty.bottom > dirty.top).then_some(dirty));
    }

    fn present(&self, alpha: u8, dirty: Option<RECT>) {
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let pos = POINT {
            x: self.origin.0,
            y: self.origin.1,
        };
        let size = SIZE {
            cx: self.size.0,
            cy: self.size.1,
        };
        let src = POINT::default();
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            hdcDst: HDC::default(),
            pptDst: &pos,
            psize: &size,
            hdcSrc: self.dib.dc,
            pptSrc: &src,
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: dirty.as_ref().map_or(std::ptr::null(), std::ptr::from_ref),
            ..Default::default()
        };
        // SAFETY: All pointers in `info` remain valid for the duration of the call.
        unsafe {
            let _ = UpdateLayeredWindowIndirect(self.hwnd, &info);
        }
    }

    fn hold_and_fade(&self, hold: Duration, fade: Duration) {
        let start = Instant::now();
        let one = Some(RECT {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        });
        while start.elapsed() < hold + fade {
            let k =
                (start.elapsed().saturating_sub(hold).as_secs_f32() / fade.as_secs_f32()).min(1.0);
            let alpha = (255.0 * (1.0 - k * k * (3.0 - 2.0 * k))).round() as u8;
            self.present(alpha, one);
            // SAFETY: Synchronizes with DWM vblank.
            if unsafe { DwmFlush() }.is_err() {
                std::thread::sleep(Duration::from_millis(16));
            }
        }
    }
}

impl Drop for Funnel {
    fn drop(&mut self) {
        // SAFETY: Destroys our own layered window on its owning thread.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

fn draw_row(snap: &Snap, line: &mut [u32], v: f32, l: f32, r: f32, squeeze: f32, cover_y: f32) {
    let lv = (squeeze.max(1.0).log2() as usize).min(snap.levels.len() - 1);
    let level = &snap.levels[lv];
    let sy = (v * level.h as f32 - 0.5).clamp(0.0, (level.h - 1) as f32);
    let y0 = sy as usize;
    let fy = ((sy - y0 as f32) * 256.0) as u32;
    let row0 = &level.px[y0 * level.w..][..level.w];
    let row1 = &level.px[(y0 + 1).min(level.h - 1) * level.w..][..level.w];
    let step = level.w as f32 / (r - l);
    let (x0, x1) = (
        (l.floor() as i32).max(0),
        (r.ceil() as i32).min(line.len() as i32),
    );
    let mut sx = (((x0 as f32 + 0.5 - l) * step - 0.5) * 65536.0) as i64;
    let inc = (step * 65536.0) as i64;
    let max = ((level.w - 1) as i64) << 16;
    let last = level.w - 1;
    for x in x0..x1 {
        let c = sx.clamp(0, max);
        sx += inc;
        let i = (c >> 16) as usize;
        let j = (i + 1).min(last);
        let fx = ((c >> 8) & 0xFF) as u32;
        let top = mix(row0[i], row0[j], fx);
        let px = if fy == 0 {
            top
        } else {
            mix(top, mix(row1[i], row1[j], fx), fy)
        } | 0xFF00_0000;
        let cover = if x == x0 || x == x1 - 1 {
            let xf = x as f32;
            ((xf + 1.0).min(r) - xf.max(l)).clamp(0.0, 1.0) * cover_y
        } else {
            cover_y
        };
        line[x as usize] = if cover >= 0.999 {
            px
        } else {
            premultiply(px, cover)
        };
    }
}

fn workers() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1).clamp(1, 8))
    })
}

fn timing() -> Option<DWM_TIMING_INFO> {
    let mut info = DWM_TIMING_INFO {
        cbSize: size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    // SAFETY: Standard DWM composition timing query.
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut info) }
        .ok()
        .map(|()| info)
}

fn next_vblank(lead: Duration) -> Option<Instant> {
    let info = timing()?;
    let (mut now, mut freq) = (0i64, 0i64);
    // SAFETY: Read-only QPC queries.
    unsafe {
        QueryPerformanceCounter(&mut now).ok()?;
        QueryPerformanceFrequency(&mut freq).ok()?;
    }
    let period = info.qpcRefreshPeriod as i64;
    if freq <= 0 || period <= 0 {
        return None;
    }
    let ready = now + (lead.as_nanos() as i128 * i128::from(freq) / 1_000_000_000) as i64;
    let mut vblank = info.qpcVBlank as i64;
    while vblank <= ready {
        vblank += period;
    }
    Some(
        Instant::now()
            + Duration::from_nanos(
                ((vblank - now) as i128 * 1_000_000_000 / i128::from(freq)) as u64,
            ),
    )
}

fn run_frames(ms: u64, reverse: bool, draw: impl Fn(f32)) {
    let start = Instant::now();
    let total = Duration::from_millis(ms.max(1));
    let mut last_cost = Duration::from_millis(2);
    loop {
        let lead = last_cost + Duration::from_micros(500);
        let shown_at = next_vblank(lead)
            .map_or_else(|| start.elapsed(), |at| at.saturating_duration_since(start));
        let k = (shown_at.as_secs_f32() / total.as_secs_f32()).min(1.0);
        let p = if reverse {
            1.0 - Genie::restore_ease(k)
        } else {
            k
        };
        let t = Instant::now();
        draw(p);
        last_cost = t.elapsed().max(last_cost.mul_f32(0.85));
        // SAFETY: Pumps thread messages and synchronizes with DWM vblank.
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if DwmFlush().is_err() {
                std::thread::sleep(Duration::from_millis(16));
            }
        }
        if k >= 1.0 {
            break;
        }
    }
}

fn wait_iconic(hwnd: HWND) -> bool {
    let deadline = Instant::now() + Duration::from_millis(500);
    // SAFETY: Read-only window iconic state query.
    while unsafe { !IsIconic(hwnd).as_bool() } {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

/// Starts a funnel minimize animation from a captured `image`.
///
/// When `wait_for_hide` is `true`, blocks briefly (up to 120 ms) until the
/// `t = 0` frame is composed on screen so the caller can hide the real window
/// with zero flicker.
pub fn minimize(
    hwnd: isize,
    image: IconImage,
    window: RECT,
    slot: RECT,
    seconds: f32,
    wait_for_hide: bool,
) -> bool {
    if !busy_set().lock().is_ok_and(|mut g| g.insert(hwnd)) {
        return false;
    }
    let snap = Arc::new(Snap::from_image(&image, window));
    remember(hwnd, snap.clone());
    let ms = (seconds * 1000.0).round().max(1.0) as u64;
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<bool>(1);
    let spawned = std::thread::Builder::new()
        .name("soupdock-funnel".into())
        .spawn(move || {
            // SAFETY: Raises only this animation thread's priority.
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }
            if let Some(funnel) = Funnel::new(Rf::from_rect(window), Rf::from_rect(slot), snap) {
                funnel.frame(0.0, false);
                funnel.show();
                let _ = ready_tx.send(true);
                if !wait_for_hide || wait_iconic(HWND(hwnd as *mut _)) {
                    run_frames(ms, false, |p| funnel.frame(p, false));
                }
            } else {
                let _ = ready_tx.send(false);
            }
            if let Ok(mut g) = busy_set().lock() {
                g.remove(&hwnd);
            }
        });
    if spawned.is_err() {
        if let Ok(mut g) = busy_set().lock() {
            g.remove(&hwnd);
        }
        return false;
    }
    if wait_for_hide {
        ready_rx
            .recv_timeout(Duration::from_millis(120))
            .unwrap_or(false)
    } else {
        true
    }
}

/// Synchronously restores and focuses `hwnd` on the animation thread so custom
/// non-client frames finish `WM_NCCALCSIZE` before DWM composes them.
fn restore_and_focus(hwnd: isize) {
    let target = HWND(hwnd as *mut _);
    // SAFETY: Runs on the dedicated animation thread (never blocks the dock UI).
    unsafe {
        let _ = ShowWindow(target, SW_RESTORE);
        if IsIconic(target).as_bool() {
            SwitchToThisWindow(target, true);
        }
        let _ = SetForegroundWindow(target);
    }
}

/// Plays the reverse funnel animation out of `slot`, restores & focuses `hwnd`,
/// then holds and smoothly fades out the landed overlay.
pub fn restore(hwnd: isize, slot: RECT, seconds: f32) -> bool {
    let Some(snap) = take_snapshot(hwnd) else {
        return false;
    };
    if !busy_set().lock().is_ok_and(|mut g| g.insert(hwnd)) {
        remember(hwnd, snap);
        return true;
    }
    let ms = (seconds * 1000.0).round().max(1.0) as u64;
    let win = Rf::from_rect(snap.window);
    let spawned = std::thread::Builder::new()
        .name("soupdock-funnel".into())
        .spawn(move || {
            // SAFETY: Raises only this animation thread's priority.
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }
            if let Some(funnel) = Funnel::new(win, Rf::from_rect(slot), snap) {
                funnel.frame(1.0, true);
                funnel.show();
                run_frames(ms, true, |p| funnel.frame(p, true));
                restore_and_focus(hwnd);
                funnel.hold_and_fade(RESTORE_HOLD, RESTORE_FADE);
            } else {
                restore_and_focus(hwnd);
            }
            if let Ok(mut g) = busy_set().lock() {
                g.remove(&hwnd);
            }
        });
    if spawned.is_err() {
        if let Ok(mut g) = busy_set().lock() {
            g.remove(&hwnd);
        }
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_matches_window_at_start_and_slot_at_end() {
        let win = Rf {
            l: 100.0,
            t: 50.0,
            r: 1100.0,
            b: 700.0,
        };
        let icon = Rf {
            l: 500.0,
            t: 1000.0,
            r: 560.0,
            b: 1060.0,
        };
        let start = Shape::at(win, icon, 0.0, false);
        assert_eq!(span(&start), Some((50.0, 700.0)));
        let Some((_, l, r)) = row_of(&start, 350.0) else {
            panic!("row at mid");
        };
        assert!((l - 100.0).abs() < 1e-3 && (r - 1100.0).abs() < 1e-3);

        let end = Shape::at(win, icon, 1.0, false);
        assert_eq!(span(&end), Some((1000.0, 1060.0)));
        let Some((_, l, r)) = row_of(&end, 1030.0) else {
            panic!("row in icon");
        };
        assert!((l - 500.0).abs() < 1e-3 && (r - 560.0).abs() < 1e-3);

        // Restore must never overshoot the real window height.
        let win_h = win.b - win.t;
        for step in 0..=20 {
            let p = step as f32 / 20.0;
            let s = Shape::at(win, icon, p, true);
            assert!(s.near - s.far <= win_h + 1e-3);
        }
    }
}
