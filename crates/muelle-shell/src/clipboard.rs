//! Native Windows clipboard history manager (`AddClipboardFormatListener`).
//!
//! Captures copied text (`CF_UNICODETEXT`), images (`PNG` / `CF_DIB`), and file
//! paths (`CF_HDROP`). Respects password-manager privacy formats so sensitive
//! copies are never stored. Recent (unpinned) history stays in memory only;
//! pinned items persist under `%APPDATA%\SoupDock\clipboard-pins.json`.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicIsize, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            DataExchange::{
                AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
                GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
                RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
            },
            LibraryLoader::GetModuleHandleW,
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT},
        },
        UI::{
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
                SendInput, VIRTUAL_KEY, VK_CONTROL,
            },
            Shell::{DROPFILES, DragQueryFileW, HDROP},
            WindowsAndMessaging::{
                ASFW_ANY, AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow,
                DispatchMessageW, GetForegroundWindow, GetMessageW, HWND_MESSAGE, IsWindow, MSG,
                PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow,
                TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLIPBOARDUPDATE, WM_CLOSE,
                WM_DESTROY, WNDCLASSW,
            },
        },
    },
    core::{PCWSTR, w},
};

use crate::{icons::IconImage, imagery};

/// Larger texts are skipped to keep memory usage bounded.
const MAX_TEXT_UNITS: usize = 512_000;
const MAX_IMAGE_PIXELS: u64 = 40_000_000;
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const THUMB_SIDE_PX: u32 = 160;
const MAX_FILES_PER_ENTRY: usize = 256;

/// Clipboard payload stored in history.
#[derive(Clone, Debug)]
pub enum ClipContent {
    Text(String),
    Image {
        /// Raw PNG bytes when available.
        png: Option<Vec<u8>>,
        /// Raw CF_DIB bytes when available.
        dib: Option<Vec<u8>>,
        /// Pre-decoded 32bpp PBGRA thumbnail for fast Direct2D rendering.
        thumb: IconImage,
        width: u32,
        height: u32,
    },
    Files(Vec<String>),
}

impl PartialEq for ClipContent {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => a == b,
            (Self::Files(a), Self::Files(b)) => a == b,
            (
                Self::Image {
                    png: p1,
                    dib: d1,
                    width: w1,
                    height: h1,
                    ..
                },
                Self::Image {
                    png: p2,
                    dib: d2,
                    width: w2,
                    height: h2,
                    ..
                },
            ) => w1 == w2 && h1 == h2 && p1 == p2 && d1 == d2,
            _ => false,
        }
    }
}

/// One item in clipboard history.
#[derive(Clone, Debug)]
pub struct ClipEntry {
    pub id: u64,
    pub pinned: bool,
    pub timestamp_ms: i64,
    pub content: ClipContent,
}

#[derive(Serialize, Deserialize)]
struct SavedPin {
    timestamp_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    files: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_file: Option<String>,
    #[serde(default)]
    image_is_png: bool,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
}

struct SharedState {
    entries: Mutex<Vec<ClipEntry>>,
    next_id: AtomicU64,
    max_recent: AtomicUsize,
    own_seq: AtomicU32,
    notify_hwnd: AtomicIsize,
    notify_msg: AtomicU32,
    pins_dir: PathBuf,
}

/// Manages the background clipboard listener thread and history store.
pub struct ClipboardManager {
    state: Arc<SharedState>,
    listener_hwnd: AtomicIsize,
    thread: Option<JoinHandle<()>>,
}

/// Global pointer used solely by the single message-only listener window proc.
static ACTIVE_STATE: Mutex<Option<Arc<SharedState>>> = Mutex::new(None);

impl ClipboardManager {
    /// Starts the clipboard listener thread and loads any persisted pinned items.
    pub fn start(max_recent: usize, notify_hwnd: HWND, notify_msg: u32) -> Result<Self, String> {
        let base_dir = muelle_config::default_path()
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        let state = Arc::new(SharedState {
            entries: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            max_recent: AtomicUsize::new(max_recent.clamp(5, 200)),
            own_seq: AtomicU32::new(0),
            notify_hwnd: AtomicIsize::new(notify_hwnd.0 as isize),
            notify_msg: AtomicU32::new(notify_msg),
            pins_dir: base_dir,
        });

        load_pins(&state);

        if let Ok(mut slot) = ACTIVE_STATE.lock() {
            *slot = Some(Arc::clone(&state));
        }

        let (tx, rx) = mpsc::channel();
        let thread_state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("soupdock-clipboard".into())
            .spawn(move || run_listener(thread_state, tx))
            .map_err(|err| err.to_string())?;

        let hwnd_raw = rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "clipboard listener timed out".to_owned())??;

        Ok(Self {
            state,
            listener_hwnd: AtomicIsize::new(hwnd_raw),
            thread: Some(handle),
        })
    }

    /// Updates the maximum number of unpinned recent entries kept in memory.
    pub fn set_max_recent(&self, max_recent: usize) {
        let clamped = max_recent.clamp(5, 200);
        self.state.max_recent.store(clamped, Ordering::Relaxed);
        if let Ok(mut entries) = self.state.entries.lock() {
            trim_recent(&mut entries, clamped);
        }
    }

    /// Returns a snapshot of all entries (newest first).
    #[must_use]
    pub fn entries(&self) -> Vec<ClipEntry> {
        self.state
            .entries
            .lock()
            .map(|e| e.clone())
            .unwrap_or_default()
    }

    /// Toggles the pinned state of `id` and persists pins to disk.
    pub fn toggle_pin(&self, id: u64) {
        let changed = self.state.entries.lock().is_ok_and(|mut entries| {
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                entry.pinned = !entry.pinned;
                true
            } else {
                false
            }
        });
        if changed {
            save_pins(&self.state);
            notify_ui(&self.state);
        }
    }

    /// Removes a single entry by id.
    pub fn delete(&self, id: u64) {
        let mut was_pinned = false;
        let removed = self.state.entries.lock().is_ok_and(|mut entries| {
            if let Some(pos) = entries.iter().position(|e| e.id == id) {
                was_pinned = entries[pos].pinned;
                entries.remove(pos);
                true
            } else {
                false
            }
        });
        if removed {
            if was_pinned {
                save_pins(&self.state);
            }
            notify_ui(&self.state);
        }
    }

    /// Clears all unpinned recent entries while keeping pinned entries intact.
    pub fn clear_recent(&self) {
        let changed = self.state.entries.lock().is_ok_and(|mut entries| {
            let before = entries.len();
            entries.retain(|e| e.pinned);
            entries.len() != before
        });
        if changed {
            notify_ui(&self.state);
        }
    }

    /// Writes entry `id` back to the Windows clipboard and optionally pastes it
    /// into `target_hwnd` via `Ctrl+V`.
    pub fn paste(&self, id: u64, target_hwnd: HWND, auto_paste: bool) -> Result<(), String> {
        let content = {
            let entries = self
                .state
                .entries
                .lock()
                .map_err(|_| "clipboard store poisoned".to_owned())?;
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.content.clone())
                .ok_or_else(|| "clipboard item not found".to_owned())?
        };

        let owner = HWND(self.listener_hwnd.load(Ordering::Relaxed) as *mut core::ffi::c_void);
        write_clipboard(owner, &self.state.own_seq, &content)?;

        // Move selected entry to the top as most recently used.
        if let Ok(mut entries) = self.state.entries.lock()
            && let Some(pos) = entries.iter().position(|e| e.id == id)
        {
            let mut entry = entries.remove(pos);
            entry.timestamp_ms = now_ms();
            entries.insert(0, entry);
        }
        notify_ui(&self.state);

        if auto_paste && !target_hwnd.0.is_null() {
            // SAFETY: Restoring focus to the previously active window before sending Ctrl+V.
            unsafe {
                if IsWindow(Some(target_hwnd)).as_bool() {
                    if GetForegroundWindow() != target_hwnd {
                        let _ = AllowSetForegroundWindow(ASFW_ANY);
                        let _ = SetForegroundWindow(target_hwnd);
                        thread::sleep(Duration::from_millis(60));
                    }
                    send_ctrl_v()?;
                }
            }
        }
        Ok(())
    }
}

impl Drop for ClipboardManager {
    fn drop(&mut self) {
        let raw = self.listener_hwnd.swap(0, Ordering::SeqCst);
        if raw != 0 {
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            // SAFETY: Asking the dedicated listener thread to close its message window.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if let Ok(mut slot) = ACTIVE_STATE.lock() {
            *slot = None;
        }
    }
}

// -----------------------------------------------------------------------------
// Pure list operations (unit-tested)
// -----------------------------------------------------------------------------

/// Inserts `entry` at the top. If identical content already exists, promotes it
/// to the top while preserving its `id` and `pinned` flag. Unpinned items beyond
/// `max_recent` are evicted; pinned items are never evicted.
fn push_entry(entries: &mut Vec<ClipEntry>, mut entry: ClipEntry, max_recent: usize) {
    if let Some(pos) = entries.iter().position(|e| e.content == entry.content) {
        let existing = entries.remove(pos);
        entry.id = existing.id;
        entry.pinned = existing.pinned;
    }
    entries.insert(0, entry);
    trim_recent(entries, max_recent);
}

fn trim_recent(entries: &mut Vec<ClipEntry>, max_recent: usize) {
    let mut recent = 0usize;
    entries.retain(|e| {
        if e.pinned {
            return true;
        }
        recent += 1;
        recent <= max_recent
    });
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn notify_ui(state: &SharedState) {
    let raw = state.notify_hwnd.load(Ordering::Relaxed);
    let msg = state.notify_msg.load(Ordering::Relaxed);
    if raw != 0 && msg != 0 {
        let hwnd = HWND(raw as *mut core::ffi::c_void);
        // SAFETY: Posting a notification message to the dock UI thread.
        unsafe {
            let _ = PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0));
        }
    }
}

// -----------------------------------------------------------------------------
// Pin persistence
// -----------------------------------------------------------------------------

fn pins_json_path(base: &Path) -> PathBuf {
    base.join("clipboard-pins.json")
}

fn pins_images_dir(base: &Path) -> PathBuf {
    base.join("clipboard-pins")
}

fn load_pins(state: &SharedState) {
    let path = pins_json_path(&state.pins_dir);
    let Ok(text) = fs::read_to_string(&path) else {
        return;
    };
    let Ok(saved) = serde_json::from_str::<Vec<SavedPin>>(&text) else {
        return;
    };

    // Initialize COM briefly for WIC image thumbnail decoding.
    // SAFETY: Balanced with CoUninitialize below when S_OK/S_FALSE.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };

    let images_dir = pins_images_dir(&state.pins_dir);
    let mut loaded = Vec::with_capacity(saved.len());
    for pin in saved {
        let content = if let Some(t) = pin.text {
            ClipContent::Text(t)
        } else if let Some(files) = pin.files {
            if files.is_empty() {
                continue;
            }
            ClipContent::Files(files)
        } else if let Some(file_name) = pin.image_file {
            let Ok(bytes) = fs::read(images_dir.join(&file_name)) else {
                continue;
            };
            let decode_bytes = if pin.image_is_png {
                bytes.clone()
            } else {
                dib_to_bmp(&bytes).unwrap_or_default()
            };
            let Some(thumb) = imagery::decode(&decode_bytes, THUMB_SIDE_PX, MAX_IMAGE_PIXELS)
            else {
                continue;
            };
            let (png, dib) = if pin.image_is_png {
                (Some(bytes), None)
            } else {
                (None, Some(bytes))
            };
            ClipContent::Image {
                png,
                dib,
                thumb,
                width: pin.width,
                height: pin.height,
            }
        } else {
            continue;
        };

        loaded.push(ClipEntry {
            id: state.next_id.fetch_add(1, Ordering::SeqCst),
            pinned: true,
            timestamp_ms: pin.timestamp_ms,
            content,
        });
    }

    if com_ok {
        // SAFETY: Balances CoInitializeEx above.
        unsafe { CoUninitialize() };
    }

    if let Ok(mut entries) = state.entries.lock() {
        entries.extend(loaded);
    }
}

fn save_pins(state: &SharedState) {
    let entries: Vec<ClipEntry> = state
        .entries
        .lock()
        .map(|e| e.iter().filter(|item| item.pinned).cloned().collect())
        .unwrap_or_default();

    let _ = fs::create_dir_all(&state.pins_dir);
    let images_dir = pins_images_dir(&state.pins_dir);
    let mut kept_files = Vec::new();
    let mut saved = Vec::with_capacity(entries.len());

    for entry in &entries {
        match &entry.content {
            ClipContent::Text(text) => saved.push(SavedPin {
                timestamp_ms: entry.timestamp_ms,
                text: Some(text.clone()),
                files: None,
                image_file: None,
                image_is_png: false,
                width: 0,
                height: 0,
            }),
            ClipContent::Files(files) => saved.push(SavedPin {
                timestamp_ms: entry.timestamp_ms,
                text: None,
                files: Some(files.clone()),
                image_file: None,
                image_is_png: false,
                width: 0,
                height: 0,
            }),
            ClipContent::Image {
                png,
                dib,
                width,
                height,
                ..
            } => {
                let _ = fs::create_dir_all(&images_dir);
                let (ext, bytes, is_png) = if let Some(p) = png {
                    ("png", p.as_slice(), true)
                } else if let Some(d) = dib {
                    ("dib", d.as_slice(), false)
                } else {
                    continue;
                };
                let name = format!("pin-{}.{ext}", entry.id);
                if fs::write(images_dir.join(&name), bytes).is_ok() {
                    kept_files.push(name.clone());
                    saved.push(SavedPin {
                        timestamp_ms: entry.timestamp_ms,
                        text: None,
                        files: None,
                        image_file: Some(name),
                        image_is_png: is_png,
                        width: *width,
                        height: *height,
                    });
                }
            }
        }
    }

    if let Ok(json) = serde_json::to_string_pretty(&saved) {
        let _ = fs::write(pins_json_path(&state.pins_dir), json);
    }

    // Remove orphaned pinned image files.
    if let Ok(read_dir) = fs::read_dir(&images_dir) {
        for item in read_dir.flatten() {
            if let Some(name) = item.file_name().to_str()
                && !kept_files.iter().any(|k| k == name)
            {
                let _ = fs::remove_file(item.path());
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Listener thread & Win32 message-only window
// -----------------------------------------------------------------------------

fn run_listener(state: Arc<SharedState>, ready: mpsc::Sender<Result<isize, String>>) {
    // SAFETY: Message-only window and WIC COM apartment live exclusively on this thread.
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = w!("SoupDockClipboardListener");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(listener_wnd_proc),
            hInstance: instance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("SoupDock Clipboard"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(err) => {
                let _ = ready.send(Err(format!("CreateWindowExW failed: {err}")));
                if com_ok {
                    CoUninitialize();
                }
                return;
            }
        };

        if let Err(err) = AddClipboardFormatListener(hwnd) {
            let _ = DestroyWindow(hwnd);
            let _ = ready.send(Err(format!("AddClipboardFormatListener failed: {err}")));
            if com_ok {
                CoUninitialize();
            }
            return;
        }

        // Capture whatever is currently on the clipboard as the initial entry.
        capture_clipboard(hwnd, &state);
        let _ = ready.send(Ok(hwnd.0 as isize));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = RemoveClipboardFormatListener(hwnd);
        if com_ok {
            CoUninitialize();
        }
    }
}

unsafe extern "system" fn listener_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            let state = ACTIVE_STATE.lock().ok().and_then(|s| s.clone());
            if let Some(state) = state {
                // SAFETY: GetClipboardSequenceNumber has no preconditions.
                let seq = unsafe { GetClipboardSequenceNumber() };
                if seq != state.own_seq.load(Ordering::SeqCst) {
                    capture_clipboard(hwnd, &state);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: Destroys our own message-only window to exit the message loop.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: Terminates this listener thread's GetMessageW loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: Standard Win32 default message processing.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: Matches a successful OpenClipboard call.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn open_clipboard(owner: HWND) -> Result<ClipboardGuard, String> {
    let target = (!owner.0.is_null()).then_some(owner);
    for _ in 0..10 {
        // SAFETY: Retrying OpenClipboard briefly in case another app holds it.
        if unsafe { OpenClipboard(target) }.is_ok() {
            return Ok(ClipboardGuard);
        }
        thread::sleep(Duration::from_millis(15));
    }
    Err("clipboard is busy".to_owned())
}

fn format_id(name: PCWSTR) -> u32 {
    // SAFETY: Standard Win32 clipboard format registration.
    unsafe { RegisterClipboardFormatW(name) }
}

fn available(format: u32) -> bool {
    // SAFETY: IsClipboardFormatAvailable is safe to call anytime.
    format != 0 && unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

fn read_bytes(format: u32) -> Option<Vec<u8>> {
    // SAFETY: Caller holds OpenClipboard; GlobalLock/GlobalUnlock are balanced.
    unsafe {
        let handle = GetClipboardData(format).ok()?;
        let global = HGLOBAL(handle.0);
        let size = GlobalSize(global);
        if size == 0 || size > MAX_IMAGE_BYTES {
            return None;
        }
        let ptr = GlobalLock(global).cast::<u8>();
        if ptr.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
        let _ = GlobalUnlock(global);
        Some(bytes)
    }
}

/// Password managers set these formats to keep secrets out of clipboard history.
fn is_private() -> bool {
    if available(format_id(w!(
        "ExcludeClipboardContentFromMonitorProcessing"
    ))) || available(format_id(w!("Clipboard Viewer Ignore")))
    {
        return true;
    }
    let history = format_id(w!("CanIncludeInClipboardHistory"));
    available(history)
        && read_bytes(history)
            .is_some_and(|b| b.len() >= 4 && u32::from_le_bytes([b[0], b[1], b[2], b[3]]) == 0)
}

fn capture_clipboard(owner: HWND, state: &SharedState) {
    let content = {
        let Ok(_guard) = open_clipboard(owner) else {
            return;
        };
        if is_private() {
            return;
        }
        read_content()
    };
    let Some(content) = content else {
        return;
    };

    let max_recent = state.max_recent.load(Ordering::Relaxed);
    if let Ok(mut entries) = state.entries.lock() {
        let entry = ClipEntry {
            id: state.next_id.fetch_add(1, Ordering::SeqCst),
            pinned: false,
            timestamp_ms: now_ms(),
            content,
        };
        push_entry(&mut entries, entry, max_recent);
    }
    notify_ui(state);
}

fn read_content() -> Option<ClipContent> {
    // 1. Copied files (Explorer, etc.) come first so they remain pasteable as files.
    if available(u32::from(CF_HDROP.0))
        && let Some(files) = read_hdrop()
    {
        return Some(ClipContent::Files(files));
    }

    // 2. Unicode text.
    if available(u32::from(CF_UNICODETEXT.0)) {
        let bytes = read_bytes(u32::from(CF_UNICODETEXT.0))?;
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .take_while(|&u| u != 0)
            .collect();
        if units.len() > MAX_TEXT_UNITS {
            return None;
        }
        let text = String::from_utf16_lossy(&units);
        return (!text.trim().is_empty()).then_some(ClipContent::Text(text));
    }

    // 3. Images (PNG and/or CF_DIB).
    let png_fmt = format_id(w!("PNG"));
    let png = available(png_fmt).then(|| read_bytes(png_fmt)).flatten();
    let dib = available(u32::from(CF_DIB.0))
        .then(|| read_bytes(u32::from(CF_DIB.0)))
        .flatten();

    if png.is_none() && dib.is_none() {
        return None;
    }

    let decode_src: Vec<u8> = if let Some(ref p) = png {
        p.clone()
    } else if let Some(ref d) = dib {
        dib_to_bmp(d)?
    } else {
        return None;
    };

    let (_, width, height) = imagery::largest_frame(&decode_src)?;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return None;
    }
    let thumb = imagery::decode(&decode_src, THUMB_SIDE_PX, MAX_IMAGE_PIXELS)?;

    Some(ClipContent::Image {
        png,
        dib,
        thumb,
        width,
        height,
    })
}

fn read_hdrop() -> Option<Vec<String>> {
    // SAFETY: Caller holds OpenClipboard and CF_HDROP is available.
    unsafe {
        let handle = GetClipboardData(u32::from(CF_HDROP.0)).ok()?;
        let hdrop = HDROP(handle.0);
        let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None) as usize;
        if count == 0 {
            return None;
        }
        let count = count.min(MAX_FILES_PER_ENTRY);
        let mut files = Vec::with_capacity(count);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i as u32, None) as usize;
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; len + 1];
            let written = DragQueryFileW(hdrop, i as u32, Some(&mut buf)) as usize;
            if written > 0 {
                files.push(String::from_utf16_lossy(&buf[..written]));
            }
        }
        (!files.is_empty()).then_some(files)
    }
}

/// Wraps a raw `CF_DIB` payload with a 14-byte BMP file header so WIC can decode it.
fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let u32_at = |o: usize| u32::from_le_bytes([dib[o], dib[o + 1], dib[o + 2], dib[o + 3]]);
    let header_size = u32_at(0) as usize;
    let bit_count = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32_at(16);
    let colors_used = u32_at(32) as usize;
    let masks = if header_size == 40 && compression == 3 {
        12
    } else {
        0
    };
    let palette = if colors_used > 0 {
        colors_used
    } else if bit_count <= 8 {
        1 << bit_count
    } else {
        0
    } * 4;
    let offset = 14usize.checked_add(header_size + masks + palette)?;
    let total = 14usize.checked_add(dib.len())?;

    let mut bmp = Vec::with_capacity(total);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&(total as u32).to_le_bytes());
    bmp.extend_from_slice(&[0, 0, 0, 0]);
    bmp.extend_from_slice(&(offset as u32).to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

// -----------------------------------------------------------------------------
// Writing back to the clipboard & sending Ctrl+V
// -----------------------------------------------------------------------------

fn global_from(bytes: &[u8]) -> Result<HGLOBAL, String> {
    // SAFETY: Allocates moveable global memory and copies `bytes` into it.
    unsafe {
        let global = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).map_err(|e| e.to_string())?;
        let ptr = GlobalLock(global).cast::<u8>();
        if ptr.is_null() {
            let _ = GlobalFree(Some(global));
            return Err("GlobalLock failed".to_owned());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        let _ = GlobalUnlock(global);
        Ok(global)
    }
}

fn set_clipboard_bytes(format: u32, bytes: &[u8]) -> Result<(), String> {
    let global = global_from(bytes)?;
    // SAFETY: On success Windows owns `global`; on failure we free it.
    unsafe {
        if let Err(err) = SetClipboardData(format, Some(HANDLE(global.0))) {
            let _ = GlobalFree(Some(global));
            return Err(format!("SetClipboardData failed: {err}"));
        }
    }
    Ok(())
}

fn write_clipboard(owner: HWND, own_seq: &AtomicU32, content: &ClipContent) -> Result<(), String> {
    let _guard = open_clipboard(owner)?;
    // SAFETY: Clipboard is open and owned by us.
    unsafe {
        EmptyClipboard().map_err(|e| format!("EmptyClipboard failed: {e}"))?;
    }

    match content {
        ClipContent::Text(text) => {
            let mut bytes = Vec::with_capacity((text.len() + 1) * 2);
            for unit in text.encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            bytes.extend_from_slice(&0u16.to_le_bytes());
            set_clipboard_bytes(u32::from(CF_UNICODETEXT.0), &bytes)?;
        }
        ClipContent::Image { png, dib, .. } => {
            let mut wrote = false;
            if let Some(d) = dib {
                set_clipboard_bytes(u32::from(CF_DIB.0), d)?;
                wrote = true;
            }
            if let Some(p) = png {
                let png_fmt = format_id(w!("PNG"));
                if png_fmt != 0 {
                    set_clipboard_bytes(png_fmt, p)?;
                    wrote = true;
                }
            }
            if !wrote {
                return Err("no image payload available".to_owned());
            }
        }
        ClipContent::Files(files) => {
            let header = DROPFILES {
                pFiles: std::mem::size_of::<DROPFILES>() as u32,
                pt: POINT { x: 0, y: 0 },
                fNC: false.into(),
                fWide: true.into(),
            };
            let header_size = std::mem::size_of::<DROPFILES>();
            let mut bytes = Vec::with_capacity(header_size + 64);
            // SAFETY: DROPFILES is a plain POD struct.
            let header_bytes = unsafe {
                std::slice::from_raw_parts((&raw const header).cast::<u8>(), header_size)
            };
            bytes.extend_from_slice(header_bytes);
            for path in files {
                for unit in path.encode_utf16() {
                    bytes.extend_from_slice(&unit.to_le_bytes());
                }
                bytes.extend_from_slice(&0u16.to_le_bytes());
            }
            bytes.extend_from_slice(&0u16.to_le_bytes());
            set_clipboard_bytes(u32::from(CF_HDROP.0), &bytes)?;
        }
    }

    // Record sequence number so our own listener ignores this write.
    // SAFETY: GetClipboardSequenceNumber has no preconditions.
    own_seq.store(unsafe { GetClipboardSequenceNumber() }, Ordering::SeqCst);
    Ok(())
}

fn send_ctrl_v() -> Result<(), String> {
    let key = |vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    const VK_V: VIRTUAL_KEY = VIRTUAL_KEY(0x56);
    let inputs = [
        key(VK_CONTROL, KEYBD_EVENT_FLAGS(0)),
        key(VK_V, KEYBD_EVENT_FLAGS(0)),
        key(VK_V, KEYEVENTF_KEYUP),
        key(VK_CONTROL, KEYEVENTF_KEYUP),
    ];
    // SAFETY: Well-formed INPUT array passed to SendInput.
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        return Err("SendInput failed for Ctrl+V".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_entry(id: u64, text: &str, pinned: bool) -> ClipEntry {
        ClipEntry {
            id,
            pinned,
            timestamp_ms: id as i64 * 1000,
            content: ClipContent::Text(text.to_owned()),
        }
    }

    #[test]
    fn push_entry_deduplicates_and_preserves_pin() {
        let mut entries = vec![text_entry(1, "alpha", true), text_entry(2, "beta", false)];
        push_entry(&mut entries, text_entry(3, "alpha", false), 5);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, 1);
        assert!(entries[0].pinned);
        assert_eq!(entries[1].id, 2);
    }

    #[test]
    fn push_entry_evicts_oldest_unpinned_but_keeps_pinned() {
        let mut entries = Vec::new();
        push_entry(&mut entries, text_entry(1, "pinned", true), 2);
        push_entry(&mut entries, text_entry(2, "first", false), 2);
        push_entry(&mut entries, text_entry(3, "second", false), 2);
        push_entry(&mut entries, text_entry(4, "third", false), 2);

        assert_eq!(entries.len(), 3);
        assert!(entries.iter().any(|e| e.id == 1 && e.pinned));
        assert!(entries.iter().any(|e| e.id == 4));
        assert!(entries.iter().any(|e| e.id == 3));
        assert!(!entries.iter().any(|e| e.id == 2));
    }

    #[test]
    fn files_content_equality_deduplicates_properly() {
        let mut entries = vec![ClipEntry {
            id: 10,
            pinned: false,
            timestamp_ms: 100,
            content: ClipContent::Files(vec![r"C:\test.txt".to_owned()]),
        }];
        push_entry(
            &mut entries,
            ClipEntry {
                id: 11,
                pinned: false,
                timestamp_ms: 200,
                content: ClipContent::Files(vec![r"C:\test.txt".to_owned()]),
            },
            5,
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, 10);
    }
}
