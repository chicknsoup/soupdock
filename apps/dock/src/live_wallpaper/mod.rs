//! Live Wallpaper controller (Zero-CPU DirectComposition Video + D3D11 HLSL Shader)
//! running on a dedicated background thread so rendering never blocks SoupDock's UI.

mod host;
mod monitor;
mod shader;
mod video;

use std::{
    cell::Cell,
    mem::size_of,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use muelle_config::{LiveWallpaperConfig, LiveWallpaperDisplays, LiveWallpaperMode};
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, HWND},
    System::{
        Threading::{CreateEventW, INFINITE, SetEvent},
        WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        },
    },
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        WindowsAndMessaging::{
            DispatchMessageW, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZESTART, MSG,
            MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, QS_ALLINPUT, TranslateMessage,
            WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
        },
    },
};

use self::{
    host::{DesktopHost, DisplayInfo, HostWindow, enumerate_displays, resolve_desktop_host},
    monitor::{PauseState, evaluate_pause_states},
    shader::{D3dDevice, ShaderEngine, ShaderParams, SwapChainSurface},
    video::VideoEngine,
};

enum Command {
    Configure(LiveWallpaperConfig),
    DisplayChanged,
    RefreshHost,
    Stop,
}

/// Lock-free shared telemetry fed from SoupDock's UI thread (WASAPI peak &
/// currently playing track's album-art accent color).
struct SharedTelemetry {
    /// `f32::to_bits` of the latest WASAPI audio peak (`0.0..=1.0`).
    audio_peak_bits: AtomicU32,
    /// Packed `0x01RRGGBB` when an accent color is present, `0` when absent.
    accent_packed: AtomicU32,
}

impl SharedTelemetry {
    fn new() -> Self {
        Self {
            audio_peak_bits: AtomicU32::new(0.0f32.to_bits()),
            accent_packed: AtomicU32::new(0),
        }
    }

    fn set_audio_peak(&self, peak: f32) {
        self.audio_peak_bits
            .store(peak.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    fn audio_peak(&self) -> f32 {
        f32::from_bits(self.audio_peak_bits.load(Ordering::Relaxed))
    }

    fn set_accent(&self, accent: Option<(u8, u8, u8)>) {
        let packed = match accent {
            Some((r, g, b)) => {
                0x0100_0000 | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
            }
            None => 0,
        };
        self.accent_packed.store(packed, Ordering::Relaxed);
    }

    fn accent(&self) -> Option<[f32; 3]> {
        let packed = self.accent_packed.load(Ordering::Relaxed);
        if (packed & 0x0100_0000) == 0 {
            return None;
        }
        let r = ((packed >> 16) & 0xFF) as f32 / 255.0;
        let g = ((packed >> 8) & 0xFF) as f32 / 255.0;
        let b = (packed & 0xFF) as f32 / 255.0;
        Some([r, g, b])
    }
}

/// Main handle held by SoupDock's `App`.
pub struct LiveWallpaper {
    tx: Sender<Command>,
    wake_event: isize,
    telemetry: Arc<SharedTelemetry>,
    thread: Option<JoinHandle<()>>,
    config: LiveWallpaperConfig,
}

impl LiveWallpaper {
    pub fn new(initial: LiveWallpaperConfig) -> Self {
        let (tx, rx) = mpsc::channel();
        // Auto-reset Win32 event to wake `MsgWaitForMultipleObjects` immediately
        // whenever a command is sent, while still pumping Win32 messages with 0ms lag.
        // SAFETY: Standard Win32 event creation; closed in `Drop` after thread join.
        let wake_event = unsafe {
            CreateEventW(None, false, false, None)
                .map(|h| h.0 as isize)
                .unwrap_or(0)
        };
        let telemetry = Arc::new(SharedTelemetry::new());
        let worker_telemetry = Arc::clone(&telemetry);
        let initial_clone = initial.clone();

        let thread = thread::Builder::new()
            .name("soupdock-live-wallpaper".into())
            .spawn(move || worker_main(initial_clone, rx, wake_event, worker_telemetry))
            .ok();

        Self {
            tx,
            wake_event,
            telemetry,
            thread,
            config: initial,
        }
    }

    fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
        if self.wake_event != 0 {
            // SAFETY: `wake_event` stays valid until `LiveWallpaper::drop` joins the worker.
            unsafe {
                let _ = SetEvent(HANDLE(self.wake_event as *mut _));
            }
        }
    }

    pub fn apply_config(&mut self, config: LiveWallpaperConfig) {
        if self.config == config {
            return;
        }
        self.config = config.clone();
        self.send(Command::Configure(config));
    }

    pub fn on_display_change(&self) {
        self.send(Command::DisplayChanged);
    }

    /// Re-verifies desktop host validity and Z-order (e.g. after wallpaper
    /// slideshow change, session unlock, Modern Standby wake, or Explorer restart).
    pub fn on_desktop_refresh(&self) {
        self.send(Command::RefreshHost);
    }

    pub fn set_audio_peak(&self, peak: f32) {
        self.telemetry.set_audio_peak(peak);
    }

    pub fn set_music_accent(&self, accent: Option<(u8, u8, u8)>) {
        self.telemetry.set_accent(accent);
    }
}

impl Drop for LiveWallpaper {
    fn drop(&mut self) {
        self.send(Command::Stop);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if self.wake_event != 0 {
            // SAFETY: Worker thread has exited; safe to close event handle.
            unsafe {
                let _ = CloseHandle(HANDLE(self.wake_event as *mut _));
            }
        }
    }
}

enum EngineRuntime {
    Shader {
        d3d: D3dDevice,
        shader: ShaderEngine,
        /// `(surface, pause_state, rendered_once)` per monitor.
        surfaces: Vec<(SwapChainSurface, PauseState, bool)>,
    },
    Video {
        video: VideoEngine,
        path: String,
    },
}

struct ActiveRuntime {
    desktop_host: DesktopHost,
    displays: Vec<DisplayInfo>,
    windows: Vec<HostWindow>,
    engine: EngineRuntime,
}

impl ActiveRuntime {
    fn build(config: &LiveWallpaperConfig) -> anyhow::Result<Self> {
        let desktop_host = resolve_desktop_host()?;
        let primary_only = config.displays == LiveWallpaperDisplays::Primary;
        let displays = enumerate_displays(primary_only);

        let mut windows = Vec::with_capacity(displays.len());
        for &disp in &displays {
            windows.push(HostWindow::create(desktop_host, disp)?);
        }

        let engine = match config.mode {
            LiveWallpaperMode::Shader => {
                let d3d = D3dDevice::new()?;
                let shader = ShaderEngine::new(&d3d.device, &d3d.context)?;
                let mut surfaces = Vec::with_capacity(displays.len());
                for (win, &disp) in windows.iter().zip(displays.iter()) {
                    let surface = d3d.create_swapchain(win.hwnd, disp.width(), disp.height())?;
                    surfaces.push((surface, PauseState::Active, false));
                }
                EngineRuntime::Shader {
                    d3d,
                    shader,
                    surfaces,
                }
            }
            LiveWallpaperMode::Video => {
                let path = config
                    .video_path
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("no video path configured"))?;
                if !Path::new(path).exists() {
                    anyhow::bail!("video file not found: {path}");
                }
                let video =
                    VideoEngine::new(&windows, &displays, path, config.mute, config.volume)?;
                EngineRuntime::Video {
                    video,
                    path: path.to_owned(),
                }
            }
            LiveWallpaperMode::Off => anyhow::bail!("cannot build runtime when mode is Off"),
        };

        Ok(Self {
            desktop_host,
            displays,
            windows,
            engine,
        })
    }

    fn enforce_z_order(&self) -> bool {
        self.windows
            .iter()
            .all(|win| win.enforce_z_order(self.desktop_host, &self.windows))
    }
}

fn worker_main(
    mut config: LiveWallpaperConfig,
    rx: Receiver<Command>,
    wake_event: isize,
    telemetry: Arc<SharedTelemetry>,
) {
    // Initialize STA COM + WinRT DispatcherQueue for DirectComposition (`Compositor`).
    // SAFETY: Runs once on this dedicated background thread.
    let _dispatcher = unsafe {
        CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_STA,
        })
        .ok()
    };

    let _minimize_hook = WinEventGuard::install();

    let mut runtime: Option<ActiveRuntime> = None;
    let mut needs_rebuild = config.is_active();
    let mut shader_time: f64 = 0.0;
    // Moon orbital progress `[0.0, 1.0)` across the entire multi-monitor span.
    // Starts at 22% so the moon is immediately visible in the upper sky on launch,
    // then drifts very slowly (~60 minutes per full multi-monitor crossing).
    let mut moon_progress: f64 = 0.22;
    let mut smoothed_audio: f32 = 0.0;
    let mut last_tick = Instant::now();
    let mut last_pause_scan = Instant::now() - Duration::from_secs(10);
    let mut last_z_check = Instant::now();

    loop {
        let mut should_stop = false;

        if !config.is_active() && runtime.is_none() {
            wait_for_event_or_msg(wake_event, INFINITE);
            pump_messages();
        }
        loop {
            match rx.try_recv() {
                Ok(cmd) => {
                    handle_cmd(
                        cmd,
                        &mut config,
                        &mut runtime,
                        &mut needs_rebuild,
                        &mut should_stop,
                    );
                    if should_stop {
                        break;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    should_stop = true;
                    break;
                }
            }
        }
        if should_stop {
            break;
        }

        pump_messages();

        if !config.is_active() {
            runtime = None;
            needs_rebuild = false;
            continue;
        }

        if needs_rebuild {
            // In Video mode, release the previous Media Foundation / DirectComposition
            // pipeline before creating a new one; in Shader mode, keep the old HostWindow
            // alive until the replacement has presented its first frame so the static
            // Windows wallpaper never flashes during a rebuild.
            if config.mode != LiveWallpaperMode::Shader {
                runtime = None;
            }
            match ActiveRuntime::build(&config) {
                Ok(mut rt) => {
                    if let EngineRuntime::Shader {
                        d3d,
                        shader,
                        surfaces,
                    } = &mut rt.engine
                    {
                        let (accent_rgb, has_accent) = if config.sync_music_accent {
                            telemetry
                                .accent()
                                .map_or(([0.0, 0.0, 0.0], 0.0), |rgb| (rgb, 1.0))
                        } else {
                            ([0.0, 0.0, 0.0], 0.0)
                        };
                        let ref_height = rt
                            .displays
                            .iter()
                            .find(|d| d.is_primary)
                            .or_else(|| rt.displays.first())
                            .map_or(1080.0, |d| d.height() as f32)
                            .max(1.0);
                        let moon_pos =
                            compute_moon_world_pos(&rt.displays, ref_height, moon_progress);
                        let moon_phase = current_lunar_phase();
                        for (idx, (surface, _, rendered)) in surfaces.iter_mut().enumerate() {
                            let (monitor_offset, display_index) =
                                rt.displays
                                    .get(idx)
                                    .map_or(([0.0, 0.0], idx as f32), |disp| {
                                        let cx = f64::from(disp.rect.left + disp.rect.right) * 0.5;
                                        let cy = f64::from(disp.rect.top + disp.rect.bottom) * 0.5;
                                        (
                                            [(cx as f32) / ref_height, (cy as f32) / ref_height],
                                            if disp.is_primary {
                                                0.0
                                            } else {
                                                (idx + 1) as f32
                                            },
                                        )
                                    });
                            let params = ShaderParams {
                                resolution: [surface.width as f32, surface.height as f32],
                                time: shader_time as f32,
                                audio_peak: smoothed_audio,
                                accent_rgb,
                                has_accent,
                                monitor_offset,
                                display_index,
                                _pad: 0.0,
                                moon_pos,
                                moon_phase,
                                _pad2: 0.0,
                            };
                            if shader
                                .render(&d3d.context, surface, config.shader_preset, params)
                                .is_ok()
                            {
                                *rendered = true;
                            }
                        }
                    }
                    if let Some(mut old_rt) = runtime.take() {
                        for win in &mut old_rt.windows {
                            win.suppress_drop_repaint();
                        }
                    }
                    runtime = Some(rt);
                    needs_rebuild = false;
                    last_pause_scan = Instant::now() - Duration::from_secs(10);
                    last_z_check = Instant::now();
                }
                Err(err) => {
                    runtime = None;
                    eprintln!("soupdock: live wallpaper init failed: {err:#}");
                    wait_for_event_or_msg(wake_event, 1000);
                    pump_messages();
                    continue;
                }
            }
        }

        let Some(rt) = runtime.as_mut() else {
            wait_for_event_or_msg(wake_event, 500);
            pump_messages();
            continue;
        };

        let now = Instant::now();
        let raw_dt = (now - last_tick).as_secs_f64().clamp(0.0, 5.0);
        let dt = (raw_dt as f32).clamp(0.0, 0.1);
        last_tick = now;

        // Re-evaluate per-monitor pause state on WinEvent wake (minimize/foreground)
        // or every 250ms so minimizing a maximized window immediately pre-renders
        // the up-to-date desktop before the DWM minimize animation reveals it.
        let pause_interval = Duration::from_millis(250);
        let force_scan = take_force_pause_scan();
        if force_scan || now.duration_since(last_pause_scan) >= pause_interval {
            last_pause_scan = now;
            let ignore_hwnd = active_minimizing_hwnd(now);
            let states = evaluate_pause_states(&rt.displays, &config, ignore_hwnd);
            match &mut rt.engine {
                EngineRuntime::Shader { surfaces, .. } => {
                    for (idx, (_, state, _)) in surfaces.iter_mut().enumerate() {
                        *state = states.get(idx).copied().unwrap_or(PauseState::Active);
                    }
                }
                EngineRuntime::Video { video, .. } => {
                    let paused: Vec<bool> = states.iter().map(|s| s.is_paused()).collect();
                    video.apply_pause_states(&paused);
                }
            }
        }

        // Periodically verify host health & Z-order right below SHELLDLL_DefView
        // (read-only unless drifted; triggers rebuild if Explorer recreated host).
        // In active Shader mode we check every frame (a few microseconds) so Explorer
        // raising WorkerW is corrected within a single frame instead of flashing.
        let z_interval = match &rt.engine {
            EngineRuntime::Shader { surfaces, .. }
                if surfaces
                    .iter()
                    .any(|(_, state, _)| *state == PauseState::Active) =>
            {
                Duration::ZERO
            }
            _ => Duration::from_millis(150),
        };
        if now.duration_since(last_z_check) >= z_interval {
            last_z_check = now;
            if !rt.enforce_z_order() {
                needs_rebuild = true;
                continue;
            }
        }

        match &mut rt.engine {
            EngineRuntime::Video { .. } => {
                // DirectComposition + GPU Video Decode handles all rendering at ~0% CPU.
                // Wait alertably for Win32 messages OR commands so our HWND queue never
                // stalls (preventing the Windows busy/loading cursor on the desktop).
                wait_for_event_or_msg(wake_event, 250);
                pump_messages();
            }
            EngineRuntime::Shader {
                d3d,
                shader,
                surfaces,
            } => {
                let any_active = surfaces
                    .iter()
                    .any(|(_, state, _)| *state == PauseState::Active);
                let any_occluded = surfaces
                    .iter()
                    .any(|(_, state, _)| *state == PauseState::Occluded);
                let any_unrendered = surfaces.iter().any(|(_, _, rendered)| !*rendered);

                // Keep the Moon (and scene time) advancing in memory while occluded
                // by maximized windows without rendering low-FPS frames behind the dock.
                // When the user minimizes the foreground window, `EVENT_SYSTEM_MINIMIZESTART`
                // wakes us immediately and pre-renders the current frame at full FPS.
                if any_active || any_occluded {
                    let speed = f64::from(config.shader_speed) / 100.0;
                    let step = if any_active { f64::from(dt) } else { raw_dt };
                    // Accumulate in f64 and wrap every 2 hours so `u_time` keeps
                    // sub-millisecond f32 precision across multi-day uptimes.
                    shader_time = (shader_time + step * speed) % 7200.0;
                    moon_progress = (moon_progress + raw_dt * speed / MOON_CROSSING_SECS) % 1.0;
                }

                if any_active || any_unrendered {
                    let target_audio = if config.audio_reactive {
                        telemetry.audio_peak().powf(0.75)
                    } else {
                        0.0
                    };
                    let alpha = if target_audio > smoothed_audio {
                        0.45
                    } else {
                        0.14
                    };
                    smoothed_audio += (target_audio - smoothed_audio) * alpha;

                    let (accent_rgb, has_accent) = if config.sync_music_accent {
                        telemetry
                            .accent()
                            .map_or(([0.0, 0.0, 0.0], 0.0), |rgb| (rgb, 1.0))
                    } else {
                        ([0.0, 0.0, 0.0], 0.0)
                    };

                    let ref_height = rt
                        .displays
                        .iter()
                        .find(|d| d.is_primary)
                        .or_else(|| rt.displays.first())
                        .map_or(1080.0, |d| d.height() as f32)
                        .max(1.0);
                    let moon_pos = compute_moon_world_pos(&rt.displays, ref_height, moon_progress);
                    let moon_phase = current_lunar_phase();

                    let mut render_failed = false;
                    for (idx, (surface, pause_state, rendered)) in surfaces.iter_mut().enumerate() {
                        if *pause_state != PauseState::Active && *rendered {
                            continue;
                        }
                        let (monitor_offset, display_index) =
                            rt.displays
                                .get(idx)
                                .map_or(([0.0, 0.0], idx as f32), |disp| {
                                    let cx = f64::from(disp.rect.left + disp.rect.right) * 0.5;
                                    let cy = f64::from(disp.rect.top + disp.rect.bottom) * 0.5;
                                    (
                                        [(cx as f32) / ref_height, (cy as f32) / ref_height],
                                        if disp.is_primary {
                                            0.0
                                        } else {
                                            (idx + 1) as f32
                                        },
                                    )
                                });
                        let params = ShaderParams {
                            resolution: [surface.width as f32, surface.height as f32],
                            time: shader_time as f32,
                            audio_peak: smoothed_audio,
                            accent_rgb,
                            has_accent,
                            monitor_offset,
                            display_index,
                            _pad: 0.0,
                            moon_pos,
                            moon_phase,
                            _pad2: 0.0,
                        };
                        match shader.render(&d3d.context, surface, config.shader_preset, params) {
                            Ok(()) => *rendered = true,
                            Err(err) => {
                                eprintln!(
                                    "soupdock: live wallpaper shader render failed; rebuilding: {err:#}"
                                );
                                render_failed = true;
                                break;
                            }
                        }
                    }
                    if render_failed {
                        needs_rebuild = true;
                        wait_for_event_or_msg(wake_event, 500);
                        pump_messages();
                        continue;
                    }
                }

                let frame_budget = if any_active {
                    Duration::from_secs_f64(1.0 / f64::from(config.fps_cap.clamp(15, 60)))
                } else {
                    pause_interval
                        .saturating_sub(now.duration_since(last_pause_scan))
                        .max(Duration::from_millis(50))
                };
                let elapsed = Instant::now().saturating_duration_since(now);
                if let Some(remaining) = frame_budget.checked_sub(elapsed) {
                    let ms = remaining.as_millis().min(u128::from(u32::MAX)) as u32;
                    if ms > 0 {
                        wait_for_event_or_msg(wake_event, ms);
                        pump_messages();
                    }
                }
            }
        }
    }

    drop(runtime);
}

thread_local! {
    static FORCE_PAUSE_SCAN: Cell<bool> = const { Cell::new(false) };
    static MINIMIZING_HWND: Cell<(isize, Option<Instant>)> = const { Cell::new((0, None)) };
}

fn take_force_pause_scan() -> bool {
    FORCE_PAUSE_SCAN.with(|flag| flag.replace(false))
}

fn active_minimizing_hwnd(now: Instant) -> isize {
    MINIMIZING_HWND.with(|slot| {
        let (hwnd, since) = slot.get();
        if let Some(t) = since
            && now.duration_since(t) < Duration::from_millis(600)
        {
            return hwnd;
        }
        if hwnd != 0 {
            slot.set((0, None));
        }
        0
    })
}

struct WinEventGuard {
    minimize: HWINEVENTHOOK,
    foreground: HWINEVENTHOOK,
}

impl WinEventGuard {
    fn install() -> Self {
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        // SAFETY: Out-of-context WinEvent hooks dispatched on this worker's own
        // message loop and unhooked on `Drop` before the thread exits.
        unsafe {
            let minimize = SetWinEventHook(
                EVENT_SYSTEM_MINIMIZESTART,
                EVENT_SYSTEM_MINIMIZESTART,
                None,
                Some(win_event_proc),
                0,
                0,
                flags,
            );
            let foreground = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(win_event_proc),
                0,
                0,
                flags,
            );
            Self {
                minimize,
                foreground,
            }
        }
    }
}

impl Drop for WinEventGuard {
    fn drop(&mut self) {
        // SAFETY: Balancing hooks installed on this thread.
        unsafe {
            if !self.minimize.is_invalid() {
                let _ = UnhookWinEvent(self.minimize);
            }
            if !self.foreground.is_invalid() {
                let _ = UnhookWinEvent(self.foreground);
            }
        }
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if event == EVENT_SYSTEM_MINIMIZESTART && !hwnd.0.is_null() {
        MINIMIZING_HWND.with(|slot| slot.set((hwnd.0 as isize, Some(Instant::now()))));
    }
    FORCE_PAUSE_SCAN.with(|flag| flag.set(true));
}

fn wait_for_event_or_msg(wake_event: isize, timeout_ms: u32) {
    // SAFETY: Standard Win32 alertable wait on our own event handle + thread message queue.
    unsafe {
        if wake_event != 0 {
            let handles = [HANDLE(wake_event as *mut _)];
            let _ = MsgWaitForMultipleObjects(Some(&handles), false, timeout_ms, QS_ALLINPUT);
        } else {
            let _ = MsgWaitForMultipleObjects(None, false, timeout_ms, QS_ALLINPUT);
        }
    }
}

fn handle_cmd(
    cmd: Command,
    config: &mut LiveWallpaperConfig,
    runtime: &mut Option<ActiveRuntime>,
    needs_rebuild: &mut bool,
    should_stop: &mut bool,
) {
    match cmd {
        Command::Stop => *should_stop = true,
        Command::DisplayChanged => {
            if config.is_active() {
                let primary_only = config.displays == LiveWallpaperDisplays::Primary;
                let current = enumerate_displays(primary_only);
                let unchanged = runtime.as_ref().is_some_and(|rt| rt.displays == current);
                if !unchanged {
                    *needs_rebuild = true;
                }
            }
        }
        Command::RefreshHost => {
            if config.is_active() {
                match runtime.as_ref() {
                    Some(rt) => {
                        if !rt.enforce_z_order() {
                            *needs_rebuild = true;
                        }
                    }
                    None => *needs_rebuild = true,
                }
            }
        }
        Command::Configure(next) => {
            let mode_changed = config.mode != next.mode;
            let displays_changed = config.displays != next.displays;
            let was_active = config.is_active();
            *config = next;
            if !config.is_active() {
                *runtime = None;
                *needs_rebuild = false;
            } else if !was_active || mode_changed || displays_changed || runtime.is_none() {
                *needs_rebuild = true;
            } else if let Some(rt) = runtime.as_mut()
                && let EngineRuntime::Video { video, path } = &mut rt.engine
            {
                if config.video_path.as_deref() != Some(path.as_str()) {
                    *needs_rebuild = true;
                } else {
                    video.set_audio(config.mute, config.volume);
                }
            }
        }
    }
}

fn pump_messages() {
    let mut msg = MSG::default();
    // SAFETY: Standard non-blocking thread message pump.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Duration (in seconds at 100% shader speed) for the Moon to drift across the
/// entire multi-monitor panoramic span (~60 minutes).
const MOON_CROSSING_SECS: f64 = 3600.0;

/// Astronomical New Moon (Sóc) reference epoch: 2000-01-06 18:14:00 UTC.
const NEW_MOON_EPOCH_UNIX: f64 = 947_182_440.0;

/// Mean synodic lunar month in seconds (29.530588853 days), matching the
/// East Asian / Vietnamese Lunar Calendar cycle.
const SYNODIC_MONTH_SECS: f64 = 29.530_588_853 * 86_400.0;

/// Returns the current synodic lunar phase in `[0.0, 1.0)`:
/// `0.0` = New Moon (Mùng 1 / Sóc), `0.25` = First Quarter, `0.5` = Full Moon (Rằm 15),
/// `0.75` = Last Quarter.
fn compute_lunar_phase(unix_secs: f64) -> f32 {
    let cycles = (unix_secs - NEW_MOON_EPOCH_UNIX) / SYNODIC_MONTH_SECS;
    cycles.rem_euclid(1.0) as f32
}

fn current_lunar_phase() -> f32 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    compute_lunar_phase(secs)
}

/// Computes the single panoramic world-space position (`pw`) of the Moon across
/// all active displays for a normalized traversal `progress` in `[0.0, 1.0)`.
fn compute_moon_world_pos(displays: &[DisplayInfo], ref_height: f32, progress: f64) -> [f32; 2] {
    if displays.is_empty() {
        return [0.0, -0.25];
    }

    let ref_h = ref_height.max(1.0);
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;

    for disp in displays {
        let cx = (f64::from(disp.rect.left + disp.rect.right) * 0.5) as f32 / ref_h;
        let cy = (f64::from(disp.rect.top + disp.rect.bottom) * 0.5) as f32 / ref_h;
        let half_w = (disp.width() as f32 / disp.height().max(1) as f32) * 0.5;
        min_x = min_x.min(cx - half_w);
        max_x = max_x.max(cx + half_w);
        min_y = min_y.min(cy - 0.5);
        max_y = max_y.max(cy + 0.5);
    }

    // Margin larger than moon radius + halo so it enters and exits smoothly off-screen.
    let margin = 0.26;
    let u = progress.rem_euclid(1.0) as f32;
    let x = (min_x - margin) + ((max_x + margin) - (min_x - margin)) * u;

    // Gentle celestial arc in the upper sky (in HLSL, smaller y is higher on screen).
    let sky_h = (max_y - min_y).clamp(0.5, 1.5);
    let y_edge = min_y + sky_h * 0.34;
    let y_peak = min_y + sky_h * 0.16;
    let arc = 4.0 * u * (1.0 - u);
    let y = y_edge - (y_edge - y_peak) * arc;

    [x, y]
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::RECT;

    #[test]
    fn lunar_phase_matches_known_new_and_full_moons() {
        // Reference New Moon: 2000-01-06 18:14:00 UTC
        assert!(compute_lunar_phase(NEW_MOON_EPOCH_UNIX) < 0.001);
        // Half synodic month later -> Full Moon (~0.5)
        let full = compute_lunar_phase(NEW_MOON_EPOCH_UNIX + SYNODIC_MONTH_SECS * 0.5);
        assert!((full - 0.5).abs() < 0.001);
        // Known New Moon: 2024-02-09 22:59:00 UTC (Tết Giáp Thìn / Mùng 1)
        let tet_2024 = compute_lunar_phase(1_707_519_540.0);
        assert!(tet_2024 < 0.02 || tet_2024 > 0.98, "got {tet_2024}");
    }

    #[test]
    fn moon_world_pos_spans_multiple_monitors_smoothly() {
        let displays = [
            DisplayInfo {
                hmonitor: 1,
                rect: RECT {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                },
                is_primary: true,
            },
            DisplayInfo {
                hmonitor: 2,
                rect: RECT {
                    left: 1920,
                    top: 0,
                    right: 3840,
                    bottom: 1080,
                },
                is_primary: false,
            },
        ];
        let start = compute_moon_world_pos(&displays, 1080.0, 0.0);
        let mid = compute_moon_world_pos(&displays, 1080.0, 0.5);
        let end = compute_moon_world_pos(&displays, 1080.0, 0.999);

        // Enters off-screen left, crosses seam (~1.7778) at mid, exits off-screen right (~3.5556)
        assert!(start[0] < 0.0);
        assert!((mid[0] - 1920.0 / 1080.0).abs() < 0.02);
        assert!(end[0] > 3840.0 / 1080.0);
        // Higher in the sky at zenith than at edges
        assert!(mid[1] < start[1]);
        assert!(mid[1] < end[1]);
    }
}
