//! Per-monitor video playback detector.
//!
//! Runs on a dedicated background worker so PDH GPU counter queries, process
//! tree snapshots, window enumeration, and WinRT SMTC reads never touch the
//! dock's UI thread. Posts a single notification message whenever the debounced
//! set of monitors actively displaying a video changes.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::Duration,
};

use windows::{
    Media::{
        Control::{
            GlobalSystemMediaTransportControlsSessionManager as Manager,
            GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
        },
        MediaPlaybackType,
    },
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow},
        },
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Performance::{
                PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
                PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
                PdhGetFormattedCounterArrayW, PdhOpenQueryW,
            },
            Threading::GetCurrentProcessId,
            WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        },
        UI::WindowsAndMessaging::{
            EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextLengthW,
            GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, PostMessageW,
        },
    },
    core::{BOOL, PCWSTR, RuntimeType, w},
};
use windows_future::IAsyncOperation;

const POLL_INTERVAL: Duration = Duration::from_millis(1500);
const SMTC_TIMEOUT: Duration = Duration::from_secs(2);
const DECODE_THRESHOLD_PCT: f64 = 0.5;
const MIN_WINDOW_WIDTH: i32 = 160;
const MIN_WINDOW_HEIGHT: i32 = 90;
/// Consecutive polls required before hiding (avoids brief autoplay flicker).
const ENTER_POLLS: u8 = 2;
/// Consecutive idle polls required before showing again (rides out buffering/seeks).
const EXIT_POLLS: u8 = 2;

/// Ancestor processes where parent-PID resolution stops so unrelated apps
/// launched by the shell or a terminal are never grouped together.
const SHELL_STOP_EXES: &[&str] = &[
    "explorer.exe",
    "svchost.exe",
    "services.exe",
    "wininit.exe",
    "sihost.exe",
    "runtimebroker.exe",
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "windowsterminal.exe",
    "conhost.exe",
];

/// Standalone video player executables whose active SMTC playback should hide
/// the dock on their monitor even when hardware GPU decode is not used.
const NATIVE_VIDEO_PLAYERS: &[&str] = &[
    "vlc",
    "mpv",
    "potplayermini64",
    "potplayermini",
    "mpc-hc64",
    "mpc-hc",
    "mpc-be64",
    "mpc-be",
    "video.ui",
    "microsoft.zunevideo",
    "microsoft.mediaplayer",
    "kodi",
    "plex",
    "stremio",
    "jellyfinmediaplayer",
];

/// Background watcher reporting which displays currently host an active video.
pub struct Watch {
    stop: Option<Sender<()>>,
    screens: Arc<Mutex<Vec<RECT>>>,
    _worker: Option<thread::JoinHandle<()>>,
}

impl Watch {
    pub fn start(notify_hwnd: HWND, message: u32) -> Self {
        let (stop_tx, stop_rx) = mpsc::channel();
        let screens = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&screens);
        let target = notify_hwnd.0 as isize;
        let worker = thread::Builder::new()
            .name("muelle-video".into())
            .spawn(move || {
                // SAFETY: Dedicated worker thread; apartment stays initialized
                // until all WinRT objects inside `run` are dropped.
                let com_ok = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
                run(target, message, &shared, &stop_rx);
                if com_ok {
                    // SAFETY: Balanced with `RoInitialize` above on this thread.
                    unsafe { RoUninitialize() };
                }
            })
            .ok();
        Self {
            stop: Some(stop_tx),
            screens,
            _worker: worker,
        }
    }

    /// Returns the debounced monitor rectangles currently playing video.
    pub fn screens(&self) -> Vec<RECT> {
        self.screens
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // Dropping the sender wakes `recv_timeout` immediately; do not join on
        // the UI thread in case a PDH or WinRT call is mid-flight.
        self.stop = None;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct VisibleWindow {
    pub hwnd: isize,
    pub pid: u32,
    pub exe: String,
    pub title: String,
    pub rect: RECT,
    pub monitor: RECT,
    pub is_foreground: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SmtcSession {
    pub title: String,
    pub app_id: String,
    pub is_video: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RectKey {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl From<RECT> for RectKey {
    fn from(r: RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

impl From<RectKey> for RECT {
    fn from(k: RectKey) -> Self {
        Self {
            left: k.left,
            top: k.top,
            right: k.right,
            bottom: k.bottom,
        }
    }
}

struct MonitorState {
    active: bool,
    streak: u8,
}

/// Per-monitor hysteresis so short autoplay clips do not flicker the dock and
/// brief buffering pauses do not pop the dock back up prematurely.
pub(crate) struct MonitorDebouncer {
    states: HashMap<RectKey, MonitorState>,
}

impl MonitorDebouncer {
    pub(crate) fn new() -> Self {
        Self {
            states: HashMap::new(),
        }
    }

    pub(crate) fn update(&mut self, detected: &[RECT]) -> Vec<RECT> {
        let now: HashSet<RectKey> = detected.iter().copied().map(RectKey::from).collect();

        for &key in &now {
            let entry = self.states.entry(key).or_insert(MonitorState {
                active: false,
                streak: 0,
            });
            if entry.active {
                entry.streak = 0;
            } else {
                entry.streak = entry.streak.saturating_add(1);
                if entry.streak >= ENTER_POLLS {
                    entry.active = true;
                    entry.streak = 0;
                }
            }
        }

        let mut remove = Vec::new();
        for (&key, entry) in &mut self.states {
            if now.contains(&key) {
                continue;
            }
            if entry.active {
                entry.streak = entry.streak.saturating_add(1);
                if entry.streak >= EXIT_POLLS {
                    remove.push(key);
                }
            } else {
                remove.push(key);
            }
        }
        for key in remove {
            self.states.remove(&key);
        }

        let mut active: Vec<RECT> = self
            .states
            .iter()
            .filter(|&(_, state)| state.active)
            .map(|(&key, _)| RECT::from(key))
            .collect();
        sort_rects(&mut active);
        active
    }
}

fn sort_rects(rects: &mut Vec<RECT>) {
    rects.sort_by_key(|r| (r.left, r.top, r.right, r.bottom));
    rects.dedup();
}

struct GpuDecodeQuery {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    primed: bool,
}

impl GpuDecodeQuery {
    fn open() -> Option<Self> {
        let mut query = PDH_HQUERY::default();
        let mut counter = PDH_HCOUNTER::default();
        // SAFETY: Standard PDH query lifecycle; handles are closed in `Drop`.
        unsafe {
            if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) != 0 {
                return None;
            }
            if PdhAddEnglishCounterW(
                query,
                w!("\\GPU Engine(*engtype_*video*)\\Utilization Percentage"),
                0,
                &mut counter,
            ) != 0
            {
                let _ = PdhCloseQuery(query);
                return None;
            }
            let _ = PdhCollectQueryData(query);
        }
        Some(Self {
            query,
            counter,
            primed: true,
        })
    }

    fn active_pids(&mut self) -> HashSet<u32> {
        let mut pids = HashSet::new();
        // SAFETY: `self.query` and `self.counter` are live PDH handles owned by `self`.
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return pids;
            }
            if !self.primed {
                self.primed = true;
                return pids;
            }
            let mut buf_size = 0u32;
            let mut item_count = 0u32;
            let _ = PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut buf_size,
                &mut item_count,
                None,
            );
            if buf_size == 0 || item_count == 0 {
                return pids;
            }
            let align = std::mem::align_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            let words = (buf_size as usize).div_ceil(align);
            let mut storage = vec![0usize; words.max(1)];
            let status = PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut buf_size,
                &mut item_count,
                Some(storage.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>()),
            );
            if status != 0 {
                return pids;
            }
            let items = std::slice::from_raw_parts(
                storage.as_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>(),
                item_count as usize,
            );
            for item in items {
                if item.FmtValue.CStatus != 0 {
                    continue;
                }
                let value = item.FmtValue.Anonymous.doubleValue;
                if value.is_finite() && value > DECODE_THRESHOLD_PCT && !item.szName.is_null() {
                    let instance = item.szName.to_string().unwrap_or_default();
                    if is_video_decode_instance(&instance)
                        && let Some(pid) = parse_pid_from_instance(&instance)
                    {
                        pids.insert(pid);
                    }
                }
            }
        }
        pids
    }
}

impl Drop for GpuDecodeQuery {
    fn drop(&mut self) {
        // SAFETY: `self.query` was opened by `PdhOpenQueryW`.
        unsafe {
            let _ = PdhCloseQuery(self.query);
        }
    }
}

fn is_video_decode_instance(name: &str) -> bool {
    let lower = name.to_lowercase();
    let Some((_, engtype)) = lower.rsplit_once("engtype_") else {
        return false;
    };
    engtype.contains("video") && !engtype.contains("encode") && !engtype.contains("jpeg")
}

fn parse_pid_from_instance(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("pid_")?;
    let digits = rest.split('_').next()?;
    digits.parse::<u32>().ok()
}

fn run(notify_hwnd: isize, message: u32, shared: &Mutex<Vec<RECT>>, stop_rx: &Receiver<()>) {
    let mut gpu = GpuDecodeQuery::open();
    if gpu.is_none() {
        muelle_shell::log::line("video: PDH GPU VideoDecode unavailable; using SMTC fallback");
    }
    let smtc_manager = Manager::RequestAsync().ok().and_then(complete_async);
    let mut debouncer = MonitorDebouncer::new();
    let mut published = Vec::new();
    let self_pid = unsafe { GetCurrentProcessId() };

    while matches!(
        stop_rx.recv_timeout(POLL_INTERVAL),
        Err(mpsc::RecvTimeoutError::Timeout)
    ) {
        let decode_pids = gpu
            .as_mut()
            .map(GpuDecodeQuery::active_pids)
            .unwrap_or_default();
        let smtc_sessions = smtc_manager
            .as_ref()
            .map(read_playing_smtc_sessions)
            .unwrap_or_default();

        let proc_map = snapshot_processes();
        let resolved_decode_pids = if decode_pids.is_empty() {
            HashSet::new()
        } else {
            resolve_app_pids(&decode_pids, &proc_map)
        };
        let windows = enumerate_visible_windows(self_pid, &proc_map);
        let detected = resolve_video_monitors(&windows, &resolved_decode_pids, &smtc_sessions);

        let next = debouncer.update(&detected);
        if next != published {
            published = next.clone();
            if let Ok(mut guard) = shared.lock() {
                *guard = next;
            }
            if notify_hwnd != 0 {
                // SAFETY: Value-only notification to the dock UI window.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(notify_hwnd as *mut _)),
                        message,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }
    }
}

fn complete_async<T: RuntimeType>(operation: IAsyncOperation<T>) -> Option<T> {
    let (send, receive) = mpsc::channel();
    operation
        .SetCompleted(&windows_future::AsyncOperationCompletedHandler::<T>::new(
            move |_, _| {
                let _ = send.send(());
                Ok(())
            },
        ))
        .ok()?;
    receive.recv_timeout(SMTC_TIMEOUT).ok()?;
    operation.GetResults().ok()
}

fn read_playing_smtc_sessions(manager: &Manager) -> Vec<SmtcSession> {
    let Ok(sessions) = manager.GetSessions() else {
        return Vec::new();
    };
    let mut active = Vec::new();
    for session in sessions {
        let Ok(info) = session.GetPlaybackInfo() else {
            continue;
        };
        if info.PlaybackStatus().ok() != Some(Status::Playing) {
            continue;
        }
        let is_video = info
            .PlaybackType()
            .ok()
            .and_then(|value| value.Value().ok())
            == Some(MediaPlaybackType::Video);
        let app_id = session
            .SourceAppUserModelId()
            .map(|s| s.to_string().to_lowercase())
            .unwrap_or_default();
        let title = session
            .TryGetMediaPropertiesAsync()
            .ok()
            .and_then(complete_async)
            .and_then(|props| props.Title().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        active.push(SmtcSession {
            title,
            app_id,
            is_video,
        });
    }
    active
}

/// Returns `pid -> (parent_pid, exe_lowercase)`.
fn snapshot_processes() -> HashMap<u32, (u32, String)> {
    let mut map = HashMap::new();
    // SAFETY: Standard ToolHelp32 process snapshot, closed before returning.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return map;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let exe = OsString::from_wide(&entry.szExeFile[..len])
                    .to_string_lossy()
                    .to_lowercase();
                map.insert(entry.th32ProcessID, (entry.th32ParentProcessID, exe));
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    map
}

/// Maps hardware-decoding PIDs (such as Chromium's GPU child process or
/// Firefox's RDD process) up to their owning application PID(s), stopping
/// before shell/system ancestors.
pub(crate) fn resolve_app_pids(
    decode_pids: &HashSet<u32>,
    proc_map: &HashMap<u32, (u32, String)>,
) -> HashSet<u32> {
    let mut resolved = HashSet::new();
    for &start_pid in decode_pids {
        let mut cur = start_pid;
        let mut visited = HashSet::new();
        for _ in 0..6 {
            if cur == 0 || cur == 4 || !visited.insert(cur) {
                break;
            }
            resolved.insert(cur);
            let Some(&(parent, ref exe)) = proc_map.get(&cur) else {
                break;
            };
            if parent == 0 || parent == 4 || parent == cur {
                break;
            }
            if let Some((_, parent_exe)) = proc_map.get(&parent) {
                if SHELL_STOP_EXES.contains(&parent_exe.as_str()) {
                    break;
                }
                // Only walk up to a parent of the same browser/player family or
                // direct child helper (avoids jumping across unrelated launchers).
                if parent_exe != exe && !is_browser_helper_child(exe, parent_exe) {
                    break;
                }
            }
            cur = parent;
        }
    }
    resolved
}

fn is_browser_helper_child(child_exe: &str, parent_exe: &str) -> bool {
    let same_stem = child_exe
        .strip_suffix(".exe")
        .zip(parent_exe.strip_suffix(".exe"))
        .is_some_and(|(c, p)| c.starts_with(p) || p.starts_with(c));
    same_stem || child_exe == "msedgewebview2.exe" || child_exe == "plugin-container.exe"
}

fn enumerate_visible_windows(
    self_pid: u32,
    proc_map: &HashMap<u32, (u32, String)>,
) -> Vec<VisibleWindow> {
    struct Ctx<'a> {
        self_pid: u32,
        foreground: HWND,
        proc_map: &'a HashMap<u32, (u32, String)>,
        out: Vec<VisibleWindow>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to `Ctx` alive for the duration of `EnumWindows`.
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx<'_>) };
        unsafe {
            let mut cloaked = 0u32;
            let is_cloaked = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
                && cloaked != 0;
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() || is_cloaked {
                return BOOL::from(true);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == ctx.self_pid {
                return BOOL::from(true);
            }
            let mut class_buf = [0u16; 64];
            let class_len = GetClassNameW(hwnd, &mut class_buf);
            let class_name = OsString::from_wide(&class_buf[..class_len as usize])
                .to_string_lossy()
                .into_owned();
            if is_shell_window_class(&class_name) {
                return BOOL::from(true);
            }
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_err() {
                return BOOL::from(true);
            }
            if (rect.right - rect.left) < MIN_WINDOW_WIDTH
                || (rect.bottom - rect.top) < MIN_WINDOW_HEIGHT
            {
                return BOOL::from(true);
            }
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(hmon, &mut info).as_bool() {
                return BOOL::from(true);
            }
            let title_len = GetWindowTextLengthW(hwnd);
            let title = if title_len > 0 {
                let mut buf = vec![0u16; (title_len + 1) as usize];
                let n = GetWindowTextW(hwnd, &mut buf);
                OsString::from_wide(&buf[..n as usize])
                    .to_string_lossy()
                    .into_owned()
            } else {
                String::new()
            };
            let exe = ctx
                .proc_map
                .get(&pid)
                .map(|(_, name)| name.clone())
                .unwrap_or_default();
            ctx.out.push(VisibleWindow {
                hwnd: hwnd.0 as isize,
                pid,
                exe,
                title,
                rect,
                monitor: info.rcMonitor,
                is_foreground: hwnd == ctx.foreground,
            });
        }
        BOOL::from(true)
    }

    let mut ctx = Ctx {
        self_pid,
        foreground: unsafe { GetForegroundWindow() },
        proc_map,
        out: Vec::new(),
    };
    // SAFETY: `ctx` outlives the synchronous `EnumWindows` callback.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&raw mut ctx) as isize));
    }
    ctx.out
}

fn is_shell_window_class(class: &str) -> bool {
    matches!(
        class,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | "ApplicationManager_ImmersiveShellWindow"
    )
}

fn covers_monitor(window: RECT, monitor: RECT) -> bool {
    const TOLERANCE: i32 = 2;
    window.left <= monitor.left + TOLERANCE
        && window.top <= monitor.top + TOLERANCE
        && window.right >= monitor.right - TOLERANCE
        && window.bottom >= monitor.bottom - TOLERANCE
}

fn is_pip_title(title: &str) -> bool {
    let lower = title.to_lowercase();
    lower == "picture in picture"
        || lower == "picture-in-picture"
        || lower.contains("picture in picture")
        || lower.contains("picture-in-picture")
        || lower.contains("hình trong hình")
}

fn title_matches_smtc(window_title: &str, smtc_title: &str) -> bool {
    let smtc = smtc_title.trim();
    if smtc.chars().count() < 3 || window_title.trim().is_empty() {
        return false;
    }
    let w_lower = window_title.to_lowercase();
    let s_lower = smtc.to_lowercase();
    w_lower.contains(&s_lower) || s_lower.contains(&w_lower)
}

fn is_native_video_player(name: &str) -> bool {
    let lower = name.to_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    NATIVE_VIDEO_PLAYERS
        .iter()
        .any(|player| stem == *player || lower.contains(player))
}

/// Resolves which monitor rectangles currently display an active video.
///
/// Only monitors containing a matched video window are returned, so docks on
/// other monitors stay visible.
pub(crate) fn resolve_video_monitors(
    windows: &[VisibleWindow],
    decode_pids: &HashSet<u32>,
    smtc_sessions: &[SmtcSession],
) -> Vec<RECT> {
    let mut monitors: Vec<RECT> = Vec::new();

    // 0. Any visible non-shell window covering an entire monitor (e.g. fullscreen
    //    video on a secondary display while the user works on the primary display).
    for window in windows {
        if covers_monitor(window.rect, window.monitor) {
            monitors.push(window.monitor);
        }
    }

    // 1. Hardware GPU VideoDecode matches, grouped by owning application PID.
    let mut by_pid: HashMap<u32, Vec<&VisibleWindow>> = HashMap::new();
    for window in windows {
        if decode_pids.contains(&window.pid) {
            by_pid.entry(window.pid).or_default().push(window);
        }
    }

    for group in by_pid.values() {
        if group.len() == 1 {
            monitors.push(group[0].monitor);
            continue;
        }
        // Multiple windows share one PID (e.g., Chrome/Edge across two monitors):
        // narrow down to the specific window(s) actually displaying the video.
        let mut matched = false;

        // 1a. Picture-in-Picture window belonging to this browser.
        for window in group {
            if is_pip_title(&window.title) {
                monitors.push(window.monitor);
                matched = true;
            }
        }

        // 1b. Window whose title matches a currently playing SMTC session.
        for window in group {
            if smtc_sessions
                .iter()
                .any(|s| title_matches_smtc(&window.title, &s.title))
            {
                monitors.push(window.monitor);
                matched = true;
            }
        }

        if matched {
            continue;
        }

        // 1c. If all windows of this PID are on the same monitor, that monitor has it.
        let first = group[0].monitor;
        if group.iter().all(|w| w.monitor == first) {
            monitors.push(first);
            continue;
        }

        // 1d. Fallback when no SMTC/PiP disambiguates multi-monitor browser windows:
        // only hide on the monitor of the foreground window of this app.
        if let Some(fg) = group.iter().find(|w| w.is_foreground) {
            monitors.push(fg.monitor);
        }
    }

    // 2. Fallback for software-decoded videos via playing SMTC sessions.
    for session in smtc_sessions {
        let is_video_source = session.is_video || is_native_video_player(&session.app_id);
        if !is_video_source {
            continue;
        }
        let mut matched_title = false;
        for window in windows {
            if title_matches_smtc(&window.title, &session.title) {
                monitors.push(window.monitor);
                matched_title = true;
            }
        }
        if matched_title {
            continue;
        }
        // Match by native video player executable when title is empty/generic.
        for window in windows {
            if is_native_video_player(&window.exe)
                && (session.app_id.is_empty()
                    || window
                        .exe
                        .strip_suffix(".exe")
                        .is_some_and(|stem| session.app_id.contains(stem)))
            {
                monitors.push(window.monitor);
            }
        }
    }

    sort_rects(&mut monitors);
    monitors
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn parses_pid_from_pdh_gpu_engine_instance() {
        assert_eq!(
            parse_pid_from_instance(
                "pid_14820_luid_0x00000000_0x00012345_phys_0_eng_5_engtype_VideoDecode"
            ),
            Some(14820)
        );
        assert_eq!(parse_pid_from_instance("invalid"), None);
    }

    #[test]
    fn matches_nvidia_amd_and_intel_video_decode_engine_names() {
        assert!(is_video_decode_instance(
            "pid_100_luid_0x0_phys_0_eng_5_engtype_VideoDecode"
        ));
        assert!(is_video_decode_instance(
            "pid_100_luid_0x0_phys_0_eng_5_engtype_video decode 1"
        ));
        assert!(is_video_decode_instance(
            "pid_100_luid_0x0_phys_0_eng_5_engtype_video codec 0"
        ));
        assert!(!is_video_decode_instance(
            "pid_100_luid_0x0_phys_0_eng_5_engtype_video jpeg"
        ));
        assert!(!is_video_decode_instance(
            "pid_100_luid_0x0_phys_0_eng_5_engtype_VideoEncode"
        ));
        assert!(!is_video_decode_instance(
            "pid_100_luid_0x0_phys_0_eng_0_engtype_3d"
        ));
    }

    #[test]
    fn resolves_chromium_gpu_child_to_browser_pid_and_stops_at_explorer() {
        let mut procs = HashMap::new();
        procs.insert(100, (4, "explorer.exe".into()));
        procs.insert(200, (100, "chrome.exe".into()));
        procs.insert(300, (200, "chrome.exe".into()));

        let decode = HashSet::from([300]);
        let resolved = resolve_app_pids(&decode, &procs);
        assert!(resolved.contains(&300));
        assert!(resolved.contains(&200));
        assert!(!resolved.contains(&100));
    }

    #[test]
    fn multi_monitor_browser_hides_only_monitor_with_matching_video_tab() {
        let mon1 = rect(0, 0, 1920, 1080);
        let mon2 = rect(1920, 0, 3840, 1080);
        let windows = vec![
            VisibleWindow {
                hwnd: 1,
                pid: 200,
                exe: "chrome.exe".into(),
                title: "Inbox - Gmail - Google Chrome".into(),
                rect: rect(100, 100, 1600, 900),
                monitor: mon1,
                is_foreground: true,
            },
            VisibleWindow {
                hwnd: 2,
                pid: 200,
                exe: "chrome.exe".into(),
                title: "Lo-Fi Beats Live - YouTube - Google Chrome".into(),
                rect: rect(2000, 100, 3600, 900),
                monitor: mon2,
                is_foreground: false,
            },
        ];
        let decode_pids = HashSet::from([200]);
        let smtc = vec![SmtcSession {
            title: "Lo-Fi Beats Live".into(),
            app_id: "chrome.exe".into(),
            is_video: false, // Chromium quirk: YouTube often reports non-Video type
        }];

        assert_eq!(
            resolve_video_monitors(&windows, &decode_pids, &smtc),
            vec![mon2]
        );
    }

    #[test]
    fn pip_window_targets_only_its_own_monitor() {
        let mon1 = rect(0, 0, 1920, 1080);
        let mon2 = rect(1920, 0, 3840, 1080);
        let windows = vec![
            VisibleWindow {
                hwnd: 1,
                pid: 200,
                exe: "chrome.exe".into(),
                title: "Docs - Google Chrome".into(),
                rect: rect(100, 100, 1600, 900),
                monitor: mon1,
                is_foreground: true,
            },
            VisibleWindow {
                hwnd: 2,
                pid: 200,
                exe: "chrome.exe".into(),
                title: "Picture in picture".into(),
                rect: rect(3200, 700, 3800, 1040),
                monitor: mon2,
                is_foreground: false,
            },
        ];
        let decode_pids = HashSet::from([200]);
        assert_eq!(
            resolve_video_monitors(&windows, &decode_pids, &[]),
            vec![mon2]
        );
    }

    #[test]
    fn software_decoded_native_player_hides_only_its_monitor() {
        let mon1 = rect(0, 0, 1920, 1080);
        let mon2 = rect(1920, 0, 3840, 1080);
        let windows = vec![
            VisibleWindow {
                hwnd: 1,
                pid: 400,
                exe: "code.exe".into(),
                title: "Muelle - Visual Studio Code".into(),
                rect: rect(0, 0, 1920, 1040),
                monitor: mon1,
                is_foreground: true,
            },
            VisibleWindow {
                hwnd: 2,
                pid: 500,
                exe: "vlc.exe".into(),
                title: "Movie.mkv - VLC media player".into(),
                rect: rect(2000, 80, 3600, 980),
                monitor: mon2,
                is_foreground: false,
            },
        ];
        let smtc = vec![SmtcSession {
            title: "Movie.mkv".into(),
            app_id: "vlc.exe".into(),
            is_video: true,
        }];
        assert_eq!(
            resolve_video_monitors(&windows, &HashSet::new(), &smtc),
            vec![mon2]
        );
    }

    #[test]
    fn unfocused_fullscreen_window_hides_only_its_own_monitor() {
        let mon1 = rect(0, 0, 1920, 1080);
        let mon2 = rect(1920, 0, 3840, 1080);
        let windows = vec![
            VisibleWindow {
                hwnd: 1,
                pid: 400,
                exe: "antigravity.exe".into(),
                title: "Muelle".into(),
                rect: rect(0, 0, 1920, 1040),
                monitor: mon1,
                is_foreground: true,
            },
            VisibleWindow {
                hwnd: 2,
                pid: 500,
                exe: "msedge.exe".into(),
                title: "Movie - Microsoft Edge".into(),
                rect: mon2,
                monitor: mon2,
                is_foreground: false,
            },
        ];
        assert_eq!(
            resolve_video_monitors(&windows, &HashSet::new(), &[]),
            vec![mon2]
        );
    }

    #[test]
    fn debouncer_requires_sustained_signal_to_enter_and_exit() {
        let mon = rect(0, 0, 1920, 1080);
        let mut debouncer = MonitorDebouncer::new();

        // Single brief spike does not trigger hide.
        assert!(debouncer.update(&[mon]).is_empty());
        assert!(debouncer.update(&[]).is_empty());

        // Two consecutive polls activate hide.
        assert!(debouncer.update(&[mon]).is_empty());
        assert_eq!(debouncer.update(&[mon]), vec![mon]);

        // Single brief gap (buffering) keeps it hidden.
        assert_eq!(debouncer.update(&[]), vec![mon]);
        assert_eq!(debouncer.update(&[mon]), vec![mon]);

        // Two consecutive idle polls release hide.
        assert_eq!(debouncer.update(&[]), vec![mon]);
        assert!(debouncer.update(&[]).is_empty());
    }
}
