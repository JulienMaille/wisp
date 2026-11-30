//! Popup-owned DWM thumbnails; no capture workers or intermediate windows.
use super::logic;
use std::time::Instant;
use windows::Win32::Foundation::COLORREF;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
    DwmQueryThumbnailSourceSize, DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, KillTimer, LWA_ALPHA, SW_HIDE, SW_SHOWNOACTIVATE, SetLayeredWindowAttributes,
    SetTimer, ShowWindow, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, w};
pub const TIMER: usize = 111;
const SHOW_MS: u32 = 110;
const HIDE_MS: u32 = 90;
pub const SIGNAL_CLASS: windows::core::PCWSTR = w!("TaskListThumbnailWnd");
struct Preview {
    id: isize,
    size: (usize, usize),
}
#[derive(Clone, Copy)]
struct Anim {
    started: Instant,
    from: f32,
    to: f32,
}
#[derive(Default)]
pub struct Thumbnails {
    previews: Vec<Option<Preview>>,
    signal: HWND,
    anim: Option<Anim>,
    targets: Vec<isize>,
    dpi: u32,
    owner: HWND,
    pub widths: Vec<f32>,
    pub visible: usize,
}
impl Thumbnails {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn matches(&self, targets: &[isize]) -> bool {
        self.targets == targets
    }
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }
    /// How far the previews are currently faded in.
    pub fn amount(&self) -> f32 {
        let Some(anim) = self.anim else { return 1.0 };
        let showing = anim.to == 1.0;
        let duration = if showing { SHOW_MS } else { HIDE_MS };
        let t = (anim.started.elapsed().as_secs_f32() / (duration as f32 / 1000.0)).clamp(0.0, 1.0);
        // A quick ease-out on arrival, a plain gentle fade on the way out.
        let eased = if showing {
            crate::ease::out_cubic(t)
        } else {
            crate::ease::smoothstep(t)
        };
        anim.from + (anim.to - anim.from) * eased
    }

    pub fn animating_out(&self) -> bool {
        self.anim.is_some_and(|anim| anim.to == 0.0)
    }

    pub fn close(&mut self) {
        for preview in self.previews.drain(..).flatten() {
            unsafe {
                let _ = DwmUnregisterThumbnail(preview.id);
            }
        }
        if !self.signal.is_invalid() {
            unsafe {
                let _ = ShowWindow(self.signal, SW_HIDE);
                let _ = DestroyWindow(self.signal);
            }
            self.signal = HWND::default();
        }
        if !self.owner.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.owner), TIMER);
            }
        }
        self.targets.clear();
        self.widths.clear();
        self.anim = None;
        self.visible = 0;
    }
    pub fn fallback(&self, column: usize) -> bool {
        self.previews
            .get(column)
            .is_none_or(|p| p.as_ref().is_none_or(|p| p.size.0 == 0 || p.size.1 == 0))
    }
    /// The signal must be visible before registration so Chromium resumes painting.
    pub fn sync(&mut self, popup: HWND, targets: &[isize], dpi: u32) {
        if self.targets == targets && self.dpi == dpi {
            return;
        }
        let amount = self.amount();
        let anim = self.anim;
        self.close();
        self.anim = anim;
        if anim.is_some() {
            unsafe {
                let _ = SetTimer(Some(self.owner), TIMER, 16, None);
            }
        }
        self.targets = targets.to_vec();
        self.dpi = dpi;
        if targets.is_empty() {
            return;
        }
        if let Ok(instance) = unsafe { GetModuleHandleW(None) } {
            // Register lazily: title-only lists allocate no preview resources.
            let class = windows::Win32::UI::WindowsAndMessaging::WNDCLASSEXW {
                cbSize: std::mem::size_of::<windows::Win32::UI::WindowsAndMessaging::WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(signal_wndproc),
                hInstance: instance.into(),
                lpszClassName: SIGNAL_CLASS,
                ..Default::default()
            };
            unsafe {
                windows::Win32::UI::WindowsAndMessaging::RegisterClassExW(&class);
            }
            self.signal = unsafe {
                CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
                    SIGNAL_CLASS,
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    Some(popup),
                    None,
                    Some(instance.into()),
                    None,
                )
            }
            .unwrap_or_default();
            if !self.signal.is_invalid() {
                unsafe {
                    let _ = SetLayeredWindowAttributes(self.signal, COLORREF(0), 0, LWA_ALPHA);
                    let _ = ShowWindow(self.signal, SW_SHOWNOACTIVATE);
                }
            }
        }
        for &target in targets {
            let preview = unsafe { DwmRegisterThumbnail(popup, HWND(target as _)) }
                .ok()
                .map(|id| {
                    let size = unsafe { DwmQueryThumbnailSourceSize(id) }
                        .ok()
                        .map(|s| (s.cx.max(0) as usize, s.cy.max(0) as usize))
                        .unwrap_or_default();
                    Preview { id, size }
                });
            let (w, h) = preview.as_ref().map(|p| p.size).unwrap_or_default();
            self.widths.push(logic::thumbnail_tile_width(w, h));
            self.previews.push(preview);
        }
        self.place(popup, dpi, amount);
    }
    pub fn place(&mut self, popup: HWND, dpi: u32, amount: f32) {
        // Fade the existing popup surface and its DWM images on the same tick.
        if !self.targets.is_empty() {
            unsafe {
                let _ = SetLayeredWindowAttributes(
                    popup,
                    COLORREF(0),
                    (255.0 * amount).round().clamp(0.0, 255.0) as u8,
                    LWA_ALPHA,
                );
            }
        }
        let scale = dpi as f32 / 96.0;
        for (column, preview) in self.previews.iter().enumerate() {
            let Some(preview) = preview else { continue };
            let left = logic::thumbnail_left(&self.widths, column) + logic::THUMB_INSET;
            let top = logic::THUMB_PAD + logic::THUMB_TITLE_H;
            let width = ((self.widths[column] - 2.0 * logic::THUMB_INSET) * scale).round() as usize;
            let height = (logic::THUMB_H * scale).round() as usize;
            let (w, h) = logic::preview_fit(preview.size.0, preview.size.1, width, height);
            let x = (left * scale).round() as i32 + (width - w) as i32 / 2;
            let y = (top * scale).round() as i32 + (height - h) as i32 / 2;
            let properties = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: RECT {
                    left: x,
                    top: y,
                    right: x + w as i32,
                    bottom: y + h as i32,
                },
                opacity: (255.0 * amount).round().clamp(0.0, 255.0) as u8,
                fVisible: BOOL::from(column < self.visible && w > 0 && h > 0),
                fSourceClientAreaOnly: BOOL(0),
                ..Default::default()
            };
            let _ = unsafe { DwmUpdateThumbnailProperties(preview.id, &properties) };
        }
    }
    /// Starts the fade in when the previews first appear.
    pub fn begin_show(&mut self, owner: HWND, popup: HWND, dpi: u32) {
        self.owner = owner;
        if self.targets.is_empty() {
            return;
        }
        self.anim = Some(Anim {
            started: Instant::now(),
            from: 0.0,
            to: 1.0,
        });
        self.place(popup, dpi, 0.0);
        unsafe {
            let _ = SetTimer(Some(owner), TIMER, 16, None);
        }
    }

    /// Starts the fade out from wherever the fade in currently is. Returns
    /// false when there is nothing to animate and the caller should close now.
    pub fn begin_hide(&mut self, owner: HWND) -> bool {
        self.owner = owner;
        if self.is_empty() {
            return false;
        }
        if self.animating_out() {
            return true;
        }
        self.anim = Some(Anim {
            started: Instant::now(),
            from: self.amount(),
            to: 0.0,
        });
        unsafe {
            let _ = SetTimer(Some(owner), TIMER, 16, None);
        }
        true
    }

    /// Reverses a fade out if the pointer came back before it finished.
    pub fn cancel_hide(&mut self) {
        if self.animating_out() {
            self.anim = Some(Anim {
                started: Instant::now(),
                from: self.amount(),
                to: 1.0,
            });
        }
    }

    /// Advances the fade. Returns true when a hide finished and the popup
    /// should be closed by the caller.
    pub fn step(&mut self, owner: HWND, popup: HWND, dpi: u32) -> bool {
        let Some(anim) = self.anim else { return false };
        let duration = if anim.to == 1.0 { SHOW_MS } else { HIDE_MS };
        let t = anim.started.elapsed().as_secs_f32() / (duration as f32 / 1000.0);
        let amount = self.amount();
        self.place(popup, dpi, amount);
        if t < 1.0 {
            return false;
        }
        unsafe {
            let _ = KillTimer(Some(owner), TIMER);
        }
        self.anim = None;
        anim.to == 0.0
    }
}

impl Drop for Thumbnails {
    fn drop(&mut self) {
        self.close();
    }
}

/// The transparent Chromium signal has no rendering or input of its own.
pub unsafe extern "system" fn signal_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wp, lp) }
}
