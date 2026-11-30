//! Launcher lifecycle, input and message loop.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant, SystemTime};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::DROPEFFECT_NONE;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::SHDoDragDrop;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

use crate::commands::{self, Command, Commands};
use crate::config::{Config, Position, Theme};
use crate::dock::space::DockSpace;
use crate::dock::{self, Dock};
use crate::drag::{self, Payload};
use crate::files::{self, FileResults, FileSearch};
use crate::history::History;
use crate::indexer::{AppEntry, IconPixels, IndexEvent, Indexer};
use crate::render::{Frame, Renderer, SurfaceFrame, layout};
use crate::search::{self, Action, Drill, FileScope, Kind, ResultItem, Searcher};
use crate::surface::nav::{self, Direction, Rect};
use crate::surface::{self, Input, Library, Widget};
use crate::taskbar::{self, Outcome, TaskbarWorker};
use crate::theme::Palette;
use crate::{hotkey, launch, system, tray, util};

use crate::messages::WM_APP_FILES;
use crate::messages::WM_APP_FRAME;
use crate::messages::WM_APP_INDEX;
use crate::messages::WM_APP_QUIT;
/// Settings posts this message after it changes the config.
#[path = "app/capture.rs"]
mod capture;
/// Drives the scripted capture of the dock and the launcher.
use crate::messages::WM_APP_COMMANDS;
use crate::messages::WM_APP_RELOAD;
use crate::messages::WM_APP_SHOW;
const CLASS_NAME: PCWSTR = crate::channel::LAUNCHER_CLASS;
const HOTKEY_ID: i32 = 1;
/// How far left of a slider's track, in DIPs, a press still grabs it.
const SLIDER_GRAB: f32 = 8.0;
const UPDATE_TIMER: usize = 5;
const CARET_TIMER: usize = 1;
/// Reads the state again while a surface is open, so it stays live.
const SURFACE_TIMER: usize = 2;
const SURFACE_REFRESH_MS: u32 = 1000;
/// Checks whether the user is done with a taskbar shown from the dock.
const PEEK_TIMER: usize = 3;
/// Tries again to hide the taskbar after a failure. At sign-in Explorer may
/// not have finished creating it.
const TASKBAR_TIMER: usize = 4;
const TASKBAR_RETRY_MS: u32 = 2000;
const TASKBAR_ATTEMPTS: u32 = 5;
/// File results shown after apps, and for a query that starts with `?`.
const MIXED_FILE_RESULTS: usize = 5;
const ONLY_FILE_RESULTS: usize = 30;
const RESCAN_AFTER: Duration = Duration::from_secs(120);
const PLACEHOLDER: &str = "Search apps and files, or try wifi, vol, time";
/// Space below the launcher at the bottom of the screen, in DIPs. Matches the
/// dock's margin so the query box covers the dock.
const BOTTOM_MARGIN: f32 = 4.0;

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// Messages that arrived while the launcher was borrowed, posted again once it's free.
type PendingMessages = crate::deferred::Queue<(u32, usize), (HWND, u32, WPARAM, LPARAM)>;

thread_local! {
    static LAUNCHER: RefCell<Option<Launcher>> = const { RefCell::new(None) };
    static PENDING_MESSAGES: RefCell<PendingMessages> = RefCell::new(crate::deferred::Queue::new());
    static DRAGGING: Cell<bool> = const { Cell::new(false) };
    static PACER: RefCell<Option<Pacer>> = const { RefCell::new(None) };
}

/// The frame pacing thread posts WM_APP_FRAME once per display refresh
/// while `active`, and only one at a time: `pending` is cleared as each
/// frame is handled, also inside a menu's or a drag's modal loop.
struct Pacer {
    active: Arc<AtomicBool>,
    pending: Arc<AtomicBool>,
    thread: std::thread::Thread,
}

/// Starts frames for an animation that just began.
fn request_frames() {
    PACER.with(|pacer| {
        if let Some(pacer) = pacer.borrow().as_ref() {
            pacer.active.store(true, Ordering::Release);
            pacer.thread.unpark();
        }
    });
}

/// Keeps frames coming while anything animates, and stops them after.
fn sync_frames() {
    let animating =
        with_launcher(|l| l.morph.is_some() || l.dock.as_ref().is_some_and(Dock::animating)).unwrap_or(false);
    PACER.with(|pacer| {
        if let Some(pacer) = pacer.borrow().as_ref() {
            pacer.active.store(animating, Ordering::Release);
            if animating {
                pacer.thread.unpark();
            }
        }
    });
}

/// Returns `None` if the launcher is already borrowed. Windows can send
/// reentrant messages during `ShowWindow` or a modal `ShellExecuteEx` call;
/// `wndproc` queues those in `PENDING_MESSAGES` and they are posted again
/// once the outer handler releases the borrow.
fn with_launcher<R>(f: impl FnOnce(&mut Launcher) -> R) -> Option<R> {
    let result = LAUNCHER.with(|cell| cell.try_borrow_mut().ok().and_then(|mut l| l.as_mut().map(f)));
    if result.is_some() {
        replay_pending_messages();
    }
    result
}

/// Runs `f`, or posts the message again once the launcher is free.
fn with_launcher_or_requeue(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, f: impl FnOnce(&mut Launcher)) {
    if with_launcher(f).is_none() {
        PENDING_MESSAGES.with(|q| q.borrow_mut().push((msg, wparam.0), (hwnd, msg, wparam, lparam)));
    }
}

pub fn run() -> Result<()> {
    let _trace = util::perf::Session::new();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().any(|a| a == name);

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ole = drag::Ole::new()?;
        let _radio_runtime = commands::radio::UiRuntime::new()?;

        // The mutex limits Wisp to one running instance.
        struct Instance(windows::Win32::Foundation::HANDLE);
        impl Drop for Instance {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        let _mutex = Instance(CreateMutexW(None, true, crate::channel::INSTANCE_MUTEX)?);
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // Wait up to 3 s for a starting instance to create its window.
            for _ in 0..30 {
                if let Ok(existing) = FindWindowW(CLASS_NAME, PCWSTR::null()) {
                    if (flag("--settings") || flag("--welcome") || flag("--page"))
                        && let Ok(exe) = std::env::current_exe()
                        && !crate::migration::same_install_window(
                            existing,
                            exe.parent().unwrap_or(std::path::Path::new("")),
                        )
                    {
                        return Err(windows::core::Error::new(
                            E_FAIL,
                            "Wisp is running from another folder. Quit that copy before opening this installation.",
                        ));
                    }
                    let mut pid = 0;
                    GetWindowThreadProcessId(existing, Some(&mut pid));
                    let _ = AllowSetForegroundWindow(pid);
                    let msg = if flag("--quit") {
                        WM_APP_QUIT
                    } else if flag("--settings") || flag("--welcome") || flag("--page") {
                        crate::channel::NATIVE_SETTINGS_MESSAGE
                    } else {
                        WM_APP_SHOW
                    };
                    let _ = PostMessageW(
                        Some(existing),
                        msg,
                        WPARAM(crate::native_settings::page_arg(&args)),
                        LPARAM(0),
                    );
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            return Err(windows::core::Error::new(
                E_FAIL,
                "Wisp is running, but its launcher window was not found within 3 s.",
            ));
        }
        if flag("--quit") {
            return Ok(());
        }

        let renderer = Renderer::new()?;
        let system_dpi = GetDpiForSystem();
        let instance = GetModuleHandleW(None)?;
        // build.rs embeds the icon as resource ID 1.
        let load_icon = |metric| -> Result<HICON> {
            let size = GetSystemMetricsForDpi(metric, system_dpi);
            let icon = LoadImageW(
                Some(instance.into()),
                PCWSTR(1 as _),
                IMAGE_ICON,
                size,
                size,
                LR_DEFAULTCOLOR,
            )?;
            Ok(HICON(icon.0))
        };
        let small_icon = load_icon(SM_CXSMICON)?;
        let large_icon = load_icon(SM_CXICON)?;

        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: large_icon,
            hIconSm: small_icon,
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err(windows::core::Error::from_thread());
        }
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);

        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            CLASS_NAME,
            &HSTRING::from(crate::channel::NAME),
            WS_POPUP | WS_CAPTION,
            0,
            0,
            100,
            100,
            None,
            None,
            Some(instance.into()),
            None,
        )?;

        // Apply WM_NCCALCSIZE before the first draw to remove the visible frame.
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        )?;

        // Config::load creates the config on first run.
        let first_run = !Config::path().exists();
        if let Err(error) = Config::adopt_previews() {
            eprintln!("Window previews default: {error}");
        }
        let (config, config_error) = Config::load();
        let (events_tx, events_rx) = channel();
        let (files_tx, files_rx) = channel();
        // Icons are drawn at 32 DIPs; extract them at the system DPI's pixel size.
        let icon_size = (32 * system_dpi as i32 + 95) / 96;
        let (commands, command_events) = Commands::spawn(hwnd, WM_APP_COMMANDS, icon_size);
        let launcher = Launcher {
            hwnd,
            config,
            config_mtime: Config::modified(),
            registered_hotkey: None,
            win_key_hook: None,
            tray_icon: small_icon,
            palette: Palette::new(true, true),
            dark: true,
            material: None,
            renderer,
            dpi: system_dpi,
            position: (0, 0),
            rows_that_fit: usize::MAX,
            visible: false,
            editor: crate::editor::Editor::default(),
            searcher: Searcher::new(),
            update_version: None,
            results: Vec::new(),
            base_results: Vec::new(),
            file_results: Vec::new(),
            file_query: None,
            selected: 0,
            scroll: 0,
            caret_visible: true,
            last_mouse: None,
            drag_press: None,
            drag_consumed: false,
            slider_drag: None,
            apps: Vec::new(),
            icons: HashMap::new(),
            history: History::load(),
            indexer: Indexer::spawn(hwnd, WM_APP_INDEX, events_tx, icon_size),
            index_events: events_rx,
            file_search: FileSearch::spawn(hwnd, WM_APP_FILES, files_tx, icon_size),
            file_events: files_rx,
            last_scan: Instant::now(),
            commands,
            command_events,
            command_state: commands::State::default(),
            list: None,
            armed: None,
            scope: None,
            surfaces: Library::load(),
            surface_errors: Vec::new(),
            surface: None,
            radios: surface::radios::Panel::default(),
            commands_sent: 0,
            taskbar: None,
            taskbar_failures: 0,
            dock_space: None,
            dock: None,
            morph: None,
            morphed: false,
            outline: None,
            previous_foreground: HWND::default(),
            previous_target: None,
        };
        LAUNCHER.with(|cell| *cell.borrow_mut() = Some(launcher));
        with_launcher(|l| {
            {
                let _span = util::perf::Span::new("start");
                l.start();
            }
            if !crate::channel::NIGHTLY {
                SetTimer(Some(l.hwnd), UPDATE_TIMER, 120_000, None);
                l.read_update_notice();
            }
            capture::start(l);
            if let Some(error) = config_error {
                tray::notify(l.hwnd, "Wisp config", &error, true);
            }
            if flag("--settings") || flag("--welcome") || flag("--page") {
                let _ = PostMessageW(
                    Some(l.hwnd),
                    crate::channel::NATIVE_SETTINGS_MESSAGE,
                    WPARAM(crate::native_settings::page_arg(&args)),
                    LPARAM(0),
                );
            } else if flag("--show") {
                l.show();
            } else if first_run && let Err(error) = launch::settings(true) {
                // Onboarding is optional. Without the settings app, Wisp starts as usual.
                tray::notify(l.hwnd, "Could not open Settings", &error.message(), true);
            }
        });

        util::perf::event("ready");
        let active = Arc::new(AtomicBool::new(false));
        let pending = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let frame_active = active.clone();
        let frame_pending = pending.clone();
        let frame_alive = alive.clone();
        let window = hwnd.0 as usize;
        let pacing = std::thread::spawn(move || {
            while frame_alive.load(Ordering::Acquire) {
                if !frame_active.load(Ordering::Acquire) {
                    std::thread::park();
                    continue;
                }
                // Without composition to wait for, such as with the display
                // off, keep roughly its pace instead of spinning.
                if windows::Win32::Graphics::Dwm::DwmFlush().is_err() {
                    std::thread::sleep(std::time::Duration::from_millis(16));
                }
                if !frame_pending.swap(true, Ordering::AcqRel) {
                    let _ = PostMessageW(Some(HWND(window as _)), WM_APP_FRAME, WPARAM(0), LPARAM(0));
                }
            }
        });
        PACER.with(|pacer| {
            *pacer.borrow_mut() = Some(Pacer {
                active: active.clone(),
                pending: pending.clone(),
                thread: pacing.thread().clone(),
            })
        });
        let mut msg = MSG::default();
        loop {
            sync_frames();
            if GetMessageW(&mut msg, None, 0, 0).0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        PACER.with(|pacer| pacer.borrow_mut().take());
        alive.store(false, Ordering::Release);
        pacing.thread().unpark();
        let _ = pacing.join();
        {
            let _span = util::perf::Span::new("quit_launcher");
            LAUNCHER.with(|cell| cell.borrow_mut().take());
        }
        util::perf::event("quit_com");
    }
    // After COM and OLE are released, which can wait as well.
    util::perf::event("quit_done");
    Ok(())
}

struct Launcher {
    hwnd: HWND,
    config: Config,
    config_mtime: Option<SystemTime>,
    /// Registered shortcut; may differ from `config.hotkey` if registration fails.
    registered_hotkey: Option<String>,
    win_key_hook: Option<crate::win_key::Hook>,
    tray_icon: HICON,
    palette: Palette,
    dark: bool,
    material: Option<crate::theme::MaterialKey>,
    renderer: Renderer,
    dpi: u32,
    /// Screen coordinates of the launcher's left edge and its top edge, or its
    /// bottom edge at the bottom of the screen, in physical pixels.
    position: (i32, i32),
    /// Number of results that fit in the current monitor's work area.
    rows_that_fit: usize,
    visible: bool,

    editor: crate::editor::Editor,
    searcher: Searcher,
    update_version: Option<String>,
    /// What the launcher shows: `base_results` with `file_results` inserted
    /// before the web search result.
    results: Vec<ResultItem>,
    /// Results computed on the UI thread: apps, calculator, URL, command, web search.
    base_results: Vec<ResultItem>,
    /// File search results, which arrive later from the file search worker.
    file_results: Vec<ResultItem>,
    /// The file query sent to the worker, if the current query searches files.
    file_query: Option<String>,
    selected: usize,
    scroll: usize,
    caret_visible: bool,
    /// Last cursor position in screen pixels, independent of the launcher layout.
    last_mouse: Option<(i32, i32)>,
    drag_press: Option<((i32, i32), Payload)>,
    drag_consumed: bool,
    /// The id of the surface slider held under the mouse button, and the
    /// value last sent for it.
    slider_drag: Option<(String, Option<u32>)>,

    apps: Vec<AppEntry>,
    icons: HashMap<String, Arc<IconPixels>>,
    history: History,
    indexer: Indexer,
    index_events: Receiver<IndexEvent>,
    file_search: FileSearch,
    file_events: Receiver<FileResults>,
    last_scan: Instant,

    commands: Commands,
    command_events: Receiver<commands::Event>,
    command_state: commands::State,
    /// The items of the open list, such as Wi-Fi networks. `None` while loading.
    list: Option<Vec<ResultItem>>,
    /// A command waiting for a second Enter, such as Restart.
    armed: Option<Command>,
    /// The list Tab opened, if any.
    scope: Option<Scope>,

    surfaces: Library,
    /// Problems with the user's surface files that the user has been told about.
    surface_errors: Vec<String>,
    surface: Option<OpenSurface>,
    radios: surface::radios::Panel,
    /// Commands sent to the worker. State read before the worker ran all of
    /// them would undo changes the launcher already shows.
    commands_sent: u64,

    /// Hides the Windows taskbar while `hide_taskbar` is on.
    taskbar: Option<TaskbarWorker>,
    /// Failed attempts to hide or restore the taskbar since the config changed.
    taskbar_failures: u32,
    /// Room kept for a dock that stays visible.
    dock_space: Option<DockSpace>,
    dock: Option<Dock>,
    morph: Option<Morph>,
    morphed: bool,
    outline: Option<RECT>,
    previous_foreground: HWND,
    previous_target: Option<commands::open_windows::Target>,
}

struct Morph {
    from: RECT,
    to: RECT,
    start: Instant,
    opening: bool,
    from_opacity: f32,
    /// As of the last frame, so its bounds and its fades come from one
    /// reading of the clock.
    progress: f32,
}

/// A surface shown instead of the results. The query filters its widgets.
struct OpenSurface {
    /// Index into `Launcher::surfaces`.
    index: usize,
    parent: Option<usize>,
    parent_focus: Option<String>,
    widgets: Vec<Widget>,
    rects: Vec<Rect>,
    focus: usize,
    /// The cursor inside the focused widget, such as an output device.
    stop: usize,
    scroll: f32,
    /// The query before the surface opened. Leaving it restores the query.
    query: String,
}

/// A list that Tab opens on a result: its actions, or a command's items such
/// as Wi-Fi networks. The query filters the list.
struct Scope {
    /// Shown before the query.
    title: String,
    drill: Option<Drill>,
    /// The result's actions, when `drill` is `None`.
    actions: Vec<ResultItem>,
    /// The query before Tab. Leaving the list restores it.
    query: String,
}

/// The release notes of a version on GitHub.
fn release_notes(version: &str) -> String {
    format!("https://github.com/SumirSeth/wisp/releases/tag/v{version}")
}

impl Launcher {
    fn start(&mut self) {
        self.sync_shell();
        self.apply_theme();
        self.set_collapsed_style(true);
        if self.unified() {
            self.paint();
        }
        // Windows needs the tray icon before it can show notifications.
        tray::add(self.hwnd, self.tray_icon, &self.tooltip());
        if !capture::active() {
            self.sync_win_key();
            self.register_hotkey(true);
        }
        self.indexer.rescan();
        self.last_scan = Instant::now();
    }

    fn tooltip(&self) -> String {
        if self.config.win_key && self.win_key_hook.is_some() {
            return format!("{} (Win)", crate::channel::NAME);
        }
        match &self.registered_hotkey {
            Some(hotkey) => format!("{} ({hotkey})", crate::channel::NAME),
            None => format!("{} (no shortcut)", crate::channel::NAME),
        }
    }

    /// Tries to restore the previous shortcut if the new shortcut cannot be
    /// registered, so an invalid config does not disable access to the launcher.
    fn register_hotkey(&mut self, report_errors: bool) {
        // The Win key replaces the shortcut, which stays saved for when it's off.
        // If the Win key can't be watched, keep the shortcut so Wisp stays reachable.
        if self.config.win_key && self.win_key_hook.is_some() {
            if self.registered_hotkey.take().is_some() {
                unsafe {
                    let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY_ID);
                }
            }
            tray::set_tip(self.hwnd, &self.tooltip());
            return;
        }
        if self.registered_hotkey.as_deref() == Some(self.config.hotkey.as_str()) {
            return;
        }
        let wanted = match hotkey::parse(&self.config.hotkey) {
            Ok(hotkey) => hotkey,
            Err(error) => {
                if report_errors {
                    tray::notify(self.hwnd, "Wisp config", &error, true);
                }
                return;
            }
        };
        let hwnd = self.hwnd;
        let register =
            |hk: &hotkey::Hotkey| unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID, hk.modifiers, hk.vk).is_ok() };

        let previous = self.registered_hotkey.take();
        if previous.is_some() {
            unsafe {
                let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID);
            }
        }
        if register(&wanted) {
            self.registered_hotkey = Some(self.config.hotkey.clone());
        } else {
            if let Some(previous) = previous
                && hotkey::parse(&previous).is_ok_and(|hk| register(&hk))
            {
                self.registered_hotkey = Some(previous);
            }
            if report_errors {
                let message = format!(
                    "Windows could not register {}. Another app may use it. Change \"hotkey\" in the config.",
                    self.config.hotkey
                );
                tray::notify(hwnd, "Could not register shortcut", &message, true);
            }
        }
        tray::set_tip(hwnd, &self.tooltip());
    }

    fn sync_win_key(&mut self) {
        if !self.config.win_key {
            self.win_key_hook = None;
        } else if self.win_key_hook.is_none() && !capture::active() {
            match crate::win_key::Hook::install(self.hwnd, WM_HOTKEY) {
                Ok(hook) => self.win_key_hook = Some(hook),
                Err(error) => tray::notify(self.hwnd, "Could not enable Win key", &error.to_string(), true),
            }
            tray::set_tip(self.hwnd, &self.tooltip());
        }
    }

    fn reload_config_if_changed(&mut self) {
        // show() also checks config, so protect ownership changes on that path.
        if self
            .dock
            .as_ref()
            .is_some_and(|dock| dock.defer_owner_message("reload_owner", WM_APP_RELOAD, WPARAM(0), LPARAM(0)))
        {
            return;
        }
        let _span = util::perf::Span::new("config");
        let mtime = Config::modified();
        if mtime == self.config_mtime {
            return;
        }
        self.config_mtime = mtime;
        let (config, warning) = match Config::read() {
            Ok(loaded) => loaded,
            Err(error) => {
                // Keep the last valid config so a read or parse error does not change it.
                tray::notify(self.hwnd, "Wisp config", &error, true);
                return;
            }
        };
        // One value that cannot be used falls back to its default; the rest applies.
        if let Some(warning) = warning {
            tray::notify(self.hwnd, "Wisp config", &warning, true);
        }
        let file_search_changed = config.file_search != self.config.file_search
            || config.file_search_everything != self.config.file_search_everything
            || config.file_search_exclude != self.config.file_search_exclude;
        self.config = config;
        self.taskbar_failures = 0;
        self.sync_shell();
        self.apply_theme();
        self.sync_win_key();
        self.register_hotkey(true);
        // Search files again with the new settings.
        if file_search_changed {
            self.file_query = None;
            if self.visible {
                self.update_results();
            }
        }
    }

    /// Hides or restores the Windows taskbar and creates or removes the dock
    /// to match the config.
    fn sync_shell(&mut self) {
        self.sync_taskbar();
        if self.dock.as_ref().is_some_and(|d| d.shared() != self.bottom()) {
            self.drop_dock();
        }
        if !self.config.dock {
            self.drop_dock();
            self.sync_reserve();
            return;
        }
        if self.dock.is_none() {
            match if self.bottom() {
                Dock::on_surface(self.hwnd)
            } else {
                Dock::new(self.hwnd)
            } {
                Ok(dock) => self.dock = Some(dock),
                Err(e) => {
                    tray::notify(self.hwnd, "Could not show the dock", &e.message(), true);
                    return;
                }
            }
        }
        if let Some(dock) = &mut self.dock {
            dock.set_apps(&self.apps, &self.icons);
            dock.configure(&dock::DockConfig::from(&self.config));
            // Notification icons need a home while the taskbar is hidden.
            dock.set_tray(self.taskbar.as_ref().is_some_and(TaskbarWorker::is_active));
            if self.visible { dock.hide() } else { dock.show() }
        }
        self.sync_reserve();
    }

    /// A dock on the launcher's window leaves its last frame there, so the
    /// window is hidden too unless the launcher is open.
    fn drop_dock(&mut self) {
        if self.dock.take().is_some_and(|dock| dock.shared()) && !self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    /// Keeps maximized windows above a dock that stays visible while the
    /// taskbar is hidden. A shown taskbar keeps its own space.
    fn sync_reserve(&mut self) {
        let hidden = self.taskbar.as_ref().is_some_and(TaskbarWorker::is_active);
        let wanted = hidden && self.dock.as_ref().is_some_and(Dock::stays_visible);
        let reserved_height = self
            .dock
            .as_ref()
            .map_or(dock::DEFAULT_RESERVED_HEIGHT, Dock::reserved_height);
        // Before the space exists, so a re-hide while Windows places it
        // cannot take the bottom back.
        if wanted && let Some(hider) = &self.taskbar {
            hider.keep_bottom(true);
        }
        if !wanted {
            self.dock_space = None;
        } else if let Some(space) = &self.dock_space {
            // The taskbar hider may have just changed the work area.
            space.set_height(reserved_height);
            space.check();
        } else {
            match DockSpace::new(reserved_height) {
                Ok(space) => self.dock_space = Some(space),
                Err(e) => eprintln!("could not keep space for the dock: {e}"),
            }
        }
        if let Some(hider) = &self.taskbar {
            hider.keep_bottom(self.dock_space.is_some());
        }
    }

    /// Shows the Windows taskbar for a moment, from the dock's chevron menu.
    fn peek_taskbar(&mut self) {
        let Some(hider) = &self.taskbar else { return };
        hider.peek();
        if !hider.is_peeking() {
            return;
        }
        // The dock would cover the taskbar.
        if let Some(dock) = &mut self.dock {
            dock.hide();
        }
        unsafe {
            SetTimer(Some(self.hwnd), PEEK_TIMER, 250, None);
        }
    }

    fn peek_tick(&mut self) {
        match &self.taskbar {
            // The answer arrives as an `Outcome::PeekTick`.
            Some(hider) => hider.peek_tick(),
            None => self.peek_done(),
        }
    }

    fn peek_done(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), PEEK_TIMER);
        }
        if let Some(dock) = &mut self.dock
            && !self.visible
        {
            dock.show();
        }
    }

    /// Hides or restores the taskbar to match the config, or hides it again.
    /// Only the taskbar and the dock's notification area change here, so a
    /// retry cannot touch the launcher or the dock's visibility.
    fn sync_taskbar(&mut self) {
        let result = match &self.taskbar {
            Some(hider) if self.config.hide_taskbar => {
                hider.reapply();
                Ok(())
            }
            _ => TaskbarWorker::configure(&mut self.taskbar, self.hwnd, self.config.hide_taskbar),
        };
        if let Err(e) = result {
            self.taskbar_failed(&e);
        }
        self.sync_tray();
    }

    /// Notification icons need a home in the dock while the taskbar is hidden.
    fn sync_tray(&mut self) {
        let active = self.taskbar.as_ref().is_some_and(TaskbarWorker::is_active);
        if let Some(dock) = &mut self.dock {
            dock.set_tray(active);
        }
    }

    /// Takes in what the taskbar thread did since the last call.
    fn drain_taskbar_results(&mut self) {
        let Some(hider) = &self.taskbar else { return };
        let active = hider.is_active();
        let mut shown = false;
        for outcome in hider.drain() {
            match outcome {
                Outcome::Applied { message, result } => match result {
                    // A later failure gets its retries again, but only once the
                    // taskbar is really hidden: a failed restore also lands here.
                    Ok(changed) if message.is_none() || changed && self.config.hide_taskbar && active => {
                        self.taskbar_failures = 0;
                        shown |= message == Some(taskbar::WM_TASKBAR_SHOW);
                    }
                    Ok(_) => {}
                    Err(failure) => self.taskbar_failed(&(&failure).into()),
                },
                Outcome::Peeked(Err(failure)) => eprintln!("could not show the taskbar: {failure:?}"),
                // Auto-hide keeps a shown taskbar collapsed until it has the focus.
                // Only this thread, which took the click, may give it the focus.
                Outcome::Peeked(Ok(())) => unsafe {
                    if let Ok(bar) = FindWindowW(w!("Shell_TrayWnd"), None) {
                        let _ = SetForegroundWindow(bar);
                    }
                },
                Outcome::PeekTick(Ok(false)) => {}
                Outcome::PeekTick(result) => {
                    if let Err(failure) = result {
                        eprintln!("could not hide the taskbar: {failure:?}");
                    }
                    self.peek_done();
                }
            }
        }
        self.sync_tray();
        // Explorer restarting or the hider reclaiming space can take the
        // dock's space away.
        self.sync_reserve();
        // Re-hiding and reclaiming space can change Explorer's z-order. Don't
        // wait for the tray host's periodic check.
        if shown && let Some(dock) = &self.dock {
            dock.outrank_tray();
        }
    }

    /// Retries quietly every 2 seconds. Only the last failure is reported, by
    /// which time the tray icon exists to show the notification.
    fn taskbar_failed(&mut self, error: &windows::core::Error) {
        eprintln!("could not change the taskbar: {error}");
        self.taskbar_failures += 1;
        if self.taskbar_failures < TASKBAR_ATTEMPTS {
            unsafe {
                SetTimer(Some(self.hwnd), TASKBAR_TIMER, TASKBAR_RETRY_MS, None);
            }
        } else if self.taskbar_failures == TASKBAR_ATTEMPTS {
            tray::notify(self.hwnd, "Could not change the taskbar", &error.message(), true);
        }
    }

    /// Hides the taskbar again after Explorer or Windows shows it.
    fn on_taskbar_message(&mut self, msg: u32) {
        match &self.taskbar {
            // `drain_taskbar_results` follows up once the hider is done.
            Some(hider) => hider.on_message(msg),
            None => self.sync_reserve(),
        }
    }

    fn update_dock_apps(&mut self) {
        if let Some(dock) = &mut self.dock {
            dock.set_apps(&self.apps, &self.icons);
        }
    }

    fn apply_theme(&mut self) {
        let dark = match self.config.theme {
            Theme::Dark => true,
            Theme::Light => false,
            Theme::System => !system::system_uses_light_theme(),
        };
        self.dark = dark;
        let tint = self.config.dock_tint();
        let key = crate::theme::MaterialKey::new(dark, self.config.backdrop, tint);
        if let Some(dock) = &mut self.dock {
            dock.apply_theme(dark, self.config.backdrop, tint);
        }
        if self.material == Some(key) {
            return;
        }
        self.material = Some(key);
        // Use the dock's persistent material and color in either launcher placement.
        self.palette = crate::theme::apply_backdrop(self.hwnd, dark, self.config.backdrop, true, tint);
        self.invalidate();
    }

    fn toggle(&mut self) {
        if self.visible { self.hide() } else { self.show() }
    }

    fn show(&mut self) {
        let _span = util::perf::Span::new("show");
        util::perf::input("show_to_content");
        self.reload_config_if_changed();
        if !capture::active() {
            self.register_hotkey(false);
        }
        self.commands.refresh();
        self.armed = None;
        self.leave_scope();
        self.radios.close();
        if let Some(open) = self.surface.take() {
            self.editor.select_all();
            self.editor.insert(&open.query);
            unsafe {
                let _ = KillTimer(Some(self.hwnd), SURFACE_TIMER);
            }
        }
        self.load_surfaces();
        if self.last_scan.elapsed() > RESCAN_AFTER {
            self.indexer.rescan();
            self.last_scan = Instant::now();
        }
        // Selecting the previous query lets the user replace it by typing.
        let should_morph =
            self.unified() && (self.morph.is_some() || self.dock.as_ref().is_some_and(Dock::mostly_visible));
        self.morphed = should_morph;
        let from = if self.unified() {
            let rect = self.outline.unwrap_or_else(|| self.current_rect());
            let suspended = self.dock.as_mut().unwrap().suspend();
            should_morph.then_some(if self.morph.is_some() || self.visible {
                rect
            } else {
                suspended
            })
        } else {
            None
        };
        let opacity = self.morph_opacity();
        if self.morph.is_none() {
            self.outline = None;
        }
        self.morph = from.map(|rect| Morph {
            from: rect,
            to: rect,
            start: Instant::now(),
            opening: true,
            from_opacity: opacity,
            progress: 0.0,
        });
        if !self.visible {
            self.previous_foreground = unsafe { GetForegroundWindow() };
            self.previous_target = commands::open_windows::Target::capture(self.previous_foreground);
        }
        self.editor.select_all();
        self.update_results();
        self.place_on_active_monitor();
        if let Some(from) = from {
            self.begin_morph(from, self.launcher_rect(), true, opacity);
        }
        self.last_mouse = cursor_pos();
        self.visible = true;
        // The launcher takes the dock's place while it is open.
        if let Some(dock) = &mut self.dock
            && !dock.shared()
        {
            dock.hide();
        }
        self.set_collapsed_style(false);
        unsafe {
            let _ = ShowWindow(self.hwnd, if capture::active() { SW_SHOWNOACTIVATE } else { SW_SHOW });
            if !capture::active() {
                let _ = SetForegroundWindow(self.hwnd);
                let _ = SetFocus(Some(self.hwnd));
            }
            // DWM acrylic uses non-client activation as well as foreground state.
            if GetForegroundWindow() == self.hwnd {
                SendMessageW(self.hwnd, WM_NCACTIVATE, Some(WPARAM(1)), Some(LPARAM(-1)));
            }
        }
        self.restart_caret();
        self.paint();
    }

    fn hide(&mut self) {
        // Hiding mid-press: the button-up may never come, so give the mouse back.
        if self.drag_press.take().is_some() | self.slider_drag.take().is_some() {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        if !self.visible {
            return;
        }
        let opacity = self.morph_opacity();
        self.trim_file_icons();
        self.visible = false;
        self.radios.close();
        if self.morphed && self.unified() && !self.taskbar.as_ref().is_some_and(TaskbarWorker::is_peeking) {
            let to = self.dock.as_ref().unwrap().resting_rect();
            self.begin_morph(self.outline.unwrap_or_else(|| self.current_rect()), to, false, opacity);
            self.set_collapsed_style(true);
            unsafe {
                if GetForegroundWindow() == self.hwnd && !self.previous_foreground.is_invalid() {
                    let _ = SetForegroundWindow(self.previous_foreground);
                }
                let _ = KillTimer(Some(self.hwnd), CARET_TIMER);
                let _ = KillTimer(Some(self.hwnd), SURFACE_TIMER);
            }
            return;
        }
        unsafe {
            let _ = KillTimer(Some(self.hwnd), CARET_TIMER);
            let _ = KillTimer(Some(self.hwnd), SURFACE_TIMER);
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.morph = None;
        self.outline = None;
        self.apply_theme();
        self.set_collapsed_style(true);
        if let Some(dock) = &mut self.dock
            && !self.taskbar.as_ref().is_some_and(TaskbarWorker::is_peeking)
        {
            dock.show();
        }
    }

    /// Uses the monitor under the cursor, or the dock's chosen screen when the
    /// launcher grows out of the dock. Reduces the result count and moves the
    /// launcher up if needed to keep it within the work area.
    fn place_on_active_monitor(&mut self) {
        let work = unsafe {
            let monitor = match dock::chosen_screen().filter(|_| self.unified()) {
                Some(bounds) => MonitorFromRect(&bounds, MONITOR_DEFAULTTONEAREST),
                None => {
                    let mut cursor = POINT::default();
                    let _ = GetCursorPos(&mut cursor);
                    MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST)
                }
            };
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let _ = GetMonitorInfoW(monitor, &mut info);
            // Use the target monitor's DPI before moving the launcher there.
            let (mut dpi_x, mut dpi_y) = (96, 96);
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
            self.set_dpi(
                crate::util::perf::hook("DOCK_DEMO_DPI")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(dpi_x),
            );
            if self.unified() { info.rcMonitor } else { info.rcWork }
        };

        let margin = self.px(16.0);
        let width = self.px(layout::WIDTH);
        let left = work.left + (work.right - work.left - width) / 2;
        if self.bottom() {
            // The query box covers the dock's spot, and results grow upward.
            let bottom = work.bottom
                - self.px(if self.unified() {
                    dock::margin(&self.config)
                } else {
                    BOTTOM_MARGIN
                });
            let available = (bottom - margin - work.top) as f32 * 96.0 / self.dpi as f32;
            self.rows_that_fit = (((available - layout::height(1)) / layout::ROW_H).max(0.0) as usize + 1).max(1);
            self.position = (left, bottom);
        } else {
            let full_height = self.px(layout::height(self.config.max_results));
            let top = (work.top + (work.bottom - work.top) / 4)
                .min(work.bottom - margin - full_height)
                .max(work.top + margin);
            let available = (work.bottom - margin - top) as f32 * 96.0 / self.dpi as f32;
            self.rows_that_fit = (((available - layout::height(1)) / layout::ROW_H).max(0.0) as usize + 1).max(1);
            self.position = (left, top);
        }
        self.apply_size();
    }

    fn set_dpi(&mut self, dpi: u32) {
        self.dpi = dpi;
        self.renderer.set_dpi(dpi);
    }

    fn on_dpi_changed(&mut self, dpi: u32) {
        if dpi != self.dpi {
            self.set_dpi(dpi);
            // A morph can't go on at the old scale: end it where it was heading.
            self.finish_morph();
            self.outline = None;
            self.apply_theme();
            if self.visible {
                self.place_on_active_monitor();
                self.invalidate();
            } else if let Some(dock) = &mut self.dock {
                dock.refresh();
            }
        }
    }

    /// The query box sits at the bottom of the screen and results stack upward.
    fn bottom(&self) -> bool {
        self.config.position == Position::Bottom
    }

    /// The launcher's height in DIPs.
    fn window_h(&self) -> f32 {
        layout::height(self.window_rows())
    }

    fn px(&self, dips: f32) -> i32 {
        (dips * self.dpi as f32 / 96.0).round() as i32
    }

    fn list_rows(&self) -> usize {
        self.config.max_results.min(self.rows_that_fit)
    }

    fn visible_rows(&self) -> usize {
        self.results.len().min(self.list_rows())
    }

    /// Surfaces reserve their widget budget; search uses only populated rows.
    fn window_rows(&self) -> usize {
        if self.surface.is_some() {
            self.list_rows()
        } else if self.unified() {
            self.visible_rows()
        } else if self.results.is_empty() {
            0
        } else {
            self.list_rows()
        }
    }

    fn apply_size(&mut self) {
        let target = self.launcher_rect();
        if let Some(morph) = &mut self.morph {
            if morph.opening {
                morph.to = target;
            }
            return;
        }
        if self.unified() && self.visible && self.outline.is_some_and(|r| r != target) {
            self.begin_morph(self.outline.unwrap(), target, true, 1.0);
        } else {
            self.set_bounds(target);
            self.outline = Some(target);
        }
    }

    fn unified(&self) -> bool {
        self.bottom() && self.dock.as_ref().is_some_and(Dock::shared)
    }

    fn launcher_rect(&self) -> RECT {
        let width = self.px(layout::WIDTH);
        let height = self.px(self.window_h());
        let top = if self.bottom() {
            self.position.1 - height
        } else {
            self.position.1
        };
        RECT {
            left: self.position.0,
            top,
            right: self.position.0 + width,
            bottom: top + height,
        }
    }

    fn current_rect(&self) -> RECT {
        let mut rect = RECT::default();
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut rect);
        }
        rect
    }

    fn set_bounds(&mut self, rect: RECT) {
        self.place_bounds(rect, true);
    }

    /// `raise` also brings the window above other topmost ones. The frames of
    /// a morph skip that: its first frame did it.
    fn place_bounds(&mut self, rect: RECT, raise: bool) {
        let _span = util::perf::Span::new("bounds");
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                rect.left,
                rect.top,
                width,
                height,
                if raise {
                    SWP_NOACTIVATE
                } else {
                    SWP_NOACTIVATE | SWP_NOZORDER
                },
            );
        }
        self.renderer.resize(width.max(1) as u32, height.max(1) as u32);
        // The dock tells other apps where its icons are once the morph ends.
        if self.morph.is_some()
            && let Some(dock) = &mut self.dock
        {
            dock.surface_rect(rect, false);
        }
    }

    fn set_collapsed_style(&self, collapsed: bool) {
        if !self.unified() && collapsed {
            return;
        }
        unsafe {
            let style = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(
                self.hwnd,
                GWL_EXSTYLE,
                if collapsed {
                    style | WS_EX_NOACTIVATE.0 as isize
                } else {
                    style & !(WS_EX_NOACTIVATE.0 as isize)
                },
            );
        }
    }

    fn morph_opacity(&self) -> f32 {
        self.morph.as_ref().map_or(if self.visible { 1.0 } else { 0.0 }, |m| {
            m.from_opacity + ((if m.opening { 1.0 } else { 0.0 }) - m.from_opacity) * m.progress
        })
    }

    fn morph_progress(&self, morph: &Morph) -> f32 {
        if let Some(value) = capture::fixed_morph() {
            return value;
        }
        (morph.start.elapsed().as_secs_f32() * 1000.0
            / crate::util::perf::slowdown()
            / if morph.opening {
                crate::morph::OPEN_MS
            } else {
                crate::morph::CLOSE_MS
            })
        .min(1.0)
    }

    fn begin_morph(&mut self, from: RECT, to: RECT, opening: bool, from_opacity: f32) {
        util::perf::event("morph_begin");
        // Composition acrylic re-blurs on every resize. Use its solid tint during
        // motion, then restore the live material once the geometry settles.
        self.palette =
            crate::theme::apply_moving_backdrop(self.hwnd, self.dark, self.config.backdrop, self.config.dock_tint());
        // The window no longer has the material `apply_theme` last set.
        self.material = None;
        // The clock starts once the backdrop is set, which can take a moment.
        self.morph = Some(Morph {
            from,
            to,
            start: Instant::now(),
            opening,
            from_opacity,
            progress: 0.0,
        });
        request_frames();
        self.outline = Some(from);
        self.set_bounds(from);
    }

    /// Ends the morph: the live material comes back, and after a closing one
    /// the window is the dock's again, at its resting place.
    fn finish_morph(&mut self) {
        let Some(morph) = self.morph.take() else {
            return;
        };
        self.apply_theme();
        if morph.opening {
            if let Some(rect) = self.outline
                && let Some(dock) = &mut self.dock
            {
                dock.surface_rect(rect, true);
            }
        } else {
            self.outline = None;
            if let Some(rect) = self.dock.as_ref().map(Dock::resting_rect) {
                self.set_bounds(rect);
            }
            if let Some(dock) = &mut self.dock {
                dock.resume();
            }
        }
    }

    fn step_morph(&mut self) {
        let _span = util::perf::Span::new("morph");
        let Some(morph) = &self.morph else {
            return;
        };
        util::perf::event("morph_frame");
        let tick = Instant::now();
        let elapsed = morph.start.elapsed().as_secs_f64() * 1000.0;
        let t = self.morph_progress(morph);
        let opening = morph.opening;
        let from = morph.from;
        let to = morph.to;
        if opening {
            capture::type_during_morph(self);
        }
        // Typing can change the target.
        let to = self.morph.as_mut().map_or(to, |m| {
            m.progress = t;
            m.to
        });
        let rect = crate::morph::bounds(from, to, t);
        self.outline = Some(rect);
        self.place_bounds(rect, false);
        self.paint();
        // The frame is drawn: a WM_PAINT for the resize would draw it again.
        unsafe {
            let _ = ValidateRect(Some(self.hwnd), None);
        }
        if t >= 1.0 {
            self.finish_morph();
        }
        if crate::util::perf::hook_on("WISP_FRAME_TIMING") {
            eprintln!(
                "morph frame timestamp_ms={elapsed:.3} work_ms={:.3}",
                tick.elapsed().as_secs_f64() * 1000.0
            );
        }
    }

    fn read_update_notice(&mut self) {
        self.update_version = None;
        if !crate::channel::NIGHTLY && self.config.check_for_updates {
            let path = util::data_dir().join("update.toml");
            let mut state = crate::update_notice::State::load(&path);
            if state.available() {
                self.update_version = Some(state.version.clone());
                if state.last_notified != state.version {
                    state.last_notified = state.version.clone();
                    if state.save(&path).is_ok() {
                        tray::notify_update(self.hwnd, &state.version);
                    }
                }
            }
        }
        if self.visible {
            self.update_results();
        }
    }

    fn update_results(&mut self) {
        let _span = util::perf::Span::new("search");
        let rows_before = self.window_rows();
        if self.surface.is_some() {
            self.update_surface();
            if self.window_rows() != rows_before {
                self.apply_size();
            }
            return;
        }
        if let Some(scope) = &self.scope {
            let items = match (scope.drill, &self.list) {
                (Some(_), Some(list)) => list.clone(),
                (Some(drill), None) => vec![commands::loading(drill)],
                (None, _) => scope.actions.clone(),
            };
            let filter = self.editor.text().trim().to_lowercase();
            self.base_results = items
                .into_iter()
                .filter(|item| filter.is_empty() || item.title.to_lowercase().contains(&filter))
                .collect();
            self.file_query = None;
            self.file_results.clear();
            self.merge_results();
            self.selected = 0;
            self.scroll = 0;
            if self.window_rows() != rows_before {
                self.apply_size();
            }
            self.invalidate();
            return;
        }
        self.base_results = commands::search(self.editor.text(), &self.command_state);
        self.base_results.extend(commands::open_windows::target_items(
            self.editor.text(),
            self.previous_target.as_ref(),
        ));
        if !commands::is_window_query(self.editor.text()) {
            self.base_results.extend(self.surfaces.search(self.editor.text()));
            self.base_results.extend(
                self.searcher
                    .search(self.editor.text(), &self.apps, &self.history, &self.config),
            );
        }
        if self.config.check_for_updates
            && self.editor.text().is_empty()
            && let Some(version) = &self.update_version
        {
            self.base_results.insert(
                0,
                ResultItem::new(
                    Kind::Command,
                    format!("Update Wisp to {version}"),
                    "Open Settings to update",
                    Action::Update,
                )
                .glyph("\u{E777}")
                .verb("Update"),
            );
            self.base_results.insert(
                1,
                ResultItem::new(
                    Kind::Command,
                    format!("What's new in Wisp {version}"),
                    "Open the release notes",
                    Action::Open(release_notes(version)),
                )
                .glyph("\u{E946}")
                .verb("Open"),
            );
        }
        if let Some(armed) = &self.armed {
            for item in &mut self.base_results {
                if let Action::Command(command @ Command::Power(power)) = &item.action
                    && command == armed
                {
                    item.title = format!("Press Enter again to {}", power.title().to_lowercase());
                    item.subtitle = "Type anything to cancel".into();
                }
            }
        }

        let scope = if self.config.file_search {
            FileScope::of(self.editor.text(), &self.base_results)
        } else {
            FileScope::None
        };
        let (file_query, limit) = match scope {
            FileScope::None => (None, 0),
            FileScope::Mixed(query) => (Some(query), MIXED_FILE_RESULTS),
            FileScope::Only(query) => (Some(query), ONLY_FILE_RESULTS),
        };
        match file_query {
            None => {
                self.file_query = None;
                self.file_results.clear();
            }
            // Keep the previous file results until the new ones arrive, so the
            // results below the apps don't flicker on each keystroke.
            Some(query) if self.file_query.as_deref() != Some(query) => {
                let exclude = Arc::from(self.config.file_search_exclude.as_slice());
                self.file_search
                    .search(query, limit, exclude, self.config.file_search_everything);
                self.file_query = Some(query.to_string());
            }
            Some(_) => {}
        }

        self.merge_results();
        self.selected = 0;
        self.scroll = 0;
        if self.window_rows() != rows_before {
            self.apply_size();
        }
        self.invalidate();
    }

    /// Rebuilds `results` from `base_results` and `file_results`.
    fn merge_results(&mut self) {
        let base = std::mem::take(&mut self.base_results);
        let web = base.iter().position(|r| r.kind == Kind::Web).unwrap_or(base.len());
        self.results = Vec::with_capacity(base.len() + self.file_results.len());
        self.results.extend(base[..web].iter().cloned());
        self.results.extend(self.file_results.iter().cloned());
        self.results.extend(base[web..].iter().cloned());
        self.base_results = base;
        capture::limit_rows(&mut self.results);
    }

    /// File icons are cached per program or shortcut, so a long session of
    /// searches keeps adding them. Past a limit, drop them while hidden; the
    /// next search loads the ones it shows again.
    fn trim_file_icons(&mut self) {
        const MAX_PER_FILE_ICONS: usize = 512;
        if self.icons.keys().filter(|key| files::is_per_file_icon(key)).count() <= MAX_PER_FILE_ICONS {
            return;
        }
        self.icons.retain(|key, _| !files::is_per_file_icon(key));
        self.renderer.clear_icons();
        self.file_search.forget_file_icons();
        // Search again on the next open, so the shown files get their icons back.
        self.file_query = None;
    }

    fn drain_file_results(&mut self) {
        let mut latest = None;
        while let Ok(results) = self.file_events.try_recv() {
            // Icons are cached even for results that are already outdated.
            self.icons.extend(results.icons);
            if let Some(hits) = results.hits
                && self.file_query.as_deref() == Some(results.query.as_str())
            {
                latest = Some(hits);
            }
        }
        let Some(hits) = latest else {
            self.invalidate();
            return;
        };

        let rows_before = self.window_rows();
        // Keep the web search result selected only if the user selected it.
        // When it is the first result, the top result stays selected instead.
        let web_selected = self.selected > 0 && self.results.get(self.selected).is_some_and(|r| r.kind == Kind::Web);
        self.file_results = hits.into_iter().map(search::file_result).collect();
        self.merge_results();
        if web_selected {
            self.selected = self.results.iter().position(|r| r.kind == Kind::Web).unwrap_or(0);
        }
        self.selected = self.selected.min(self.results.len().saturating_sub(1));
        self.move_selection(0, false);
        if self.window_rows() != rows_before {
            self.apply_size();
        }
        self.invalidate();
    }

    fn move_selection(&mut self, delta: isize, wrap: bool) {
        let len = self.results.len() as isize;
        if len == 0 {
            return;
        }
        let target = self.selected as isize + delta;
        self.selected = if wrap {
            target.rem_euclid(len)
        } else {
            target.clamp(0, len - 1)
        } as usize;
        let rows = self.visible_rows();
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + rows {
            self.scroll = self.selected + 1 - rows;
        }
        self.invalidate();
    }

    fn activate(&mut self, admin: bool) {
        let Some(result) = self.results.get(self.selected).cloned() else {
            return;
        };
        self.perform(&result.action, &result.title, result.kind, admin);
    }

    fn perform(&mut self, action: &Action, title: &str, kind: Kind, admin: bool) {
        let outcome = match action {
            Action::Launch {
                id,
                path,
                admin: as_admin,
            } => {
                let result = launch::app(id, path.as_deref(), admin || *as_admin);
                if result.is_ok() {
                    self.history.record(id);
                    self.update_dock_apps();
                }
                result
            }
            Action::DockPin { id, name, path, pinned } => {
                let file = util::data_dir().join("dock-pins.toml");
                let mut pins = crate::dock::pins::load(&file);
                crate::dock::pins::set(
                    &mut pins,
                    crate::dock::pins::Pin {
                        id: id.clone(),
                        name: name.clone(),
                        path: path.clone(),
                    },
                    *pinned,
                );
                if let Err(error) = crate::dock::pins::save(&file, &pins) {
                    tray::notify(self.hwnd, "Could not save dock pins", &error.to_string(), true);
                    return;
                }
                if let Some(dock) = &mut self.dock {
                    dock.reload_pins();
                }
                self.leave_scope();
                return;
            }
            Action::SoundView => {
                if let Some(index) = self.surfaces.specs.iter().position(|s| s.title == "Sound") {
                    self.open_surface(index);
                }
                return;
            }
            Action::SurfaceBack => {
                self.leave_surface();
                return;
            }
            Action::Update => launch::update_settings(),
            Action::Copy(text) => system::set_clipboard(self.hwnd, text),
            Action::Open(target) => launch::open(target),
            Action::Shell { command, .. } if command.is_empty() => return,
            Action::Shell {
                command,
                admin: as_admin,
            } => launch::shell(command, admin || *as_admin),
            Action::Reveal(path) => launch::reveal(path),
            Action::None => return,
            Action::Command(command) => {
                self.run_command(command.clone());
                return;
            }
            Action::Surface(index) => {
                self.open_surface(*index);
                return;
            }
        };
        match outcome {
            Ok(()) => self.hide(),
            Err(e) if launch::is_cancelled(&e) => {}
            Err(e) => tray::notify(
                self.hwnd,
                &format!("Could not {} {}", kind.verb().to_lowercase(), title),
                &e.message(),
                true,
            ),
        }
    }

    /// Toggles and adjustments stay open and show the new state. Other
    /// commands close the launcher. Commands that lose work need a second Enter.
    fn run_command(&mut self, command: Command) {
        match &command {
            Command::RadioView(wifi) => {
                let title = if *wifi { "Wi-Fi" } else { "Bluetooth" };
                if let Some(index) = self.surfaces.specs.iter().position(|s| s.title == title) {
                    self.open_surface(index);
                }
                return;
            }
            Command::RadioSelect(id) => {
                self.select_radio(id);
                return;
            }
            Command::WifiPower(on) | Command::BluetoothPower(on) if self.radios.wifi.is_some() => {
                self.radios.request_power(*on, self.hwnd, WM_APP_COMMANDS);
                self.update_surface();
                return;
            }
            _ => {}
        }

        if let Command::Power(power) = command
            && power.needs_confirmation()
            && self.armed.as_ref() != Some(&command)
        {
            self.armed = Some(command);
            let selected = self.selected;
            self.update_results();
            self.move_selection(selected as isize, false);
            return;
        }
        self.armed = None;
        match command {
            Command::Quit => unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_APP_QUIT, WPARAM(0), LPARAM(0));
                return;
            },
            Command::WispSettings => {
                if let Err(error) = launch::settings(false) {
                    tray::notify(self.hwnd, "Could not open Settings", &error.message(), true);
                }
                self.hide();
                return;
            }
            // These need the launcher's foreground rights, so they run here.
            Command::FocusWindow(hwnd) => {
                if let Err(error) = commands::open_windows::focus(hwnd) {
                    tray::notify(self.hwnd, "Wisp", &error, true);
                }
                self.hide();
                return;
            }
            Command::WindowControl(ref target, control) => {
                if !target.valid() {
                    tray::notify(self.hwnd, "Wisp", "The original window was closed or replaced.", true);
                    return;
                }
                self.hide();
                if let Err(error) = target.run(control) {
                    tray::notify(self.hwnd, "Wisp", &error, true);
                }
                return;
            }
            Command::Power(power) => {
                self.hide();
                if let Err(error) = commands::power::run(power) {
                    tray::notify(self.hwnd, "Wisp", &error, true);
                }
                return;
            }
            _ => {}
        }
        // Show the new state now; the worker confirms it.
        surface::apply(&command, &mut self.command_state);
        match &command {
            Command::NightLight(on) => self.command_state.night_light = Some(*on),
            Command::LightMode(light) => self.command_state.color_modes = Some([*light; 2]),
            Command::WifiPower(on) => {
                if let Some(Some(wifi)) = &mut self.command_state.wifi {
                    wifi.on = *on;
                    wifi.network = wifi.network.take().filter(|_| *on);
                }
            }
            Command::BluetoothPower(on) => {
                if let Some(Some(bluetooth)) = &mut self.command_state.bluetooth {
                    bluetooth.on = *on;
                    bluetooth.connected.retain(|_| *on);
                }
            }
            Command::Volume(percent) => {
                if let Some(Some(audio)) = &mut self.command_state.audio {
                    audio.volume = *percent;
                    audio.muted = *percent == 0;
                }
            }
            Command::Mute(muted) => {
                if let Some(Some(audio)) = &mut self.command_state.audio {
                    audio.muted = *muted;
                }
            }
            Command::CloseWindow(hwnd) => self.command_state.windows.retain(|w| w.hwnd != *hwnd),
            _ => {}
        }
        let stays_open = command.stays_open();
        self.commands.run(command);
        self.commands_sent += 1;
        if !stays_open {
            self.hide();
            return;
        }
        // Reload an open list, since the command may change it.
        if let Some(drill) = self.scope.as_ref().and_then(|s| s.drill) {
            self.list = None;
            self.commands.list(drill);
        }
        let selected = self.selected;
        self.update_results();
        self.move_selection(selected as isize, false);
    }

    /// Opens the selected result's list: a command's items or the result's actions.
    fn enter_scope(&mut self) {
        if self.scope.is_some() {
            return;
        }
        let Some(item) = self.results.get(self.selected) else {
            return;
        };
        if !item.has_more() {
            return;
        }
        if let Action::Surface(index) = item.action {
            self.open_surface(index);
            return;
        }
        let (title, drill, actions) = match item.drill {
            Some(drill) => {
                self.list = None;
                self.commands.list(drill);
                (drill.title().to_string(), Some(drill), Vec::new())
            }
            None => {
                let mut actions = item.actions();
                let pins = crate::dock::pins::load(&util::data_dir().join("dock-pins.toml"));
                let pinned = matches!(&item.action, Action::Launch { id, .. } if pins.iter().any(|pin| pin.id.eq_ignore_ascii_case(id)));
                if let Some(action) = item.dock_action(pinned) {
                    actions.push(action);
                }
                if actions.is_empty() {
                    return;
                }
                (item.title.clone(), None, actions)
            }
        };
        self.scope = Some(Scope {
            title,
            drill,
            actions,
            query: self.editor.text().to_string(),
        });
        self.editor.select_all();
        self.editor.insert("");
        self.update_results();
    }

    /// Returns to the results the list was opened from. Returns false if no list is open.
    fn leave_scope(&mut self) -> bool {
        let Some(scope) = self.scope.take() else {
            return false;
        };
        self.list = None;
        self.editor.select_all();
        self.editor.insert(&scope.query);
        self.update_results();
        true
    }

    fn drain_command_events(&mut self) {
        let mut changed = self.radios.wifi.is_some();
        self.radios.take();
        while let Ok(event) = self.command_events.try_recv() {
            match event {
                commands::Event::State(mut state, icons, ran) => {
                    // The worker read this before running every command sent,
                    // so keep what the launcher shows for those.
                    if ran < self.commands_sent {
                        let shown = &self.command_state;
                        state.night_light = shown.night_light;
                        state.power_saver = shown.power_saver;
                        state.color_modes = shown.color_modes;
                        state.wifi = shown.wifi.clone();
                        state.bluetooth = shown.bluetooth.clone();
                        state.audio = shown.audio.clone();
                        // Keep the shown play state, but take a new track's details.
                        if let (Some(Some(media)), Some(Some(old))) = (&mut state.media, &shown.media) {
                            media.playing = old.playing;
                        }
                        state.outputs = shown.outputs.clone();
                        for session in &mut state.sessions {
                            if let Some(old) = shown.sessions.iter().find(|s| s.pid == session.pid) {
                                session.volume = old.volume;
                                session.muted = old.muted;
                            }
                        }
                    }
                    changed |= !icons.is_empty() || self.command_state != *state;
                    let saver_changed = self.command_state.power_saver != state.power_saver;
                    self.command_state = *state;
                    if saver_changed {
                        self.apply_theme();
                    }
                    self.icons.extend(icons);
                }
                commands::Event::List(drill, items) => {
                    if self.scope.as_ref().is_some_and(|s| s.drill == Some(drill)) {
                        self.list = Some(items);
                        changed = true;
                    }
                }
                commands::Event::Failed(error) => tray::notify(self.hwnd, "Wisp", &error, true),
            }
        }
        if changed && self.visible {
            let selected = self.selected;
            self.update_results();
            self.move_selection(selected as isize, false);
        }
    }

    fn reveal_selected(&mut self) {
        if let Some(path) = self.results.get(self.selected).and_then(ResultItem::path)
            && launch::reveal(path).is_ok()
        {
            self.hide();
        }
    }

    fn copy_selected_path(&mut self) {
        if let Some(path) = self.results.get(self.selected).and_then(ResultItem::path) {
            let _ = system::set_clipboard(self.hwnd, path);
        }
    }

    fn drain_index_events(&mut self) {
        let mut apps_changed = false;
        let mut icons_changed = false;
        while let Ok(event) = self.index_events.try_recv() {
            match event {
                IndexEvent::Apps(apps) => {
                    self.apps = apps;
                    apps_changed = true;
                }
                IndexEvent::Icons(icons) => {
                    self.icons.extend(icons);
                    icons_changed = true;
                }
            }
        }
        if apps_changed || icons_changed {
            self.update_dock_apps();
        }
        if apps_changed && self.visible {
            let selected = self.selected;
            self.update_results();
            self.move_selection(selected as isize, false);
        } else if icons_changed {
            self.invalidate();
        }
    }

    fn on_key(&mut self, vk: VIRTUAL_KEY) -> bool {
        let down = |key: VIRTUAL_KEY| unsafe { GetKeyState(key.0 as i32) < 0 };
        let (ctrl, shift) = (down(VK_CONTROL), down(VK_SHIFT));
        if self.surface.is_some() && self.on_surface_key(vk, ctrl, shift) {
            self.restart_caret();
            return true;
        }
        let page = self.list_rows() as isize;
        let mut edited = false;
        match vk {
            VK_ESCAPE => {
                if !self.leave_scope() {
                    self.hide();
                }
                return true;
            }
            VK_RETURN => {
                self.activate(ctrl && shift);
                return true;
            }
            VK_UP => self.move_on_screen(-1, true),
            VK_DOWN => self.move_on_screen(1, true),
            VK_TAB if shift => {
                self.leave_scope();
            }
            VK_TAB => self.enter_scope(),
            VK_PRIOR => self.move_on_screen(-page, false),
            VK_NEXT => self.move_on_screen(page, false),
            VK_LEFT => self.editor.left(ctrl, shift),
            VK_RIGHT => self.editor.right(ctrl, shift),
            VK_HOME => self.editor.home(shift),
            VK_END => self.editor.end(shift),
            VK_BACK if self.scope.is_some() && self.editor.text().is_empty() => {
                self.leave_scope();
            }
            VK_BACK => edited = self.editor.backspace(ctrl),
            VK_DELETE => edited = self.editor.delete(ctrl),
            VK_A if ctrl => self.editor.select_all(),
            VK_C if ctrl && shift => self.copy_selected_path(),
            VK_C if ctrl => self.copy(),
            VK_X if ctrl && self.editor.has_selection() => {
                self.copy();
                self.editor.insert("");
                edited = true;
            }
            VK_V if ctrl => {
                if let Some(text) = system::get_clipboard(self.hwnd) {
                    self.editor.insert(&text.replace(['\r', '\n'], " "));
                    edited = true;
                }
            }
            VK_E if ctrl && shift => {
                self.reveal_selected();
                return true;
            }
            _ => return false,
        }
        if edited {
            self.armed = None;
            self.update_results();
        }
        self.restart_caret();
        self.invalidate();
        true
    }

    fn copy(&mut self) {
        let text = if self.editor.has_selection() {
            Some(self.editor.selected_text())
        } else {
            match self.results.get(self.selected) {
                Some(ResultItem {
                    kind: Kind::Calc,
                    title,
                    ..
                }) => Some(title.as_str()),
                _ => None,
            }
        };
        if let Some(text) = text {
            let _ = system::set_clipboard(self.hwnd, text);
        }
    }

    fn on_char(&mut self, unit: u16) {
        if matches!(self.radios.phase, surface::radios::Phase::Password(_)) {
            if unit >= 32 && unit != 127 && self.radios.password.len() < 128 {
                self.radios.password.push(unit);
                self.update_surface();
            }
            return;
        }
        // Space presses the focused widget, unless it is part of a filter.
        if unit == u16::from(b' ') && self.surface.is_some() && self.editor.text().is_empty() {
            self.activate_surface();
            return;
        }
        if self.editor.push_utf16(unit) {
            self.armed = None;
            self.update_results();
            self.restart_caret();
        }
    }

    fn row_at(&self, y: i32) -> Option<usize> {
        let y = y as f32 * 96.0 / self.dpi as f32;
        layout::row_at(y, self.visible_rows(), self.window_h(), self.bottom()).map(|row| self.scroll + row)
    }

    /// Moves the selection by `delta` rows on screen. At the bottom of the
    /// screen the list runs upward, so up moves to the next result.
    fn move_on_screen(&mut self, delta: isize, wrap: bool) {
        let delta = if self.bottom() { -delta } else { delta };
        self.move_selection(delta, wrap);
    }

    fn content_point(&self, x: i32, y: i32) -> (i32, i32) {
        if self.morph.is_none() {
            return (x, y);
        }
        let r = self.current_rect();
        let scale = self.dpi as f32 / 96.0;
        let (ox, oy) = crate::morph::content_offset(
            (r.right - r.left) as f32,
            (r.bottom - r.top) as f32,
            layout::WIDTH * scale,
            self.window_h() * scale,
        );
        ((x as f32 - ox).round() as i32, (y as f32 - oy).round() as i32)
    }

    fn on_mouse_move(&mut self, x: i32, y: i32) {
        // Windows also sends mouse moves when the launcher moves under the cursor.
        // Compare screen positions so resizing and morphing keep the selection.
        let Some(position) = cursor_pos() else {
            return;
        };
        if !mouse_moved(&mut self.last_mouse, position) {
            return;
        }
        if self.surface.is_some() {
            if let Some(index) = self.widget_at(x, y) {
                self.focus_widget(index);
            }
            return;
        }
        if let Some(row) = self.row_at(y)
            && row != self.selected
        {
            self.selected = row;
            self.invalidate();
        }
    }

    fn on_click(&mut self, x: i32, y: i32) {
        if self.surface.is_some() {
            self.on_surface_click(x, y);
            return;
        }
        if let Some(row) = self.row_at(y) {
            self.selected = row;
            self.activate(false);
        }
    }

    fn restart_caret(&mut self) {
        self.caret_visible = true;
        unsafe {
            SetTimer(Some(self.hwnd), CARET_TIMER, GetCaretBlinkTime(), None);
        }
        self.invalidate();
    }

    fn invalidate(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn paint(&mut self) {
        let _span = util::perf::Span::new("paint");
        let opacity = self.morph_opacity();
        let content_size = self.morph.as_ref().map(|_| (layout::WIDTH, self.window_h()));
        let text = self.editor.text();
        let frame = Frame {
            palette: &self.palette,
            text,
            caret: util::utf16_offset(text, self.editor.caret()),
            anchor: util::utf16_offset(text, self.editor.anchor()),
            caret_visible: self.caret_visible,
            placeholder: if self.scope.is_some() || self.surface.is_some() {
                "Filter"
            } else {
                PLACEHOLDER
            },
            chip: match (&self.scope, &self.surface) {
                (_, Some(open)) => self.surfaces.specs.get(open.index).map(|spec| spec.title.as_str()),
                (Some(scope), None) => Some(scope.title.as_str()),
                (None, None) => None,
            },
            results: &self.results,
            selected: self.selected,
            scroll: self.scroll,
            rows: self.visible_rows(),
            icons: &self.icons,
            surface: self.surface.as_ref().map(|open| SurfaceFrame {
                widgets: &open.widgets,
                rects: &open.rects,
                focus: open.focus,
                stop: open.stop,
                scroll: open.scroll,
                rows: self.list_rows(),
            }),
            bottom: self.bottom(),
            opacity: crate::morph::fades(opacity).1,
            dock_opacity: crate::morph::fades(opacity).0,
            content_size,
            radius: crate::morph::radius(opacity),
        };
        if let Err(e) = self.renderer.draw(self.hwnd, &frame, |rt| {
            if crate::morph::fades(opacity).0 > 0.0
                && let Some(dock) = &mut self.dock
            {
                let size = unsafe { rt.GetSize() };
                let rect = dock.resting_rect();
                let scale = self.dpi as f32 / 96.0;
                let dock_height = (rect.bottom - rect.top) as f32 / scale;
                let (x, y) = crate::morph::content_offset(
                    size.width,
                    size.height,
                    (rect.right - rect.left) as f32 / scale,
                    dock_height,
                );
                unsafe {
                    rt.SetTransform(&windows_numerics::Matrix3x2::translation(x, y));
                }
                let result = dock.draw_on(rt);
                unsafe {
                    rt.SetTransform(&windows_numerics::Matrix3x2::identity());
                }
                result
            } else {
                Ok(())
            }
        }) {
            eprintln!("could not draw launcher: {e}");
        }
    }

    fn on_tray_command(&mut self, cmd: u32) {
        match cmd {
            tray::CMD_OPEN => self.show(),
            tray::CMD_RESCAN => {
                self.indexer.rescan();
                self.last_scan = Instant::now();
            }
            tray::CMD_SETTINGS => {
                if let Err(error) = launch::settings(false) {
                    tray::notify(self.hwnd, "Could not open Settings", &error.message(), true);
                }
            }
            tray::CMD_CONFIG => {
                let path = Config::path();
                let path = path.to_string_lossy();
                // Notepad can edit the config if Windows cannot open .toml files.
                if launch::open(&path).is_err() {
                    let _ = launch::notepad(&path);
                }
            }
            tray::CMD_AUTOSTART => {
                if let Err(e) = system::set_autostart(!system::autostart_enabled()) {
                    tray::notify(self.hwnd, "Could not change Start with Windows", &e.message(), true);
                }
            }
            // Defer destruction until this handler releases the launcher borrow.
            // WM_DESTROY needs to borrow the launcher for shutdown.
            tray::CMD_QUIT => unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            },
            _ => {}
        }
    }

    /// Reloads the surface library, reporting new problems with the user's files.
    fn load_surfaces(&mut self) {
        let _span = util::perf::Span::new("surfaces");
        self.surfaces.reload();
        let new: Vec<&String> = self
            .surfaces
            .errors
            .iter()
            .filter(|e| !self.surface_errors.contains(e))
            .collect();
        if !new.is_empty() {
            let message = new.iter().map(|e| e.as_str()).collect::<Vec<_>>().join("\n");
            tray::notify(self.hwnd, "Wisp surfaces", &message, true);
        }
        self.surface_errors = self.surfaces.errors.clone();
    }

    fn open_surface(&mut self, index: usize) {
        if self.surfaces.specs.get(index).is_none() {
            return;
        }
        self.leave_scope();
        let radio = self.surfaces.specs.get(index).and_then(|s| {
            s.parts.iter().find_map(|p| match p {
                surface::Part::Networks => Some(true),
                surface::Part::Devices => Some(false),
                _ => None,
            })
        });
        let parent = surface::parent_index(&self.surfaces.specs, self.surface.as_ref().map(|s| s.index), index);
        let parent_focus = self
            .surface
            .as_ref()
            .filter(|s| Some(s.index) == parent)
            .and_then(|s| s.widgets.get(s.focus))
            .map(|w| w.id.clone());
        let query = self
            .surface
            .as_ref()
            .map(|s| s.query.clone())
            .unwrap_or_else(|| self.editor.text().to_string());
        self.radios.close();
        if let Some(wifi) = radio {
            self.radios.open(wifi, self.hwnd, WM_APP_COMMANDS);
        }
        let rows_before = self.window_rows();
        self.surface = Some(OpenSurface {
            index,
            parent,
            parent_focus,
            widgets: Vec::new(),
            rects: Vec::new(),
            focus: 0,
            stop: 0,
            scroll: 0.0,
            query,
        });
        self.editor.select_all();
        self.editor.insert("");
        self.results.clear();
        self.update_surface();
        if self.window_rows() != rows_before {
            self.apply_size();
        }
        if radio.is_none() {
            self.commands.refresh();
        }
        unsafe {
            SetTimer(Some(self.hwnd), SURFACE_TIMER, SURFACE_REFRESH_MS, None);
        }
        self.invalidate();
    }

    /// Returns to the results the surface was opened from. Returns false if no surface is open.
    fn leave_surface(&mut self) -> bool {
        let Some(open) = self.surface.take() else {
            return false;
        };
        self.radios.close();
        if let Some(parent) = open.parent {
            self.editor.select_all();
            self.editor.insert(&open.query);
            self.open_surface(parent);
            if let Some(id) = open.parent_focus
                && let Some(index) = self
                    .surface
                    .as_ref()
                    .and_then(|s| s.widgets.iter().position(|w| w.id == id))
            {
                self.focus_widget(index);
            }
            return true;
        }
        unsafe {
            let _ = KillTimer(Some(self.hwnd), SURFACE_TIMER);
        }
        self.editor.select_all();
        self.editor.insert(&open.query);
        self.update_results();
        true
    }

    /// Resolves the open surface against the latest state, keeping the focus
    /// on the same widget.
    fn update_surface(&mut self) {
        let Some(open) = &mut self.surface else {
            return;
        };
        let Some(spec) = self.surfaces.specs.get(open.index) else {
            return;
        };
        let focused = open
            .widgets
            .get(open.focus)
            .map(|w| (w.id.clone(), w.command_at(open.stop).cloned()));
        open.widgets = if self.radios.wifi.is_some() {
            self.radios.widgets(self.editor.text())
        } else {
            surface::resolve(spec, &self.command_state, self.editor.text())
        };
        if spec.title == "Sound"
            && open
                .parent
                .and_then(|index| self.surfaces.specs.get(index))
                .is_some_and(|parent| parent.title == "Now")
        {
            open.widgets.push(surface::back_widget());
        }
        if let Some(Some(media)) = &self.command_state.media
            && let Some(app) = self.apps.iter().find(|app| app.name.eq_ignore_ascii_case(&media.app))
            && let Some(widget) = open
                .widgets
                .iter_mut()
                .find(|w| w.quick == Some(surface::quick::Slot::Media))
        {
            widget.icon = Some(app.id.clone());
        }
        if let Some(armed) = &self.armed {
            let label = open
                .widgets
                .iter()
                .find(|w| w.activate(0) == Some(Action::Command(armed.clone())))
                .map(|w| w.label.clone());
            if let Some(label) = label
                && let Some(hint) = open
                    .widgets
                    .iter_mut()
                    .find(|w| w.quick == Some(surface::quick::Slot::Hint))
            {
                hint.label = format!("Press Enter again to {}", label.to_lowercase());
                hint.detail = "confirm".into();
            }
        }
        open.rects = nav::layout(&open.widgets, crate::render::surface_width());
        let same = focused
            .as_ref()
            .and_then(|(id, _)| open.widgets.iter().position(|w| &w.id == id));
        let moved = match same {
            Some(index) => {
                open.focus = index;
                // Options can reorder, such as the default output moving first.
                let widget = &open.widgets[index];
                if let Some(stop) = focused.and_then(|(_, command)| widget.stop_of(&command?)) {
                    open.stop = stop;
                }
                open.stop = open.stop.min(widget.stops().saturating_sub(1));
                false
            }
            None => {
                open.focus = surface::first_control(&open.widgets);
                open.stop = open.widgets.get(open.focus).map_or(0, Widget::first_stop);
                true
            }
        };
        self.results.clear();
        // Keep a scroll position the user chose unless the focus moved.
        if moved {
            self.scroll_surface_to_focus();
        } else {
            self.clamp_surface_scroll();
        }
        self.invalidate();
    }

    fn clamp_surface_scroll(&mut self) {
        let view_h = self.view_height();
        if let Some(open) = &mut self.surface {
            let max = (nav::content_height(&open.rects) - view_h).max(0.0);
            open.scroll = open.scroll.clamp(0.0, max);
        }
    }

    fn view_height(&self) -> f32 {
        self.list_rows() as f32 * layout::ROW_H
    }

    fn scroll_surface_to_focus(&mut self) {
        let view_h = self.view_height();
        if let Some(open) = &mut self.surface {
            let max = (nav::content_height(&open.rects) - view_h).max(0.0);
            if let Some(rect) = open.rects.get(open.focus) {
                open.scroll = nav::scroll_to(rect, open.scroll, view_h);
            }
            open.scroll = open.scroll.clamp(0.0, max);
        }
    }

    fn focus_widget(&mut self, index: usize) {
        let Some(open) = &mut self.surface else {
            return;
        };
        if index == open.focus || index >= open.widgets.len() {
            return;
        }
        open.focus = index;
        open.stop = open.widgets[index].first_stop();
        self.scroll_surface_to_focus();
        self.invalidate();
    }

    /// Handles keys while a surface is open. Returns false for keys that edit the filter.
    fn on_surface_key(&mut self, vk: VIRTUAL_KEY, ctrl: bool, shift: bool) -> bool {
        if let surface::radios::Phase::Password(name) = &self.radios.phase {
            let name = name.clone();
            match vk {
                VK_ESCAPE => {
                    self.radios.phase.cancel();
                    self.radios.password.fill(0);
                    self.radios.password.clear();
                }
                VK_BACK => {
                    if let Some(last) = self.radios.password.pop()
                        && (0xDC00..=0xDFFF).contains(&last)
                    {
                        self.radios.password.pop();
                    }
                }
                VK_V if ctrl => {
                    if let Some(text) = system::get_clipboard(self.hwnd) {
                        self.radios.password.extend(
                            text.chars()
                                .filter(|c| !c.is_control())
                                .collect::<String>()
                                .encode_utf16()
                                .take(128 - self.radios.password.len()),
                        );
                    }
                }
                VK_RETURN if !self.radios.password.is_empty() => {
                    if let Some(mut network) = self
                        .radios
                        .networks
                        .as_ref()
                        .and_then(|n| n.list.iter().find(|n| n.name == name))
                        .cloned()
                    {
                        network.profile = None;
                        let password = String::from_utf16_lossy(&self.radios.password);
                        self.radios.password.fill(0);
                        self.radios.password.clear();
                        self.radios.phase.submit(true);
                        self.radios.start(
                            surface::radios::Job::Network(network, Some(password)),
                            self.hwnd,
                            WM_APP_COMMANDS,
                        );
                    }
                }
                _ => {}
            }
            self.update_surface();
            return true;
        }
        let Some(open) = &self.surface else {
            return false;
        };
        let count = open.widgets.len();
        let focus = open.focus;
        match vk {
            VK_ESCAPE => {
                self.leave_surface();
            }
            VK_BACK if self.editor.text().is_empty() => {
                self.leave_surface();
            }
            VK_RETURN => self.activate_surface(),
            VK_TAB if count > 0 => {
                let next = if shift { focus + count - 1 } else { focus + 1 } % count;
                self.focus_widget(next);
            }
            VK_UP | VK_DOWN => {
                let direction = if vk == VK_UP { Direction::Up } else { Direction::Down };
                if let Some(next) = nav::control_neighbour(&open.widgets, &open.rects, focus, direction) {
                    self.focus_widget(next);
                }
            }
            VK_LEFT | VK_RIGHT => {
                let step: i32 = if vk == VK_LEFT { -1 } else { 1 };
                let Some(widget) = open.widgets.get(focus) else {
                    return true;
                };
                match &widget.input {
                    Input::Slider { value, target, .. } => {
                        let by = if ctrl { 1 } else { surface::STEP } as i32;
                        let value = (*value as i32 + step * by).clamp(0, 100) as u32;
                        self.run_command(target.command(value));
                    }
                    Input::Choice { .. } | Input::Buttons { .. }
                        if (0..widget.stops() as i32).contains(&(open.stop as i32 + step)) =>
                    {
                        if let Some(open) = &mut self.surface {
                            open.stop = (open.stop as i32 + step) as usize;
                        }
                        self.invalidate();
                    }
                    _ => {
                        let direction = if step < 0 { Direction::Left } else { Direction::Right };
                        if let Some(next) = nav::control_neighbour(&open.widgets, &open.rects, focus, direction) {
                            self.focus_widget(next);
                        }
                    }
                }
            }
            VK_PRIOR | VK_NEXT => {
                let view_h = self.view_height();
                if let Some(open) = &mut self.surface {
                    let max = (nav::content_height(&open.rects) - view_h).max(0.0);
                    let by = if vk == VK_PRIOR { -view_h } else { view_h };
                    open.scroll = (open.scroll + by).clamp(0.0, max);
                }
                self.invalidate();
            }
            _ => return false,
        }
        true
    }

    /// Runs what the focused widget does, such as switching Wi-Fi off.
    fn activate_surface(&mut self) {
        let Some(open) = &self.surface else {
            return;
        };
        let Some(widget) = open.widgets.get(open.focus) else {
            return;
        };
        if let Some(action) = widget.activate(open.stop) {
            let label = widget.label.clone();
            self.perform(&action, &label, Kind::Command, false);
        }
    }

    fn select_radio(&mut self, id: &str) {
        use surface::radios::{Job, Phase};
        if self.radios.busy() || matches!(self.radios.phase, Phase::Password(_)) {
            return;
        }
        if self.radios.wifi == Some(true) {
            let network = self
                .radios
                .networks
                .as_ref()
                .and_then(|n| n.list.iter().find(|n| n.name == id))
                .cloned();
            if let Some(network) = network
                && self.radios.phase.select(&network)
            {
                self.radios
                    .start(Job::Network(network, None), self.hwnd, WM_APP_COMMANDS);
            }
        } else if let Some(device) = self.radios.devices.iter().find(|d| d.id == id).cloned() {
            if matches!(&self.radios.phase, Phase::Failed(failed, _) if failed == id) {
                let _ = launch::open("ms-settings:bluetooth");
            } else if let Some(endpoint) = device.audio_id {
                self.radios.phase = Phase::Pending(device.id);
                self.radios
                    .start(Job::Audio(endpoint, !device.connected), self.hwnd, WM_APP_COMMANDS);
            } else {
                let _ = launch::open("ms-settings:bluetooth");
            }
        }
        self.update_surface();
    }

    /// Converts window pixels to DIPs relative to the surface's top-left corner.
    fn surface_point(&self, x: i32, y: i32) -> Option<(f32, f32)> {
        let open = self.surface.as_ref()?;
        let scale = 96.0 / self.dpi as f32;
        let (ox, oy) = crate::render::surface_origin(self.bottom());
        let (x, y) = (x as f32 * scale, y as f32 * scale);
        if y < oy || y > oy + self.view_height() {
            return None;
        }
        Some((x - ox, y - oy + open.scroll))
    }

    fn widget_at(&self, x: i32, y: i32) -> Option<usize> {
        let (sx, sy) = self.surface_point(x, y)?;
        self.surface.as_ref()?.rects.iter().position(|r| r.contains(sx, sy))
    }

    fn on_surface_click(&mut self, x: i32, y: i32) {
        let Some(index) = self.widget_at(x, y) else {
            return;
        };
        self.focus_widget(index);
        let scale = 96.0 / self.dpi as f32;
        let stop = self
            .renderer
            .stop_at(x as f32 * scale, y as f32 * scale)
            .filter(|(widget, _)| *widget == index)
            .map(|(_, stop)| stop);
        if self.surface_point(x, y).is_none() {
            return;
        }
        let Some(open) = &mut self.surface else {
            return;
        };
        match &open.widgets[index].input {
            Input::Slider { .. } => {
                // A press on the track starts a drag instead; this is the
                // speaker or the name, which mutes as Enter does.
                if let Some(Action::Command(command)) = open.widgets[index].activate(0) {
                    self.run_command(command);
                }
            }
            Input::Choice { .. } | Input::Buttons { .. } => {
                if let Some(stop) = stop {
                    open.stop = stop;
                    self.activate_surface();
                }
            }
            _ => self.activate_surface(),
        }
    }

    /// Starts dragging a slider pressed at window point (`x`, `y`): it jumps
    /// to the press and follows the mouse until the button comes up.
    fn press_slider(&mut self, x: i32, y: i32) -> bool {
        let Some(index) = self.widget_at(x, y) else {
            return false;
        };
        let Some(open) = &self.surface else {
            return false;
        };
        let widget = &open.widgets[index];
        if !matches!(widget.input, Input::Slider { .. }) {
            return false;
        }
        // The speaker and the name are not the track: a click there mutes.
        let Some((sx, _)) = self.surface_point(x, y) else {
            return false;
        };
        if sx < nav::slider_track(&open.rects[index], widget.quick.is_some()).0 - SLIDER_GRAB {
            return false;
        }
        self.slider_drag = Some((widget.id.clone(), None));
        self.focus_widget(index);
        self.drag_slider(x);
        true
    }

    /// Moves the dragged slider to window x coordinate `x`, which may be
    /// outside the slider or the window.
    fn drag_slider(&mut self, x: i32) {
        let (Some((id, sent)), Some(open)) = (&self.slider_drag, &self.surface) else {
            return;
        };
        let Some(index) = open.widgets.iter().position(|w| &w.id == id) else {
            return;
        };
        let Input::Slider { value, muted, target } = &open.widgets[index].input else {
            return;
        };
        let (ox, _) = crate::render::surface_origin(self.bottom());
        let sx = x as f32 * 96.0 / self.dpi as f32 - ox;
        let new = nav::slider_value(&open.rects[index], sx, open.widgets[index].quick.is_some());
        // Compare with the value last sent, not the shown one, which a device
        // that snaps to coarse steps can move back. The first press also
        // unmutes, even at the shown value.
        let changed = match sent {
            Some(sent) => new != *sent,
            None => new != *value || (*muted && new > 0),
        };
        if changed {
            let command = target.command(new);
            if let Some((_, sent)) = &mut self.slider_drag {
                *sent = Some(new);
            }
            self.run_command(command);
        }
    }

    fn on_surface_wheel(&mut self, up: bool) {
        let view_h = self.view_height();
        if let Some(open) = &mut self.surface {
            let max = (nav::content_height(&open.rects) - view_h).max(0.0);
            open.scroll = (open.scroll + if up { -48.0 } else { 48.0 }).clamp(0.0, max);
        }
        self.invalidate();
    }

    fn surface_tick(&mut self) {
        if self.visible && self.surface.is_some() {
            if self.radios.wifi.is_some() {
                self.radios.take();
                self.radios.refresh(self.hwnd, WM_APP_COMMANDS);
            } else {
                self.commands.refresh();
            }
            // The clock changes without new state.
            self.update_surface();
        }
    }

    /// Each step can wait on Explorer or another thread, so a trace times
    /// them apart.
    fn shutdown(&mut self) {
        {
            let _span = util::perf::Span::new("quit_win_key");
            self.win_key_hook = None;
        }
        {
            let _span = util::perf::Span::new("quit_dock");
            self.dock = None;
        }
        {
            let _span = util::perf::Span::new("quit_taskbar");
            if let Some(Err(e)) = self.taskbar.take().map(TaskbarWorker::shutdown) {
                eprintln!("could not restore the taskbar: {e}");
            }
        }
        // Removed last, so Windows works the work area out again from the
        // restored taskbar and the remaining app bars. Waits, so the space
        // is back before Wisp exits.
        if let Some(space) = self.dock_space.take() {
            let _span = util::perf::Span::new("quit_dock_space");
            space.close();
        }
        unsafe {
            let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY_ID);
        }
        let _span = util::perf::Span::new("quit_tray_icon");
        tray::remove(self.hwnd);
    }
}

fn loword(v: usize) -> u32 {
    (v & 0xFFFF) as u32
}

fn mouse_pos(lparam: LPARAM) -> (i32, i32) {
    (
        (lparam.0 & 0xFFFF) as i16 as i32,
        ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
    )
}

fn cursor_pos() -> Option<(i32, i32)> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.ok().map(|()| (point.x, point.y))
}

fn mouse_moved(last: &mut Option<(i32, i32)>, position: (i32, i32)) -> bool {
    last.replace(position).is_some_and(|previous| previous != position)
}

// Run OLE without borrowing the launcher: its modal loop dispatches window messages.
fn run_drag(hwnd: HWND, payload: Payload) {
    unsafe {
        let _ = ReleaseCapture();
    }
    let Ok(data) = payload.data_object() else {
        return;
    };
    let _ = payload.set_image(&data);
    DRAGGING.with(|d| d.set(true));
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    let effect = unsafe { SHDoDragDrop(Some(hwnd), &data, None, payload.effect()) };
    // Restore the same query on cancellation. A completed drop uses the normal
    // hide path, including the return morph into the dock.
    with_launcher(|l| {
        if effect.is_ok_and(|effect| effect != DROPEFFECT_NONE) {
            l.hide();
        }
        if l.visible || l.morph.is_some() {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                if l.visible {
                    let _ = SetForegroundWindow(hwnd);
                    let _ = SetFocus(Some(hwnd));
                }
            }
            l.invalidate();
        }
    });
    DRAGGING.with(|d| d.set(false));
}

fn replay_pending_messages() {
    loop {
        let next = PENDING_MESSAGES.with(|q| q.borrow_mut().pop());
        let Some((hwnd, msg, wp, lp)) = next else {
            break;
        };
        unsafe {
            let _ = PostMessageW(Some(hwnd), msg, wp, lp);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(filtered) = (unsafe { crate::theme::filter_broadcast(msg, wparam, lparam) }) else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    if filtered != msg {
        return unsafe { wndproc(hwnd, filtered, wparam, LPARAM(0)) };
    }
    // Reload can replace/drop Dock, and quit destroys it. A standalone dock menu
    // borrows State without borrowing Launcher, so delay ownership changes too.
    if matches!(msg, WM_APP_RELOAD | WM_APP_QUIT)
        && LAUNCHER.with(|cell| {
            cell.try_borrow().ok().is_some_and(|launcher| {
                launcher.as_ref().and_then(|l| l.dock.as_ref()).is_some_and(|dock| {
                    dock.defer_owner_message(
                        if msg == WM_APP_RELOAD {
                            "reload_owner"
                        } else {
                            "quit_owner"
                        },
                        msg,
                        wparam,
                        lparam,
                    )
                })
            })
        })
    {
        return LRESULT(0);
    }
    let busy = LAUNCHER.with(|cell| cell.try_borrow_mut().is_err());
    if busy
        && (Dock::owns_message(msg, wparam)
            || dock::retain_message(msg)
            || matches!(
                msg,
                WM_HOTKEY
                    | WM_APP_SHOW
                    | WM_APP_QUIT
                    | WM_APP_RELOAD
                    | WM_APP_INDEX
                    | WM_APP_FILES
                    | WM_APP_COMMANDS
                    | WM_APP_FRAME
                    | WM_CLOSE
                    | dock::WM_SHOW_NOW
                    | dock::WM_SHOW_LAUNCHER
                    | dock::WM_DOCK_SHOW_TASKBAR
                    | taskbar::WM_TASKBAR_SHOW
                    | taskbar::WM_RECOVERY_DONE
            )
            || msg == TASKBAR_CREATED.load(Ordering::Relaxed))
    {
        // These handlers never consume the ephemeral broadcast/DPI payload.
        let lp = if matches!(msg, WM_DPICHANGED | WM_SETTINGCHANGE | WM_POWERBROADCAST | WM_INPUT) {
            LPARAM(0)
        } else {
            lparam
        };
        let deferred_msg = if msg == WM_INPUT { dock::WM_DOCK_WAKE } else { msg };
        PENDING_MESSAGES.with(|q| {
            let mut q = q.borrow_mut();
            let key = (deferred_msg, wparam.0);
            let value = (hwnd, deferred_msg, wparam, lp);
            if msg == WM_HOTKEY {
                q.append(key, value);
            } else {
                q.push(key, value);
            }
        });
        // Our WM_CLOSE handler hides Wisp; the default would destroy it.
        if msg == WM_CLOSE {
            return LRESULT(0);
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let result = unsafe { wndproc_inner(hwnd, msg, wparam, lparam) };
    if !busy {
        replay_pending_messages();
    }
    result
}

unsafe fn wndproc_inner(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // The dock's app menu lands here when the dock shares the launcher's window.
    if DRAGGING.with(Cell::get)
        && matches!(
            msg,
            WM_ACTIVATE
                | WM_HOTKEY
                | WM_APP_SHOW
                | WM_KEYDOWN
                | WM_SYSKEYDOWN
                | WM_CHAR
                | WM_MOUSEMOVE
                | WM_LBUTTONDOWN
                | WM_LBUTTONUP
                | WM_RBUTTONUP
                | WM_MOUSEWHEEL
                | WM_MOUSEHWHEEL
        )
    {
        return LRESULT(0);
    }
    let dock_message = with_launcher(|l| {
        l.unified()
            && (Dock::owns_message(msg, wparam)
                || !l.visible
                    && l.morph.is_none()
                    && matches!(
                        msg,
                        WM_PAINT
                            | WM_MOUSEMOVE
                            | WM_MOUSELEAVE
                            | WM_MOUSEACTIVATE
                            | WM_CAPTURECHANGED
                            | WM_LBUTTONDOWN
                            | WM_LBUTTONUP
                            | WM_MBUTTONUP
                            | WM_RBUTTONUP
                            | WM_MOUSEWHEEL
                            | WM_MOUSEHWHEEL
                            | WM_NCACTIVATE
                    ))
    })
    .unwrap_or(false);
    if dock_message {
        return with_launcher(|l| l.dock.as_ref().unwrap().dispatch(msg, wparam, lparam)).unwrap_or(LRESULT(0));
    }
    match msg {
        // DWM needs the frame styles for acrylic. Make the full window client area.
        WM_NCCALCSIZE if wparam.0 != 0 => return LRESULT(0),
        // Keep the activation state but never paint the caption. It lands on
        // the client area, as a "Wisp" title strip across the top of the dock.
        // This also covers the dock's menus: while one is open the launcher is
        // borrowed, so the dock's own handler above never sees the message.
        WM_NCACTIVATE => return unsafe { DefWindowProcW(hwnd, msg, wparam, LPARAM(-1)) },
        WM_NCHITTEST => return LRESULT(HTCLIENT as isize),
        WM_HOTKEY => {
            util::perf::input("hotkey_to_content");
            if !crate::native_settings::record_hotkey(lparam) {
                with_launcher(Launcher::toggle);
            }
        }
        crate::channel::NATIVE_SETTINGS_MESSAGE => {
            if let Err(error) = crate::native_settings::open(wparam.0) {
                tray::notify(hwnd, "Could not open native Settings", &error.message(), true);
            }
        }
        WM_APP_SHOW => {
            with_launcher(Launcher::show);
        }
        WM_TIMER if capture::owns_timer(wparam.0) => capture::on_timer(hwnd, wparam.0),
        WM_APP_QUIT => unsafe {
            let _ = DestroyWindow(hwnd);
        },
        WM_APP_RELOAD => {
            with_launcher(|l| {
                l.reload_config_if_changed();
                l.read_update_notice();
                if let Some(dock) = &mut l.dock {
                    dock.reload_pins();
                }
            });
        }
        crate::update_notice::MESSAGE => {
            with_launcher(Launcher::read_update_notice);
        }
        WM_TIMER if wparam.0 == UPDATE_TIMER => {
            unsafe {
                SetTimer(Some(hwnd), UPDATE_TIMER, 86_400_000, None);
            }
            with_launcher(|l| {
                if l.config.check_for_updates
                    && !crate::channel::NIGHTLY
                    && let Ok(exe) = std::env::current_exe()
                {
                    use std::os::windows::process::CommandExt;
                    let _ = std::process::Command::new(exe)
                        .arg("--check-updates")
                        .creation_flags(0x08000000)
                        .spawn();
                }
            });
        }
        WM_APP_FRAME => {
            PACER.with(|pacer| {
                if let Some(pacer) = pacer.borrow().as_ref() {
                    pacer.pending.store(false, Ordering::Release);
                }
            });
            with_launcher(|l| {
                l.step_morph();
                if let Some(dock) = &mut l.dock {
                    dock.frame();
                }
            });
            // Also inside a modal loop, where the main loop doesn't run.
            sync_frames();
        }
        WM_APP_INDEX => with_launcher_or_requeue(hwnd, msg, wparam, lparam, Launcher::drain_index_events),
        WM_APP_FILES => with_launcher_or_requeue(hwnd, msg, wparam, lparam, Launcher::drain_file_results),
        WM_APP_COMMANDS => with_launcher_or_requeue(hwnd, msg, wparam, lparam, Launcher::drain_command_events),
        WM_ACTIVATE if loword(wparam.0) == WA_INACTIVE => {
            with_launcher_or_requeue(hwnd, msg, wparam, lparam, Launcher::hide)
        }
        WM_DPICHANGED => {
            with_launcher(|l| {
                if let Some(dock) = &l.dock {
                    dock.dispatch(msg, wparam, lparam);
                }
                l.on_dpi_changed(loword(wparam.0));
            });
            return LRESULT(0);
        }
        // The closed launcher's window is the dock's, and a menu can leave it
        // in front. Keys typed then must not edit a launcher no one sees.
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_CHAR if with_launcher(|l| !l.visible) == Some(true) => {}
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            // Holding Enter must not toggle a radio again after its worker finishes.
            if wparam.0 == VK_RETURN.0 as usize
                && lparam.0 & (1 << 30) != 0
                && with_launcher(|l| l.radios.wifi.is_some()) == Some(true)
            {
                return LRESULT(0);
            }
            if with_launcher(|l| l.on_key(VIRTUAL_KEY(wparam.0 as u16))) == Some(true) {
                return LRESULT(0);
            }
        }
        WM_CHAR => {
            util::perf::input("key_to_content");
            with_launcher(|l| l.on_char(wparam.0 as u16));
            return LRESULT(0);
        }
        // Suppress the Windows beep for Alt shortcuts handled by the launcher.
        WM_SYSCHAR => return LRESULT(0),
        WM_RBUTTONUP => {
            let (_, y) = mouse_pos(lparam);
            with_launcher(|l| {
                if l.visible
                    && l.surface.is_none()
                    && l.morph.is_none()
                    && let Some(row) = l.row_at(y)
                    && row < l.results.len()
                {
                    l.move_selection(row as isize - l.selected as isize, false);
                    l.enter_scope();
                    l.invalidate();
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let point = mouse_pos(lparam);
            with_launcher(|l| {
                l.drag_consumed = false;
                l.slider_drag = None;
                if l.visible && l.surface.is_some() && l.morph.is_none() {
                    let (x, y) = l.content_point(point.0, point.1);
                    if l.press_slider(x, y) {
                        l.drag_press = None;
                        unsafe {
                            SetCapture(hwnd);
                        }
                        return;
                    }
                }
                l.drag_press = if l.visible && l.surface.is_none() && l.morph.is_none() {
                    l.row_at(point.1)
                        .and_then(|row| l.results.get(row))
                        .and_then(Payload::from_result)
                        .map(|payload| (point, payload))
                } else {
                    None
                };
                if l.drag_press.is_some() {
                    unsafe {
                        SetCapture(hwnd);
                    }
                }
            });
        }
        WM_CAPTURECHANGED => {
            with_launcher(|l| {
                l.drag_press = None;
                l.slider_drag = None;
            });
        }
        WM_MOUSEMOVE => {
            let (x, y) = mouse_pos(lparam);
            let payload = with_launcher(|l| {
                if l.slider_drag.is_some() {
                    if wparam.0 & 1 == 0 {
                        // The button-up went elsewhere.
                        l.slider_drag = None;
                        unsafe {
                            let _ = ReleaseCapture();
                        }
                    } else {
                        let (x, _) = l.content_point(x, y);
                        l.drag_slider(x);
                        return None;
                    }
                }
                if wparam.0 & 1 == 0 {
                    l.drag_press = None;
                } else if let Some((start, _)) = l.drag_press.as_ref() {
                    let size = unsafe {
                        (
                            GetSystemMetricsForDpi(SM_CXDRAG, l.dpi),
                            GetSystemMetricsForDpi(SM_CYDRAG, l.dpi),
                        )
                    };
                    if drag::crossed_threshold(*start, (x, y), size) {
                        l.drag_consumed = true;
                        return l.drag_press.take().map(|(_, payload)| payload);
                    }
                }
                let (x, y) = l.content_point(x, y);
                l.on_mouse_move(x, y);
                None
            })
            .flatten();
            if let Some(payload) = payload {
                run_drag(hwnd, payload);
                return LRESULT(0);
            }
        }
        WM_LBUTTONUP => {
            let (x, y) = mouse_pos(lparam);
            with_launcher(|l| {
                if l.slider_drag.is_some() {
                    let (x, _) = l.content_point(x, y);
                    l.drag_slider(x);
                    l.slider_drag = None;
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    return;
                }
                let consumed = std::mem::take(&mut l.drag_consumed);
                let captured = l.drag_press.take().is_some();
                if captured {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                }
                let mut rect = RECT::default();
                let inside = !captured
                    || unsafe { GetClientRect(hwnd, &mut rect).is_ok() && PtInRect(&rect, POINT { x, y }).as_bool() };
                if !consumed && inside {
                    let (x, y) = l.content_point(x, y);
                    l.on_click(x, y);
                }
            });
        }
        WM_MOUSEWHEEL => {
            let delta = (wparam.0 >> 16) as u16 as i16;
            with_launcher(|l| {
                if l.surface.is_some() {
                    l.on_surface_wheel(delta > 0);
                } else {
                    l.move_on_screen(if delta > 0 { -1 } else { 1 }, false);
                }
            });
        }
        WM_TIMER if wparam.0 == SURFACE_TIMER => {
            with_launcher(Launcher::surface_tick);
        }
        WM_TIMER if wparam.0 == CARET_TIMER => {
            with_launcher(|l| {
                l.caret_visible = !l.caret_visible;
                l.invalidate();
            });
        }
        WM_PAINT => unsafe {
            let mut ps = PAINTSTRUCT::default();
            BeginPaint(hwnd, &mut ps);
            with_launcher(Launcher::paint);
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        },
        WM_ERASEBKGND => return LRESULT(1),
        // Battery saver and theme changes can turn transparency off.
        WM_THEMECHANGED | WM_POWERBROADCAST => {
            with_launcher(|l| {
                l.apply_theme();
                if msg == WM_POWERBROADCAST {
                    l.commands.refresh();
                }
            });
        }
        WM_SETTINGCHANGE => {
            // Explorer waits for every window while it broadcasts this, and
            // the taskbar hider asks Explorer for its state: let it go first.
            unsafe {
                let _ = ReplyMessage(LRESULT(0));
            }
            with_launcher(|l| {
                l.on_taskbar_message(msg);
            });
        }
        WM_DISPLAYCHANGE | taskbar::WM_TASKBAR_SHOW | taskbar::WM_RECOVERY_DONE => {
            if msg == WM_DISPLAYCHANGE {
                with_launcher(|l| {
                    if let Some(dock) = &l.dock {
                        dock.dispatch(msg, wparam, lparam);
                    }
                });
            }
            unsafe {
                let _ = ReplyMessage(LRESULT(0));
            }
            with_launcher(|l| {
                l.on_taskbar_message(msg);
                if msg == WM_DISPLAYCHANGE
                    && !l.visible
                    && let Some(dock) = &mut l.dock
                {
                    dock.refresh();
                }
            });
        }
        dock::WM_SHOW_NOW => {
            with_launcher(|l| {
                l.load_surfaces();
                if l.surfaces.specs.iter().any(|s| s.title == "Now") {
                    l.show();
                    if let Some(index) = l.surfaces.specs.iter().position(|s| s.title == "Now") {
                        l.open_surface(index);
                    }
                } else if let Err(error) = crate::launch::open("ms-actioncenter:") {
                    eprintln!("Dock Now: {error}");
                }
            });
        }
        dock::WM_SHOW_LAUNCHER => {
            with_launcher(Launcher::show);
        }
        dock::WM_DOCK_SHOW_TASKBAR => {
            with_launcher(Launcher::peek_taskbar);
        }
        taskbar::WM_TASKBAR_RESULT => {
            with_launcher(Launcher::drain_taskbar_results);
        }
        WM_TIMER if wparam.0 == PEEK_TIMER => {
            with_launcher(Launcher::peek_tick);
        }
        WM_TIMER if wparam.0 == TASKBAR_TIMER => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TASKBAR_TIMER);
            }
            with_launcher(Launcher::sync_taskbar);
        }
        WM_ENDSESSION if wparam.0 != 0 => taskbar::emergency_restore(),
        tray::WM_TRAY => match loword(lparam.0 as usize) {
            event if tray::notification_click(event) => {
                let _ = launch::update_settings();
            }
            WM_LBUTTONUP => {
                with_launcher(Launcher::show);
            }
            WM_RBUTTONUP | WM_CONTEXTMENU => {
                // Release the launcher borrow before the menu's modal loop handles messages.
                let Some(hotkey) = with_launcher(|l| l.registered_hotkey.clone().unwrap_or_default()) else {
                    return LRESULT(0);
                };
                let cmd = tray::show_menu(hwnd, &hotkey, system::autostart_enabled());
                with_launcher(|l| l.on_tray_command(cmd));
            }
            _ => {}
        },
        // Keep Wisp running after Alt+F4 so the shortcut can reopen the launcher.
        WM_CLOSE => {
            with_launcher(Launcher::hide);
            return LRESULT(0);
        }
        WM_DESTROY => unsafe {
            with_launcher(Launcher::shutdown);
            PostQuitMessage(0);
        },
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
            // Explorer removes tray icons when it restarts.
            with_launcher(|l| {
                tray::add(l.hwnd, l.tray_icon, &l.tooltip());
                // The new Explorer shows its taskbar again.
                l.on_taskbar_message(m);
            });
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::mouse_moved;

    #[test]
    fn stationary_cursor_keeps_selection_across_layout_changes() {
        let mut last = Some((800, 600));
        // Growing or moving the launcher changes content coordinates, not these.
        for _ in 0..3 {
            assert!(!mouse_moved(&mut last, (800, 600)));
        }
    }

    #[test]
    fn real_cursor_movement_allows_hover() {
        let mut last = Some((-800, 600));
        assert!(mouse_moved(&mut last, (-799, 600)));
        assert!(!mouse_moved(&mut last, (-799, 600)));
        assert!(mouse_moved(&mut last, (-799, 601)));
        assert!(mouse_moved(&mut last, (-800, 600)));
    }

    #[test]
    fn unknown_cursor_position_needs_a_baseline() {
        let mut last = None;
        assert!(!mouse_moved(&mut last, (800, 600)));
        assert_eq!(last, Some((800, 600)));
        assert!(mouse_moved(&mut last, (801, 600)));
    }
}
