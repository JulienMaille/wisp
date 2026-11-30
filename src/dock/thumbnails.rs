//! Popup-owned DWM thumbnails and the Chromium rendering signal.

use super::logic;
use std::sync::Once;
use std::time::Instant;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
    DwmQueryThumbnailSourceSize, DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, IsIconic, KillTimer, LWA_ALPHA, RegisterClassExW, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetLayeredWindowAttributes, SetTimer, SetWindowPos,
    ShowWindow, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR, w};

/// Dock timer used for the popup fade.
pub const TIMER: usize = 111;

const SHOW_MS: u32 = 180;
const HIDE_MS: u32 = 90;
/// The previews rise into place as they fade in: enough travel to read as a
/// settle without the popup appearing to fly up from below.
const RISE: f32 = 10.0;
/// Physical height below which a minimized source is only its caption stub.
const MIN_ICONIC_FRAME: usize = 96;
const SIGNAL_CLASS: PCWSTR = w!("TaskListThumbnailWnd");

/// A registered source and its latest pixel dimensions.
struct Preview {
    id: isize,
    size: (usize, usize),
}

/// A reversible fade measured from a monotonic clock.
#[derive(Clone, Copy)]
struct Anim {
    started: Instant,
    from: f32,
    to: f32,
}

/// Popup-owned registrations and fade lifetime.
#[derive(Default)]
pub struct Thumbnails {
    previews: Vec<Option<Preview>>,
    signal: HWND,
    anim: Option<Anim>,
    targets: Vec<isize>,
    dpi: u32,
    owner: HWND,
    /// Popup position at rest, so the rise never drifts from the layout.
    base: Option<(i32, i32)>,
    /// Aspect-derived tile widths, in DIPs.
    pub widths: Vec<f32>,
    /// Number of sources with room in the popup.
    pub visible: usize,
}

impl Thumbnails {
    /// Creates an empty preview list.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether there are any sources to animate.
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    /// How far the previews are currently faded in.
    pub fn amount(&self) -> f32 {
        let Some(anim) = self.anim else { return 1.0 };
        let duration = if anim.to == 1.0 { SHOW_MS } else { HIDE_MS };
        let t = (anim.started.elapsed().as_secs_f32() / (duration as f32 / 1000.0)).clamp(0.0, 1.0);
        // The same gentle curve both ways, so the rise reads as deliberate
        // travel rather than a flicker at the head of the animation.
        anim.from + (anim.to - anim.from) * crate::ease::smoothstep(t)
    }

    /// Whether the popup is fading towards hidden.
    pub fn animating_out(&self) -> bool {
        self.anim.is_some_and(|anim| anim.to == 0.0)
    }

    /// Releases registrations, the signal window and the animation timer.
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

    /// Minimized or unavailable sources use the application icon.
    pub fn fallback(&self, column: usize) -> bool {
        self.previews
            .get(column)
            .is_none_or(|p| p.as_ref().is_none_or(|p| p.size.0 == 0 || p.size.1 == 0))
    }

    /// The signal must be visible before registration so Chromium resumes painting.
    pub fn sync(&mut self, popup: HWND, targets: &[isize], dpi: u32) {
        if self.targets == targets && self.dpi == dpi {
            self.refresh_sizes();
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
            // Register lazily, once per process; text lists allocate no resources.
            static REGISTER: Once = Once::new();
            REGISTER.call_once(|| {
                let class = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(signal_wndproc),
                    hInstance: instance.into(),
                    lpszClassName: SIGNAL_CLASS,
                    ..Default::default()
                };
                unsafe { RegisterClassExW(&class) };
            });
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
                .map(|id| Preview { id, size: (0, 0) });
            let (w, h) = preview.as_ref().map(|p| p.size).unwrap_or_default();
            self.widths.push(logic::thumbnail_tile_width(w, h));
            self.previews.push(preview);
        }
        self.refresh_sizes();
        self.place(popup, dpi, amount);
    }

    /// Refreshes source sizes without replacing any DWM registration.
    /// Returns whether any source geometry changed, including within a width clamp.
    pub fn refresh_sizes(&mut self) -> bool {
        let mut changed = false;
        for (column, preview) in self.previews.iter_mut().enumerate() {
            if let Some(preview) = preview {
                let old_size = preview.size;
                let size = unsafe { DwmQueryThumbnailSourceSize(preview.id) }
                    .map(|s| (s.cx.max(0) as usize, s.cy.max(0) as usize))
                    .unwrap_or_default();
                // DWM keeps a minimized window's last frame, as the taskbar
                // shows. Without one it reports the minimized caption stub,
                // which falls back to the app icon.
                let stub = unsafe { IsIconic(HWND(self.targets[column] as _)) }.as_bool() && size.1 < MIN_ICONIC_FRAME;
                preview.size = if stub { (0, 0) } else { size };
                let width = logic::thumbnail_tile_width(preview.size.0, preview.size.1);
                changed |= old_size != preview.size;
                self.widths[column] = width;
            }
        }
        changed
    }

    /// Positions live images; the popup's layered alpha alone controls fading.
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
            let [left, top, right, bottom] = logic::thumbnail_preview_rect(&self.widths, column, scale);
            let width = ((right - left) * scale).round() as usize;
            let height = ((bottom - top) * scale).round() as usize;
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
                opacity: 255,
                fVisible: BOOL::from(column < self.visible && w > 0 && h > 0),
                fSourceClientAreaOnly: BOOL(0),
                ..Default::default()
            };
            let _ = unsafe { DwmUpdateThumbnailProperties(preview.id, &properties) };
        }
    }

    /// Records the popup's rest position for the rise to settle back to.
    pub fn set_base(&mut self, left: i32, top: i32) {
        self.base = Some((left, top));
    }

    /// The entire popup, labels included, rises into place with the fade.
    fn rise(&self, popup: HWND, dpi: u32) {
        let Some((left, top)) = self.base else { return };
        let rise = rise(self.amount(), dpi);
        unsafe {
            let _ = SetWindowPos(
                popup,
                None,
                left,
                top + rise,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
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
        self.rise(popup, dpi);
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
        self.rise(popup, dpi);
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

/// How far below its rest position the popup sits for the current fade amount.
fn rise(amount: f32, dpi: u32) -> i32 {
    ((1.0 - amount.clamp(0.0, 1.0)) * RISE * (dpi as f32 / 96.0)).round() as i32
}

/// The transparent Chromium signal has no rendering or input of its own.
unsafe extern "system" fn signal_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

#[cfg(test)]
mod tests {
    use super::rise;

    #[test]
    fn preview_rise_settles_at_rest_and_scales_with_dpi() {
        assert_eq!(rise(1.0, 96), 0);
        assert_eq!(rise(0.0, 96), 10);
        assert_eq!(rise(0.0, 192), 20);
        // An overshooting ease never lifts the popup past its rest position.
        assert_eq!(rise(2.0, 96), 0);
        assert_eq!(rise(-1.0, 96), 10);
    }

    #[test]
    fn preview_rise_covers_its_travel_across_the_show() {
        // Half-way through the show, smoothstep leaves about half the rise
        // still to cover, so the popup is visibly on its way rather than
        // already at rest.
        assert!(rise(0.5, 96) > 4);
        assert!(rise(0.5, 96) < rise(0.0, 96));
    }
}
