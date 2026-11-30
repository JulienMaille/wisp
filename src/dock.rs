//! Independent, nonactivating app dock on the message-loop thread.

#[path = "dock/dodge.rs"]
mod dodge;

#[path = "dock/artwork.rs"]
mod artwork;
#[path = "dock/desktops.rs"]
mod desktops;
#[path = "dock/jump_lists.rs"]
mod jump_lists;
#[path = "dock/logic.rs"]
pub(crate) mod logic;
#[path = "dock/motion.rs"]
mod motion;
#[path = "dock/pins.rs"]
pub(crate) mod pins;
#[path = "dock/render.rs"]
mod render;
#[path = "dock/space.rs"]
pub mod space;

#[path = "dock/status.rs"]
mod status;
#[path = "dock/thumbnails.rs"]
mod thumbnails;
#[path = "dock/tray.rs"]
mod tray;

/// Reserved height in DIPs at the default app icon size.
pub const DEFAULT_RESERVED_HEIGHT: f32 = logic::HEIGHT + 2.0 * logic::MARGIN;

/// The gap below the dock for the launcher at the bottom, in DIPs.
pub fn margin(config: &crate::config::Config) -> f32 {
    (config.dock_margin as f32).min(logic::MAX_MARGIN) * logic::layout_scale(config.dock_icon_size as f32)
}

use crate::deferred::{Deferred, Queue};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{
    CoTaskMemFree,
    StructuredStorage::{PropVariantClear, PropVariantToStringAlloc},
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetCapture, GetDoubleClickTime, GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE,
    TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE, VK_LBUTTON, VK_RBUTTON, VK_SHIFT,
};
use windows::Win32::UI::Input::{RAWINPUTDEVICE, RIDEV_INPUTSINK, RIDEV_REMOVE, RegisterRawInputDevices};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, Error, GUID, HSTRING, Result, w};

use crate::commands::open_windows::{self, Window};
use crate::config::{Backdrop, WindowListMode};
use crate::indexer::{AppEntry, IconPixels};
use crate::theme::{Palette, Tint};
use crate::tray_host::{self, Action, TrayHost};

use crate::messages::WM_APP_FRAME;
use crate::messages::WM_ARTWORK;
use crate::messages::WM_CLOSE_FLYOUT;
pub(crate) use crate::messages::WM_DOCK_DRAIN;
/// Asks the owner to show the Windows taskbar for a moment, for icons the
/// dock lacks.
pub use crate::messages::WM_DOCK_SHOW_TASKBAR;
pub(crate) use crate::messages::WM_DOCK_WAKE;
use crate::messages::WM_FLYOUT_MENU;
use crate::messages::WM_RADIOS;
use crate::messages::WM_REFRESH;
pub use crate::messages::WM_SHOW_LAUNCHER;
pub use crate::messages::WM_SHOW_NOW;
/// The tray host's icons changed.
use crate::messages::WM_TRAY_CHANGED;
use crate::messages::{WM_DOCK_DODGE, WM_DOCK_STATUS};
/// Shows a notification icon's tooltip after a short hover.
const TIP_TIMER: usize = 104;
const TIP_MS: u32 = 450;
/// App menu commands. Pin and Unpin share one, as they did before.
const MENU_PIN: usize = 1;
const MENU_CLOSE: usize = 2;
/// The app's name, which starts a new window, and its second menu.
const MENU_NEW_WINDOW: usize = 10;
const MENU_ADMIN: usize = 12;
const MENU_LOCATION: usize = 13;
const MENU_PROPERTIES: usize = 14;
const MENU_END_TASK: usize = 15;
/// Tooltips wrap past this width, in DIPs.
const TIP_MAX: f32 = 320.0;
/// Lists an app's windows after the same hover, and hides it once the pointer
/// has left both the list and the dock.
const WINDOWS_TIMER: usize = 107;
const WINDOWS_HIDE_TIMER: usize = 108;
const WINDOWS_HIDE_MS: u32 = 220;
/// The last timer ID handled by the dock's wndproc.
const LAST_TIMER: usize = thumbnails::TIMER;
const REFRESH_TIMER: usize = 101;
/// WM_REFRESH's wParam when only other apps' windows changed.
const REFRESH_WINDOWS: usize = 1;
/// Watches the pointer for the bottom edge while the dock is hidden, and
/// for leaving while it shows.
const POLL_TIMER: usize = 102;
/// 10 ms tick that steps the dock's entry and collection animations.
const HOVER_TIMER: usize = 105;
const POLL_MS: u32 = 100;
/// Polls faster while the pointer moves in the lower part of a screen and the
/// dock is hidden, so the dock starts to slide in soon after the pointer
/// reaches the edge.
const NEAR_POLL_MS: u32 = 15;
/// Fast polls without pointer movement before the dock goes back to the slow
/// poll. Windows then wakes it on the next movement (`WM_INPUT`), so a
/// resting pointer costs what it does far from the edge.
const STILL_POLLS: u8 = 4;
/// Polls the pointer may spend away from the dock before it hides.
const HIDE_AFTER: u8 = 5;
/// The slide and the hover take this long. The owner's frames step them
/// (`Dock::frame`), so no timer here does.
const SLIDE_MS: f32 = 180.0;
const HOVER_MS: f32 = 110.0;
/// Windows' Ease of Access preference for client-area animations.
fn animations_enabled() -> bool {
    let mut enabled = BOOL(0);
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut enabled as *mut BOOL).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    result.map_or(true, |_| enabled.as_bool())
}
/// Hides the desktop pill after a scroll.
const DESKTOP_TIMER: usize = 106;
/// Fires as each minute starts, for the clock.
const CLOCK_TIMER: usize = 109;
const DODGE_TIMER: usize = 110;
/// What a [`WM_FLYOUT_MENU`] reports while an icon's menu, opened from the
/// flyout, is shown. Its `lParam` is the window, or the pressed point.
const MENU_FOREGROUND: usize = 0;
/// A Win32 menu popup opened (`EVENT_SYSTEM_MENUPOPUPSTART`).
const MENU_POPUP: usize = 1;
/// A top-level window appeared; Qt and Steam menus are plain windows.
const MENU_SHOWN: usize = 2;
/// A menu popup ended, or a window hid or was destroyed.
const MENU_CLOSED: usize = 3;
/// A mouse button went down anywhere, from the low-level mouse hook.
const MENU_PRESS: usize = 4;
/// A dock that stays visible and isn't in use checks for fullscreen apps at
/// this rate; its clock, volume and battery update from events.
const QUIET_POLL_MS: u32 = 500;
const DESKTOP_PILL_MS: u32 = 1100;
/// Wheel input right after a switch is the same flick, not another request.
const DESKTOP_PAUSE: Duration = Duration::from_millis(300);
thread_local! {
    static EVENT_TARGET: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    /// The hook on the foreground app's window moves, and that app's process.
    static FOREGROUND_HOOK: Cell<(HWINEVENTHOOK, u32)> = const { Cell::new((HWINEVENTHOOK(std::ptr::null_mut()), 0)) };
    /// Whether the foreground window covered its screen at the last move.
    static FOREGROUND_FULLSCREEN: Cell<bool> = const { Cell::new(false) };
    /// The flyout while an icon's menu opened from it is shown. Window events
    /// and the mouse hook report to it only then.
    static FLYOUT_MENU_TARGET: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
}

#[derive(Clone)]
pub(super) struct Item {
    app: AppEntry,
    windows: Vec<Window>,
}

/// Work that waits on the user or another program: menus and launches,
/// which can show UAC. It runs with the dock's state released, so the dock
/// keeps painting and updating, and Windows can't reenter a borrowed state.
enum Outside {
    AppMenu(Box<AppMenu>),
    Chevron { owner: HWND },
    Launch(Launch),
}

/// What a menu choice asks of the dock's state afterwards.
enum AfterMenu {
    TogglePin(String),
}

impl Outside {
    fn run(self, hwnd: HWND) -> Option<AfterMenu> {
        match self {
            Outside::AppMenu(menu) => (*menu).track(hwnd),
            Outside::Chevron { owner } => {
                chevron_track(hwnd, owner);
                None
            }
            Outside::Launch(launch) => {
                launch.run();
                None
            }
        }
    }
}

struct Launch {
    app: AppEntry,
    /// The index knows the app, so it starts by its ID.
    known: bool,
    admin: bool,
    owner: HWND,
}

impl Launch {
    fn run(self) {
        let Launch {
            app,
            known,
            admin,
            owner,
        } = self;
        let result = if known {
            crate::launch::app(&app.id, app.path.as_deref(), admin)
        } else if let Some(path) = &app.path {
            if admin {
                crate::launch::app(&app.id, Some(path), true)
            } else {
                crate::launch::open(path)
            }
        } else {
            crate::launch::app(&app.id, None, admin)
        };
        if let Err(error) = result
            && !crate::launch::is_cancelled(&error)
        {
            eprintln!("Dock launch: {error}");
            if admin {
                // Some apps, such as most Store apps, cannot run elevated.
                crate::tray::notify(
                    owner,
                    &format!("Could not run {} as administrator", app.name),
                    &error.message(),
                    true,
                );
            }
        }
    }
}

/// An app's menu, built and ready to open.
struct AppMenu {
    menu: HMENU,
    id: String,
    app: AppEntry,
    windows: Vec<isize>,
    location: Option<String>,
    ending: Option<open_windows::EndTask>,
    jump_items: Vec<jump_lists::Item>,
    new_window: Launch,
    admin: Launch,
    owner: HWND,
}

impl AppMenu {
    /// Opens the menu at the pointer and does what the user picks.
    fn track(self, hwnd: HWND) -> Option<AfterMenu> {
        let AppMenu {
            menu,
            id,
            app,
            windows,
            location,
            ending,
            jump_items,
            new_window,
            admin,
            owner,
        } = self;
        let command = unsafe {
            let mut point = POINT::default();
            let _ = GetCursorPos(&mut point);
            let _ = SetForegroundWindow(hwnd);
            let command =
                TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, point.x, point.y, None, hwnd, None).0 as usize;
            // DestroyMenu recursively destroys the attached submenu.
            let _ = DestroyMenu(menu);
            command
        };
        match command {
            MENU_PIN => return Some(AfterMenu::TogglePin(id)),
            MENU_CLOSE => {
                for hwnd in windows {
                    let _ = open_windows::close(hwnd);
                }
            }
            MENU_NEW_WINDOW => new_window.run(),
            MENU_ADMIN => admin.run(),
            MENU_LOCATION => {
                if let Some(path) = &location
                    && let Err(error) = crate::launch::reveal(path)
                {
                    eprintln!("Dock open file location: {error}");
                }
            }
            MENU_PROPERTIES => {
                if let Some(path) = &location
                    && let Err(error) = crate::launch::properties(path)
                {
                    eprintln!("Dock properties: {error}");
                }
            }
            MENU_END_TASK => {
                if let Some(ending) = ending
                    && let Err(error) = ending.end()
                {
                    let hint = if error.denied {
                        " It may be running as another user or protected by Windows. Task Manager can end it."
                    } else {
                        ""
                    };
                    crate::tray::notify(
                        owner,
                        &format!("Could not end {}", app.name),
                        &format!("{}{hint}", error.message),
                        true,
                    );
                }
            }
            command => {
                if let Some(item) = command
                    .checked_sub(jump_lists::MENU_FIRST)
                    .and_then(|i| jump_items.get(i))
                    && let Err(error) = item.invoke()
                {
                    eprintln!("Dock Jump List: {error}");
                }
            }
        }
        None
    }
}

/// The notification area's chevron menu: show the taskbar, or its settings.
fn chevron_track(hwnd: HWND, owner: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let _ = AppendMenuW(menu, MF_STRING, 1, w!("Show taskbar"));
        let _ = AppendMenuW(menu, MF_STRING, 2, w!("Taskbar settings"));
        let mut point = POINT::default();
        let _ = GetCursorPos(&mut point);
        let _ = SetForegroundWindow(hwnd);
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            None,
            hwnd,
            None,
        )
        .0;
        let _ = DestroyMenu(menu);
        match command {
            1 => {
                let _ = PostMessageW(Some(owner), WM_DOCK_SHOW_TASKBAR, WPARAM(0), LPARAM(0));
            }
            2 => {
                if let Err(error) = crate::launch::open("ms-settings:taskbar") {
                    eprintln!("Dock taskbar settings: {error}");
                }
            }
            _ => {}
        }
    }
}

/// The dock's popup windows, stored in each one's extra window bytes.
#[derive(Clone, Copy)]
enum Popup {
    Flyout = 1,
    Tip = 2,
    Windows = 3,
}

struct WindowId {
    exe: String,
    aumid: Option<String>,
    read: Instant,
}

/// How long a window's app ID is trusted. Some apps, such as browsers for
/// their web apps, set it after their window appears.
const WINDOW_ID_TTL: Duration = Duration::from_secs(2);

/// Fires [`CLOCK_TIMER`] just after the next minute starts.
fn arm_clock(hwnd: HWND) {
    unsafe {
        let now = windows::Win32::System::SystemInformation::GetLocalTime();
        let into_minute = u32::from(now.wSecond) * 1000 + u32::from(now.wMilliseconds);
        SetTimer(Some(hwnd), CLOCK_TIMER, 60_000 - into_minute.min(59_999) + 20, None);
    }
}

/// What the dock shows for its items: their apps and windows.
fn items_key(items: &[Item]) -> Vec<(String, Vec<isize>)> {
    items
        .iter()
        .map(|item| (item.app.id.clone(), item.windows.iter().map(|w| w.hwnd).collect()))
        .collect()
}

/// Identifies the pins, so app matches made for other pins are dropped.
fn pins_key(pins: &[AppEntry]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for pin in pins {
        pin.id.hash(&mut hasher);
        pin.path.hash(&mut hasher);
    }
    hasher.finish()
}

enum PressTarget {
    App(String),
    Section(logic::Section),
}

struct Press {
    target: PressTarget,
    sections: [logic::Section; 9],
    x: i32,
    dragging: bool,
    order: Vec<String>,
    pins: Vec<AppEntry>,
}

#[derive(Clone)]
pub(super) struct AppExit {
    pub(super) item: Item,
    pub(super) identity: String,
    pub(super) motion: motion::Motion,
}

#[derive(Clone, Copy)]
pub(super) struct TrayMotion {
    pub(super) order: motion::Motion,
    pub(super) x: motion::Motion,
    pub(super) y: motion::Motion,
    pub(super) inline: Option<motion::Motion>,
}

#[derive(Clone)]
pub(super) struct TrayExit {
    pub(super) shown: tray::Shown,
    pub(super) motion: TrayMotion,
    pub(super) inline_position: Option<f32>,
}

/// Where a tray icon stood before the tray changed: its flyout order, the
/// inline row it sat in, and the position it had animated to.
#[derive(Clone, Copy)]
struct TrayPrior {
    order: f32,
    opacity: f32,
    inline: Option<f32>,
    x: f32,
    y: f32,
}

/// The inline row each tray icon sits in, by icon key.
fn inline_ranks(shown: &[tray::Shown], inline: &[usize]) -> HashMap<tray_host::Key, f32> {
    inline
        .iter()
        .enumerate()
        .filter_map(|(rank, &index)| shown.get(index).map(|shown| (shown.icon.key(), rank as f32)))
        .collect()
}

struct State {
    hwnd: HWND,
    owner: HWND,
    apps: Vec<AppEntry>,
    icons: HashMap<String, Arc<IconPixels>>,
    artwork: artwork::Artwork,
    items: Vec<Item>,
    pinned: Vec<AppEntry>,
    order: [logic::Section; 9],
    press: Option<Press>,
    suppress_click: bool,
    app_motion: HashMap<String, motion::Motion>,
    app_exits: Vec<AppExit>,
    palette: Palette,
    backdrop: Backdrop,
    /// The user's dock color, kept so system theme changes reapply it.
    tint: Option<Tint>,
    dark: bool,
    material: Option<crate::theme::MaterialKey>,
    window_list_mode: WindowListMode,
    app_icon_size: f32,
    renderer: render::Renderer,
    dpi: u32,
    hover: Option<usize>,
    visible: bool,
    fullscreen: bool,
    dodge_watch: Option<dodge::Watch>,
    overlapped: bool,
    fullscreen_reveal: Option<HWND>,
    scheduled: bool,
    scroll: usize,
    capacity: usize,
    status: status::Status,
    status_placement: logic::StatusPlacement,
    radios: status::Radios,
    percent_width: f32,
    radio_worker: status::RadioWorker,
    hover_part: Option<logic::Part>,
    hover_part_level: f32,
    /// The pointer touched the bottom edge, so the dock slid in.
    revealed: bool,
    away: u8,
    /// The poll timer's current interval.
    poll_ms: u32,
    /// The pointer at the last poll, and how many fast polls in a row found it
    /// there.
    last_cursor: POINT,
    still_polls: u8,
    /// Separate from idle polling: valid only since the last eligible poll.
    edge_previous: Option<(POINT, Instant)>,
    /// Where the pointer revealed the dock: it stays on that screen while it
    /// shows, even if the pointer carries on to the screen below.
    reveal_at: Option<POINT>,
    /// Where the dock shows, from `dock_screen`.
    screen: ScreenChoice,
    /// The bounds of the screen the dock stays on, or `None` while it follows
    /// the pointer.
    fixed: Option<RECT>,
    /// Consumed crossing, retained while the pointer rests at this shared edge.
    edge_held: Option<(RECT, std::ops::Range<i32>)>,
    /// Windows reports the next pointer movement, while the pointer rests in
    /// the lower part of a screen and the dock is hidden.
    listening: bool,
    /// Stays revealed regardless of the pointer, for the demo's screenshots,
    /// optionally at another DPI than the monitor's.
    held: bool,
    /// Whether the dock hides until the pointer touches a bottom edge. When
    /// false it stays on the primary screen.
    autohide: bool,
    /// The gap below the dock, in DIPs at the default icon size.
    margin: f32,
    dodge_windows: bool,
    search_button: bool,
    suspended: bool,
    animations_enabled: bool,
    held_dpi: Option<u32>,
    /// Where the window rests, in physical pixels, and when it began sliding there.
    top: i32,
    slide: Option<Instant>,
    slide_from: f32,
    slide_to: f32,
    hover_levels: Vec<f32>,
    hover_tick: Option<Instant>,
    /// Wheel delta over the volume not yet spent on a whole percent.
    wheel: i32,
    /// Wheel travel toward the next desktop switch, and when the last one happened.
    desktop_travel: i32,
    desktop_switched: Option<Instant>,
    /// The desktops the pill above the dock shows, while it shows.
    desktop_pill: Option<desktops::Desktops>,
    /// The dock's left edge on screen, in physical pixels.
    left: i32,
    width: i32,
    surface_rect: Option<RECT>,
    /// Hosts the notification area while the taskbar is hidden.
    tray_host: Option<TrayHost>,
    tray: Vec<tray::Shown>,
    tray_motion: HashMap<tray_host::Key, TrayMotion>,
    tray_exits: Vec<TrayExit>,
    /// Indices into `tray` of the icons shown in the dock itself.
    inline: Vec<usize>,
    /// Indices into `tray` of the icons left for the flyout, in cell order.
    hidden: Vec<usize>,
    /// Lists the notification icons missing from the dock above the chevron.
    flyout: HWND,
    flyout_open: bool,
    /// When the flyout began settling in, for its opening bounce.
    flyout_settle: Option<Instant>,
    flyout_hover: Option<usize>,
    /// The process whose menu was opened from the flyout. The flyout stays
    /// open beside it, and closes when the menu closes or on a click outside both.
    flyout_menu: Option<ProcessIdentity>,
    /// Processes found to descend from [`State::flyout_menu`], such as
    /// Steam's `steamwebhelper.exe`, which draws Steam's menu.
    flyout_kin: Vec<ProcessIdentity>,
    /// The app's menu windows seen since the right-click. Once the last one
    /// closes, the flyout closes too.
    flyout_menus: Vec<HWND>,
    /// Whether the last press landed on Wisp's own windows, so a menu that
    /// closes because of it leaves the flyout open.
    flyout_own_press: bool,
    /// Watches Win32 menu popups and mouse presses while a menu is shown.
    flyout_hooks: Option<(HWINEVENTHOOK, HHOOK)>,
    flyout_renderer: render::Renderer,
    tip: HWND,
    tip_renderer: render::Renderer,
    /// What the pointer rests on, and the text the tooltip shows for it.
    tip_target: Option<tray::Tip>,
    tip_text: String,
    /// The window list above the hovered app icon: which slot it belongs to,
    /// its rows and their windows, and the row under the pointer.
    windows: HWND,
    windows_renderer: render::Renderer,
    name_hook: HWINEVENTHOOK,
    windows_slot: Option<usize>,
    windows_rows: Vec<String>,
    windows_targets: Vec<isize>,
    /// Live previews and their fade, owned for the popup's lifetime.
    thumbnails: thumbnails::Thumbnails,
    /// Each window's program and app ID, read once and checked again after
    /// [`WINDOW_ID_TTL`]: reading an app ID asks the shell.
    window_ids: HashMap<isize, WindowId>,
    /// Apps matched to a program and app ID. Cleared when apps or pins change.
    app_matches: HashMap<(String, Option<String>), Option<AppEntry>>,
    /// The pins `app_matches` was built for.
    matched_pins: u64,
    /// A scheduled refresh must lay the dock out again, not only rescan windows.
    relayout: bool,
    /// Set while a window-change refresh runs: it may skip layout and redraw
    /// when no app, window or status changed.
    layout_unchanged_ok: bool,
    windows_hover: Option<usize>,
    /// The preview close target beneath the pointer.
    windows_close_hover: Option<usize>,
    /// The last click on a notification icon, to tell double clicks.
    tray_click: Option<(tray_host::Key, Instant)>,
    /// The demo's flyout and its hovered icon, applied as icons arrive.
    held_flyout: Option<Option<usize>>,
}

type DockMessage = (HWND, u32, WPARAM, LPARAM);
type PendingMessages = Queue<(isize, u32, usize), DockMessage>;

struct StateCell {
    state: Deferred<State>,
    messages: RefCell<PendingMessages>,
    /// Menus and launches waiting on the user run with the state released.
    /// While one runs, the dock must outlive it.
    modal: Cell<u32>,
    /// Messages that could drop the dock, held until no menu or launch runs.
    owner_messages: RefCell<Vec<(HWND, u32, WPARAM, LPARAM)>>,
}
impl std::ops::Deref for StateCell {
    type Target = Deferred<State>;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}
impl StateCell {
    fn new(state: State) -> Self {
        Self {
            state: Deferred::new(state),
            messages: RefCell::new(Queue::new()),
            modal: Cell::new(0),
            owner_messages: RefCell::new(Vec::new()),
        }
    }

    /// Runs `outside` with the state released, then applies what it asks of the state.
    fn run_outside(&self, hwnd: HWND, outside: Outside) {
        self.modal.set(self.modal.get() + 1);
        let after = outside.run(hwnd);
        self.modal.set(self.modal.get() - 1);
        self.run(None, move |s| {
            if let Some(AfterMenu::TogglePin(id)) = &after {
                s.toggle_pin(id);
            }
            // The menu's choice may have closed, started or ended apps.
            s.refresh();
        });
        if self.modal.get() == 0 {
            for (owner, msg, wp, lp) in self.owner_messages.take() {
                unsafe {
                    let _ = PostMessageW(Some(owner), msg, wp, lp);
                }
            }
        }
    }
    fn defer_message(&self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) {
        let msg = if msg == WM_INPUT { WM_DOCK_WAKE } else { msg };
        if retain_message(msg) {
            let lp = if matches!(msg, WM_DPICHANGED | WM_SETTINGCHANGE | WM_POWERBROADCAST | WM_DOCK_WAKE) {
                LPARAM(0)
            } else {
                lp
            };
            self.messages
                .borrow_mut()
                .push((hwnd.0 as isize, msg, wp.0), (hwnd, msg, wp, lp));
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_DOCK_DRAIN, WPARAM(0), LPARAM(0));
            }
        }
    }
    fn drain(&self) {
        self.state.drain();
        if self.try_borrow_mut().is_err() {
            return;
        }
        loop {
            let next = self.messages.borrow_mut().pop();
            let Some((hwnd, msg, wp, lp)) = next else {
                break;
            };
            unsafe {
                let _ = PostMessageW(Some(hwnd), msg, wp, lp);
            }
        }
    }
}

/// Only retain scalar payloads: DPI/setting pointers expire with SendMessage.
/// Dock handlers recompute placement and material without using those pointers.
pub(crate) fn retain_message(msg: u32) -> bool {
    matches!(
        msg,
        WM_TIMER
            | WM_CLOSE
            | WM_MOUSELEAVE
            | WM_REFRESH
            | WM_ARTWORK
            | WM_DOCK_STATUS
            | WM_TRAY_CHANGED
            | WM_RADIOS
            | WM_CLOSE_FLYOUT
            | WM_FLYOUT_MENU
            | WM_DOCK_WAKE
            | WM_PAINT
            | WM_DISPLAYCHANGE
            | WM_SHOWWINDOW
            | WM_DPICHANGED
            | WM_SETTINGCHANGE
            | WM_THEMECHANGED
            | WM_POWERBROADCAST
            | WM_CAPTURECHANGED
            | WM_ACTIVATE
    )
}

/// Where the dock shows: `dock_screen` in the config.
#[derive(Clone, Debug, PartialEq)]
pub enum ScreenChoice {
    /// The screen whose bottom edge the pointer touches. A dock that stays
    /// visible uses the main screen.
    Pointer,
    Main,
    /// A screen by its [`crate::screens::Screen::id`]. The main screen stands
    /// in while it isn't connected.
    Named(String),
}

impl ScreenChoice {
    pub fn parse(value: &str) -> Self {
        match value.trim() {
            "" | crate::screens::POINTER => Self::Pointer,
            crate::screens::MAIN => Self::Main,
            id => Self::Named(id.to_owned()),
        }
    }
}

/// The screen the dock stays on, and whether the user chose it, for the
/// launcher and for the threads that keep its space and hide the taskbar.
static SCREEN: std::sync::Mutex<(Option<RECT>, bool)> = std::sync::Mutex::new((None, false));

/// The bounds of the screen the dock stays on, or `None` while it follows
/// the pointer.
pub fn fixed_screen() -> Option<RECT> {
    SCREEN.lock().map_or(None, |screen| screen.0)
}

/// The screen the user chose for the dock, if they chose one.
pub fn chosen_screen() -> Option<RECT> {
    SCREEN.lock().map_or(None, |screen| screen.0.filter(|_| screen.1))
}

/// Dock settings prepared before entering the state mutation.
#[derive(Clone)]
pub struct DockConfig {
    placement: logic::StatusPlacement,
    order: [logic::Section; 9],
    size: f32,
    mode: WindowListMode,
    search: bool,
    autohide: bool,
    dodge_windows: bool,
    screen: ScreenChoice,
    margin: f32,
}
impl From<&crate::config::Config> for DockConfig {
    fn from(config: &crate::config::Config) -> Self {
        let placement = logic::StatusPlacement::new(&config.dock_status_group, &config.dock_status_icons);
        let order = logic::section_order(config.dock_order.iter().map(String::as_str));
        let size = (config.dock_icon_size as f32).clamp(logic::MIN_APP_ICON_SIZE, logic::MAX_APP_ICON_SIZE);
        let mode = config.window_list;
        let search = config.dock_search_button;
        let autohide = config.dock_autohide;
        let dodge_windows = autohide && config.dock_dodge_windows;
        let screen = ScreenChoice::parse(&config.dock_screen);
        let margin = (config.dock_margin as f32).min(logic::MAX_MARGIN);
        Self {
            placement,
            order,
            size,
            mode,
            search,
            autohide,
            dodge_windows,
            screen,
            margin,
        }
    }
}

/// Own on the launcher's message-loop thread. Never borrows Launcher from its wndproc.
pub struct Dock {
    hwnd: HWND,
    shared: bool,
    popups: Vec<HWND>,
    state: Box<StateCell>,
    hooks: Vec<HWINEVENTHOOK>,
    autohide: Cell<bool>,
    app_icon_size: Cell<f32>,
    margin: Cell<f32>,
}

impl Dock {
    pub fn new(owner: HWND) -> Result<Self> {
        Self::create(owner, false)
    }

    pub fn on_surface(owner: HWND) -> Result<Self> {
        Self::create(owner, true)
    }

    fn create(owner: HWND, shared: bool) -> Result<Self> {
        // A new state starts following the pointer, so a previous dock's
        // screen must not outlive it.
        if let Ok(mut screen) = SCREEN.lock() {
            *screen = (None, false);
        }
        if EVENT_TARGET.with(|target| !target.get().is_invalid()) {
            return Err(Error::new(E_FAIL, "A dock already exists on this thread"));
        }
        let mut state = Box::new(StateCell::new(State {
            hwnd: HWND::default(),
            owner,
            apps: Vec::new(),
            icons: HashMap::new(),
            artwork: artwork::Artwork::default(),
            items: Vec::new(),
            pinned: load_pins(),
            order: logic::DEFAULT_ORDER,
            press: None,
            suppress_click: false,
            app_motion: HashMap::new(),
            app_exits: Vec::new(),
            palette: Palette::new(true, true),
            backdrop: Backdrop::Acrylic,
            tint: None,
            dark: true,
            material: None,
            window_list_mode: WindowListMode::default(),
            app_icon_size: logic::DEFAULT_APP_ICON_SIZE,
            renderer: render::Renderer::new()?,
            dpi: 96,
            hover: None,
            visible: false,
            fullscreen: false,
            dodge_watch: None,
            overlapped: false,
            fullscreen_reveal: None,
            scheduled: false,
            scroll: 0,
            capacity: usize::MAX,
            status: status::read(logic::StatusPlacement {
                group: [false; 4],
                icons: [false; 4],
            }),
            status_placement: logic::StatusPlacement {
                group: [false; 4],
                icons: [false; 4],
            },
            radios: status::Radios::default(),
            percent_width: 28.0,
            radio_worker: status::RadioWorker::default(),
            hover_part: None,
            hover_part_level: 0.0,
            revealed: false,
            away: 0,
            poll_ms: POLL_MS,
            last_cursor: POINT::default(),
            still_polls: 0,
            edge_previous: None,
            reveal_at: None,
            screen: ScreenChoice::Pointer,
            fixed: None,
            edge_held: None,
            listening: false,
            held: false,
            autohide: true,
            margin: logic::MARGIN,
            dodge_windows: false,
            search_button: true,
            suspended: false,
            animations_enabled: animations_enabled(),
            held_dpi: None,
            top: 0,
            slide: None,
            slide_from: 0.0,
            slide_to: 0.0,
            hover_levels: Vec::new(),
            hover_tick: None,
            wheel: 0,
            desktop_travel: 0,
            desktop_switched: None,
            desktop_pill: None,
            left: 0,
            width: 0,
            surface_rect: None,
            tray_host: None,
            tray: Vec::new(),
            tray_motion: HashMap::new(),
            tray_exits: Vec::new(),
            inline: Vec::new(),
            hidden: Vec::new(),
            flyout: HWND::default(),
            flyout_open: false,
            flyout_settle: None,
            flyout_hover: None,
            flyout_menu: None,
            flyout_kin: Vec::new(),
            flyout_menus: Vec::new(),
            flyout_own_press: false,
            flyout_hooks: None,
            flyout_renderer: render::Renderer::new()?,
            tip: HWND::default(),
            tip_renderer: render::Renderer::new()?,
            tip_target: None,
            tip_text: String::new(),
            windows: HWND::default(),
            windows_renderer: render::Renderer::new()?,
            name_hook: HWINEVENTHOOK::default(),
            windows_slot: None,
            windows_rows: Vec::new(),
            windows_targets: Vec::new(),
            thumbnails: thumbnails::Thumbnails::new(),
            window_ids: HashMap::new(),
            app_matches: HashMap::new(),
            matched_pins: 0,
            relayout: false,
            layout_unchanged_ok: false,
            windows_hover: None,
            windows_close_hover: None,
            tray_click: None,
            held_flyout: None,
        }));
        let instance = unsafe { GetModuleHandleW(None)? };
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("Wisp.Dock"),
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
            ..Default::default()
        };
        if unsafe { RegisterClassExW(&class) } == 0 && unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS {
            return Err(Error::from_thread());
        }
        let hwnd = if shared {
            unsafe {
                SetWindowLongPtrW(owner, GWLP_USERDATA, (&raw mut *state) as isize);
            }
            owner
        } else {
            unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                    class.lpszClassName,
                    w!("Wisp Dock"),
                    WS_POPUP | WS_CAPTION,
                    0,
                    0,
                    64,
                    44,
                    None,
                    None,
                    Some(instance.into()),
                    Some((&raw mut *state).cast()),
                )?
            }
        };
        state.borrow_mut().hwnd = hwnd;
        let mut dock = Self {
            hwnd,
            shared,
            popups: Vec::new(),
            state,
            hooks: Vec::new(),
            autohide: Cell::new(true),
            app_icon_size: Cell::new(logic::DEFAULT_APP_ICON_SIZE),
            margin: Cell::new(logic::MARGIN),
        };
        // The flyout and tooltips are owned by the dock, so they stay above it.
        let popup = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(popup_wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("Wisp.DockPopup"),
            hCursor: class.hCursor,
            // Which popup a window is: see `Popup`.
            cbWndExtra: size_of::<isize>() as i32,
            ..Default::default()
        };
        if unsafe { RegisterClassExW(&popup) } == 0 && unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS {
            return Err(Error::from_thread());
        }
        for (kind, style, title) in [
            // The flyout takes focus, for Esc and closing on a click elsewhere.
            (Popup::Flyout, WS_EX_TOOLWINDOW | WS_EX_TOPMOST, w!("Notification area")),
            (
                Popup::Tip,
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
                w!("Wisp Dock tooltip"),
            ),
            // The window list takes clicks, but not the focus.
            (
                Popup::Windows,
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("Wisp Dock windows"),
            ),
        ] {
            let window = unsafe {
                CreateWindowExW(
                    style,
                    popup.lpszClassName,
                    title,
                    WS_POPUP | WS_CAPTION,
                    0,
                    0,
                    1,
                    1,
                    Some(hwnd),
                    None,
                    Some(instance.into()),
                    Some((&raw mut *dock.state).cast()),
                )?
            };
            dock.popups.push(window);
            unsafe {
                SetWindowLongPtrW(window, WINDOW_LONG_PTR_INDEX(0), kind as isize);
            }
            let mut s = dock.state.borrow_mut();
            match kind {
                Popup::Flyout => s.flyout = window,
                Popup::Tip => s.tip = window,
                Popup::Windows => s.windows = window,
            }
        }
        EVENT_TARGET.with(|target| target.set(hwnd));
        crate::commands::audio::notify_level_changes(hwnd, WM_DOCK_STATUS);
        arm_clock(hwnd);
        track_foreground();
        for (first, last) in [
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            // Windows on other desktops are cloaked, so switching desktops changes the apps.
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ] {
            let hook = unsafe {
                SetWinEventHook(
                    first,
                    last,
                    None,
                    Some(window_event),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
            if hook.is_invalid() {
                return Err(Error::from_thread());
            }
            dock.hooks.push(hook);
        }
        dock.apply_theme(true, Backdrop::Acrylic, None);
        dock.refresh();
        Ok(dock)
    }

    fn native_rect(&self) -> RECT {
        let mut rect = RECT::default();
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut rect);
        }
        rect
    }
    fn update<R>(&self, key: Option<&'static str>, op: impl FnOnce(&mut State) -> R + 'static) -> Option<R> {
        let result = self.state.run(key, op);
        if result.is_none() {
            unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_DOCK_DRAIN, WPARAM(0), LPARAM(0));
            }
        }
        self.state.drain();
        result
    }

    /// Keep ownership changes out of a standalone dock's modal stack as well.
    /// Returns false when idle so the caller can handle the message normally.
    pub fn defer_owner_message(&self, key: &'static str, msg: u32, wp: WPARAM, lp: LPARAM) -> bool {
        if self.state.modal.get() > 0 {
            if let Ok(s) = self.state.try_borrow() {
                self.state.owner_messages.borrow_mut().push((s.owner, msg, wp, lp));
                return true;
            }
        } else if self.state.try_borrow_mut().is_ok() {
            return false;
        }
        self.update(Some(key), move |s| unsafe {
            let _ = PostMessageW(Some(s.owner), msg, wp, lp);
        });
        true
    }

    pub fn draw_on(&mut self, rt: &windows::Win32::Graphics::Direct2D::ID2D1HwndRenderTarget) -> Result<()> {
        // A render target belongs to this frame: skip it while busy and invalidate for a later paint.
        let result = if let Ok(mut s) = self.state.try_borrow_mut() {
            s.paint(Some(rt))
        } else {
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
            Ok(())
        };
        self.state.drain();
        result
    }

    pub fn shared(&self) -> bool {
        self.shared
    }

    pub fn dispatch(&self, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe { wndproc(self.hwnd, msg, wp, lp) }
    }

    pub fn owns_message(msg: u32, wp: WPARAM) -> bool {
        msg == WM_TIMER && (REFRESH_TIMER..=LAST_TIMER).contains(&wp.0)
            || matches!(
                msg,
                WM_DOCK_DODGE
                    | WM_REFRESH
                    | WM_ARTWORK
                    | WM_DOCK_STATUS
                    | WM_TRAY_CHANGED
                    | WM_RADIOS
                    | WM_INPUT
                    | WM_DOCK_DRAIN
                    | WM_DOCK_WAKE
                    | WM_CLOSE_FLYOUT
            )
    }

    pub fn mostly_visible(&self) -> bool {
        // While busy, use native visibility without consulting the animation.
        let Ok(s) = self.state.try_borrow() else {
            return unsafe { IsWindowVisible(self.hwnd).as_bool() };
        };
        unsafe { crate::morph::can_morph(IsWindowVisible(self.hwnd).as_bool(), s.slide_value()) }
    }

    /// Slides the dock in as the pointer would, and keeps it in, for captures.
    pub fn capture_reveal(&mut self) {
        self.update(Some("capture_reveal"), move |s| {
            s.held = true;
            s.reveal();
        });
    }

    pub fn capture_slide(&mut self) {
        self.update(None, move |s| {
            let to = if s.slide_to > 0.5 { 0.0 } else { 1.0 };
            s.revealed = to < 0.5;
            if !s.revealed {
                s.radio_worker.hide();
            }
            unsafe {
                let _ = ShowWindow(s.hwnd, SW_SHOWNOACTIVATE);
            }
            s.start_slide(to);
        });
    }

    pub fn animating(&self) -> bool {
        // While a handler holds the state, assume so: the frame is applied once it lets go.
        self.state
            .try_borrow()
            .map(|s| s.slide.is_some() || s.hover_tick.is_some())
            .unwrap_or(true)
    }

    pub fn frame(&mut self) {
        self.update(Some("frame"), move |s| {
            if s.slide.is_some() {
                s.step_slide();
            }
            if s.hover_tick.is_some() {
                s.step_hover();
            }
        });
    }

    /// Pauses placement without hiding the shared surface.
    pub fn suspend(&mut self) -> RECT {
        self.update(Some("suspend"), move |s| {
            s.retract();
            let mut rect = RECT::default();
            unsafe {
                let _ = GetWindowRect(s.hwnd, &mut rect);
                if !IsWindowVisible(s.hwnd).as_bool() {
                    let height = rect.bottom - rect.top;
                    let layout_scale = logic::layout_scale(s.app_icon_size);
                    rect.top =
                        s.top + height + (logic::margin(s.margin, layout_scale) * s.dpi as f32 / 96.0).round() as i32;
                    rect.bottom = rect.top + height;
                }
                let _ = KillTimer(Some(s.hwnd), POLL_TIMER);
            }
            s.listen(false);
            s.suspended = true;
            rect
        })
        // While busy, return the current native rectangle; placement catches up after the menu.
        .unwrap_or_else(|| {
            let mut rect = RECT::default();
            unsafe {
                let _ = GetWindowRect(self.hwnd, &mut rect);
            }
            rect
        })
    }

    pub fn resume(&mut self) {
        self.update(Some("resume"), move |s| {
            s.suspended = false;
            s.surface_rect = None;
            s.revealed = true;
            s.visible = true;
            s.away = 0;
            s.stop_slide();
            // The icons are back at rest, whether or not `refresh` lays out again.
            s.publish_rects();
            s.refresh();
            s.start_poll(POLL_MS);
        });
    }

    /// Where the launcher's window is while the dock is part of it. `settled`
    /// once it stops moving, which is when other apps are told.
    pub fn surface_rect(&mut self, rect: RECT, settled: bool) {
        self.update(Some("surface_rect"), move |s| {
            s.surface_rect = Some(rect);
            if settled {
                s.publish_rects();
            }
        });
    }

    pub fn resting_rect(&self) -> RECT {
        // Current window geometry is the best available rectangle while busy.
        let Ok(s) = self.state.try_borrow() else {
            return self.native_rect();
        };
        RECT {
            left: s.left,
            top: s.top,
            right: s.left + s.width,
            bottom: s.top + (logic::height(logic::layout_scale(s.app_icon_size)) * s.dpi as f32 / 96.0).round() as i32,
        }
    }

    /// Call after index or icon batches.
    pub fn set_apps(&mut self, apps: &[AppEntry], icons: &HashMap<String, Arc<IconPixels>>) {
        // Usually the state is free: update it from the borrowed lists, and
        // copy them only when the change has to wait for a menu to close.
        self.state.drain();
        if let Ok(mut s) = self.state.try_borrow_mut() {
            s.apply_apps(apps, icons);
            return;
        }
        let apps = apps.to_vec();
        let icons = icons.clone();
        self.update(Some("set_apps"), move |s| s.apply_apps(&apps, &icons));
    }

    pub fn configure(&mut self, config: &DockConfig) {
        let DockConfig {
            placement,
            order,
            size,
            mode,
            search,
            autohide,
            dodge_windows,
            screen,
            margin,
        } = config.clone();
        self.app_icon_size.set(size);
        self.autohide.set(autohide);
        self.margin.set(margin);
        self.update(Some("configure"), move |s| {
            if s.status_placement == placement
                && s.order == order
                && s.app_icon_size == size
                && s.window_list_mode == mode
                && s.search_button == search
                && s.autohide == autohide
                && s.dodge_windows == dodge_windows
                && s.screen == screen
                && s.margin == margin
            {
                return;
            }
            s.finish_press(false);
            s.hide_tip();
            s.hide_windows();
            s.hover = None;
            s.hover_part = None;
            if s.status_placement != placement {
                s.radio_worker.hide();
                s.radios = status::Radios::default();
            }
            s.status_placement = placement;
            s.order = order;
            s.app_icon_size = size;
            s.window_list_mode = mode;
            s.search_button = search;
            s.autohide = autohide;
            s.dodge_windows = dodge_windows;
            s.dodge_watch = None;
            s.dodge_watch = dodge_windows.then(|| dodge::Watch::new(s.hwnd));
            s.screen = screen;
            s.margin = margin;
            s.resolve_screen();
            s.away = 0;
            if !autohide && s.visible && !s.suspended && !s.revealed {
                // Setting `revealed` alone would leave the slide hidden.
                s.reveal();
            } else {
                s.refresh();
            }
        });
    }

    pub fn reload_pins(&mut self) {
        self.update(Some("reload_pins"), move |s| {
            s.finish_press(false);
            let pins = load_pins();
            if pins == s.pinned {
                return;
            }
            s.pinned = pins;
            s.migrate_pins();
            s.update_pins();
        });
    }

    pub fn refresh(&mut self) {
        self.update(Some("refresh"), move |s| {
            s.refresh();
        });
    }

    pub fn apply_theme(&mut self, dark: bool, backdrop: Backdrop, tint: Option<Tint>) {
        self.update(Some("apply_theme"), move |s| {
            s.finish_press(false);
            s.apply_material(dark, backdrop, tint);
        });
    }

    /// Hosts the notification area in the dock while `enabled`, which
    /// should follow the hidden taskbar. Failure leaves icons to Explorer.
    pub fn set_tray(&mut self, enabled: bool) {
        self.update(Some("set_tray"), move |s| {
            s.finish_press(false);
            if enabled == s.tray_host.is_some() {
                return;
            }
            if enabled {
                match TrayHost::start(s.hwnd, WM_TRAY_CHANGED) {
                    Ok(host) => s.tray_host = Some(host),
                    Err(error) => {
                        eprintln!("Dock notification area: {error}");
                        return;
                    }
                }
            } else {
                s.close_flyout();
                s.hide_tip();
                s.tray_host = None;
            }
            s.sync_tray();
        });
    }

    /// Keeps notification icons reaching Wisp after Explorer shows its taskbar.
    pub fn outrank_tray(&self) {
        self.update(Some("outrank_tray"), move |s| {
            if let Some(host) = &s.tray_host {
                host.outrank();
            }
        });
    }

    /// Lets the dock auto-hide: it appears when the pointer reaches the
    /// bottom edge of a screen.
    pub fn show(&mut self) {
        self.update(Some("show"), move |s| {
            if s.visible && !s.suspended {
                return;
            }
            s.suspended = false;
            s.visible = true;
            // A dock that stays visible comes back in place, without sliding.
            s.revealed = !s.autohide;
            if !s.revealed {
                s.radio_worker.hide();
            }
            s.surface_rect = None;
            s.stop_slide();
            s.start_poll(POLL_MS);
            s.refresh();
        });
    }
    /// Reveals the dock for good, with a fixed hover, so screenshots can show it
    /// without moving the pointer.
    pub fn hold(&mut self, hover: Option<usize>, hover_part: Option<&str>, dpi: Option<u32>) {
        let hover_part = hover_part.map(str::to_owned);
        self.update(Some("hold"), move |s| {
            let hover_part = hover_part.as_deref();
            s.held = true;
            s.held_dpi = dpi;
            s.revealed = true;
            s.hover = hover;
            s.animate_hover();
            s.hover_part = match hover_part {
                Some("volume" | "battery" | "status") => Some(logic::Part::Status),
                Some("clock") => Some(logic::Part::Clock),
                Some("chevron") => Some(logic::Part::Chevron),
                Some(part) => part
                    .strip_prefix("tray")
                    .and_then(|i| i.parse().ok())
                    .map(logic::Part::Tray),
                _ => None,
            };
            // "flyout" opens the flyout, "flyout2" also hovers its third icon.
            s.held_flyout = hover_part
                .and_then(|part| part.strip_prefix("flyout"))
                .map(|rest| rest.parse().ok());
            s.reveal();
            s.stop_slide();
            s.place();
            if hover_part == Some("desktops") {
                s.show_desktops(desktops::read());
            }
            s.sync_tray();
        });
    }
    /// Whether the dock stays on screen instead of auto-hiding.
    pub fn stays_visible(&self) -> bool {
        !self.autohide.get()
    }

    /// The room a dock that stays visible keeps at the bottom of the primary
    /// screen, in DIPs: its height and the margins above and below it.
    pub fn reserved_height(&self) -> f32 {
        let scale = logic::layout_scale(self.app_icon_size.get());
        let margin = self.margin.get();
        // On the edge, the dock needs no room below it, and none above.
        logic::height(scale)
            + if margin > 0.0 {
                2.0 * logic::margin(margin, scale)
            } else {
                0.0
            }
    }

    /// Hides the dock until `show`, such as while the launcher is open.
    pub fn hide(&mut self) {
        self.update(Some("hide"), move |s| {
            s.retract();
            s.visible = false;
            s.revealed = false;
            s.listen(false);
            unsafe {
                let _ = KillTimer(Some(s.hwnd), POLL_TIMER);
                let _ = ShowWindow(s.hwnd, SW_HIDE);
            }
        });
    }
}

impl Drop for Dock {
    fn drop(&mut self) {
        EVENT_TARGET.with(|target| target.set(HWND::default()));
        if let Ok(mut s) = self.state.try_borrow_mut() {
            s.finish_press(false);
            s.listen(false);
            s.hide_windows();
        }
        unsafe {
            for hook in self.hooks.drain(..) {
                let _ = UnhookWinEvent(hook);
            }
            untrack_foreground();
            let _ = KillTimer(Some(self.hwnd), REFRESH_TIMER);
            let _ = KillTimer(Some(self.hwnd), POLL_TIMER);
            let _ = KillTimer(Some(self.hwnd), TIP_TIMER);
            let _ = KillTimer(Some(self.hwnd), DESKTOP_TIMER);
            let _ = KillTimer(Some(self.hwnd), WINDOWS_TIMER);
            let _ = KillTimer(Some(self.hwnd), WINDOWS_HIDE_TIMER);
            let _ = KillTimer(Some(self.hwnd), CLOCK_TIMER);
            let _ = KillTimer(Some(self.hwnd), DODGE_TIMER);
            // Remove the pointer before synchronous destruction can reenter the wndproc.
            for hwnd in self.popups.iter().copied().chain(std::iter::once(self.hwnd)) {
                if !hwnd.is_invalid() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
            }
            // Destroys the owned flyout, tooltip and window list too.
            if self.shared {
                for hwnd in &self.popups {
                    let _ = DestroyWindow(*hwnd);
                }
            } else {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

impl State {
    /// Paint directly: UpdateWindow would reenter a wndproc whose state is borrowed.
    fn paint_now(&mut self) {
        if self.suspended {
            // A shared dock's window is the open launcher's: let it paint.
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
            return;
        }
        match self.paint(None) {
            Ok(()) => unsafe {
                let _ = ValidateRect(Some(self.hwnd), None);
            },
            Err(error) => {
                eprintln!("Dock redraw: {error}");
                unsafe {
                    let _ = InvalidateRect(Some(self.hwnd), None, false);
                }
            }
        }
    }

    fn request_motion_tick(&mut self) {
        self.hover_tick.get_or_insert_with(Instant::now);
        unsafe { SetTimer(Some(self.hwnd), HOVER_TIMER, 10, None) };
    }

    fn update_app_motion(&mut self, old: &[Item], new: &[Item]) {
        if old.len() == new.len()
            && old
                .iter()
                .zip(new)
                .all(|(a, b)| a.app.id.eq_ignore_ascii_case(&b.app.id))
        {
            return;
        }
        let now = Instant::now();
        let mut prior: HashMap<String, (f32, f32)> = old
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let identity = item.app.id.to_lowercase();
                let (position, opacity) = self.app_motion.get(&identity).map_or((index as f32, 1.0), |motion| {
                    let (position, opacity, _) = motion.value(now);
                    (position, opacity)
                });
                (identity, (position, opacity))
            })
            .collect();
        for exit in &self.app_exits {
            let (position, opacity, _) = exit.motion.value(now);
            if new.iter().any(|item| item.app.id.eq_ignore_ascii_case(&exit.identity)) {
                prior.insert(exit.identity.clone(), (position, opacity));
            }
        }
        let new_ids: Vec<_> = new.iter().map(|item| item.app.id.to_lowercase()).collect();
        self.app_exits
            .retain(|exit| !new_ids.iter().any(|id| id == &exit.identity));
        self.app_exits.retain(|exit| exit.motion.value(now).2);
        self.app_motion.clear();
        for (index, item) in new.iter().enumerate() {
            let identity = item.app.id.to_lowercase();
            let target = index as f32;
            let (from, opacity_from, duration) = if let Some((position, opacity)) = prior.remove(&identity) {
                (position, opacity, motion::MOVE_MS)
            } else {
                (target, 0.0, motion::ENTER_MS)
            };
            if self.animations_enabled && ((from - target).abs() > 0.001 || opacity_from < 0.999) {
                self.app_motion.insert(
                    identity,
                    motion::Motion::arriving(from, target, opacity_from, Duration::from_millis(duration), now),
                );
            }
        }
        for item in old {
            let identity = item.app.id.to_lowercase();
            if let Some((position, opacity)) = prior.remove(&identity)
                && self.animations_enabled
            {
                self.app_exits.push(AppExit {
                    item: item.clone(),
                    identity,
                    motion: motion::Motion::departing(position, opacity, Duration::from_millis(motion::EXIT_MS), now),
                });
            }
        }
        if !self.app_motion.is_empty() || !self.app_exits.is_empty() {
            self.request_motion_tick();
        }
    }

    fn update_tray_motion(
        &mut self,
        old: &[tray::Shown],
        old_inline: &[usize],
        new: &[tray::Shown],
        new_inline: &[usize],
    ) {
        if old
            .iter()
            .map(|shown| shown.icon.key())
            .eq(new.iter().map(|shown| shown.icon.key()))
            && old_inline == new_inline
        {
            return;
        }
        let now = Instant::now();
        let prior = self.tray_prior(old, old_inline, new, now);
        let new_inline_rank = inline_ranks(new, new_inline);
        self.tray_exits
            .retain(|exit| !new.iter().any(|shown| shown.icon.key() == exit.shown.icon.key()));
        self.tray_exits.retain(|exit| exit.motion.order.value(now).2);
        self.tray_motion.clear();
        for (index, shown) in new.iter().enumerate() {
            let key = shown.icon.key();
            let target = index as f32;
            let (target_x, target_y) = logic::flyout_cell(index);
            let prior = prior.get(&key).copied().unwrap_or_else(|| TrayPrior {
                order: target,
                opacity: 0.0,
                inline: new_inline_rank.get(&key).copied(),
                x: target_x,
                y: target_y,
            });
            let entering = prior.opacity < 0.999;
            let order = motion::Motion::arriving(
                prior.order,
                target,
                prior.opacity,
                Duration::from_millis(if entering { motion::ENTER_MS } else { motion::MOVE_MS }),
                now,
            );
            let inline = new_inline_rank.get(&key).copied().map(|to| {
                let from = prior.inline.unwrap_or(to);
                motion::Motion::arriving(from, to, prior.opacity, order.duration, now)
            });
            let x = motion::Motion {
                from: prior.x,
                to: target_x,
                ..order
            };
            let y = motion::Motion {
                from: prior.y,
                to: target_y,
                ..order
            };
            if self.animations_enabled
                && (prior.opacity < 0.999
                    || (prior.order - target).abs() > 0.001
                    || (prior.x - target_x).abs() > 0.001
                    || (prior.y - target_y).abs() > 0.001
                    || inline.is_some_and(|m| (m.from - m.to).abs() > 0.001))
            {
                self.tray_motion.insert(key, TrayMotion { order, x, y, inline });
            }
        }
        self.queue_tray_exits(old, new, &prior, now);
        if !self.tray_motion.is_empty() || !self.tray_exits.is_empty() {
            self.request_motion_tick();
        }
    }

    /// Where each tray icon stood before the tray changed, carrying whatever
    /// part of a running transition it has already animated through.
    fn tray_prior(
        &self,
        old: &[tray::Shown],
        old_inline: &[usize],
        new: &[tray::Shown],
        now: Instant,
    ) -> HashMap<tray_host::Key, TrayPrior> {
        let old_inline_rank = inline_ranks(old, old_inline);
        let mut prior: HashMap<_, _> = old
            .iter()
            .enumerate()
            .map(|(index, shown)| {
                let key = shown.icon.key();
                let old_motion = self.tray_motion.get(&key);
                let (target_x, target_y) = logic::flyout_cell(index);
                let (order, opacity) = old_motion.map_or((index as f32, 1.0), |m| {
                    let (position, opacity, _) = m.order.value(now);
                    (position, opacity)
                });
                let (x, y) = old_motion.map_or((target_x, target_y), |m| (m.x.value(now).0, m.y.value(now).0));
                let inline = old_motion
                    .and_then(|m| m.inline)
                    .map(|m| m.value(now).0)
                    .or_else(|| old_inline_rank.get(&key).copied());
                (
                    key,
                    TrayPrior {
                        order,
                        opacity,
                        inline,
                        x,
                        y,
                    },
                )
            })
            .collect();
        // An icon that is leaving and coming back starts from where its exit
        // got to, rather than jumping to its flyout position.
        for exit in &self.tray_exits {
            let key = exit.shown.icon.key();
            if new.iter().any(|shown| shown.icon.key() == key) {
                let (order, opacity, _) = exit.motion.order.value(now);
                prior.insert(
                    key,
                    TrayPrior {
                        order,
                        opacity,
                        inline: exit.motion.inline.map(|motion| motion.value(now).0),
                        x: exit.motion.x.value(now).0,
                        y: exit.motion.y.value(now).0,
                    },
                );
            }
        }
        prior
    }

    /// Fades out the icons the tray no longer shows, where they already stood.
    fn queue_tray_exits(
        &mut self,
        old: &[tray::Shown],
        new: &[tray::Shown],
        prior: &HashMap<tray_host::Key, TrayPrior>,
        now: Instant,
    ) {
        if !self.animations_enabled {
            return;
        }
        for (index, shown) in old.iter().enumerate() {
            let key = shown.icon.key();
            if new.iter().any(|current| current.icon.key() == key) {
                continue;
            }
            let prior = prior.get(&key).copied().unwrap_or_else(|| {
                let (x, y) = logic::flyout_cell(index);
                TrayPrior {
                    order: index as f32,
                    opacity: 1.0,
                    inline: None,
                    x,
                    y,
                }
            });
            let exiting =
                motion::Motion::departing(prior.order, prior.opacity, Duration::from_millis(motion::EXIT_MS), now);
            self.tray_exits.push(TrayExit {
                shown: shown.clone(),
                motion: TrayMotion {
                    order: exiting,
                    x: motion::Motion {
                        from: prior.x,
                        to: prior.x,
                        ..exiting
                    },
                    y: motion::Motion {
                        from: prior.y,
                        to: prior.y,
                        ..exiting
                    },
                    inline: prior.inline.map(|position| motion::Motion {
                        from: position,
                        to: position,
                        ..exiting
                    }),
                },
                inline_position: prior.inline,
            });
        }
    }

    fn step_collection_motion(&mut self) -> bool {
        let now = Instant::now();
        self.app_motion.retain(|_, motion| motion.value(now).2);
        self.app_exits.retain(|exit| exit.motion.value(now).2);
        self.tray_motion.retain(|_, motion| motion.order.value(now).2);
        self.tray_exits.retain(|exit| exit.motion.order.value(now).2);
        !self.app_motion.is_empty()
            || !self.app_exits.is_empty()
            || !self.tray_motion.is_empty()
            || !self.tray_exits.is_empty()
    }

    fn paint(&mut self, rt: Option<&windows::Win32::Graphics::Direct2D::ID2D1HwndRenderTarget>) -> Result<()> {
        let _span = crate::util::perf::Span::new("dock_paint");
        let hwnd = self.hwnd;
        let parts = self.parts();
        let layout = self.row_layout();
        let State {
            renderer,
            items,
            app_motion,
            app_exits,
            icons,
            palette,
            dpi,
            hover_levels,
            app_icon_size,
            capacity,
            scroll,
            status,
            radios,
            hover_part,
            hover_part_level,
            tray,
            tray_motion,
            tray_exits,
            inline,
            flyout_open,
            ..
        } = self;
        let frame = &render::Frame {
            layout,
            dpi: *dpi,
            palette,
            items,
            app_motion,
            app_exits,
            icons,
            hover_levels,
            app_icon_size: *app_icon_size,
            layout_scale: logic::layout_scale(*app_icon_size),
            capacity: *capacity,
            scroll: *scroll,
            status,
            radios,
            hover_part: *hover_part,
            hover_part_level: *hover_part_level,
            parts: &parts,
            tray,
            tray_motion,
            tray_exits,
            inline,
            flyout_open: *flyout_open,
        };
        match rt {
            Some(rt) => renderer.draw_on(rt, frame),
            None => renderer.draw(hwnd, frame),
        }
    }

    fn apply_material(&mut self, dark: bool, backdrop: Backdrop, tint: Option<Tint>) {
        let key = crate::theme::MaterialKey::new(dark, backdrop, tint);
        if self.material == Some(key) {
            return;
        }
        self.material = Some(key);
        self.backdrop = backdrop;
        self.tint = tint;
        self.dark = dark;
        self.palette = crate::theme::apply_backdrop(self.hwnd, dark, backdrop, true, tint);
        // Popups over the dock (flyouts, tooltips, window lists) wear the same color.
        for hwnd in [self.flyout, self.tip, self.windows] {
            crate::theme::apply_backdrop(hwnd, dark, backdrop, true, tint);
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }

    fn refresh(&mut self) {
        if self.dragging() {
            return;
        }
        if self.suspended || !self.visible {
            return;
        }
        // Other apps' windows change constantly. A hidden dock skips the window
        // scan and catches up in `reveal`.
        if self.visible && !self.revealed && self.slide.is_none() && !self.held {
            unsafe {
                if IsWindowVisible(self.hwnd).as_bool() {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
            }
            return;
        }
        let before = self.layout_unchanged_ok.then(|| items_key(&self.items));
        let windows = open_windows::list();
        let pins = pins_key(&self.pinned);
        if pins != self.matched_pins {
            self.matched_pins = pins;
            self.app_matches.clear();
        }
        self.window_ids
            .retain(|hwnd, _| windows.iter().any(|w| w.hwnd == *hwnd));
        let now = Instant::now();
        let mut items: Vec<Item> = Vec::new();
        for window in windows {
            let aumid = match self.window_ids.get(&window.hwnd) {
                Some(id) if id.exe == window.exe && now.duration_since(id.read) < WINDOW_ID_TTL => id.aumid.clone(),
                _ => {
                    // A window that names no app may still belong to a packaged one,
                    // whose process does.
                    let aumid = window_aumid(HWND(window.hwnd as _)).or_else(|| {
                        logic::package_family(&window.exe).and_then(|_| open_windows::window_process_aumid(window.hwnd))
                    });
                    self.window_ids.insert(
                        window.hwnd,
                        WindowId {
                            exe: window.exe.clone(),
                            aumid: aumid.clone(),
                            read: now,
                        },
                    );
                    aumid
                }
            };
            let (pinned, apps) = (&self.pinned, &self.apps);
            let app = self
                .app_matches
                .entry((window.exe.clone(), aumid.clone()))
                .or_insert_with(|| {
                    logic::match_app(pinned, &window.exe, aumid.as_deref())
                        .or_else(|| logic::match_app(apps, &window.exe, aumid.as_deref()))
                        .cloned()
                })
                .clone()
                .unwrap_or_else(|| {
                    let id = aumid.filter(|s| !s.is_empty()).unwrap_or_else(|| window.exe.clone());
                    AppEntry {
                        aliases: Vec::new(),
                        name: open_windows::program_name(&window.exe).into(),
                        id,
                        path: (!window.exe.is_empty()).then(|| window.exe.clone()),
                    }
                });
            if app.id.is_empty() {
                continue;
            }
            if let Some(item) = items.iter_mut().find(|item| item.app.id.eq_ignore_ascii_case(&app.id)) {
                item.windows.push(window);
            } else {
                items.push(Item {
                    app,
                    windows: vec![window],
                });
            }
        }
        // A slot may now belong to another app, or contain different windows.
        let previous = self
            .windows_slot
            .and_then(|slot| self.item_at(slot))
            .map(|item| (item.app.id.clone(), item.app.name.clone(), item.windows.clone()));
        let old_items = std::mem::take(&mut self.items);
        let previous_windows: Vec<_> = if self.window_list_mode == WindowListMode::Thumbnails {
            old_items
                .iter()
                .map(|item| (item.app.id.clone(), item.windows.clone()))
                .collect()
        } else {
            Vec::new()
        };
        self.items = logic::stable_order(old_items.clone(), items, |old, new| {
            old.app.id.eq_ignore_ascii_case(&new.app.id)
        });
        // Preserve first-seen window order only for preview mode.
        if self.window_list_mode == WindowListMode::Thumbnails {
            for item in &mut self.items {
                if let Some((_, old)) = previous_windows
                    .iter()
                    .find(|(id, _)| id.eq_ignore_ascii_case(&item.app.id))
                {
                    item.windows = logic::stable_order(old.clone(), std::mem::take(&mut item.windows), |old, new| {
                        old.hwnd == new.hwnd
                    });
                }
            }
        }
        self.order_pins();
        let ordered = self.items.clone();
        self.update_app_motion(&old_items, &ordered);
        if let Some(slot) = self.windows_slot
            && self.item_at(slot).is_none_or(|item| {
                !logic::show_window_list(self.window_list_mode, item.windows.len())
                    || previous.as_ref().is_none_or(|(id, name, windows)| {
                        !id.eq_ignore_ascii_case(&item.app.id)
                            || *name != item.app.name
                            || (self.window_list_mode != WindowListMode::Thumbnails
                                && (windows.len() != item.windows.len()
                                    || windows
                                        .iter()
                                        .any(|old| !item.windows.iter().any(|new| old.hwnd == new.hwnd))))
                    })
            })
        {
            self.hide_windows();
        }
        let status = status::read(self.status_placement);
        let unchanged = before.is_some_and(|before| before == items_key(&self.items)) && status == self.status;
        self.status = status;
        if !unchanged {
            self.place();
        }
        if self.suspended {
            return;
        }
        self.update_dodge();
        let fullscreen = fullscreen_foreground(self.hwnd);
        self.set_fullscreen(fullscreen);
        if !self.fullscreen {
            self.refresh_window_titles();
        }
        if self.fullscreen && !self.revealed_over_fullscreen() {
            self.retract();
            self.revealed = false;
        }
        unsafe {
            let was_shown = IsWindowVisible(self.hwnd).as_bool();
            let shown = self.visible
                && (self.revealed || self.slide.is_some())
                && (!self.fullscreen || self.revealed_over_fullscreen());
            let _ = ShowWindow(self.hwnd, if shown { SW_SHOWNOACTIVATE } else { SW_HIDE });
            if unchanged && shown && was_shown {
                // Nothing to draw: the same apps, windows and status.
            } else if shown && !was_shown {
                // Layout no longer reorders the dock; come back above other
                // topmost windows only when it appears.
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                self.paint_now();
            } else {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
    }

    /// Ends whatever the dock is doing for the user, before it goes out of
    /// sight: a press, the flyout, the tooltip, the window list, a slide and
    /// the radio reads.
    /// Works out the screen the dock stays on, after a setting or display
    /// change, and shares it with the launcher and the dock's other threads.
    fn resolve_screen(&mut self) {
        self.fixed = match &self.screen {
            ScreenChoice::Pointer if self.autohide => None,
            ScreenChoice::Named(id) => crate::screens::find(id)
                .map(|screen| screen.bounds)
                .or_else(crate::screens::main),
            _ => crate::screens::main(),
        };
        if let Ok(mut screen) = SCREEN.lock() {
            *screen = (self.fixed, self.screen != ScreenChoice::Pointer);
        }
    }

    fn retract(&mut self) {
        self.finish_press(false);
        self.close_flyout();
        self.hide_tip();
        self.hide_windows();
        self.stop_slide();
        self.radio_worker.hide();
        self.edge_previous = None;
        self.edge_held = None;
        self.reveal_at = None;
    }

    fn apply_apps(&mut self, apps: &[AppEntry], icons: &HashMap<String, Arc<IconPixels>>) {
        let mut changed = self.apps != apps;
        if changed {
            self.apps = apps.to_vec();
            self.app_matches.clear();
            self.migrate_pins();
        }
        for (id, pixels) in icons {
            if !self.icons.contains_key(id) {
                self.icons.insert(id.clone(), pixels.clone());
                changed = true;
            }
        }
        if changed {
            self.refresh();
        }
    }

    fn order_pins(&mut self) {
        if self.pinned.is_empty() {
            self.items.retain(|item| !item.windows.is_empty());
            return;
        }
        let running = std::mem::take(&mut self.items)
            .into_iter()
            .filter(|item| !item.windows.is_empty())
            .collect();
        self.items = logic::pinned_first(
            self.pinned.iter().map(|pin| Item {
                app: AppEntry {
                    aliases: Vec::new(),
                    id: pin.id.clone(),
                    name: pin.name.clone(),
                    path: pin.path.clone(),
                },
                windows: Vec::new(),
            }),
            running,
            |a, b| a.app.id.eq_ignore_ascii_case(&b.app.id),
        );
    }

    /// Moves pins made from a Store app's exe to the app's ID, once the index knows it.
    fn migrate_pins(&mut self) {
        if logic::migrate_packaged_pins(&mut self.pinned, &self.apps) {
            self.save_pins();
        }
    }

    fn update_pins(&mut self) {
        self.hide_windows();
        self.hide_tip();
        self.hover = None;
        self.order_pins();
        self.place();
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn row_layout(&self) -> logic::RowLayout {
        logic::RowLayout {
            launcher: self.search_button,
            apps: logic::AppLayout {
                count: self.count(),
                pinned: self.pinned.len().saturating_sub(self.scroll).min(self.count()),
            },
            order: self.order,
            status: self.status_placement,
            percent_width: self.percent_width,
            tray: self.tray_host.as_ref().map(|_| logic::TrayLayout {
                inline: self.inline.len(),
                overflow: !self.hidden.is_empty(),
            }),
        }
    }

    fn count(&self) -> usize {
        self.items.len().saturating_sub(self.scroll).min(self.capacity)
    }

    fn update_dodge(&mut self) {
        if !self.dodge_windows || self.suspended || !self.visible {
            return;
        }
        let height = (logic::height(logic::layout_scale(self.app_icon_size)) * self.dpi as f32 / 96.0).round() as i32;
        let rect = RECT {
            left: self.left,
            top: self.top,
            right: self.left + self.width,
            bottom: self.top + height,
        };
        self.overlapped = self.dodge_watch.as_ref().is_some_and(|watch| watch.overlaps(rect));
        if !self.overlapped && !self.revealed && !fullscreen_foreground(self.hwnd) {
            self.revealed = true;
            self.away = 0;
            self.start_slide(0.0);
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    }

    fn revealed_over_fullscreen(&self) -> bool {
        let foreground = unsafe { GetForegroundWindow() };
        self.fullscreen_reveal == Some(foreground)
    }

    fn set_fullscreen(&mut self, fullscreen: bool) {
        if !fullscreen {
            self.fullscreen_reveal = None;
        }
        self.fullscreen = fullscreen;
    }

    /// Slides the dock in when the pointer reaches a bottom edge, and out once
    /// it has been away for a moment.
    /// `waiting`: a menu or a launch of the dock's is waiting on the user.
    fn poll(&mut self, waiting: bool) {
        let _span = crate::util::perf::Span::new("dock_poll");
        let mut cursor = POINT::default();
        if unsafe { GetCursorPos(&mut cursor) }.is_err() {
            self.edge_previous = None;
            return;
        }
        self.hold_bottom_crossing(&mut cursor);
        let hidden = !self.revealed && self.slide.is_none();
        let fullscreen = fullscreen_foreground(self.hwnd);
        self.set_fullscreen(fullscreen);
        if !hidden && fullscreen && !self.revealed_over_fullscreen() {
            self.retract();
            self.revealed = false;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            return;
        }
        if self.press.is_some() && unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } >= 0 {
            self.finish_press(true);
        }
        if !self.revealed {
            if (!self.autohide || self.dodge_windows && !self.overlapped) && !fullscreen {
                // Back after a fullscreen app, or after the launcher closed.
                if !fullscreen_foreground(self.hwnd) {
                    self.reveal();
                }
                return;
            }
            // Dragging along the bottom edge, such as a scroll bar, is not a request for the dock.
            let dragging =
                unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 || GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 };
            let moved = cursor != self.last_cursor;
            self.last_cursor = cursor;
            // On a chosen screen, other screens' bottom edges don't count.
            let monitor = cursor_monitor(cursor).filter(|m| self.fixed.is_none_or(|fixed| fixed == *m));
            let at_edge = monitor.is_some_and(|m| cursor.y >= m.bottom - 2);
            self.reveal_at = None;
            let near_edge = monitor.is_some_and(|m| cursor.y >= m.bottom - (m.bottom - m.top) / 3);
            if !dragging && at_edge {
                self.fullscreen_reveal = fullscreen.then(|| unsafe { GetForegroundWindow() });
                self.listen(false);
                self.reveal_at = Some(cursor);
                self.reveal();
                self.start_poll(POLL_MS);
            } else if !near_edge {
                // Away from the edge, the slow poll is enough.
                self.listen(false);
                self.set_poll(POLL_MS);
            } else if moved {
                // Over a full-screen app, the slow poll is enough. The check
                // runs only when the pointer starts to move, so a resting
                // pointer costs no more than before.
                self.still_polls = 0;
                self.listen(false);
                let fast = self.poll_ms == NEAR_POLL_MS || !fullscreen_foreground(self.hwnd);
                self.set_poll(if fast { NEAR_POLL_MS } else { POLL_MS });
            } else if self.still_polls < STILL_POLLS {
                // A resting pointer can't reach the edge. Poll slowly until it
                // moves again, and let Windows report that movement unless a
                // full-screen app is in front. Checked once per rest.
                self.still_polls += 1;
                if self.still_polls == STILL_POLLS {
                    if !fullscreen_foreground(self.hwnd) {
                        self.listen(true);
                    }
                    self.set_poll(POLL_MS);
                }
            }
            return;
        }
        self.listen(false);
        // Once the dock hides, a resting pointer counts its rest afresh.
        self.still_polls = 0;
        if (self.autohide || fullscreen) && self.poll_ms != POLL_MS {
            // HIDE_AFTER counts slow polls.
            self.start_poll(POLL_MS);
        }
        let mut rect = RECT::default();
        let _ = unsafe { GetWindowRect(self.hwnd, &mut rect) };
        if poll_flyout_clicks(self.flyout_open, self.held, self.flyout_menu.is_some())
            && unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 || GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 }
        {
            let mut flyout = RECT::default();
            let _ = unsafe { GetWindowRect(self.flyout, &mut flyout) };
            let inside =
                |r: &RECT| cursor.x >= r.left && cursor.x < r.right && cursor.y >= r.top && cursor.y < r.bottom;
            if !inside(&flyout) && !inside(&rect) {
                self.close_flyout();
            }
        }
        let slack = (12 * self.dpi / 96) as i32;
        // The gap below the dock counts as on it, so the pointer can rest on the edge.
        // The dock stays while its flyout is open.
        let mut windows_rect = RECT::default();
        let windows_open = unsafe { IsWindowVisible(self.windows) }.as_bool()
            && unsafe { GetWindowRect(self.windows, &mut windows_rect) }.is_ok();
        let over_windows = windows_open
            && cursor.x >= windows_rect.left
            && cursor.x < windows_rect.right
            && cursor.y >= windows_rect.top
            && cursor.y < windows_rect.bottom;
        // The dock stays under its own menu, wherever the pointer goes in it.
        let near = (!self.autohide || self.dodge_windows && !self.overlapped) && !fullscreen
            || waiting
            || self.held
            || self.press.is_some()
            || self.flyout_open
            || over_windows
            || cursor.x >= rect.left - slack && cursor.x < rect.right + slack && cursor.y >= rect.top - slack
            // The whole bottom edge reveals the dock, so resting anywhere on it keeps it up.
            // Otherwise a pointer beside the dock hides it and shows it again in a loop.
            || cursor_monitor(cursor).is_some_and(|m| {
                cursor.y >= m.bottom - 2 && rect.left < m.right && rect.right > m.left
            });
        if near {
            self.away = 0;
        } else {
            self.away += 1;
            if self.away >= HIDE_AFTER {
                self.hide_tip();
                self.hide_windows();
                self.revealed = false;
                self.radio_worker.hide();
                self.start_slide(1.0);
                return;
            }
        }
        if !self.autohide && !fullscreen {
            // Nothing to count: only fullscreen apps and clicks away from the
            // flyout matter, and the flyout and window list need a quick answer.
            let busy = self.press.is_some() || self.flyout_open || windows_open || self.held;
            self.set_poll(if busy { POLL_MS } else { QUIET_POLL_MS });
        }
    }

    /// Checks sampled downward motion, with no hook or clipping.
    fn hold_bottom_crossing(&mut self, cursor: &mut POINT) {
        let dragging =
            unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 || GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 };
        if !self.visible || !self.autohide || self.suspended || self.held || dragging {
            self.edge_previous = None;
            self.edge_held = None;
            return;
        }
        let previous = self.edge_previous.replace((*cursor, Instant::now()));
        // Test the latch before resetting it: the second push can land well
        // below the edge in a single poll and must still pass through freely.
        let already_held = self.edge_held.is_some();
        if !self.revealed
            && !already_held
            && let Some((previous, sampled)) = previous
            && cursor.y > previous.y
            && logic::glided(previous, *cursor, sampled.elapsed())
            && let Some(upper) = cursor_monitor(previous)
            && let Some(lower) = cursor_monitor(*cursor)
            && upper.bottom == lower.top
            && self.fixed.is_none_or(|fixed| fixed == upper)
            && !fullscreen_foreground(self.hwnd)
        {
            let mut dpi_x = 96;
            let mut dpi_y = 96;
            let monitor = unsafe { MonitorFromPoint(previous, MONITOR_DEFAULTTONULL) };
            if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok() {
                let (_, _, width) = self.dimensions(upper.right - upper.left, dpi_x.max(96));
                let left = upper.left + (upper.right - upper.left - width) / 2;
                let span = left..left + width;
                if let Some(held) = logic::bottom_edge_hold(&[upper, lower], previous, *cursor, span.clone(), false)
                    && unsafe { SetCursorPos(held.x, held.y) }.is_ok()
                {
                    *cursor = held;
                    self.edge_previous = Some((held, Instant::now()));
                    self.edge_held = Some((upper, span));
                }
            }
        }
        if self
            .edge_held
            .as_ref()
            .is_some_and(|(upper, span)| !logic::at_held_edge(*upper, *cursor, span))
        {
            self.edge_held = None;
        }
    }

    /// Starts or restarts the poll timer at `ms`.
    fn start_poll(&mut self, ms: u32) {
        self.poll_ms = ms;
        unsafe {
            SetTimer(Some(self.hwnd), POLL_TIMER, ms, None);
        }
    }

    /// Changes the poll timer to `ms` unless it already runs at that interval.
    fn set_poll(&mut self, ms: u32) {
        if ms != self.poll_ms {
            self.start_poll(ms);
        }
    }

    /// Asks Windows to report pointer movement (`WM_INPUT`), or stops it. Only
    /// a resting pointer listens; a moving one is followed by the fast poll.
    fn listen(&mut self, on: bool) {
        if self.listening == on {
            return;
        }
        let device = RAWINPUTDEVICE {
            // The generic desktop page's mouse.
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: if on { RIDEV_INPUTSINK } else { RIDEV_REMOVE },
            hwndTarget: if on { self.hwnd } else { HWND::default() },
        };
        let result = unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) };
        if let Err(error) = &result {
            eprintln!("Dock pointer listener: {error}");
        }
        // Without the listener, a resting pointer keeps the slow poll as before.
        self.listening = on && result.is_ok();
    }

    /// The pointer moved while resting near the edge: follow it with the fast poll.
    fn wake(&mut self) {
        if self.listening {
            self.listen(false);
            self.still_polls = 0;
            self.start_poll(NEAR_POLL_MS);
        }
    }

    /// Shows the dock, or reverses an outgoing slide at its current position.
    fn reveal(&mut self) {
        let hidden = !self.revealed && self.slide.is_none();
        self.revealed = true;
        self.update_status();
        self.away = 0;
        if hidden {
            self.slide_to = 1.0;
        }
        self.start_slide(0.0);
        self.refresh();
    }

    /// How far through its time a running slide is: 1 or more once it is over.
    fn slide_progress(&self) -> Option<f32> {
        self.slide
            .map(|start| start.elapsed().as_secs_f32() * 1000.0 / crate::util::perf::slowdown() / SLIDE_MS)
    }

    fn slide_value(&self) -> f32 {
        self.slide_value_at(self.slide_progress())
    }

    fn slide_value_at(&self, progress: Option<f32>) -> f32 {
        progress.map_or(self.slide_to, |t| logic::slide_value(self.slide_from, self.slide_to, t))
    }

    fn start_slide(&mut self, to: f32) {
        if to > 0.5 {
            self.hide_windows();
        }
        crate::util::perf::event("slide_begin");
        if !self.animations_enabled {
            self.slide = None;
            self.slide_from = to;
            self.slide_to = to;
            let height =
                (logic::height(logic::layout_scale(self.app_icon_size)) * self.dpi as f32 / 96.0).round() as i32;
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    self.left,
                    self.top + (height as f32 * to).round() as i32,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                if to >= 1.0 && !self.revealed {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
            }
            return;
        }
        self.slide_from = self.slide_value();
        self.slide_to = to;
        self.slide = Some(Instant::now());
        self.request_frame();
    }

    /// Asks the owner for an animation frame. It looks for animations between
    /// messages of its own loop only, so one begun inside a menu's loop would
    /// wait for the menu to close.
    fn request_frame(&self) {
        unsafe {
            let _ = PostMessageW(Some(self.owner), WM_APP_FRAME, WPARAM(0), LPARAM(0));
        }
    }

    fn stop_slide(&mut self) {
        self.slide = None;
        self.slide_from = 0.0;
        self.slide_to = 0.0;
    }

    fn slide_offset(&self, height: i32) -> i32 {
        self.slide_offset_at(height, self.slide_value())
    }

    fn slide_offset_at(&self, height: i32, value: f32) -> i32 {
        let layout_scale = logic::layout_scale(self.app_icon_size);
        ((height + (logic::margin(self.margin, layout_scale) * self.dpi as f32 / 96.0).round() as i32) as f32 * value)
            .round() as i32
    }

    fn step_slide(&mut self) {
        let _span = crate::util::perf::Span::new("slide");
        crate::util::perf::event("slide_frame");
        let tick = Instant::now();
        let elapsed = self.slide.map_or(0.0, |s| s.elapsed().as_secs_f64() * 1000.0);
        // One reading of the clock places the dock and decides whether the
        // slide is over, so the last frame is always the resting place.
        let progress = self.slide_progress();
        unsafe {
            // `left`, `width` and the height are known from `place`.
            let height = logic::height(logic::layout_scale(self.app_icon_size));
            let offset = self.slide_offset_at(
                (height * self.dpi as f32 / 96.0).round() as i32,
                self.slide_value_at(progress),
            );
            let _ = SetWindowPos(
                self.hwnd,
                None,
                self.left,
                self.top + offset,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            if progress.is_some_and(|t| t >= 1.0) {
                self.slide = None;
                if !self.revealed {
                    self.fullscreen_reveal = None;
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                // Once per slide, where the icons came to rest.
                self.publish_rects();
            }
        }
        if crate::util::perf::hook_on("WISP_FRAME_TIMING") {
            eprintln!(
                "slide frame timestamp_ms={elapsed:.3} work_ms={:.3}",
                tick.elapsed().as_secs_f64() * 1000.0
            );
        }
    }

    fn animate_hover(&mut self) {
        if !self.animations_enabled {
            self.hover_levels.resize(self.items.len() + 1, 0.0);
            self.hover_levels.fill(0.0);
            if let Some(index) = self.hover
                && let Some(level) = self.hover_levels.get_mut(index)
            {
                *level = 1.0;
            }
            self.hover_part_level = if self.hover_part.is_some() { 1.0 } else { 0.0 };
            self.hover_tick = None;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), HOVER_TIMER);
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
            return;
        }
        if self.hover_tick.is_none() {
            self.hover_tick = Some(Instant::now());
            self.request_frame();
        }
    }

    fn step_hover(&mut self) {
        let now = Instant::now();
        let step = self.hover_tick.replace(now).map_or(1.0, |last| {
            now.duration_since(last).as_secs_f32() * 1000.0 / crate::util::perf::slowdown() / HOVER_MS
        });
        self.hover_levels.resize(self.items.len() + 1, 0.0);
        let mut moving = false;
        for (index, level) in self.hover_levels.iter_mut().enumerate() {
            let goal = if self.hover == Some(index) { 1.0 } else { 0.0 };
            *level += (goal - *level).clamp(-step, step);
            moving |= *level != goal;
        }
        let part_goal = if self.hover_part.is_some() { 1.0 } else { 0.0 };
        self.hover_part_level += (part_goal - self.hover_part_level).clamp(-step, step);
        moving |= self.hover_part_level != part_goal;
        moving |= self.step_collection_motion();
        moving |= self.step_flyout_settle();
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
            if self.flyout_open {
                let _ = InvalidateRect(Some(self.flyout), None, false);
            }
        }
        if !moving {
            self.hover_tick = None;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), HOVER_TIMER);
            }
        }
    }

    /// The same capacity and rounding for placement and a prospective edge hold.
    fn dimensions(&self, monitor_width: i32, dpi: u32) -> (usize, usize, i32) {
        let scale = dpi as f32 / 96.0;
        let layout_scale = logic::layout_scale(self.app_icon_size);
        let mut fixed = self.row_layout();
        fixed.apps = logic::AppLayout { count: 1, pinned: 0 };
        let available = monitor_width as f32 / scale - 8.0 * layout_scale - fixed.width(layout_scale)
            + logic::slot(layout_scale)
            - if !self.pinned.is_empty() && self.items.len() > self.pinned.len() {
                logic::separator_width(layout_scale)
            } else {
                0.0
            };
        let capacity = ((available / logic::slot(layout_scale)) as usize).max(1);
        let scroll = self.scroll.min(self.items.len().saturating_sub(capacity));
        let mut row = self.row_layout();
        row.apps.count = self.items.len().saturating_sub(scroll).min(capacity);
        row.apps.pinned = self.pinned.len().saturating_sub(scroll).min(row.apps.count);
        let width = (row.width(layout_scale) * scale).ceil() as i32;
        (capacity, scroll, width)
    }

    /// Keeps the flyout's opening bounce running until it settles.
    fn step_flyout_settle(&mut self) -> bool {
        if self
            .flyout_settle
            .is_some_and(|started| started.elapsed() >= Duration::from_millis(motion::FLYOUT_SETTLE_MS))
        {
            self.flyout_settle = None;
        }
        self.flyout_settle.is_some()
    }

    fn place(&mut self) {
        let previous = (self.dpi, self.left, self.top, self.width, self.scroll, self.capacity);
        if self.suspended {
            return;
        }
        match self.renderer.percent_width(logic::layout_scale(self.app_icon_size)) {
            Ok(width) => self.percent_width = width,
            Err(error) => eprintln!("Dock percentage width: {error}"),
        }
        unsafe {
            // The dock appears on its chosen screen, or on the screen whose
            // bottom edge the pointer touched.
            let mut cursor = POINT::default();
            if let Some(point) = self.reveal_at.filter(|_| self.autohide && self.revealed) {
                cursor = point;
            } else if self.autohide {
                let _ = GetCursorPos(&mut cursor);
            }
            let monitor = if self.dragging() {
                MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTOPRIMARY)
            } else if let Some(fixed) = self.fixed {
                MonitorFromRect(&fixed, MONITOR_DEFAULTTOPRIMARY)
            } else {
                MonitorFromPoint(cursor, MONITOR_DEFAULTTOPRIMARY)
            };
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                return;
            }
            // Move first, then query the window's new monitor DPI. Skipped on the
            // same monitor, where the jump would show.
            if MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONULL) != monitor {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    info.rcMonitor.left,
                    info.rcMonitor.bottom - 60,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW,
                );
            }
            self.dpi = self.held_dpi.unwrap_or_else(|| GetDpiForWindow(self.hwnd)).max(96);
            let scale = self.dpi as f32 / 96.0;
            // Notification icons are rendered for the DPI they are shown at.
            let size = tray::icon_size(self.dpi);
            if self
                .tray
                .iter()
                .any(|shown| shown.pixels.as_ref().is_some_and(|p| p.width != size as u32))
            {
                let icons = std::mem::take(&mut self.tray)
                    .into_iter()
                    .map(|shown| shown.icon)
                    .collect();
                (self.tray, self.inline, self.hidden) = tray::update(Vec::new(), icons, size);
                self.tray_motion.clear();
                self.tray_exits.clear();
            }
            let size = logic::icon_pixels(self.dpi, self.app_icon_size);
            self.artwork.drain();
            for item in &self.items {
                {
                    let path = item
                        .app
                        .path
                        .clone()
                        .unwrap_or_else(|| format!("shell:AppsFolder\\{}", item.app.id));
                    if let Some(pixels) = self.artwork.request(self.hwnd, &item.app.id, &path, size) {
                        self.icons.insert(item.app.id.clone(), pixels);
                    }
                }
            }
            let layout_scale = logic::layout_scale(self.app_icon_size);
            let (capacity, scroll, width) = self.dimensions(info.rcMonitor.right - info.rcMonitor.left, self.dpi);
            self.capacity = capacity;
            self.scroll = scroll;
            let height = (logic::height(layout_scale) * scale).round() as i32;
            let x = info.rcMonitor.left + (info.rcMonitor.right - info.rcMonitor.left - width) / 2;
            self.top =
                info.rcMonitor.bottom - height - (logic::margin(self.margin, layout_scale) * scale).round() as i32;
            self.left = x;
            self.width = width;
            let y = self.top + self.slide_offset(height);
            let mut old = RECT::default();
            let known = GetWindowRect(self.hwnd, &mut old).is_ok();
            let resized = !known || old.right - old.left != width || old.bottom - old.top != height;
            let flags = SWP_NOACTIVATE | SWP_NOZORDER | if resized { SWP_NOCOPYBITS } else { SWP_NOSIZE };
            if resized || old.left != x || old.top != y {
                let _ = SetWindowPos(self.hwnd, None, x, y, width, height, flags);
            }
            if resized {
                self.paint_now();
            }
        }
        if previous != (self.dpi, self.left, self.top, self.width, self.scroll, self.capacity) {
            self.hide_windows();
        }
        // The chevron and icons move whenever the dock's width changes.
        if self.flyout_open {
            self.layout_flyout();
        }
        if unsafe { IsWindowVisible(self.tip) }.as_bool() {
            self.show_tip();
        }
        self.publish_rects();
    }

    /// The status parts, with the notification area while the dock hosts it.
    fn parts(&self) -> Vec<logic::Part> {
        self.status.parts(self.row_layout().tray, self.status_placement)
    }

    /// A part's rectangle on screen where the dock rests, in physical pixels.
    fn part_rect(&self, part: logic::Part) -> Option<RECT> {
        let layout_scale = logic::layout_scale(self.app_icon_size);
        let row = self.row_layout();
        let left = row.part_left(part, layout_scale)?;
        Some(self.span_rect(left, row.part_width(part, layout_scale)))
    }

    /// An app slot's rectangle on screen where the dock rests, in physical pixels.
    fn item_rect(&self, slot: usize) -> RECT {
        let layout_scale = logic::layout_scale(self.app_icon_size);
        self.span_rect(self.row_layout().left(slot, layout_scale), logic::slot(layout_scale))
    }

    /// A span of the dock's row on screen, from its left edge and width in
    /// DIPs, in physical pixels. Inside the launcher, the row is scaled to
    /// the launcher's current rect.
    fn span_rect(&self, left: f32, width: f32) -> RECT {
        let scale = self.dpi as f32 / 96.0;
        let px = |dip: f32| (dip * scale).round() as i32;
        let rect = self.surface_rect;
        let x = |dip| match rect {
            Some(rect) => {
                rect.left + (px(dip) as f32 * (rect.right - rect.left) as f32 / self.width.max(1) as f32).round() as i32
            }
            None => self.left + px(dip),
        };
        let height = logic::height(logic::layout_scale(self.app_icon_size));
        let top = rect.map_or(self.top + self.slide_offset(px(height)), |r| r.bottom - px(height));
        RECT {
            left: x(left),
            top,
            right: x(left + width),
            bottom: top + px(height),
        }
    }

    /// A flyout cell's rectangle on screen, in physical pixels.
    fn cell_rect(&self, index: usize) -> RECT {
        let scale = self.dpi as f32 / 96.0;
        let mut flyout = RECT::default();
        let _ = unsafe { GetWindowRect(self.flyout, &mut flyout) };
        let (left, top) = logic::flyout_cell(index);
        let px = |dip: f32| (dip * scale).round() as i32;
        RECT {
            left: flyout.left + px(left),
            top: flyout.top + px(top),
            right: flyout.left + px(left + logic::FLYOUT_CELL),
            bottom: flyout.top + px(top + logic::FLYOUT_CELL),
        }
    }

    /// Tells the tray host where icons are, for apps that place their
    /// windows by Shell_NotifyIconGetRect. Hidden icons point at the chevron.
    fn publish_rects(&self) {
        let Some(host) = &self.tray_host else { return };
        let mut rects = tray_host::Rects {
            fallback: self.part_rect(logic::Part::Chevron),
            ..Default::default()
        };
        for (position, &index) in self.inline.iter().enumerate() {
            if let Some(rect) = self.part_rect(logic::Part::Tray(position)) {
                rects.icons.insert(self.tray[index].icon.key(), rect);
            }
        }
        if self.flyout_open {
            for (position, &index) in self.hidden.iter().enumerate() {
                rects
                    .icons
                    .insert(self.tray[index].icon.key(), self.cell_rect(position));
            }
        }
        host.set_rects(rects);
    }

    /// Rereads the tray host's icons.
    fn sync_tray(&mut self) {
        let icons = self.tray_host.as_ref().map(TrayHost::icons).unwrap_or_default();
        let size = tray::icon_size(self.dpi);
        let old_tray = std::mem::take(&mut self.tray);
        let old_inline = std::mem::take(&mut self.inline);
        let (next_tray, next_inline, next_hidden) = tray::update(old_tray.clone(), icons, size);
        self.update_tray_motion(&old_tray, &old_inline, &next_tray, &next_inline);
        self.tray = next_tray;
        self.inline = next_inline;
        self.hidden = next_hidden;
        if self.flyout_hover.is_some_and(|i| i >= self.hidden.len()) {
            self.flyout_hover = None;
        }
        let stale = match self.tip_target {
            Some(tray::Tip::Inline(i)) => i >= self.inline.len(),
            Some(tray::Tip::Flyout(i)) => i >= self.hidden.len(),
            Some(tray::Tip::Chevron) => self.tray_host.is_none() || self.hidden.is_empty(),
            Some(tray::Tip::Status(_)) => false,
            // The desktop pill has nothing to do with the tray.
            None => false,
        };
        if stale {
            self.hide_tip();
        }
        if self.tray_host.is_none() || self.hidden.is_empty() {
            self.close_flyout();
        }
        self.place();
        if self.held {
            self.apply_hold();
        }
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    /// Shows the demo's held flyout or tooltip once the icons are known.
    fn apply_hold(&mut self) {
        if self.tray_host.is_none() && !matches!(self.hover_part, Some(logic::Part::Status | logic::Part::Icon(_))) {
            return;
        }
        if let Some(hover) = self.held_flyout {
            if !self.flyout_open {
                self.open_flyout();
            }
            self.flyout_hover = hover.filter(|&i| i < self.hidden.len());
            self.tip_target = self.flyout_hover.map(tray::Tip::Flyout);
        } else {
            self.tip_target = match self.hover_part {
                Some(part @ (logic::Part::Status | logic::Part::Icon(_))) => Some(tray::Tip::Status(part)),
                Some(logic::Part::Chevron) => Some(tray::Tip::Chevron),
                Some(logic::Part::Tray(i)) if i < self.inline.len() => Some(tray::Tip::Inline(i)),
                _ => None,
            };
        }
        self.show_tip();
        unsafe {
            let _ = InvalidateRect(Some(self.flyout), None, false);
        }
    }

    fn toggle_flyout(&mut self) {
        if self.flyout_open {
            self.close_flyout();
        } else {
            self.open_flyout();
        }
    }

    fn open_flyout(&mut self) {
        if self.tray_host.is_none() || self.hidden.is_empty() {
            return;
        }
        self.hide_tip();
        self.hide_windows();
        self.flyout_open = true;
        self.flyout_hover = None;
        self.flyout_settle = self.animations_enabled.then(Instant::now);
        if self.flyout_settle.is_some() {
            self.request_motion_tick();
        }
        self.layout_flyout();
        unsafe {
            let _ = SetWindowPos(
                self.flyout,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(self.flyout, SW_SHOWNA);
            // The click on the chevron lets Wisp take the foreground, which
            // the flyout needs for Esc and to close on a click elsewhere.
            if !self.held {
                let _ = SetForegroundWindow(self.flyout);
            }
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
        self.publish_rects();
    }

    /// Sizes the flyout to its icons and centers it above the chevron.
    fn layout_flyout(&mut self) {
        if self.hidden.is_empty() {
            self.close_flyout();
            return;
        }
        let scale = self.dpi as f32 / 96.0;
        let exit_count = self
            .tray_exits
            .iter()
            .map(|exit| exit.motion.order.to.max(0.0).ceil() as usize + 1)
            .max()
            .unwrap_or(0);
        let (width, height) = logic::flyout_size(self.hidden.len().max(exit_count));
        let (width, height) = ((width * scale).round() as i32, (height * scale).round() as i32);
        let Some(chevron) = self.part_rect(logic::Part::Chevron) else {
            return;
        };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            let _ = GetMonitorInfoW(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
        }
        let margin = (logic::FLYOUT_GAP * scale).round() as i32;
        let monitor = info.rcMonitor;
        let x = ((chevron.left + chevron.right - width) / 2)
            .min(monitor.right - margin - width)
            .max(monitor.left + margin);
        let y = self.top - margin - height;
        unsafe {
            // Tray updates can relayout an open flyout while an app's menu
            // sits above it. Preserve that order until the flyout opens again.
            let _ = SetWindowPos(self.flyout, None, x, y, width, height, SWP_NOACTIVATE | SWP_NOZORDER);
            let _ = InvalidateRect(Some(self.flyout), None, false);
        }
    }

    fn close_flyout(&mut self) {
        if !self.flyout_open {
            return;
        }
        self.flyout_open = false;
        self.flyout_hover = None;
        self.end_flyout_menu();
        self.flyout_settle = None;
        if matches!(self.tip_target, Some(tray::Tip::Flyout(_))) {
            self.hide_tip();
        }
        unsafe {
            let _ = ShowWindow(self.flyout, SW_HIDE);
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
        self.publish_rects();
    }

    /// Keeps the flyout open beside the menu that process `pid` is about to
    /// show, and starts watching for that menu to close. False if the process
    /// can't be identified or the hooks can't be set; the flyout then closes.
    fn start_flyout_menu(&mut self, pid: u32) -> bool {
        let Some(owner) = process_identity(pid) else {
            return false;
        };
        if self.flyout_menu != Some(owner) {
            // Kin found for another app, or an earlier process with this PID.
            self.flyout_kin.clear();
        }
        self.flyout_menu = Some(owner);
        self.flyout_menus.clear();
        self.flyout_own_press = false;
        if self.flyout_hooks.is_some() {
            return true;
        }
        unsafe {
            // Foreground, show, hide and destroy events already reach
            // `window_event` through the dock's own hooks.
            let menus = SetWinEventHook(
                EVENT_SYSTEM_MENUPOPUPSTART,
                EVENT_SYSTEM_MENUPOPUPEND,
                None,
                Some(window_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            // Toolkit menus that never take the foreground, like Qt's, only
            // close on a click elsewhere, which no window event reports.
            let instance = GetModuleHandleW(None).ok().map(HINSTANCE::from);
            let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(flyout_mouse), instance, 0);
            match mouse {
                Ok(mouse) if !menus.is_invalid() => {
                    self.flyout_hooks = Some((menus, mouse));
                    FLYOUT_MENU_TARGET.with(|target| target.set(self.flyout));
                    true
                }
                result => {
                    match result {
                        Ok(mouse) => {
                            eprintln!("Flyout menu hooks: no menu event hook");
                            let _ = UnhookWindowsHookEx(mouse);
                        }
                        Err(error) => eprintln!("Flyout menu hooks: {error}"),
                    }
                    if !menus.is_invalid() {
                        let _ = UnhookWinEvent(menus);
                    }
                    self.flyout_menu = None;
                    false
                }
            }
        }
    }

    /// Stops watching an icon's menu. The flyout itself stays as it is.
    fn end_flyout_menu(&mut self) {
        FLYOUT_MENU_TARGET.with(|target| target.set(HWND::default()));
        if let Some((menus, mouse)) = self.flyout_hooks.take() {
            unsafe {
                let _ = UnhookWinEvent(menus);
                let _ = UnhookWindowsHookEx(mouse);
            }
        }
        self.flyout_menu = None;
        self.flyout_kin.clear();
        self.flyout_menus.clear();
        self.flyout_own_press = false;
    }

    /// Handles a [`WM_FLYOUT_MENU`] report. True when the user left the menu
    /// and the flyout: the menu closed, another app took the foreground, or
    /// a press landed outside both.
    fn flyout_menu_event(&mut self, kind: usize, lp: LPARAM) -> bool {
        if self.flyout_menu.is_none() {
            return false;
        }
        let ours = std::process::id();
        let window = HWND(lp.0 as _);
        match kind {
            MENU_FOREGROUND => {
                let foreground = unsafe { GetForegroundWindow() };
                let pid = window_pid(foreground);
                if foreground.is_invalid() || pid == ours {
                    return false;
                }
                // Unconfirmed identity counts as another app.
                if self.flyout_app(pid) != Some(true) {
                    return true;
                }
                if unsafe { IsWindowVisible(foreground) }.as_bool() && menu_like(foreground) {
                    self.track_flyout_menu(foreground);
                }
                false
            }
            MENU_POPUP | MENU_SHOWN => {
                // Shows of unrelated windows are no reason to close.
                let shown = kind == MENU_POPUP || unsafe { IsWindowVisible(window) }.as_bool();
                if shown && menu_like(window) && self.flyout_app(window_pid(window)) == Some(true) {
                    self.track_flyout_menu(window);
                }
                false
            }
            MENU_CLOSED => {
                if self.flyout_menus.is_empty() {
                    return false;
                }
                self.flyout_menus
                    .retain(|&menu| menu != window && unsafe { IsWindowVisible(menu) }.as_bool());
                if !self.flyout_menus.is_empty() {
                    return false;
                }
                if std::mem::take(&mut self.flyout_own_press) {
                    // A press on the flyout dismissed the menu; the flyout
                    // handles that press itself, as without a menu.
                    self.end_flyout_menu();
                    return false;
                }
                true
            }
            MENU_PRESS => {
                let point = POINT {
                    x: (lp.0 & 0xFFFF) as u16 as i16 as i32,
                    y: ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32,
                };
                let target = unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) };
                if target.is_invalid() {
                    return true;
                }
                // The dock and flyout handle their own clicks, chevron included.
                let pid = window_pid(target);
                self.flyout_own_press = pid == ours;
                if self.flyout_own_press {
                    return false;
                }
                !(menu_like(target) && self.flyout_app(pid) == Some(true))
            }
            _ => false,
        }
    }

    /// Remembers one of the app's menu windows and keeps the flyout below it.
    fn track_flyout_menu(&mut self, menu: HWND) {
        if !self.flyout_menus.contains(&menu) {
            self.flyout_menus.push(menu);
        }
        keep_flyout_below_menu(self.flyout, menu);
    }

    /// Whether process `pid` is the flyout menu's app or one of its
    /// descendants. None when its identity can't be confirmed.
    fn flyout_app(&mut self, pid: u32) -> Option<bool> {
        let owner = self.flyout_menu?;
        let process = process_identity(pid)?;
        if process == owner || self.flyout_kin.contains(&process) {
            return Some(true);
        }
        let kin = descends_from(process, owner)?;
        if kin {
            self.flyout_kin.push(process);
        }
        Some(kin)
    }

    /// Sends a gesture on `tray[index]` to its app, as Explorer would.
    /// `center` is the icon's center on screen.
    fn click_tray(&mut self, index: usize, action: Action, center: POINT) {
        let Some(shown) = self.tray.get(index) else { return };
        let key = shown.icon.key();
        let double = Duration::from_millis(unsafe { GetDoubleClickTime() }.into());
        let action = match action {
            Action::Click
                if self
                    .tray_click
                    .is_some_and(|(last, at)| last == key && at.elapsed() < double) =>
            {
                self.tray_click = None;
                Action::DoubleClick
            }
            Action::Click => {
                self.tray_click = Some((key, Instant::now()));
                Action::Click
            }
            other => other,
        };
        self.hide_tip();
        if let Err(error) = tray_host::invoke(&self.tray[index].icon, action, center.x, center.y) {
            eprintln!("Dock notification icon: {error}");
            // No menu opens, so there is none to watch.
            if action == Action::Menu {
                self.end_flyout_menu();
            }
        }
    }

    /// An inline icon's gesture; its anchor is the icon's center.
    fn click_inline(&mut self, position: usize, action: Action) {
        let (Some(&index), Some(rect)) = (self.inline.get(position), self.part_rect(logic::Part::Tray(position)))
        else {
            return;
        };
        let center = POINT {
            x: (rect.left + rect.right) / 2,
            y: (rect.top + rect.bottom) / 2,
        };
        self.click_tray(index, action, center);
    }

    /// The pointer rests on `target`; its tooltip follows after a moment.
    fn hover_tip(&mut self, target: Option<tray::Tip>) {
        // The open flyout already shows what the chevron's tooltip offers.
        let target = target.filter(|&t| !(t == tray::Tip::Chevron && self.flyout_open));
        // Beside an icon's menu, a tooltip would raise the dock's popups,
        // flyout included, above the menu. Steam's menu opens slowly, so a
        // small move after the right-click was enough to bury it.
        let target = target.filter(|t| !(matches!(t, tray::Tip::Flyout(_)) && self.flyout_menu.is_some()));
        if self.tip_target == target || self.held {
            return;
        }
        self.hide_tip();
        self.tip_target = target;
        if target.is_some() {
            self.hide_windows();
            unsafe {
                SetTimer(Some(self.hwnd), TIP_TIMER, TIP_MS, None);
            }
        }
    }

    /// Lists the windows of the app under the pointer, or of none.
    fn hover_windows(&mut self, slot: Option<usize>) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), WINDOWS_HIDE_TIMER);
        }
        let slot = slot.filter(|&slot| {
            self.window_list_mode != WindowListMode::Off
                && self
                    .item_at(slot)
                    .is_some_and(|item| logic::show_window_list(self.window_list_mode, item.windows.len()))
        });
        if self.windows_slot == slot {
            // Returning to the same icon during a fade out should keep it open.
            if slot.is_some() {
                self.cancel_thumb_hide();
            }
            return;
        }
        let shown = self.windows_slot.is_some();
        self.hide_windows();
        self.windows_slot = slot;
        if slot.is_some() {
            self.hide_tip();
            unsafe {
                let _ = SetTimer(Some(self.hwnd), WINDOWS_TIMER, if shown { 0 } else { TIP_MS }, None);
            }
        }
    }

    /// The item in a visible slot.
    fn item_at(&self, slot: usize) -> Option<&Item> {
        slot.checked_sub(1).and_then(|i| self.items.get(i + self.scroll))
    }

    /// Drops every live preview when the popup closes or its windows change.
    fn clear_thumbnails(&mut self) {
        self.thumbnails.close();
        unsafe {
            let style = GetWindowLongPtrW(self.windows, GWL_EXSTYLE);
            if style & WS_EX_LAYERED.0 as isize != 0 {
                let _ = SetLayeredWindowAttributes(self.windows, COLORREF(0), 255, LWA_ALPHA);
                SetWindowLongPtrW(self.windows, GWL_EXSTYLE, style & !(WS_EX_LAYERED.0 as isize));
            }
        }
    }

    /// Applies the current fade to the previews and the popup.
    fn place_thumbnails(&mut self, amount: f32) {
        self.thumbnails.place(self.windows, self.dpi, amount);
    }

    /// Advances the fade, closing the popup when a hide finishes.
    fn step_thumb_anim(&mut self) {
        if self.thumbnails.step(self.hwnd, self.windows, self.dpi) {
            self.hide_windows();
        }
    }

    /// Starts the fade in when the previews first appear.
    fn show_thumb_anim(&mut self) {
        self.thumbnails.begin_show(self.hwnd, self.windows, self.dpi);
    }

    /// Starts the fade out, closing at once when there is nothing to animate.
    fn hide_thumb_anim(&mut self) {
        if !self.thumbnails.begin_hide(self.hwnd) {
            self.hide_windows();
        }
    }

    /// Reverses a fade out if the pointer came back before it finished.
    fn cancel_thumb_hide(&mut self) {
        self.thumbnails.cancel_hide();
    }

    /// Hides the window list and forgets its windows.
    fn hide_windows(&mut self) {
        // Hide before restoring full alpha, so a completed fade cannot flash.
        unsafe {
            let _ = ShowWindow(self.windows, SW_HIDE);
        }
        self.clear_thumbnails();
        if !self.name_hook.is_invalid() {
            unsafe {
                let _ = UnhookWinEvent(self.name_hook);
            }
            self.name_hook = HWINEVENTHOOK::default();
        }
        self.windows_slot = None;
        self.windows_hover = None;
        self.windows_close_hover = None;
        self.windows_rows.clear();
        self.windows_targets.clear();
        unsafe {
            let _ = KillTimer(Some(self.hwnd), WINDOWS_TIMER);
            let _ = KillTimer(Some(self.hwnd), WINDOWS_HIDE_TIMER);
            let _ = KillTimer(Some(self.hwnd), thumbnails::TIMER);
        }
    }

    /// Keeps the list a moment while the pointer crosses to it, then hides it.
    fn leave_windows(&mut self) {
        if self.windows_slot.is_none() {
            return;
        }
        let shown = unsafe { IsWindowVisible(self.windows) }.as_bool();
        if !shown {
            // It never appeared, so a pending hover is now stale.
            self.hide_windows();
            return;
        }
        unsafe {
            let _ = SetTimer(Some(self.hwnd), WINDOWS_HIDE_TIMER, WINDOWS_HIDE_MS, None);
        }
    }

    /// Draws the hovered app's windows above its icon.
    fn show_windows(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), WINDOWS_TIMER);
        }
        if !self.visible || self.suspended || self.fullscreen || !self.revealed || self.slide_to > 0.5 {
            self.hide_windows();
            return;
        }
        let Some(slot) = self.windows_slot else { return };
        let count = self.item_at(slot).map_or(0, |item| item.windows.len());
        if !logic::show_window_list(self.window_list_mode, count) {
            self.hide_windows();
            return;
        }
        let Some(item) = self.item_at(slot) else {
            self.hide_windows();
            return;
        };
        let rows: Vec<String> = item
            .windows
            .iter()
            .map(|window| match window.title.trim() {
                "" => item.app.name.clone(),
                title => title.to_string(),
            })
            .collect();
        let targets: Vec<isize> = item.windows.iter().map(|window| window.hwnd).collect();
        if rows.is_empty() {
            self.hide_windows();
            return;
        }
        self.windows_hover = None;
        self.windows_close_hover = None;
        if self.name_hook.is_invalid() {
            self.name_hook = unsafe {
                SetWinEventHook(
                    EVENT_OBJECT_NAMECHANGE,
                    EVENT_OBJECT_NAMECHANGE,
                    None,
                    Some(window_event),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
        }
        self.layout_windows(slot, rows, targets);
        self.show_thumb_anim();
    }

    /// Updates titles by handle, preserving the displayed order and click targets
    /// even when a foreground change has reordered the app's windows.
    fn refresh_window_titles(&mut self) {
        let Some(slot) = self.windows_slot.filter(|_| !self.windows_rows.is_empty()) else {
            return;
        };
        let Some(item) = self.item_at(slot) else { return };
        if self.window_list_mode != WindowListMode::Thumbnails {
            let mut rows = self.windows_rows.clone();
            for (row, target) in rows.iter_mut().zip(&self.windows_targets) {
                let Some(window) = item.windows.iter().find(|window| window.hwnd == *target) else {
                    self.hide_windows();
                    return;
                };
                *row = match window.title.trim() {
                    "" => item.app.name.clone(),
                    title => title.to_string(),
                };
            }
            if rows != self.windows_rows {
                self.layout_windows(slot, rows, self.windows_targets.clone());
            }
            return;
        }
        let targets: Vec<_> = item.windows.iter().map(|window| window.hwnd).collect();
        let rows: Vec<_> = item
            .windows
            .iter()
            .map(|window| match window.title.trim() {
                "" => item.app.name.clone(),
                title => title.to_string(),
            })
            .collect();
        // Re-layout cached registrations as sources resize or become minimized.
        self.layout_windows(slot, rows, targets);
    }

    /// Measures and places the list after its row text changes.
    fn layout_windows(&mut self, slot: usize, mut rows: Vec<String>, mut targets: Vec<isize>) {
        let scale = self.dpi as f32 / 96.0;
        let thumbnails = self.window_list_mode == WindowListMode::Thumbnails;
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST), &mut info) }.as_bool() {
            self.hide_windows();
            return;
        }
        let anchor = self.item_rect(slot);
        let gap = (6.0 * scale).round() as i32;
        let available = anchor.top - gap - (info.rcWork.top + gap);
        let wide = info.rcWork.right - info.rcWork.left - 2 * gap;
        if thumbnails {
            unsafe {
                let style = GetWindowLongPtrW(self.windows, GWL_EXSTYLE);
                SetWindowLongPtrW(self.windows, GWL_EXSTYLE, style | WS_EX_LAYERED.0 as isize);
            }
            self.thumbnails.sync(self.windows, &targets, self.dpi);
        } else {
            self.clear_thumbnails();
        }
        let capacity = if thumbnails {
            if logic::thumbnail_height(scale) <= available {
                logic::thumbnail_columns(wide, scale, &self.thumbnails.widths)
            } else {
                0
            }
        } else {
            logic::window_list_rows(available, scale, logic::LIST_PAD.1)
        };
        if capacity == 0 {
            self.hide_windows();
            return;
        }
        if rows.len() > capacity {
            // Keep the first (most recently used) windows. The final row only
            // reports the remainder and has no target or hover highlight.
            let visible = if thumbnails { capacity } else { capacity - 1 };
            let total = self.item_at(slot).map_or(targets.len(), |item| item.windows.len());
            rows.truncate(visible);
            targets.truncate(visible);
            rows.push(format!("+{} more", total - visible));
        }
        let (width, height) = if thumbnails {
            let more = rows.len() > targets.len();
            let tiles = rows.len() - usize::from(more);
            (
                logic::thumbnail_width(&self.thumbnails.widths[..tiles], more, scale),
                logic::thumbnail_height(scale),
            )
        } else {
            let Ok((width, height)) = self.windows_renderer.measure_windows(&rows) else {
                self.hide_windows();
                return;
            };
            ((width * scale).ceil() as i32, (height * scale).ceil() as i32)
        };
        let x = ((anchor.left + anchor.right - width) / 2)
            .min(info.rcWork.right - gap - width)
            .max(info.rcWork.left + gap);
        self.hide_tip();
        self.windows_hover = self.windows_hover.filter(|&row| row < targets.len());
        self.windows_close_hover = None;
        self.windows_rows = rows;
        self.windows_targets = targets;
        unsafe {
            let _ = SetWindowPos(
                self.windows,
                Some(HWND_TOPMOST),
                x,
                anchor.top - gap - height,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = InvalidateRect(Some(self.windows), None, false);
        }
        if thumbnails {
            self.thumbnails.set_base(x, anchor.top - gap - height);
            // A resize can move tiles beneath a stationary pointer.
            if self.windows_hover.is_some() {
                let mut point = POINT::default();
                if unsafe { GetCursorPos(&mut point) }.is_ok()
                    && unsafe { ScreenToClient(self.windows, &mut point) }.as_bool()
                {
                    let lp = LPARAM(((point.y as u16 as u32) << 16 | point.x as u16 as u32) as isize);
                    self.windows_hover = self.windows_hit(lp);
                    self.windows_close_hover = self.windows_close_hit(lp);
                }
            }
            self.thumbnails.visible = self.windows_targets.len();
            self.place_thumbnails(self.thumbnails.amount());
        }
    }

    /// The window row or preview tile under a popup pointer position.
    fn windows_hit(&self, lp: LPARAM) -> Option<usize> {
        let scale = self.dpi as f32 / 96.0;
        if self.window_list_mode == WindowListMode::Thumbnails {
            return logic::thumbnail_hit(
                (lp.0 as i16) as f32 / scale,
                ((lp.0 >> 16) as i16) as f32 / scale,
                &self.thumbnails.widths[..self.windows_targets.len()],
                scale,
            );
        }
        let y = ((lp.0 >> 16) as i16) as f32 / scale;
        let row = (y - logic::LIST_PAD.1) / logic::LIST_ROW;
        (row >= 0.0)
            .then_some(row as usize)
            .filter(|&row| row < self.windows_targets.len())
    }

    /// The close button beneath the pointer, excluding text and overflow rows.
    fn windows_close_hit(&self, lp: LPARAM) -> Option<usize> {
        if self.window_list_mode != WindowListMode::Thumbnails {
            return None;
        }
        let scale = self.dpi as f32 / 96.0;
        self.windows_hit(lp).filter(|&row| {
            logic::thumbnail_close_hit(
                (lp.0 as i16) as f32 / scale,
                ((lp.0 >> 16) as i16) as f32 / scale,
                &self.thumbnails.widths,
                row,
                scale,
            )
        })
    }

    fn hide_tip(&mut self) {
        self.tip_target = None;
        self.desktop_pill = None;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), DESKTOP_TIMER);
            let _ = KillTimer(Some(self.hwnd), TIP_TIMER);
            let _ = ShowWindow(self.tip, SW_HIDE);
        }
    }

    /// Shows the tooltip above what the pointer rests on.
    fn show_tip(&mut self) {
        if matches!(self.tip_target, Some(tray::Tip::Status(_)))
            && self.visible
            && self.revealed
            && !self.suspended
            && !self.fullscreen
        {
            // Hovering wants fresh details, but not a read on every redraw.
            self.refresh_radios(status::RADIO_HOVER);
        }
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIP_TIMER);
        }
        let (text, anchor) = match self.tip_target {
            Some(tray::Tip::Status(part)) => (
                self.status.tooltip_for(&self.radios, &self.status_items(part)),
                self.part_rect(part),
            ),
            Some(tray::Tip::Chevron) => ("Show hidden icons".to_string(), self.part_rect(logic::Part::Chevron)),
            Some(tray::Tip::Inline(i)) => (
                self.inline
                    .get(i)
                    .map(|&i| self.tray[i].icon.tip.clone())
                    .unwrap_or_default(),
                self.part_rect(logic::Part::Tray(i)),
            ),
            Some(tray::Tip::Flyout(i)) => (
                self.hidden
                    .get(i)
                    .and_then(|&index| self.tray.get(index))
                    .map(|shown| shown.icon.tip.clone())
                    .unwrap_or_default(),
                Some(self.cell_rect(i)),
            ),
            None => return,
        };
        let text = text.trim().to_string();
        let Some(anchor) = anchor.filter(|_| !text.is_empty()) else {
            return;
        };
        let scale = self.dpi as f32 / 96.0;
        let Ok((width, height)) = self.tip_renderer.measure_tip(&text, TIP_MAX) else {
            return;
        };
        let (width, height) = ((width * scale).ceil() as i32, (height * scale).ceil() as i32);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            let _ = GetMonitorInfoW(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
        }
        let gap = (6.0 * scale).round() as i32;
        let x = ((anchor.left + anchor.right - width) / 2)
            .min(info.rcMonitor.right - gap - width)
            .max(info.rcMonitor.left + gap);
        self.tip_text = text;
        unsafe {
            let _ = SetWindowPos(
                self.tip,
                Some(HWND_TOPMOST),
                x,
                anchor.top - gap - height,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = InvalidateRect(Some(self.tip), None, false);
        }
    }

    /// Offers the taskbar for icons the dock lacks, and Windows' settings
    /// for which icons show in the dock.
    /// Closes what the taskbar menu would cover; the menu itself runs outside.
    fn chevron_menu(&mut self) -> Outside {
        self.close_flyout();
        self.hide_tip();
        self.hide_windows();
        Outside::Chevron { owner: self.owner }
    }

    fn hit(&self, lp: LPARAM) -> Option<usize> {
        let scale = self.dpi as f32 / 96.0;
        self.row_layout().hit(
            (lp.0 as i16) as f32 / scale,
            ((lp.0 >> 16) as i16) as f32 / scale,
            logic::layout_scale(self.app_icon_size),
        )
    }

    fn hit_part(&self, lp: LPARAM) -> Option<logic::Part> {
        let scale = self.dpi as f32 / 96.0;
        self.row_layout().part_hit(
            (lp.0 as i16) as f32 / scale,
            ((lp.0 >> 16) as i16) as f32 / scale,
            &self.parts(),
            logic::layout_scale(self.app_icon_size),
        )
    }

    /// Opens Now, the calendar, or the tray target.
    fn click_part(&mut self, part: logic::Part) {
        let target = match part {
            logic::Part::Chevron => {
                self.toggle_flyout();
                return;
            }
            logic::Part::Tray(position) => {
                self.click_inline(position, Action::Click);
                return;
            }
            logic::Part::Status | logic::Part::Icon(_) => {
                unsafe {
                    let _ = PostMessageW(Some(self.owner), WM_SHOW_NOW, WPARAM(0), LPARAM(0));
                }
                return;
            }
            logic::Part::Clock => "ms-actioncenter:",
        };
        if let Err(error) = crate::launch::open(target) {
            eprintln!("Dock status: {error}");
        }
    }

    /// Wheel `delta` over the dock switches desktops a notch at a time,
    /// negative toward the right.
    fn wheel_desktops(&mut self, delta: i32) {
        if self.desktop_switched.is_some_and(|at| at.elapsed() < DESKTOP_PAUSE) {
            self.desktop_travel = 0;
            return;
        }
        let (step, travel) = logic::wheel_desktop(self.desktop_travel, delta);
        self.desktop_travel = travel;
        let Some(right) = step else { return };
        // Explorer updates its list after the switch, so a showing pill knows better.
        let mut desktops = self.desktop_pill.take().unwrap_or_else(desktops::read);
        let target = if right {
            desktops.current + 1
        } else {
            desktops.current.wrapping_sub(1)
        };
        // Like Windows, the ends don't wrap around. The pill still shows where you are.
        if target < desktops.names.len() {
            desktops::switch(right);
            desktops.current = target;
            self.desktop_switched = Some(Instant::now());
        }
        self.show_desktops(desktops);
    }

    /// Shows the desktops in a pill above the dock for a moment.
    fn show_desktops(&mut self, desktops: desktops::Desktops) {
        self.hide_windows();
        self.tip_target = None;
        let name = &desktops.names[desktops.current];
        let Ok((width, height)) = self.tip_renderer.measure_desktops(desktops.names.len(), name) else {
            return;
        };
        let scale = self.dpi as f32 / 96.0;
        let (width, height) = ((width * scale).ceil() as i32, (height * scale).ceil() as i32);
        let gap = (6.0 * scale).round() as i32;
        self.desktop_pill = Some(desktops);
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIP_TIMER);
            let mut dock = RECT::default();
            let _ = GetWindowRect(self.hwnd, &mut dock);
            let _ = SetWindowPos(
                self.tip,
                Some(HWND_TOPMOST),
                (dock.left + dock.right - width) / 2,
                dock.top - gap - height,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = InvalidateRect(Some(self.tip), None, false);
            if !self.held {
                SetTimer(Some(self.hwnd), DESKTOP_TIMER, DESKTOP_PILL_MS, None);
            }
        }
    }

    /// Wheel `delta` over sound's placement changes volume by 2% a notch.
    fn wheel_volume(&mut self, delta: i32) {
        let Some(volume) = self.status.volume else {
            return;
        };
        let (percent, rest) = logic::wheel_volume(volume.percent, self.wheel + delta);
        self.wheel = rest;
        if percent != volume.percent
            && let Err(error) = crate::commands::audio::set_volume(percent)
        {
            eprintln!("Dock volume: {error}");
        }
        self.update_status();
    }

    fn status_items(&self, part: logic::Part) -> Vec<logic::StatusItem> {
        match part {
            logic::Part::Icon(item) => vec![item],
            logic::Part::Status => logic::STATUS_ITEMS
                .into_iter()
                .filter(|item| self.status_placement.group[*item as usize])
                .collect(),
            _ => Vec::new(),
        }
    }

    fn refresh_radios(&mut self, age: std::time::Duration) {
        let wifi = self.status_placement.visible(logic::StatusItem::Wifi);
        let bluetooth = self.status_placement.visible(logic::StatusItem::Bluetooth);
        if wifi || bluetooth {
            self.radio_worker.refresh(self.hwnd, WM_RADIOS, age, wifi, bluetooth);
        }
    }

    fn refresh_status_tip(&mut self) {
        if matches!(self.tip_target, Some(tray::Tip::Status(_))) && unsafe { IsWindowVisible(self.tip) }.as_bool() {
            self.show_tip();
        }
    }

    /// Rereads the status, redrawing if it changed.
    fn update_status(&mut self) {
        let _span = crate::util::perf::Span::new("status");
        if self.visible && self.revealed && !self.suspended && !self.fullscreen {
            self.refresh_radios(status::RADIO_POLL);
        }
        let status = status::read(self.status_placement);
        if status != self.status {
            self.status = status;
            self.refresh_status_tip();
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
    }

    fn click(&mut self, index: usize, new_instance: bool) -> Option<Outside> {
        if index == 0 {
            unsafe {
                let _ = PostMessageW(Some(self.owner), WM_SHOW_LAUNCHER, WPARAM(0), LPARAM(0));
            }
        } else if let Some(item) = self.items.get(index - 1 + self.scroll) {
            if !new_instance && let Some(window) = item.windows.first() {
                // Clicking the app already in front minimizes it, as its
                // taskbar button does; any other click brings it forward.
                if item.windows.iter().any(|w| open_windows::is_foreground(w.hwnd)) {
                    for window in &item.windows {
                        if let Err(error) = open_windows::minimize(window.hwnd) {
                            eprintln!("Dock minimize: {error}");
                        }
                    }
                } else if let Err(error) = open_windows::focus(window.hwnd) {
                    eprintln!("Dock activation: {error}");
                }
            } else {
                return Some(Outside::Launch(self.launch(&item.app, false)));
            }
        }
        None
    }

    /// Starts `app`, or another instance of it, as clicking it in Start would.
    fn launch(&self, app: &AppEntry, admin: bool) -> Launch {
        Launch {
            app: app.clone(),
            known: self.apps.iter().any(|known| known.id == app.id),
            admin,
            owner: self.owner,
        }
    }

    /// The app at a dock slot: its ID, its file and its windows.
    fn app_at(&self, index: usize) -> Option<(String, Option<String>, Vec<isize>)> {
        let item = index.checked_sub(1).and_then(|i| self.items.get(i + self.scroll))?;
        let id = item.app.id.clone();
        // A pin made before the index knew the app may lack the file the index has.
        let path = item.app.path.clone().or_else(|| {
            self.apps
                .iter()
                .find(|known| known.id.eq_ignore_ascii_case(&id))
                .and_then(|known| known.path.clone())
        });
        Some((id, path, item.windows.iter().map(|window| window.hwnd).collect()))
    }

    /// Starts reading the hovered app's Jump List, so its menu opens ready.
    fn prefetch_jump_list(&self) {
        if let Some((id, path, windows)) = self.hover.and_then(|index| self.app_at(index)) {
            jump_lists::prefetch(&id, path.as_deref(), &windows);
        }
    }

    /// Builds an app's menu from the state. It opens outside, see [`AppMenu::track`].
    fn menu_plan(&mut self, index: usize) -> Option<AppMenu> {
        let item = index.checked_sub(1).and_then(|i| self.items.get(i + self.scroll))?;
        let (id, path, windows) = self.app_at(index)?;
        let app = item.app.clone();
        let pinned = self.pinned.iter().any(|pin| pin.id.eq_ignore_ascii_case(&id));
        // A Store app starts by its ID and runs from its package: it has no file
        // to show, and its windows belong to hosts such as ApplicationFrameHost.
        let packaged = path.is_none() && app.id.contains('!');
        // The file to reveal: the app's own path, else the running program's.
        let location = path
            .clone()
            .filter(|path| path.contains('\\'))
            .or_else(|| item.windows.iter().map(|w| w.exe.clone()).find(|exe| !exe.is_empty()))
            .filter(|path| {
                let lower = path.to_ascii_lowercase();
                !packaged && !lower.contains(r"\windowsapps\") && !lower.ends_with(r"\applicationframehost.exe")
            });
        let hosted = item
            .windows
            .iter()
            .any(|w| w.exe.to_ascii_lowercase().ends_with(r"\applicationframehost.exe"));
        let owners: Vec<_> = item
            .windows
            .iter()
            .map(|w| open_windows::owner(w.hwnd, window_aumid(HWND(w.hwnd as _)).as_deref()))
            .collect();
        let shell = owners.contains(&open_windows::Owner::Shell);
        let mut pids: Vec<u32> = owners
            .iter()
            .filter_map(|owner| match owner {
                open_windows::Owner::Process(pid) => Some(*pid),
                _ => None,
            })
            .collect();
        pids.sort_unstable();
        pids.dedup();
        // Held from now until the menu closes, so End task ends these
        // processes and no other that might take one of their IDs. Only
        // offered where Windows offers it on the taskbar.
        let ending = (!shell && end_task_enabled())
            .then(|| open_windows::EndTask::open(&pids))
            .filter(open_windows::EndTask::has_target);
        // Only file-backed programs can run elevated; packaged apps and shell hosts cannot.
        let elevatable = !shell
            && !hosted
            && !packaged
            && location.as_deref().is_some_and(|path| {
                let lower = path.to_ascii_lowercase();
                lower.ends_with(".exe") || lower.ends_with(".lnk")
            });
        let jumps = jump_lists::read(&id, path.as_deref(), &windows);
        {
            unsafe {
                let (menu, submenu) = match (CreatePopupMenu(), CreatePopupMenu()) {
                    (Ok(menu), Ok(submenu)) => (menu, submenu),
                    (menu, submenu) => {
                        for menu in [menu, submenu].into_iter().flatten() {
                            let _ = DestroyMenu(menu);
                        }
                        return None;
                    }
                };
                let mut jump_items = Vec::new();
                for section in jumps {
                    let header = HSTRING::from(section.title);
                    let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &header);
                    for item in section.items {
                        let title = HSTRING::from(item.title.replace('&', "&&").replace(['\t', '\r', '\n'], " "));
                        let command = jump_lists::MENU_FIRST + jump_items.len();
                        if AppendMenuW(menu, MF_STRING, command, &title).is_ok() {
                            jump_items.push(item);
                        }
                    }
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                }
                // The taskbar's order, with items that do not apply left out:
                // the app's name, pinning, then closing.
                let name = HSTRING::from(app.name.as_str());
                // The parent owns the submenu only after a successful attach.
                if AppendMenuW(menu, MF_POPUP, submenu.0 as usize, &name).is_err() {
                    let _ = DestroyMenu(submenu);
                    let _ = DestroyMenu(menu);
                    return None;
                }
                let pin = if pinned {
                    w!("Unpin from dock")
                } else {
                    w!("Pin to dock")
                };
                let _ = AppendMenuW(menu, MF_STRING, MENU_PIN, pin);
                if !windows.is_empty() {
                    let close = if windows.len() > 1 {
                        w!("Close all windows")
                    } else {
                        w!("Close window")
                    };
                    let _ = AppendMenuW(menu, MF_STRING, MENU_CLOSE, close);
                }
                if ending.is_some() {
                    let _ = AppendMenuW(menu, MF_STRING, MENU_END_TASK, w!("End task"));
                }
                let _ = AppendMenuW(submenu, MF_STRING, MENU_NEW_WINDOW, w!("New window"));
                if elevatable {
                    let _ = AppendMenuW(submenu, MF_STRING, MENU_ADMIN, w!("Run as administrator"));
                }
                if location.is_some() {
                    let _ = AppendMenuW(submenu, MF_STRING, MENU_LOCATION, w!("Open file location"));
                }
                if location.is_some() {
                    let _ = AppendMenuW(submenu, MF_STRING, MENU_PROPERTIES, w!("Properties"));
                }
                let new_window = self.launch(&app, false);
                let admin = self.launch(&app, true);
                Some(AppMenu {
                    menu,
                    id,
                    app,
                    windows,
                    location,
                    ending,
                    jump_items,
                    new_window,
                    admin,
                    owner: self.owner,
                })
            }
        }
    }

    fn dragging(&self) -> bool {
        self.press.as_ref().is_some_and(|press| press.dragging)
    }

    /// Captures an app or section press until it becomes a click or a drag.
    fn press(&mut self, lp: LPARAM) {
        self.finish_press(false);
        self.suppress_click = false;
        let scale = logic::layout_scale(self.app_icon_size);
        let x = (lp.0 as i16) as f32 * 96.0 / self.dpi as f32;
        let target = if let Some(item) = self.hit(lp).and_then(|slot| self.item_at(slot)) {
            PressTarget::App(item.app.id.clone())
        } else {
            // Notification icons keep their app-owned click behavior.
            if matches!(self.hit_part(lp), Some(logic::Part::Tray(_))) {
                return;
            }
            PressTarget::Section(self.row_layout().section_at(x, scale))
        };
        self.press = Some(Press {
            target,
            sections: self.order,
            x: (lp.0 as i16).into(),
            dragging: false,
            order: self.items.iter().map(|item| item.app.id.clone()).collect(),
            pins: self.pinned.clone(),
        });
        unsafe {
            SetCapture(self.hwnd);
        }
    }

    /// Follows the pointer after the system's horizontal drag distance.
    fn drag_to(&mut self, lp: LPARAM, released: bool) -> bool {
        if self.press.is_none() {
            return false;
        }
        if !released && unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } >= 0 {
            return self.finish_press(true);
        }
        let press = self.press.as_mut().unwrap();
        let x = i32::from(lp.0 as i16);
        if !press.dragging {
            let threshold = unsafe { GetSystemMetricsForDpi(SM_CXDRAG, self.dpi) }.max(1);
            if (x - press.x).abs() < threshold {
                return false;
            }
            press.dragging = true;
            self.hide_tip();
            self.hide_windows();
            self.close_flyout();
            self.hover = None;
            self.hover_part = None;
            self.animate_hover();
            self.revealed = true;
            self.start_slide(0.0);
        }
        let scale = logic::layout_scale(self.app_icon_size);
        let x = x as f32 * 96.0 / self.dpi as f32;
        let id = match &self.press.as_ref().unwrap().target {
            PressTarget::Section(section) => {
                let section = *section;
                let target = self.row_layout().section_target(section, x, scale);
                if target != section {
                    logic::move_section(&mut self.order, section, target);
                    self.place();
                    unsafe {
                        let _ = InvalidateRect(Some(self.hwnd), None, false);
                    }
                }
                return true;
            }
            PressTarget::App(id) => id,
        };
        let Some(from) = self.items.iter().position(|item| item.app.id.eq_ignore_ascii_case(id)) else {
            self.finish_press(false);
            return true;
        };
        if let Some(target) = self.row_layout().drop_target(x, scale, self.scroll, self.pinned.len()) {
            let old_pins = self.pinned.len();
            if target.index == from && target.pinned == (from < old_pins) {
                return true;
            }
            let pins = logic::move_app(&mut self.items, from, target, old_pins);
            if from < old_pins || pins != old_pins {
                self.pinned = self.items[..pins].iter().map(|item| item.app.clone()).collect();
            }
            if pins != old_pins {
                self.place();
            } else {
                self.publish_rects();
            }
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
        true
    }

    /// Drops or cancels a drag. A drag never also activates the app.
    fn finish_press(&mut self, drop: bool) -> bool {
        let Some(press) = self.press.take() else {
            return false;
        };
        unsafe {
            if GetCapture() == self.hwnd {
                let _ = ReleaseCapture();
            }
        }
        self.suppress_click |= press.dragging || !drop;
        if !press.dragging {
            return false;
        }
        if matches!(press.target, PressTarget::Section(_)) {
            if !drop {
                self.order = press.sections;
            } else if self.order != press.sections {
                let names: Vec<_> = self.order.iter().map(|section| section.name()).collect();
                match crate::config::Config::save_order(&names) {
                    Ok(()) => unsafe {
                        let _ = PostMessageW(Some(self.owner), crate::messages::WM_APP_RELOAD, WPARAM(0), LPARAM(0));
                    },
                    Err(error) => {
                        eprintln!("Dock order: {error}");
                        self.order = press.sections;
                    }
                }
            }
            self.update_pins();
        } else if !drop {
            self.pinned = press.pins;
            self.items
                .sort_by_key(|item| press.order.iter().position(|id| id.eq_ignore_ascii_case(&item.app.id)));
            self.update_pins();
        } else if self
            .pinned
            .iter()
            .map(|app| &app.id)
            .ne(press.pins.iter().map(|app| &app.id))
        {
            self.save_pins();
        } else {
            self.update_pins();
        }
        self.hover_part = None;
        self.animate_hover();
        self.refresh();
        true
    }

    fn toggle_pin(&mut self, id: &str) {
        if let Some(at) = self.pinned.iter().position(|pin| pin.id.eq_ignore_ascii_case(id)) {
            self.pinned.remove(at);
        } else if let Some(item) = self.items.iter().find(|item| item.app.id.eq_ignore_ascii_case(id)) {
            self.pinned.push(AppEntry {
                aliases: Vec::new(),
                id: item.app.id.clone(),
                name: item.app.name.clone(),
                path: item.app.path.clone(),
            });
        }
        self.save_pins();
    }

    fn save_pins(&mut self) {
        let pins: Vec<_> = self
            .pinned
            .iter()
            .map(|app| pins::Pin {
                id: app.id.clone(),
                name: app.name.clone(),
                path: app.path.clone(),
            })
            .collect();
        if let Err(error) = pins::save(&crate::util::data_dir().join("dock-pins.toml"), &pins) {
            eprintln!("Dock pins: {error}");
            self.pinned = load_pins();
        }
        self.update_pins();
    }
}

fn load_pins() -> Vec<AppEntry> {
    pins::load(&crate::util::data_dir().join("dock-pins.toml"))
        .into_iter()
        .map(|pin| AppEntry {
            aliases: Vec::new(),
            id: pin.id,
            name: pin.name,
            path: pin.path,
        })
        .collect()
}

/// Whether Windows offers End task on the taskbar: Settings > System > For
/// developers > End task. Off for most people, so the dock hides it too.
fn end_task_enabled() -> bool {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    let mut value = 0u32;
    let mut size = 4u32;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced\\TaskbarDeveloperSettings"),
            w!("TaskbarEndTask"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
        .is_ok()
            && value == 1
    }
}

fn window_aumid(hwnd: HWND) -> Option<String> {
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
        // PKEY_AppUserModel_ID, defined here to avoid an unrelated storage feature.
        let key = PROPERTYKEY {
            fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
            pid: 5,
        };
        let mut value = store.GetValue(&key).ok()?;
        let result = PropVariantToStringAlloc(&value);
        let _ = PropVariantClear(&mut value);
        let ptr = result.ok()?;
        let text = ptr.to_string().ok();
        CoTaskMemFree(Some(ptr.0.cast()));
        text.filter(|text| !text.is_empty())
    }
}

/// The screen under the pointer, if the pointer is within its width.
fn cursor_monitor(cursor: POINT) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let found = unsafe { GetMonitorInfoW(MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST), &mut info) }.as_bool();
    let monitor = info.rcMonitor;
    (found && (monitor.left..monitor.right).contains(&cursor.x)).then_some(monitor)
}

/// The dock's screen: the chosen one, even before the hidden dock first moves
/// there, or the one its window is on.
fn dock_monitor(dock: HWND) -> HMONITOR {
    match fixed_screen() {
        Some(bounds) => unsafe { MonitorFromRect(&bounds, MONITOR_DEFAULTTONEAREST) },
        None => unsafe { MonitorFromWindow(dock, MONITOR_DEFAULTTONEAREST) },
    }
}

fn fullscreen_foreground(dock: HWND) -> bool {
    thread_local! {
        static LAST_FULLSCREEN: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    }
    let hwnd = unsafe { GetForegroundWindow() };
    let previous = LAST_FULLSCREEN.with(Cell::get);
    let fullscreen = fullscreen_window(dock, hwnd, previous == hwnd);
    LAST_FULLSCREEN.with(|cell| cell.set(if fullscreen { hwnd } else { HWND::default() }));
    fullscreen
}

fn fullscreen_window(dock: HWND, hwnd: HWND, was_fullscreen: bool) -> bool {
    unsafe {
        if hwnd.is_invalid()
            || hwnd == dock
            || IsIconic(hwnd).as_bool()
            || MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) != dock_monitor(dock)
        {
            return false;
        }
        let mut class = [0u16; 128];
        let len = GetClassNameW(hwnd, &mut class);
        if matches!(
            String::from_utf16_lossy(&class[..len as usize]).as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        ) {
            return false;
        }
        let mut rect = RECT::default();
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetWindowRect(hwnd, &mut rect).is_err()
            || !GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info).as_bool()
        {
            return false;
        }
        logic::covers_screen(
            rect,
            info.rcMonitor,
            info.rcWork,
            IsZoomed(hwnd).as_bool(),
            was_fullscreen,
        )
    }
}

unsafe extern "system" fn window_event(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    forward_flyout_menu_event(event, hwnd, object, child);
    if event == EVENT_SYSTEM_FOREGROUND {
        track_foreground();
    } else {
        if !matches!(
            event,
            EVENT_OBJECT_DESTROY
                | EVENT_OBJECT_SHOW
                | EVENT_OBJECT_HIDE
                | EVENT_OBJECT_NAMECHANGE
                | EVENT_OBJECT_CLOAKED
                | EVENT_OBJECT_UNCLOAKED
        ) || object != OBJID_WINDOW.0
            || child != 0
            || hwnd.is_invalid()
        {
            return;
        }
        if event != EVENT_OBJECT_DESTROY && unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
            return;
        }
    }
    EVENT_TARGET.with(|target| unsafe {
        let hwnd = target.get();
        if !hwnd.is_invalid() {
            let _ = PostMessageW(Some(hwnd), WM_REFRESH, WPARAM(REFRESH_WINDOWS), LPARAM(0));
        }
    });
}

/// Follows the foreground app's window moves, and only that app's: a video
/// that goes fullscreen (F11) moves its window without a foreground change.
/// Every other app's moves stay unhooked.
fn track_foreground() {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
        let pid = if pid == std::process::id() { 0 } else { pid };
        let (hook, hooked) = FOREGROUND_HOOK.with(Cell::get);
        if pid != hooked || hook.is_invalid() != (pid == 0) {
            if !hook.is_invalid() {
                let _ = UnhookWinEvent(hook);
            }
            let hook = if pid == 0 {
                HWINEVENTHOOK::default()
            } else {
                SetWinEventHook(
                    EVENT_OBJECT_LOCATIONCHANGE,
                    EVENT_OBJECT_LOCATIONCHANGE,
                    None,
                    Some(foreground_moved),
                    pid,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
            FOREGROUND_HOOK.with(|cell| cell.set((hook, pid)));
        }
        let target = EVENT_TARGET.with(Cell::get);
        if !target.is_invalid() {
            FOREGROUND_FULLSCREEN.with(|cell| cell.set(fullscreen_foreground(target)));
        }
    }
}

fn untrack_foreground() {
    let (hook, _) = FOREGROUND_HOOK.with(|cell| cell.replace((HWINEVENTHOOK::default(), 0)));
    if !hook.is_invalid() {
        unsafe {
            let _ = UnhookWinEvent(hook);
        }
    }
}

/// Refreshes the dock only when the foreground window starts or stops
/// covering its screen, not on every move of it.
unsafe extern "system" fn foreground_moved(
    _: HWINEVENTHOOK,
    _: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if object != OBJID_WINDOW.0 || child != 0 || hwnd != unsafe { GetForegroundWindow() } {
        return;
    }
    let target = EVENT_TARGET.with(Cell::get);
    if target.is_invalid() {
        return;
    }
    let fullscreen = fullscreen_foreground(target);
    if FOREGROUND_FULLSCREEN.with(|cell| cell.replace(fullscreen)) != fullscreen {
        unsafe {
            let _ = PostMessageW(Some(target), WM_REFRESH, WPARAM(REFRESH_WINDOWS), LPARAM(0));
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let Some(filtered) = crate::theme::filter_broadcast(msg, wp, lp) else {
            return DefWindowProcW(hwnd, msg, wp, lp);
        };
        if filtered != msg {
            return wndproc(hwnd, filtered, wp, LPARAM(0));
        }
        if msg == WM_NCACTIVATE {
            return DefWindowProcW(hwnd, msg, WPARAM(1), LPARAM(-1));
        }
        if msg == WM_MOUSEACTIVATE {
            return LRESULT(MA_NOACTIVATE as isize);
        }
        if msg == WM_NCCALCSIZE && wp.0 != 0 {
            return LRESULT(0);
        }
        if msg == WM_NCHITTEST {
            return LRESULT(HTCLIENT as isize);
        }
        if msg == WM_ERASEBKGND {
            return LRESULT(1);
        }
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StateCell;
        if let Some(cell) = pointer.as_ref() {
            if cell.try_borrow_mut().is_err() {
                cell.defer_message(hwnd, msg, wp, lp);
                // DefWindowProc would destroy the window instead of our usual hide.
                if msg == WM_CLOSE {
                    return LRESULT(0);
                }
                // Validate paint / free raw input through DefWindowProc; discard stale input.
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            if msg == WM_DOCK_DRAIN {
                cell.drain();
                return LRESULT(0);
            }
        }
        let result = wndproc_inner(hwnd, msg, wp, lp);
        if let Some(cell) = pointer.as_ref() {
            cell.drain();
        }
        result
    }
}

unsafe fn wndproc_inner(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let create = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StateCell;
        if !pointer.is_null()
            && let Ok(mut s) = (*pointer).try_borrow_mut()
        {
            match msg {
                WM_SETTINGCHANGE | WM_POWERBROADCAST | WM_THEMECHANGED => {
                    let dark = s.dark;
                    let (backdrop, tint) = (s.backdrop, s.tint);
                    s.apply_material(dark, backdrop, tint);
                    // Battery level and charging arrive here too.
                    if msg == WM_POWERBROADCAST {
                        s.update_status();
                    }
                    if msg == WM_SETTINGCHANGE {
                        s.animations_enabled = animations_enabled();
                        if !s.animations_enabled {
                            s.stop_slide();
                            s.hover_tick = None;
                            let _ = KillTimer(Some(hwnd), HOVER_TIMER);
                            s.app_motion.clear();
                            s.app_exits.clear();
                            s.tray_motion.clear();
                            s.tray_exits.clear();
                            s.animate_hover();
                            let height = (logic::height(logic::layout_scale(s.app_icon_size)) * s.dpi as f32 / 96.0)
                                .round() as i32;
                            let offset = if s.revealed { 0 } else { height };
                            let _ = SetWindowPos(
                                hwnd,
                                None,
                                s.left,
                                s.top + offset,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                            if !s.revealed {
                                let _ = ShowWindow(hwnd, SW_HIDE);
                            }
                        }
                    }
                }
                WM_DOCK_DODGE => {
                    if s.dodge_windows {
                        SetTimer(Some(hwnd), DODGE_TIMER, 100, None);
                    }
                    return LRESULT(0);
                }
                WM_TIMER if wp.0 == DODGE_TIMER => {
                    let _ = KillTimer(Some(hwnd), DODGE_TIMER);
                    dodge::ready();
                    s.update_dodge();
                    return LRESULT(0);
                }
                WM_DOCK_STATUS => {
                    s.update_status();
                    return LRESULT(0);
                }
                WM_TIMER if wp.0 == CLOCK_TIMER => {
                    s.update_status();
                    arm_clock(hwnd);
                    return LRESULT(0);
                }
                WM_ARTWORK => {
                    s.artwork.drain();
                    s.place();
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                WM_REFRESH => {
                    // Anything but another app's windows changing lays the dock out again.
                    if wp.0 != REFRESH_WINDOWS {
                        s.relayout = true;
                    }
                    if !s.scheduled {
                        s.scheduled = SetTimer(Some(hwnd), REFRESH_TIMER, 100, None) != 0;
                    }
                    return LRESULT(0);
                }
                WM_TIMER if wp.0 == POLL_TIMER => {
                    s.poll((*pointer).modal.get() > 0);
                    return LRESULT(0);
                }
                WM_TIMER if wp.0 == HOVER_TIMER => {
                    s.step_hover();
                    return LRESULT(0);
                }
                WM_DOCK_WAKE => {
                    s.wake();
                    return LRESULT(0);
                }
                WM_INPUT => {
                    s.wake();
                    // Windows frees the input data in DefWindowProc.
                    return DefWindowProcW(hwnd, msg, wp, lp);
                }
                WM_TIMER if wp.0 == TIP_TIMER => {
                    s.show_tip();
                    return LRESULT(0);
                }
                WM_TIMER if wp.0 == DESKTOP_TIMER => {
                    let _ = KillTimer(Some(hwnd), DESKTOP_TIMER);
                    if s.desktop_pill.take().is_some() {
                        let _ = ShowWindow(s.tip, SW_HIDE);
                    }
                    return LRESULT(0);
                }
                WM_TIMER if wp.0 == WINDOWS_TIMER => {
                    s.prefetch_jump_list();
                    s.show_windows();
                    return LRESULT(0);
                }
                WM_TIMER if wp.0 == WINDOWS_HIDE_TIMER => {
                    let _ = KillTimer(Some(hwnd), WINDOWS_HIDE_TIMER);
                    let mut cursor = POINT::default();
                    let _ = GetCursorPos(&mut cursor);
                    let over = |window: HWND| {
                        let mut rect = RECT::default();
                        GetWindowRect(window, &mut rect).is_ok()
                            && (rect.left..rect.right).contains(&cursor.x)
                            && (rect.top..rect.bottom).contains(&cursor.y)
                    };
                    if !over(s.hwnd) && !over(s.windows) {
                        s.hide_thumb_anim();
                    }
                    return LRESULT(0);
                }
                WM_TIMER if wp.0 == thumbnails::TIMER => {
                    s.step_thumb_anim();
                    return LRESULT(0);
                }
                WM_RADIOS => {
                    if let Some(radios) = s.radio_worker.take()
                        && s.visible
                        && s.revealed
                        && !s.suspended
                        && !s.fullscreen
                        && radios != s.radios
                    {
                        s.radios = radios;
                        s.refresh_status_tip();
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    return LRESULT(0);
                }
                WM_TRAY_CHANGED => {
                    s.sync_tray();
                    return LRESULT(0);
                }
                WM_TIMER if wp.0 == REFRESH_TIMER => {
                    let _ = KillTimer(Some(hwnd), REFRESH_TIMER);
                    s.scheduled = false;
                    let relayout = std::mem::take(&mut s.relayout);
                    s.layout_unchanged_ok = !relayout;
                    s.refresh();
                    s.layout_unchanged_ok = false;
                    return LRESULT(0);
                }
                WM_DPICHANGED | WM_DISPLAYCHANGE => {
                    if msg == WM_DISPLAYCHANGE {
                        s.edge_previous = None;
                        s.edge_held = None;
                        // The chosen screen may have come back, or gone.
                        s.resolve_screen();
                    }
                    s.finish_press(false);
                    s.hide_windows();
                    let _ = PostMessageW(Some(hwnd), WM_REFRESH, WPARAM(0), LPARAM(0));
                    return LRESULT(0);
                }
                WM_CAPTURECHANGED => {
                    // A message held while the state was busy can arrive after
                    // a newer press took the capture again: only end a press
                    // that really lost it.
                    if GetCapture() != hwnd {
                        s.finish_press(false);
                    }
                    return LRESULT(0);
                }
                WM_LBUTTONDOWN => {
                    s.press(lp);
                    return LRESULT(0);
                }
                WM_MOUSEMOVE => {
                    if s.drag_to(lp, false) {
                        return LRESULT(0);
                    }
                    let hover = s.hit(lp);
                    let hover_part = s.hit_part(lp);
                    if s.hover != hover || s.hover_part != hover_part {
                        s.hover = hover;
                        s.animate_hover();
                        s.hover_part = hover_part;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    s.hover_tip(match hover_part {
                        Some(part @ (logic::Part::Status | logic::Part::Icon(_))) => Some(tray::Tip::Status(part)),
                        Some(logic::Part::Chevron) => Some(tray::Tip::Chevron),
                        Some(logic::Part::Tray(i)) => Some(tray::Tip::Inline(i)),
                        _ => None,
                    });
                    s.hover_windows(if hover_part.is_none() { hover } else { None });
                    let _ = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    });
                    return LRESULT(0);
                }
                WM_MOUSELEAVE => {
                    s.hover = None;
                    s.animate_hover();
                    s.hover_part = None;
                    s.hover_tip(None);
                    s.leave_windows();
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                WM_LBUTTONUP | WM_MBUTTONUP => {
                    if msg == WM_LBUTTONUP {
                        if s.dragging() {
                            s.drag_to(lp, true);
                        }
                        s.finish_press(true);
                        if std::mem::take(&mut s.suppress_click) {
                            return LRESULT(0);
                        }
                    }
                    // The dock never takes the focus, so the flyout can't see this click.
                    if s.hit_part(lp) != Some(logic::Part::Chevron) {
                        s.close_flyout();
                    }
                    s.hide_windows();
                    let mut outside = None;
                    if let Some(index) = s.hit(lp) {
                        outside = s.click(index, msg == WM_MBUTTONUP);
                    } else if let Some(part) = s.hit_part(lp)
                        && msg == WM_LBUTTONUP
                    {
                        s.click_part(part);
                    }
                    let target = s.hwnd;
                    drop(s);
                    if let Some(outside) = outside {
                        (*pointer).run_outside(target, outside);
                    }
                    return LRESULT(0);
                }
                WM_RBUTTONUP => {
                    s.finish_press(false);
                    s.close_flyout();
                    s.hide_windows();
                    let mut outside = None;
                    if let Some(index) = s.hit(lp) {
                        outside = s.menu_plan(index).map(|menu| Outside::AppMenu(Box::new(menu)));
                    } else {
                        match s.hit_part(lp) {
                            Some(part @ (logic::Part::Status | logic::Part::Icon(_))) => {
                                if let Err(error) = crate::launch::open(s.status_items(part)[0].settings()) {
                                    eprintln!("Dock sound settings: {error}");
                                }
                            }
                            Some(logic::Part::Chevron) => outside = Some(s.chevron_menu()),
                            Some(logic::Part::Tray(position)) => s.click_inline(position, Action::Menu),
                            _ => {}
                        }
                    }
                    let target = s.hwnd;
                    drop(s);
                    if let Some(outside) = outside {
                        (*pointer).run_outside(target, outside);
                    }
                    return LRESULT(0);
                }
                WM_MOUSEWHEEL => {
                    s.hide_windows();
                    let delta = (wp.0 >> 16) as i16;
                    // Wheel messages carry screen coordinates.
                    let mut point = POINT {
                        x: (lp.0 as i16).into(),
                        y: ((lp.0 >> 16) as i16).into(),
                    };
                    let _ = ScreenToClient(hwnd, &mut point);
                    let client = LPARAM(((point.y as u16 as isize) << 16) | point.x as u16 as isize);
                    if logic::wheel_changes_volume(s.hit_part(client), s.status_placement) {
                        s.wheel_volume(delta.into());
                        return LRESULT(0);
                    }
                    // Shift scrolls the apps when more run than fit.
                    if GetKeyState(VK_SHIFT.0 as i32) >= 0 {
                        s.wheel_desktops(delta.into());
                        return LRESULT(0);
                    }
                    s.scroll = if delta < 0 {
                        (s.scroll + 1).min(s.items.len().saturating_sub(s.capacity))
                    } else {
                        s.scroll.saturating_sub(1)
                    };
                    if s.dragging() {
                        s.drag_to(client, false);
                    } else {
                        s.hover = s.hit(client);
                        s.animate_hover();
                    }
                    s.publish_rects();
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                WM_MOUSEHWHEEL => {
                    s.hide_windows();
                    // Positive is a swipe toward the right.
                    s.wheel_desktops(-i32::from((wp.0 >> 16) as i16));
                    return LRESULT(0);
                }
                WM_PAINT => {
                    let mut paint = PAINTSTRUCT::default();
                    let _ = BeginPaint(hwnd, &mut paint);
                    if let Err(error) = s.paint(None) {
                        eprintln!("Dock paint: {error}");
                    }
                    let _ = EndPaint(hwnd, &paint);
                    return LRESULT(0);
                }
                WM_CLOSE => {
                    s.retract();
                    s.visible = false;
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    return LRESULT(0);
                }
                WM_NCDESTROY => {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

/// The flyout and the tooltip, which share the dock's state.
unsafe extern "system" fn popup_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StateCell;
        if let Some(cell) = pointer.as_ref() {
            if cell.try_borrow_mut().is_err() {
                cell.defer_message(hwnd, msg, wp, lp);
                // DefWindowProc would destroy the window instead of our usual hide.
                if msg == WM_CLOSE {
                    return LRESULT(0);
                }
                // Validate paint / free raw input through DefWindowProc; discard stale input.
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            if msg == WM_DOCK_DRAIN {
                cell.drain();
                return LRESULT(0);
            }
        }
        let result = popup_wndproc_inner(hwnd, msg, wp, lp);
        if let Some(cell) = pointer.as_ref() {
            cell.drain();
        }
        result
    }
}

unsafe fn popup_wndproc_inner(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let create = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        if msg == WM_NCCALCSIZE && wp.0 != 0 {
            return LRESULT(0);
        }
        if msg == WM_ERASEBKGND {
            return LRESULT(1);
        }
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StateCell;
        let Some(cell) = pointer.as_ref() else {
            return DefWindowProcW(hwnd, msg, wp, lp);
        };
        // Known without the state, which may be busy.
        let kind = GetWindowLongPtrW(hwnd, WINDOW_LONG_PTR_INDEX(0));
        let tip = kind == Popup::Tip as isize;
        if tip {
            // The tooltip never takes the pointer or the focus.
            match msg {
                WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
                WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
                _ => {}
            }
        } else if msg == WM_NCHITTEST {
            return LRESULT(HTCLIENT as isize);
        }
        let windows = kind == Popup::Windows as isize;
        if windows {
            match msg {
                // Clicks land here, but the list never takes the focus.
                WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
                WM_MOUSEMOVE => {
                    let Ok(mut s) = cell.try_borrow_mut() else {
                        return DefWindowProcW(hwnd, msg, wp, lp);
                    };
                    s.away = 0;
                    let _ = KillTimer(Some(s.hwnd), WINDOWS_HIDE_TIMER);
                    s.cancel_thumb_hide();
                    let hover = s.windows_hit(lp);
                    let close_hover = s.windows_close_hit(lp);
                    if s.windows_hover != hover || s.windows_close_hover != close_hover {
                        s.windows_close_hover = close_hover;
                        s.windows_hover = hover;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    let _ = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    });
                    return LRESULT(0);
                }
                WM_MOUSELEAVE => {
                    let Ok(mut s) = cell.try_borrow_mut() else {
                        return DefWindowProcW(hwnd, msg, wp, lp);
                    };
                    s.windows_hover = None;
                    s.windows_close_hover = None;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    s.leave_windows();
                    return LRESULT(0);
                }
                WM_LBUTTONUP | WM_MBUTTONUP => {
                    let Ok(mut s) = cell.try_borrow_mut() else {
                        return DefWindowProcW(hwnd, msg, wp, lp);
                    };
                    if let Some(row) = s.windows_hit(lp)
                        && let Some(&target) = s.windows_targets.get(row)
                    {
                        let close = msg == WM_MBUTTONUP || s.windows_close_hit(lp) == Some(row);
                        if !close || s.window_list_mode != WindowListMode::Thumbnails {
                            s.hide_windows();
                        }
                        let result = if close {
                            open_windows::close(target)
                        } else {
                            open_windows::focus(target)
                        };
                        if let Err(error) = result {
                            eprintln!("Dock window: {error}");
                        }
                    }
                    return LRESULT(0);
                }
                WM_SHOWWINDOW if wp.0 == 0 && !IsWindowVisible(hwnd).as_bool() => {
                    if let Ok(mut s) = cell.try_borrow_mut() {
                        s.hide_windows();
                    }
                    return LRESULT(0);
                }
                WM_DPICHANGED | WM_DISPLAYCHANGE => {
                    if let Ok(mut s) = cell.try_borrow_mut() {
                        s.hide_windows();
                    }
                    return LRESULT(0);
                }
                WM_PAINT => {
                    let Ok(mut s) = cell.try_borrow_mut() else {
                        return DefWindowProcW(hwnd, msg, wp, lp);
                    };
                    let mut paint = PAINTSTRUCT::default();
                    let _ = BeginPaint(hwnd, &mut paint);
                    let icon = s
                        .windows_slot
                        .and_then(|slot| s.item_at(slot))
                        .and_then(|item| {
                            s.icons.get(&item.app.id).or_else(|| {
                                item.app
                                    .path
                                    .as_ref()
                                    .and_then(|path| s.icons.get(&format!("exe:{}", path.to_lowercase())))
                            })
                        })
                        .cloned();
                    if s.window_list_mode == WindowListMode::Thumbnails {
                        let changed = s.thumbnails.refresh_sizes();
                        if changed {
                            s.refresh_window_titles();
                        }
                    }
                    let State {
                        windows_renderer,
                        palette,
                        dpi,
                        windows_rows,
                        windows_hover,
                        windows_close_hover,
                        windows_targets,
                        window_list_mode,
                        thumbnails,
                        ..
                    } = &mut *s;
                    let style = if *window_list_mode == WindowListMode::Thumbnails {
                        render::WindowRows::Previews(thumbnails)
                    } else {
                        render::WindowRows::Titles
                    };
                    if let Err(error) = windows_renderer.draw_windows(
                        hwnd,
                        *dpi,
                        palette,
                        windows_rows,
                        *windows_hover,
                        *windows_close_hover,
                        style,
                        windows_targets,
                        icon.as_ref(),
                    ) {
                        eprintln!("Dock window list: {error}");
                    }
                    let _ = EndPaint(hwnd, &paint);
                    return LRESULT(0);
                }
                _ => return DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
        let Ok(mut s) = cell.try_borrow_mut() else {
            return DefWindowProcW(hwnd, msg, wp, lp);
        };
        let scale = s.dpi as f32 / 96.0;
        let cell_at = |s: &State, lp: LPARAM| {
            logic::flyout_hit(
                (lp.0 as i16) as f32 / scale,
                ((lp.0 >> 16) as i16) as f32 / scale,
                s.hidden.len(),
            )
        };
        match msg {
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut paint);
                let State {
                    tray,
                    hidden,
                    tray_motion,
                    tray_exits,
                    palette,
                    dpi,
                    flyout_settle,
                    flyout_hover,
                    flyout_renderer,
                    tip_renderer,
                    tip_text,
                    desktop_pill,
                    ..
                } = &mut *s;
                let result = if let Some(pill) = desktop_pill.as_ref().filter(|_| tip) {
                    tip_renderer.draw_desktops(
                        hwnd,
                        *dpi,
                        palette,
                        (pill.current, pill.names.len()),
                        &pill.names[pill.current],
                    )
                } else if tip {
                    tip_renderer.draw_tip(hwnd, *dpi, palette, tip_text)
                } else {
                    flyout_renderer.draw_flyout(
                        hwnd,
                        &render::FlyoutFrame {
                            dpi: *dpi,
                            palette,
                            tray,
                            hidden,
                            tray_motion,
                            tray_exits,
                            hover: *flyout_hover,
                            open: flyout_settle.map_or(1.0, |started| {
                                (started.elapsed().as_secs_f32() * 1000.0 / motion::FLYOUT_SETTLE_MS as f32)
                                    .clamp(0.0, 1.0)
                            }),
                        },
                    )
                };
                if let Err(error) = result {
                    eprintln!("Dock popup paint: {error}");
                }
                let _ = EndPaint(hwnd, &paint);
                return LRESULT(0);
            }
            _ if tip => {}
            WM_MOUSEMOVE => {
                let hover = cell_at(&s, lp);
                if s.flyout_hover != hover {
                    s.flyout_hover = hover;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                s.hover_tip(hover.map(tray::Tip::Flyout));
                let _ = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                });
                return LRESULT(0);
            }
            WM_MOUSELEAVE => {
                s.flyout_hover = None;
                s.hover_tip(None);
                let _ = InvalidateRect(Some(hwnd), None, false);
                return LRESULT(0);
            }
            // A click uses an icon and closes the flyout, as on the taskbar's
            // overflow. A right-click keeps it open beside the icon's menu.
            WM_LBUTTONUP | WM_RBUTTONUP => {
                if let Some(position) = cell_at(&s, lp)
                    && let Some(&index) = s.hidden.get(position)
                {
                    let rect = s.cell_rect(position);
                    let center = POINT {
                        x: (rect.left + rect.right) / 2,
                        y: (rect.top + rect.bottom) / 2,
                    };
                    if msg == WM_LBUTTONUP {
                        s.close_flyout();
                        s.click_tray(index, Action::Click, center);
                    } else {
                        let pid = s.tray[index].icon.pid;
                        if !s.start_flyout_menu(pid) {
                            // Without knowing whose menu it is, the flyout
                            // can't tell when to close; close it now.
                            s.close_flyout();
                        }
                        s.click_tray(index, Action::Menu, center);
                    }
                }
                return LRESULT(0);
            }
            WM_FLYOUT_MENU => {
                if s.flyout_menu_event(wp.0, lp) {
                    s.close_flyout();
                }
                return LRESULT(0);
            }
            WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => {
                s.close_flyout();
                return LRESULT(0);
            }
            // Closing within activation changes can reenter; close afterwards.
            WM_ACTIVATE if (wp.0 & 0xFFFF) as u32 == WA_INACTIVE => {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE_FLYOUT, WPARAM(0), LPARAM(0));
            }
            WM_CLOSE_FLYOUT => {
                // A held demo flyout stays for its screenshot, and one beside
                // an icon's menu waits for a click elsewhere.
                if !s.held && s.flyout_menu.is_none() && GetForegroundWindow() != hwnd {
                    s.close_flyout();
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
                s.close_flyout();
                return LRESULT(0);
            }
            _ => {}
        }
        drop(s);
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

/// Poll for clicks if the flyout could not take focus. While an icon's menu
/// is open, its mouse hook checks clicks against the menu instead.
fn poll_flyout_clicks(open: bool, held: bool, menu: bool) -> bool {
    open && !held && !menu
}

/// Passes window events on to the flyout while an icon's menu is shown.
fn forward_flyout_menu_event(event: u32, hwnd: HWND, object: i32, child: i32) {
    let target = FLYOUT_MENU_TARGET.with(Cell::get);
    if target.is_invalid() {
        return;
    }
    let window = object == OBJID_WINDOW.0 && child == 0 && !hwnd.is_invalid();
    let kind = match event {
        EVENT_SYSTEM_FOREGROUND => MENU_FOREGROUND,
        EVENT_SYSTEM_MENUPOPUPSTART if !hwnd.is_invalid() => MENU_POPUP,
        EVENT_SYSTEM_MENUPOPUPEND if !hwnd.is_invalid() => MENU_CLOSED,
        EVENT_OBJECT_SHOW if window => MENU_SHOWN,
        EVENT_OBJECT_HIDE | EVENT_OBJECT_DESTROY if window => MENU_CLOSED,
        _ => return,
    };
    unsafe {
        let _ = PostMessageW(Some(target), WM_FLYOUT_MENU, WPARAM(kind), LPARAM(hwnd.0 as isize));
    }
}

/// Reports each mouse press while an icon's menu is shown. Posted, so the
/// hook returns at once and never delays input.
unsafe extern "system" fn flyout_mouse(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32
            && matches!(
                wp.0 as u32,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
            )
        {
            let target = FLYOUT_MENU_TARGET.with(Cell::get);
            if !target.is_invalid() {
                let point = (*(lp.0 as *const MSLLHOOKSTRUCT)).pt;
                let packed = (point.x as u16 as u32) | ((point.y as u16 as u32) << 16);
                let _ = PostMessageW(
                    Some(target),
                    WM_FLYOUT_MENU,
                    WPARAM(MENU_PRESS),
                    LPARAM(packed as isize),
                );
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }
}

/// A process told apart from later ones that reuse its ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcessIdentity {
    pid: u32,
    /// Creation time, in 100 ns units since 1601.
    created: u64,
}

/// The running process `pid`, or None when it can't be opened.
fn process_identity(pid: u32) -> Option<ProcessIdentity> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut times = [FILETIME::default(); 4];
        let [created, exited, kernel, user] = &mut times;
        let result = GetProcessTimes(handle, created, exited, kernel, user);
        let _ = CloseHandle(handle);
        result.ok()?;
        Some(ProcessIdentity {
            pid,
            created: (u64::from(times[0].dwHighDateTime) << 32) | u64::from(times[0].dwLowDateTime),
        })
    }
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

/// Whether `hwnd` looks like a menu rather than an app's main window.
/// Menus differ by toolkit: Win32 and Qt draw captionless popups, while
/// Steam's has caption bits but is topmost and a tool window.
fn menu_like(hwnd: HWND) -> bool {
    let style = WINDOW_STYLE(unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32);
    let ex = WINDOW_EX_STYLE(unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32);
    ex.contains(WS_EX_TOPMOST)
        || ex.contains(WS_EX_TOOLWINDOW)
        || (style.contains(WS_POPUP) && !style.contains(WS_CAPTION))
}

/// An owned flyout can be raised along with its dock after the menu opens.
/// Restore its place below the menu only when their order has changed.
fn keep_flyout_below_menu(flyout: HWND, menu: HWND) {
    unsafe {
        let mut above = GetWindow(menu, GW_HWNDPREV).unwrap_or_default();
        while !above.is_invalid() {
            if above == flyout {
                let _ = SetWindowPos(flyout, Some(menu), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                return;
            }
            above = GetWindow(above, GW_HWNDPREV).unwrap_or_default();
        }
    }
}

/// Whether `process` descends from `ancestor`. None when that can't be
/// confirmed, such as when a process in between can't be opened.
fn descends_from(process: ProcessIdentity, ancestor: ProcessIdentity) -> Option<bool> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    let mut parents = std::collections::HashMap::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe {
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    descends(process, ancestor, |pid| parents.get(&pid).copied(), process_identity)
}

/// Walks `process`'s parents. A parent ID is only a hint: once the parent
/// exits, its ID can be reused, so each parent must be confirmed to have
/// started before its child.
fn descends(
    process: ProcessIdentity,
    ancestor: ProcessIdentity,
    parent_of: impl Fn(u32) -> Option<u32>,
    identity: impl Fn(u32) -> Option<ProcessIdentity>,
) -> Option<bool> {
    let mut child = process;
    // Reused IDs can make a chain loop; walk a bounded depth.
    for _ in 0..32 {
        let Some(parent) = parent_of(child.pid) else {
            return Some(false);
        };
        if parent == 0 || parent == child.pid {
            return Some(false);
        }
        if parent == ancestor.pid {
            return Some(ancestor.created <= child.created && identity(parent)? == ancestor);
        }
        let parent = identity(parent)?;
        if parent.created > child.created {
            // The real parent exited and another process took its ID.
            return Some(false);
        }
        child = parent;
    }
    Some(false)
}

impl Drop for State {
    fn drop(&mut self) {
        self.hide_windows();
        self.end_flyout_menu();
        if !self.name_hook.is_invalid() {
            unsafe {
                let _ = UnhookWinEvent(self.name_hook);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_surface_routes_radio_results_to_the_dock() {
        assert!(Dock::owns_message(WM_RADIOS, WPARAM(0)));
        assert!(!Dock::owns_message(WM_SHOW_NOW, WPARAM(0)));
    }

    #[test]
    fn regular_poll_leaves_clicks_to_the_tray_menu_hook() {
        assert!(!poll_flyout_clicks(true, false, true));
        assert!(poll_flyout_clicks(true, false, false));
        assert!(!poll_flyout_clicks(true, true, false));
        assert!(!poll_flyout_clicks(false, false, false));
    }

    #[test]
    fn menu_kin_needs_each_parent_to_be_older_than_its_child() {
        let p = |pid, created| ProcessIdentity { pid, created };
        // steam (1) → steamwebhelper (2) → steamwebhelper (3)
        let tree = [(p(1, 10), 0), (p(2, 20), 1), (p(3, 30), 2)];
        let parent_of = |pid| tree.iter().find(|(p, _)| p.pid == pid).map(|&(_, parent)| parent);
        let identity = |pid| tree.iter().find(|(p, _)| p.pid == pid).map(|&(p, _)| p);
        assert_eq!(descends(p(2, 20), p(1, 10), parent_of, identity), Some(true));
        assert_eq!(descends(p(3, 30), p(1, 10), parent_of, identity), Some(true));
        assert_eq!(descends(p(1, 10), p(3, 30), parent_of, identity), Some(false));
        // The menu's app exited and a newer process took its ID.
        assert_eq!(descends(p(2, 20), p(1, 25), parent_of, identity), Some(false));
        // A process started before the app can't be its child, whatever its parent ID says.
        assert_eq!(descends(p(2, 5), p(1, 10), parent_of, identity), Some(false));
        // An intermediate parent that took a dead parent's ID breaks the chain.
        let reused = |pid| {
            identity(pid).map(|p| {
                if p.pid == 2 {
                    ProcessIdentity { created: 40, ..p }
                } else {
                    p
                }
            })
        };
        assert_eq!(descends(p(3, 30), p(1, 10), parent_of, reused), Some(false));
        // A parent in between that can't be opened can't be confirmed.
        let hidden = |pid| identity(pid).filter(|p| p.pid != 2);
        assert_eq!(descends(p(3, 30), p(1, 10), parent_of, hidden), None);
    }

    #[test]
    fn own_process_has_a_stable_identity() {
        let pid = std::process::id();
        let first = process_identity(pid).unwrap();
        assert_eq!(process_identity(pid), Some(first));
        assert_eq!(process_identity(0), None);
    }

    #[test]
    fn flyout_stays_below_menu_after_its_owner_is_raised() {
        unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        unsafe {
            let class_name = w!("Wisp.Test.FlyoutMenuOrder");
            let instance: HINSTANCE = GetModuleHandleW(None).unwrap().into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                lpszClassName: class_name,
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0);
            let create = |owner| {
                CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                    class_name,
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    100,
                    100,
                    owner,
                    None,
                    Some(instance),
                    None,
                )
                .unwrap()
            };
            let dock = create(None);
            let flyout = create(Some(dock));
            let menu = create(None);
            let raise = |hwnd| {
                SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                )
                .unwrap();
            };
            raise(menu);
            keep_flyout_below_menu(flyout, menu);
            let initial_order = FindWindowW(class_name, None).unwrap() == menu;
            raise(dock);
            let owner_raised_flyout = FindWindowW(class_name, None).unwrap() == flyout;
            keep_flyout_below_menu(flyout, menu);
            let repaired_order = FindWindowW(class_name, None).unwrap() == menu;
            let still_topmost = WINDOW_EX_STYLE(GetWindowLongW(flyout, GWL_EXSTYLE) as u32).contains(WS_EX_TOPMOST);
            DestroyWindow(menu).unwrap();
            DestroyWindow(flyout).unwrap();
            DestroyWindow(dock).unwrap();
            UnregisterClassW(class_name, Some(instance)).unwrap();
            assert!(initial_order, "An already-correct menu order must be preserved");
            assert!(owner_raised_flyout, "The test must reproduce a later owner raise");
            assert!(repaired_order, "The menu must return above the flyout");
            assert!(still_topmost, "The flyout must remain in the topmost band");
        }
    }
}
