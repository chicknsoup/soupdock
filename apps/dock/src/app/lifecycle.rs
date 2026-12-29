//! Startup, shutdown, taskbar takeover, updates and the message loop.

use std::{collections::HashMap, env, sync::atomic::Ordering, thread, time::Instant};

use anyhow::Result;
use muelle_core::{attention::Attention, spring::Spring};
use muelle_shell::{
    appbar::AppBar,
    power,
    recycle_bin::BinWatch,
    status,
    system::downloads_folder,
    taskbar,
    tracker::{self, WindowTracker},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DwmFlush, DwmSetWindowAttribute},
        System::{
            Console::{CTRL_C_EVENT, SetConsoleCtrlHandler},
            LibraryLoader::GetModuleHandleW,
            Ole::{IDropTarget, OleInitialize, OleUninitialize, RegisterDragDrop, RevokeDragDrop},
            RemoteDesktop::{
                NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
                WTSUnRegisterSessionNotification,
            },
            WinRT::Composition::ICompositorDesktopInterop,
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_MENU, VK_TAB},
            WindowsAndMessaging::{
                CreateWindowExW, DispatchMessageW, EVENT_OBJECT_CLOAKED,
                EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND,
                FindWindowW, GetMessageW, GetWindowThreadProcessId, IDC_ARROW, KillTimer,
                LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostMessageW, RegisterClassW,
                RegisterShellHookWindow, RegisterWindowMessageW, SetTimer, TranslateMessage,
                WINDOW_EX_STYLE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_CLOSE, WM_QUIT,
                WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
            },
        },
    },
    core::{BOOL, Interface, w},
};

use crate::{assets::Visuals, drop::DropTarget, gfx::Gfx, strings, thumbnails::Thumbnails};

use super::{
    APP, APPBAR_CALLBACK, ASSETS_READY, App, BIN_CHANGED, CLOAK_HOOK, CONFIG_CHANGED, DROP_WINDOW,
    FOREGROUND_HOOK, HOVER_OMEGA, LAST_FRONT, LAUNCH_BOUNCE_LIMIT, LOCATION_HOOK,
    LOCATION_HOOK_THREAD, MAIN_WINDOW, MAX_SNAPSHOTS, MINIMIZE_HOOK, MOVESIZE_HOOK, Outside,
    PINS_CHANGED, PREPARE_MINIMIZE, PreviewOrder, SHELL_HOOK, SYNC_DELAY_MS, SYNC_TIMER,
    TASKBAR_CREATED, TASKBAR_DELAY_MS, TASKBAR_MAX_ATTEMPTS, TASKBAR_PREFS_CHANGED, TASKBAR_TAKEN,
    TASKBAR_TIMER, UPDATE_AFTER_START, UPDATE_EVERY, UPDATE_RETRY, UPDATE_TIMER, WINDOW_CLASS,
    events::{on_win_event, wndproc},
    feedback::query_bin_in_background,
    millis,
    preferences::{load_config, roster_from, save_settings},
    with_app, with_app_then,
};

pub fn request_quit() {
    // SAFETY: Searches for the window and posts a message with no associated data.
    unsafe {
        if let Ok(hwnd) = FindWindowW(WINDOW_CLASS, None) {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

pub(super) unsafe extern "system" fn on_console_ctrl(event: u32) -> BOOL {
    let hwnd = MAIN_WINDOW.load(Ordering::Relaxed);
    if event == CTRL_C_EVENT && hwnd != 0 {
        // SAFETY: Only a message is sent; if the window no longer exists, the call has no effect.
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        return true.into();
    }
    false.into()
}

pub(super) fn main_window() -> HWND {
    HWND(MAIN_WINDOW.load(Ordering::Relaxed) as *mut _)
}

/// Scopes `EVENT_OBJECT_LOCATIONCHANGE` to the thread owning `hwnd` so the
/// kernel filters out cursor/caret/child-window noise from every other thread.
pub(super) fn rebind_location_hook(hwnd: HWND) {
    let thread_id = if hwnd.0.is_null() {
        0
    } else {
        // SAFETY: Read-only thread query for a window handle.
        unsafe { GetWindowThreadProcessId(hwnd, None) }
    };
    let prev_thread = LOCATION_HOOK_THREAD.load(Ordering::Relaxed);
    let prev_hook = LOCATION_HOOK.load(Ordering::Relaxed);
    if thread_id == prev_thread && (thread_id == 0 || prev_hook != 0) {
        return;
    }
    if prev_hook != 0 {
        // SAFETY: Unhooking a handle created on this same UI thread.
        unsafe {
            let _ = UnhookWinEvent(HWINEVENTHOOK(prev_hook as *mut _));
        }
        LOCATION_HOOK.store(0, Ordering::Relaxed);
    }
    if thread_id == 0 {
        LOCATION_HOOK_THREAD.store(0, Ordering::Relaxed);
        return;
    }
    // SAFETY: Out-of-context hook delivered on this UI thread's message loop.
    let hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_LOCATIONCHANGE,
            None,
            Some(on_win_event),
            0,
            thread_id,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    LOCATION_HOOK.store(hook.0 as isize, Ordering::Relaxed);
    LOCATION_HOOK_THREAD.store(
        if hook.0.is_null() { 0 } else { thread_id },
        Ordering::Relaxed,
    );
}

/// `true` if the dock already lists the window `hwnd`.
pub(super) fn is_tracked(hwnd: isize) -> bool {
    APP.with(|cell| {
        cell.try_borrow().is_ok_and(|app| {
            app.as_ref()
                .is_some_and(|app| app.windows.iter().any(|window| window.hwnd == hwnd))
        })
    })
}

pub(super) fn is_animating() -> bool {
    APP.with_borrow(|app| app.as_ref().is_some_and(App::is_animating))
}

/// Main loop. Sleeps while idle (0% CPU) and advances one frame per display
/// refresh while an animation is running.
///
/// Outside animations, the thread uses EcoQoS because remaining work (window
/// tracking and recomposition) is not time-sensitive.
pub(super) fn message_loop() {
    let mut msg = MSG::default();
    let mut was_animating = None;
    unsafe {
        loop {
            let animating = is_animating();
            if was_animating != Some(animating) {
                power::set_thread_efficiency(!animating);
                if was_animating == Some(true) {
                    with_app("recorte de memoria", |app| {
                        app.schedule_trim();
                        Ok(())
                    });
                }
                was_animating = Some(animating);
            }
            if animating {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        return;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                with_app_then("animación", App::tick);
                // Wait for the next refresh to pace animation without timers.
                let _ = DwmFlush();
            } else {
                let status = GetMessageW(&mut msg, None, 0, 0);
                if status.0 <= 0 {
                    if status.0 < 0 {
                        eprintln!("muelle: error al leer la cola de mensajes de Windows");
                    }
                    return;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

pub fn run() -> Result<()> {
    let startup = Instant::now();
    muelle_shell::log::line(concat!("inicio, versión ", env!("CARGO_PKG_VERSION")));
    let gfx = Gfx::new()?.with_error_handler(crate::recovery::graphics_error);
    // SAFETY: The thread is already a single-threaded COM apartment (see
    // `main`); OLE adds drag and drop on top of it and is released at the end.
    unsafe { OleInitialize(None)? };

    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WINDOW_CLASS;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class,
            ..Default::default()
        });

        let base = WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let create = |extra: WINDOW_EX_STYLE| {
            CreateWindowExW(
                base | extra,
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
            )
        };
        let visual = create(WS_EX_LAYERED | WS_EX_TRANSPARENT)?;
        let input = create(WINDOW_EX_STYLE::default())?;

        // Without this, the system backdrop brush appears black. Windows 10
        // does not know the attribute; the dock then draws solid glass
        // (`system::transparency_enabled`), so the error is not fatal.
        let enable = BOOL::from(true);
        let _ = DwmSetWindowAttribute(
            visual,
            DWMWA_USE_HOSTBACKDROPBRUSH,
            (&raw const enable).cast(),
            size_of::<BOOL>() as u32,
        );

        let target = gfx
            .compositor
            .cast::<ICompositorDesktopInterop>()?
            .CreateDesktopWindowTarget(visual, true)?;

        muelle_config::migrate_legacy_folder();
        let config = load_config();
        strings::set_language(config.language);
        crate::appearance::set(config.appearance);
        crate::appearance::set_menu_bar(config.menu_bar_appearance);
        let roster = roster_from(&config);
        let auto_hide = config.auto_hide;
        let slide_omega = config.dock_auto_hide_speed.omega();
        let mut app = App {
            visual,
            input,
            gfx,
            target,
            appbar: AppBar::register(visual, APPBAR_CALLBACK),
            taskbar_worker: None,
            taskbar_retry: false,
            taskbar_attempts: 0,
            fullscreen: false,
            smart_hidden: false,
            video_hidden: false,
            video_screens: Vec::new(),
            video_watch: config
                .hide_on_video
                .then(|| crate::video::Watch::start(input, super::VIDEO_CHANGED)),
            moving_since: None,
            roster,
            tracker: WindowTracker::default(),
            windows: Vec::new(),
            preview_order: PreviewOrder::default(),
            last_rects: HashMap::new(),
            entries: Vec::new(),
            icons: Visuals::new(visual, ASSETS_READY)?,
            icon_redraw_at: HashMap::new(),
            downloads: downloads_folder(),
            bin_full: false,
            _bin_watch: BinWatch::register(input, BIN_CHANGED),
            _saver_watch: power::SaverWatch::new(input.0 as isize),
            pin_watch: muelle_shell::pins::watch(visual.0 as isize, PINS_CHANGED),
            badge_watch: status::watch_taskbar_settings(visual.0 as isize, TASKBAR_PREFS_CHANGED),
            attention: Attention::default(),
            attention_enabled: status::taskbar_badges_enabled(),
            app_badges: None,
            badge_counts: HashMap::new(),
            assets: HashMap::new(),
            assets_for: None,
            placeholder: None,
            remove_label: None,
            config,
            slide: Spring::at(if auto_hide { 1.0 } else { 0.0 }, slide_omega),
            press: None,
            drag: None,
            incoming: Vec::new(),
            incoming_pin: None,
            drag_over: false,
            spring: None,
            spring_opened_group: false,
            switching: false,
            switch_started: Instant::now(),
            switch_ended: None,
            launched: Instant::now(),
            update_tried: None,
            follow: None,
            pointed: false,
            pending_drop: None,
            bounces: HashMap::new(),
            minimized: Vec::new(),
            thumbnails: Thumbnails::new(visual),
            flights: Vec::new(),
            snapshots: Vec::new(),
            menubar: None,
            edge_watch: None,
            dock_display: None,
            names: HashMap::new(),
            calmed: Vec::new(),
            started: false,
            stage: None,
            hovering: false,
            hovered: None,
            preview_candidate: None,
            preview: None,
            group_view: None,
            control_center: None,
            tray_host: None,
            tray_menu: None,
            pinned_tray_lingering: None,
            pinned_tray_cache: None,
            calendar: None,
            start_menu: None,
            start_menu_catalog: Vec::new(),
            start_menu_win_pinned: Vec::new(),
            start_menu_catalog_loading: false,
            secondary_docks: Vec::new(),
            widgets: None,
            live_wallpaper: None,
            clipboard_manager: None,
            clipboard_popup: None,
            win_d_hook: 0,
            win_d_batch: Vec::new(),
            win_d_restore_order: Vec::new(),
            group_was_open: None,
            ghost: None,
            menu_open: false,
            mascot: None,
            companion: super::companion::State::default(),
            weather: super::weather::State::default(),
            // Initial registration notifications establish the baseline after
            // the queue starts, without playing a startup charging/saver act.
            power_seen: None,
            charging_shown: None,
            moments: crate::moments::Moments::default(),
            welcome_tries: 0,
            cursor: 0.0,
            amount: Spring::at(0.0, HOVER_OMEGA),
            last_frame: Instant::now(),
        };
        let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        let _ = CONFIG_CHANGED.set(RegisterWindowMessageW(
            muelle_shell::dock_link::CONFIG_CHANGED,
        ));
        let prepare_msg = RegisterWindowMessageW(muelle_shell::dock_link::PREPARE_MINIMIZE);
        let _ = PREPARE_MINIMIZE.set(prepare_msg);
        if prepare_msg != 0 {
            // Allow external hooks (e.g. Windhawk) from any integrity level to
            // notify either dock window synchronously right before a minimize.
            for target in [visual, input] {
                let _ = windows::Win32::UI::WindowsAndMessaging::ChangeWindowMessageFilterEx(
                    target,
                    prepare_msg,
                    windows::Win32::UI::WindowsAndMessaging::MSGFLT_ALLOW,
                    None,
                );
            }
        }
        MAIN_WINDOW.store(visual.0 as isize, Ordering::Relaxed);
        // The dock inherits the "ignore Ctrl+C" attribute from its parent
        // (some tools enable it), so clear it to ensure Ctrl+C is handled.
        let _ = SetConsoleCtrlHandler(None, false);
        let _ = SetConsoleCtrlHandler(Some(on_console_ctrl), true);

        // Apps uninstalled while Muelle was closed leave the dock.
        if app.prune_missing_apps() {
            save_settings(&app.roster, &app.config);
        }
        // Pins and unpins made on the Windows taskbar while Muelle was closed.
        if let Err(error) = app.sync_taskbar_pins() {
            eprintln!("muelle: apps fijadas de la barra de Windows: {error:#}");
        }
        app.sync()?;
        // `sync` recomposes only when the list changes; run it unconditionally at startup.
        if app.stage.is_none() {
            app.refresh()?;
        }
        // After the dock: creating the bar and reserving its strip take
        // 60-130 ms, which the dock no longer waits for.
        app.apply_menu_bar_setting();
        app.sync_tray_host();
        // Otherwise the bar shows no app name until the user switches windows.
        if let Err(error) = app.update_menu_bar_app() {
            eprintln!("muelle: barra superior: {error:#}");
        }
        match crate::widgets::WidgetHost::new(
            &app.gfx,
            input,
            super::WIDGET_HOTKEY_ID,
            super::WIDGET_MEDIA_CHANGED,
            app.config.widgets.clone(),
        ) {
            Ok(host) => {
                app.widgets = Some(host);
                app.sync_widget_timer();
            }
            Err(error) => eprintln!("muelle: widgets: {error:#}"),
        }
        app.live_wallpaper = Some(crate::live_wallpaper::LiveWallpaper::new(
            app.config.live_wallpaper.clone(),
        ));
        app.sync_win_d_hook();
        app.sync_title_bar_hook();
        app.sync_clipboard_service();

        // The shell notifies this window when a window is created, closed,
        // activated, or requests attention.
        let _ = SHELL_HOOK.set(RegisterWindowMessageW(w!("SHELLHOOK")));
        RegisterShellHookWindow(input).ok()?;
        // Delivered through this thread's message loop; no code runs in other processes.
        let minimize_hook = SetWinEventHook(
            EVENT_SYSTEM_MINIMIZESTART,
            EVENT_SYSTEM_MINIMIZEEND,
            None,
            Some(on_win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        MINIMIZE_HOOK.store(minimize_hook.0 as isize, Ordering::Relaxed);
        // Switching virtual desktops hides (cloaks) the windows of the one
        // left and shows those of the one entered, and no shell hook says so.
        let cloak_hook = SetWinEventHook(
            EVENT_OBJECT_CLOAKED,
            EVENT_OBJECT_UNCLOAKED,
            None,
            Some(on_win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        CLOAK_HOOK.store(cloak_hook.0 as isize, Ordering::Relaxed);
        // Alt+Tab: the switcher coming to the front. One event per window
        // switch, so it costs nothing while the user works in one app.
        let foreground_hook = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        FOREGROUND_HOOK.store(foreground_hook.0 as isize, Ordering::Relaxed);
        let movesize_hook = SetWinEventHook(
            EVENT_SYSTEM_MOVESIZEEND,
            EVENT_SYSTEM_MOVESIZEEND,
            None,
            Some(on_win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        MOVESIZE_HOOK.store(movesize_hook.0 as isize, Ordering::Relaxed);
        let initial_front = tracker::foreground_window();
        LAST_FRONT.store(initial_front, Ordering::Relaxed);
        rebind_location_hook(HWND(initial_front as *mut _));
        let target: IDropTarget = DropTarget.into();
        RegisterDragDrop(input, &target)?;
        DROP_WINDOW.store(input.0 as isize, Ordering::Relaxed);

        app.schedule_update();
        crate::search_worker::launch(app.config.search.enabled);
        app.sync_break_timer();
        app.sync_taskband();
        // The day's greeting, or a new version's celebration; and again
        // after an unlock (see `on_session_change`).
        app.arm_welcome();
        let _ = WTSRegisterSessionNotification(input, NOTIFY_FOR_THIS_SESSION);
        APP.set(Some(app));
    }

    // Hiding the taskbar is a synchronous Explorer call that takes 50–500 ms
    // depending on load. Run it off the UI thread after the dock is visible.
    query_bin_in_background();
    with_app("ocultar la barra de Windows", |app| {
        app.request_taskbar(false)
    });

    muelle_shell::log::line(&format!(
        "interfaz inicializada en {} ms desde app::run; comienza el bucle de mensajes",
        startup.elapsed().as_millis()
    ));
    message_loop();
    // The taskbar's overlay calls go back to Explorer.
    crate::overlays::stop();
    // SAFETY: The drop target was registered on this window in this thread.
    unsafe {
        let _ = RevokeDragDrop(HWND(DROP_WINDOW.load(Ordering::Relaxed) as *mut _));
        let _ =
            WTSUnRegisterSessionNotification(HWND(DROP_WINDOW.load(Ordering::Relaxed) as *mut _));
        for hook in [
            &MINIMIZE_HOOK,
            &CLOAK_HOOK,
            &FOREGROUND_HOOK,
            &LOCATION_HOOK,
            &MOVESIZE_HOOK,
        ] {
            let handle = hook.swap(0, Ordering::Relaxed);
            if handle != 0 {
                let _ = UnhookWinEvent(HWINEVENTHOOK(handle as *mut _));
            }
        }
        LOCATION_HOOK_THREAD.store(0, Ordering::Relaxed);
    }
    let taking_over = APP.with_borrow_mut(|app| {
        app.as_mut().and_then(|app| {
            app.restore_transitions();
            app.taskbar_worker.take()
        })
    });
    APP.set(None);
    // SAFETY: Balances `OleInitialize` above, on the same thread.
    unsafe { OleUninitialize() };
    // Wait for taskbar takeover to finish before restoring it.
    if let Some(worker) = taking_over {
        let _ = worker.join();
    }
    Ok(())
}

impl App {
    /// Aims the update timer at the next look: a day after the last one,
    /// which survives restarts, and never sooner than two minutes after the
    /// dock starts. So the dock wakes for it once a day, not on a schedule.
    pub(super) fn schedule_update(&self) {
        // SAFETY: Timers on our own window; setting one again replaces it.
        unsafe {
            if !self.config.check_updates || !self.config.auto_update {
                let _ = KillTimer(Some(self.input), UPDATE_TIMER);
                return;
            }
            // Also counted from the last try in this session: if the date
            // could not be saved, the registry would call it due again at
            // once, and the dock would start one update after another.
            let since_try = self
                .update_tried
                .map_or(std::time::Duration::ZERO, |tried| {
                    UPDATE_EVERY.saturating_sub(tried.elapsed())
                });
            let wait = muelle_shell::updates::due_in(UPDATE_EVERY)
                .max(UPDATE_AFTER_START.saturating_sub(self.launched.elapsed()))
                .max(since_try);
            SetTimer(Some(self.input), UPDATE_TIMER, millis(wait), None);
        }
    }

    /// Starts the background update: Settings without a window, which does
    /// the network part and exits when there is nothing to install. The
    /// dock itself never touches the network.
    pub(super) fn update_now(&mut self) {
        // SAFETY: Our own timer.
        unsafe {
            let _ = KillTimer(Some(self.input), UPDATE_TIMER);
        }
        if !self.config.check_updates || !self.config.auto_update {
            return;
        }
        // Installing restarts the dock: not in the middle of a game.
        if self.fullscreen {
            // SAFETY: Our own timer.
            unsafe { SetTimer(Some(self.input), UPDATE_TIMER, millis(UPDATE_RETRY), None) };
            return;
        }
        // Recorded first: whatever happens, the next look is tomorrow.
        muelle_shell::updates::mark_checked();
        self.update_tried = Some(Instant::now());
        self.schedule_update();
        let settings = env::current_exe()
            .ok()
            .map(|exe| exe.with_file_name("soupdock-cfg.exe"))
            .filter(|path| path.exists());
        if let Some(settings) = settings
            && let Err(error) = std::process::Command::new(settings).arg("--update").spawn()
        {
            eprintln!("muelle: actualización: {error}");
        }
    }

    pub(super) fn tick(&mut self) -> Result<Option<Outside>> {
        let now = Instant::now();
        let flying = self.flights.len();
        let gfx = &self.gfx;
        let snapshots = &mut self.snapshots;
        let mut restore: Vec<isize> = Vec::new();
        let foreground = tracker::foreground_window();
        // The Alt+Tab switcher can briefly have no foreground HWND. Cancel
        // before a deferred restore gets a chance to fight the keyboard.
        let switching = unsafe {
            GetAsyncKeyState(i32::from(VK_MENU.0)) < 0 && GetAsyncKeyState(i32::from(VK_TAB.0)) < 0
        };
        self.flights.retain_mut(|flight| {
            if switching || !flight.is_current(foreground) {
                return false;
            }
            let going = flight.step(gfx, now);
            if flight.take_restore(!going) {
                restore.push(flight.hwnd);
            }
            if !going && let Some(snapshot) = flight.take_snapshot_for_restore() {
                if snapshots.len() >= MAX_SNAPSHOTS {
                    snapshots.remove(0);
                }
                snapshots.push((flight.hwnd, snapshot));
            }
            going
        });
        if self.flights.len() != flying {
            // Confirm the windows really are minimized, or restored.
            // SAFETY: Timer on our own window.
            unsafe { SetTimer(Some(self.input), SYNC_TIMER, SYNC_DELAY_MS, None) };
        }
        let dt = now.duration_since(self.last_frame).as_secs_f32();
        self.amount.step(dt);
        self.slide.step(dt);
        for dock in &mut self.secondary_docks {
            dock.tick(dt);
        }
        self.last_frame = now;
        if self
            .moving_since
            .is_some_and(|since| since.elapsed() >= super::DOCK_MOVED_LIMIT)
        {
            self.set_moving(false);
        }

        self.bounces.retain(|_, bounce| {
            let elapsed = now.duration_since(bounce.start).as_secs_f32();
            let until = bounce.until.unwrap_or(LAUNCH_BOUNCE_LIMIT);
            elapsed < until
        });
        self.render()?;
        if !restore.is_empty() {
            if !self.win_d_restore_order.is_empty() {
                let order = std::mem::take(&mut self.win_d_restore_order);
                // Mark every remaining flight in this batch as already restored so a
                // second flight finishing one frame later cannot steal focus from `top`.
                for flight in &mut self.flights {
                    let _ = flight.take_restore(true);
                }
                for &hwnd in order[1..].iter().rev() {
                    // SAFETY: Synchronous restore ensures background windows finish
                    // before the top window is activated above them.
                    unsafe {
                        let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                            HWND(hwnd as *mut _),
                            windows::Win32::UI::WindowsAndMessaging::SW_RESTORE,
                        );
                    }
                }
                return Ok(order
                    .first()
                    .copied()
                    .map(|top| Outside::Activate(vec![top])));
            }
            let top = restore.pop();
            return Ok(top.map(|hwnd| Outside::Activate(vec![hwnd])));
        }
        Ok(None)
    }

    /// Re-hides the Windows taskbar in the background if Explorer recreated it
    /// or the watchdog temporarily restored it during a UI stall.
    pub(super) fn repair_taskbar_if_needed(&mut self) -> Result<()> {
        if self.taskbar_worker.is_none()
            && self.taskbar_attempts < TASKBAR_MAX_ATTEMPTS
            && taskbar::needs_visibility_repair()
        {
            self.request_taskbar(false)?;
        }
        Ok(())
    }

    /// Explorer can block on taking over the taskbar, especially after it
    /// restarts. Coalesce notifications while the worker owns that request.
    pub(super) fn request_taskbar(&mut self, rebuild: bool) -> Result<()> {
        if self.taskbar_worker.is_some() {
            self.taskbar_retry |= rebuild;
            return Ok(());
        }
        let window = self.visual.0 as isize;
        self.taskbar_attempts = self.taskbar_attempts.saturating_add(1);
        self.taskbar_worker = Some(thread::Builder::new().name("muelle-taskbar".into()).spawn(
            move || {
                let hidden = taskbar::take_over();
                // SAFETY: Only a message with scalar data is sent to our UI.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(window as *mut _)),
                        TASKBAR_TAKEN,
                        WPARAM(usize::from(rebuild)),
                        LPARAM(isize::from(hidden)),
                    );
                }
            },
        )?);
        Ok(())
    }

    pub(super) fn taskbar_taken(&mut self, rebuild: bool, hidden: bool) -> Result<()> {
        // The worker has finished its Explorer call and posted this reply.
        self.taskbar_worker = None;
        if std::mem::take(&mut self.taskbar_retry) {
            return self.request_taskbar(true);
        }
        if !hidden {
            // Explorer is still starting or recreated its taskbar during our
            // request. Retry briefly without blocking the UI or polling forever.
            if self.taskbar_attempts < TASKBAR_MAX_ATTEMPTS {
                unsafe {
                    SetTimer(Some(self.input), TASKBAR_TIMER, TASKBAR_DELAY_MS, None);
                }
            } else {
                muelle_shell::log::line(
                    "barra de Windows pendiente tras 50 intentos; se reintentará al reiniciarse Explorer o reanudar Windows",
                );
            }
            return Ok(());
        }
        self.taskbar_attempts = 0;
        if rebuild {
            self.appbar = None;
            self.appbar = AppBar::register(self.visual, APPBAR_CALLBACK);
            self.drop_tray_menu();
            self.drop_calendar();
            self.menubar = None;
            self.apply_menu_bar_setting();
        } else if let Some(bar) = &mut self.menubar {
            bar.re_reserve();
        }
        self.stage = None;
        self.refresh()
    }

    pub(super) fn is_animating(&self) -> bool {
        !self.amount.is_settled()
            || !self.slide.is_settled()
            || self
                .stage
                .as_ref()
                .is_some_and(|stage| stage.reorder.is_some())
            || !self.bounces.is_empty()
            || !self.flights.is_empty()
            || self.moving_since.is_some()
            || self.secondary_docks.iter().any(|dock| dock.is_animating())
    }
}
