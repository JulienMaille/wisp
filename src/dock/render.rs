//! Small Direct2D renderer, separate from the launcher's renderer.

use super::logic::Part;
use super::status::Status;
use super::tray::Shown;
use super::{AppExit, Item, TrayExit, TrayMotion, logic, motion};
use crate::indexer::IconPixels;
use crate::theme::Palette;
use crate::tray_host::Key;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, HWND, RECT};
use windows::Win32::Graphics::Direct2D::{Common::*, *};
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetForegroundWindow};
use windows::core::{PCWSTR, Result, w};

/// Vertical layout, in DIPs, shared by the app slots and the status parts.
/// Icons sit a little above center to leave room for the running indicator.
use super::logic::{ICON_CENTER_Y, INDICATOR_TOP, TILE_BOTTOM, TILE_RADIUS, TILE_TOP};
const UPPER: (f32, f32) = (8.0, 29.0);
const LOWER: (f32, f32) = (28.0, 48.0);

/// How an app's windows are shown in the hover popup.
pub enum WindowRows<'a> {
    Titles,
    Previews(&'a super::thumbnails::Thumbnails),
}

struct Target {
    rt: ID2D1HwndRenderTarget,
    brush: ID2D1SolidColorBrush,
    bitmaps: HashMap<String, (Arc<IconPixels>, ID2D1Bitmap)>,
    /// Notification-area icons, by their tray identity.
    tray: HashMap<Key, (Arc<IconPixels>, ID2D1Bitmap)>,
    size: D2D_SIZE_U,
}

struct Formats {
    /// A fallback tile's initial.
    letter: IDWriteTextFormat,
    time: IDWriteTextFormat,
    small: IDWriteTextFormat,
    /// Segoe Fluent Icons, for the search button and the status glyphs.
    search: IDWriteTextFormat,
    chevron: IDWriteTextFormat,
    matrix: IDWriteTextFormat,
    status_icon: IDWriteTextFormat,
    glyph: IDWriteTextFormat,
    badge: IDWriteTextFormat,
    /// Tooltips: left-aligned and wrapping.
    tip: IDWriteTextFormat,
    /// One line of the window list, clipped at the card's edge.
    row: IDWriteTextFormat,
    /// Thumbnail titles, shortened with an ellipsis when they overrun.
    thumb_row: IDWriteTextFormat,
}

/// The factories, fonts and text formats every dock window draws with. The
/// dock and its popups share one set on the UI thread.
struct Shared {
    factory: ID2D1Factory,
    dw: IDWriteFactory,
    text_font: PCWSTR,
    display_font: PCWSTR,
    icon_font: PCWSTR,
    /// By font scale: the dock's icon size sets one, the popups use 1.
    formats: std::cell::RefCell<HashMap<u32, std::rc::Rc<Formats>>>,
}

impl Shared {
    fn get() -> Result<std::rc::Rc<Shared>> {
        // Never dropped: the set lives as long as Wisp, and releasing it
        // while the process exits crashed in Direct2D's teardown.
        thread_local! {
            static SHARED: std::mem::ManuallyDrop<std::cell::OnceCell<std::rc::Rc<Shared>>> =
                const { std::mem::ManuallyDrop::new(std::cell::OnceCell::new()) };
        }
        SHARED.with(|cell| {
            if let Some(shared) = cell.get() {
                return Ok(shared.clone());
            }
            let shared = unsafe {
                let factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
                let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
                let fonts = crate::render::Fonts::installed(&dw);
                std::rc::Rc::new(Shared {
                    factory,
                    dw,
                    text_font: fonts.text,
                    display_font: fonts.display,
                    icon_font: fonts.icons,
                    formats: Default::default(),
                })
            };
            Ok(cell.get_or_init(|| shared).clone())
        })
    }

    fn formats(&self, scale: f32) -> Result<std::rc::Rc<Formats>> {
        if let Some(formats) = self.formats.borrow().get(&scale.to_bits()) {
            return Ok(formats.clone());
        }
        let formats = std::rc::Rc::new(create_formats(
            &self.dw,
            self.text_font,
            self.display_font,
            self.icon_font,
            scale,
        )?);
        self.formats.borrow_mut().insert(scale.to_bits(), formats.clone());
        Ok(formats)
    }
}

pub struct Renderer {
    shared: std::rc::Rc<Shared>,
    formats: std::rc::Rc<Formats>,
    format_scale: f32,
    target: Option<Target>,
    shared_target: Option<Target>,
    percent_width: Option<f32>,
}

pub struct Frame<'a> {
    pub layout: logic::RowLayout,
    pub dpi: u32,
    pub palette: &'a Palette,
    pub items: &'a [Item],
    pub(super) app_motion: &'a HashMap<String, motion::Motion>,
    pub(super) app_exits: &'a [AppExit],
    pub icons: &'a HashMap<String, Arc<IconPixels>>,
    pub hover_levels: &'a [f32],
    pub app_icon_size: f32,
    pub layout_scale: f32,
    pub capacity: usize,
    pub scroll: usize,
    pub status: &'a Status,
    pub radios: &'a super::status::Radios,
    pub hover_part: Option<Part>,
    pub hover_part_level: f32,
    pub parts: &'a [Part],
    /// Every shown notification icon, and which of them sit in the dock.
    pub tray: &'a [Shown],
    pub(super) tray_motion: &'a HashMap<Key, TrayMotion>,
    pub(super) tray_exits: &'a [TrayExit],
    pub inline: &'a [usize],
    pub flyout_open: bool,
}

/// The notification-area flyout's grid.
pub struct FlyoutFrame<'a> {
    pub dpi: u32,
    pub palette: &'a Palette,
    pub tray: &'a [Shown],
    /// Indices into `tray` of the icons missing from the dock row.
    pub hidden: &'a [usize],
    pub(super) tray_motion: &'a HashMap<Key, TrayMotion>,
    pub(super) tray_exits: &'a [TrayExit],
    pub hover: Option<usize>,
    /// Opening progress, for the flyout's settling bounce.
    pub open: f32,
}

fn create_formats(dw: &IDWriteFactory, text: PCWSTR, display: PCWSTR, icons: PCWSTR, scale: f32) -> Result<Formats> {
    unsafe {
        let format = |family: PCWSTR, weight, size| -> Result<IDWriteTextFormat> {
            let format = dw.CreateTextFormat(
                family,
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size * scale,
                w!("en-us"),
            )?;
            format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            Ok(format)
        };
        let tip = dw.CreateTextFormat(
            text,
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            12.0,
            w!("en-us"),
        )?;
        tip.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
        tip.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
        tip.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
        let row = dw.CreateTextFormat(
            text,
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            11.5,
            w!("en-us"),
        )?;
        row.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
        let thumb_row = dw.CreateTextFormat(
            text,
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            11.5 * scale,
            w!("en-us"),
        )?;
        thumb_row.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
        thumb_row.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        thumb_row.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let trimming = DWRITE_TRIMMING {
            granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
            delimiter: 0,
            delimiterCount: 0,
        };
        let ellipsis = dw.CreateEllipsisTrimmingSign(&thumb_row)?;
        thumb_row.SetTrimming(&trimming, &ellipsis)?;
        Ok(Formats {
            letter: format(display, DWRITE_FONT_WEIGHT_SEMI_BOLD, 15.0)?,
            time: format(text, DWRITE_FONT_WEIGHT_SEMI_BOLD, 14.0)?,
            small: format(text, DWRITE_FONT_WEIGHT_NORMAL, 12.5)?,
            search: format(icons, DWRITE_FONT_WEIGHT_NORMAL, 21.0)?,
            chevron: format(icons, DWRITE_FONT_WEIGHT_NORMAL, 12.0)?,
            glyph: format(icons, DWRITE_FONT_WEIGHT_NORMAL, 17.0)?,
            status_icon: format(icons, DWRITE_FONT_WEIGHT_NORMAL, 21.0)?,
            matrix: format(icons, DWRITE_FONT_WEIGHT_NORMAL, 14.0)?,
            badge: format(icons, DWRITE_FONT_WEIGHT_NORMAL, 8.0)?,
            tip,
            row,
            thumb_row,
        })
    }
}

impl Frame<'_> {
    fn count(&self) -> usize {
        self.items.len().saturating_sub(self.scroll).min(self.capacity)
    }

    /// Rounds a DIP coordinate to the nearest physical pixel, for crisp edges.
    fn snap(&self, dip: f32) -> f32 {
        let scale = self.dpi as f32 / 96.0;
        (dip * scale).round() / scale
    }

    fn snap_rect(&self, left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
        rect(self.snap(left), self.snap(top), self.snap(right), self.snap(bottom))
    }

    /// One physical pixel, in DIPs.
    fn hairline(&self) -> f32 {
        96.0 / self.dpi as f32
    }
}

impl Renderer {
    pub fn new() -> Result<Self> {
        {
            let shared = Shared::get()?;
            let formats = shared.formats(1.0)?;
            Ok(Self {
                shared,
                formats,
                format_scale: 1.0,
                target: None,
                shared_target: None,
                percent_width: None,
            })
        }
    }

    /// Measure once per font scale; values and radio names never affect geometry.
    pub fn percent_width(&mut self, scale: f32) -> Result<f32> {
        self.update_formats(scale)?;
        if let Some(width) = self.percent_width {
            return Ok(width);
        }
        let wide: Vec<u16> = "100%".encode_utf16().collect();
        let width = unsafe {
            let layout = self
                .shared
                .dw
                .CreateTextLayout(&wide, &self.formats.small, 10000.0, 1000.0)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            (metrics.widthIncludingTrailingWhitespace / scale).ceil()
        };
        self.percent_width = Some(width);
        Ok(width)
    }

    pub fn draw(&mut self, hwnd: HWND, frame: &Frame) -> Result<()> {
        self.update_formats(frame.layout_scale)?;
        self.paint(hwnd, frame.dpi, frame.palette, |target, formats| {
            background(target, frame.palette, frame.layout_scale);
            unsafe { draw(target, formats, frame) }.and_then(|()| draw_status(target, formats, frame))
        })
    }

    pub fn draw_on(&mut self, rt: &ID2D1HwndRenderTarget, frame: &Frame) -> Result<()> {
        self.update_formats(frame.layout_scale)?;
        if self.shared_target.as_ref().is_none_or(|t| t.rt != *rt) {
            self.shared_target = Some(Target {
                rt: rt.clone(),
                brush: unsafe { rt.CreateSolidColorBrush(&frame.palette.text, None)? },
                bitmaps: HashMap::new(),
                tray: HashMap::new(),
                size: D2D_SIZE_U::default(),
            });
        }
        let target = self.shared_target.as_mut().unwrap();
        unsafe { draw(target, &self.formats, frame) }.and_then(|()| draw_status(target, &self.formats, frame))
    }

    fn update_formats(&mut self, scale: f32) -> Result<()> {
        if self.format_scale != scale {
            self.formats = self.shared.formats(scale)?;
            self.format_scale = scale;
            self.percent_width = None;
        }
        Ok(())
    }

    pub fn draw_flyout(&mut self, hwnd: HWND, frame: &FlyoutFrame) -> Result<()> {
        self.paint(hwnd, frame.dpi, frame.palette, |target, _| draw_flyout(target, frame))
    }

    pub fn draw_tip(&mut self, hwnd: HWND, dpi: u32, palette: &Palette, tip: &str) -> Result<()> {
        self.paint(hwnd, dpi, palette, |target, formats| {
            background(target, palette, 1.0);
            let size = unsafe { target.rt.GetSize() };
            unsafe { target.brush.SetColor(&palette.text) };
            text(
                &target.rt,
                &target.brush,
                &formats.tip,
                tip,
                rect(TIP_PAD.0, TIP_PAD.1, size.width - TIP_PAD.0, size.height),
            );
            Ok(())
        })
    }

    /// A tooltip's window size in DIPs, wrapping past `max` DIPs of text.
    pub fn measure_tip(&self, tip: &str, max: f32) -> Result<(f32, f32)> {
        let wide: Vec<u16> = tip.encode_utf16().collect();
        unsafe {
            let layout = self.shared.dw.CreateTextLayout(&wide, &self.formats.tip, max, 1000.0)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            Ok((
                metrics.widthIncludingTrailingWhitespace.ceil() + 2.0 * TIP_PAD.0,
                metrics.height.ceil() + 2.0 * TIP_PAD.1,
            ))
        }
    }

    /// Paints the tile chrome beneath the popup's DWM thumbnails.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_windows(
        &mut self,
        hwnd: HWND,
        dpi: u32,
        palette: &Palette,
        rows: &[String],
        hover: Option<usize>,
        close_hover: Option<usize>,
        style: WindowRows<'_>,
        targets: &[isize],
        icon: Option<&Arc<IconPixels>>,
    ) -> Result<()> {
        self.paint(hwnd, dpi, palette, |target, formats| {
            background(target, palette, 1.0);
            let size = unsafe { target.rt.GetSize() };
            let previews = match style {
                WindowRows::Previews(p) => Some(p),
                WindowRows::Titles => None,
            };
            let foreground = unsafe { GetForegroundWindow() }.0 as isize;
            for (index, row) in rows.iter().enumerate() {
                let (mut line, highlight) = if let Some(p) = previews {
                    let [left, top, right, bottom] =
                        logic::thumbnail_rect(&p.widths[..targets.len()], index, dpi as f32 / 96.0);
                    (
                        rect(
                            left + logic::THUMB_TEXT_OFFSET,
                            top,
                            right - logic::THUMB_TITLE_H,
                            top + logic::THUMB_TITLE_H,
                        ),
                        rect(left, top, right, bottom),
                    )
                } else {
                    let top = logic::LIST_PAD.1 + index as f32 * logic::LIST_ROW;
                    let line = rect(
                        logic::LIST_PAD.0,
                        top,
                        size.width - logic::LIST_PAD.0,
                        top + logic::LIST_ROW,
                    );
                    (line, line)
                };
                if hover == Some(index) || (previews.is_some() && targets.get(index) == Some(&foreground)) {
                    let mut color = palette.row_selected;
                    if hover != Some(index) {
                        color.a *= logic::THUMB_ACTIVE_ALPHA;
                    }
                    unsafe {
                        target.brush.SetColor(&color);
                        let radius = if previews.is_some() {
                            TILE_RADIUS
                        } else {
                            logic::LIST_RADIUS
                        };
                        target
                            .rt
                            .FillRoundedRectangle(&rounded(highlight, radius), &target.brush);
                    }
                }
                if let Some(p) = previews {
                    if index < targets.len() {
                        if let Some(pixels) = icon {
                            let bitmap = app_bitmap(target, "window-list-icon", pixels)?;
                            let scale = dpi as f32 / 96.0;
                            let left = highlight.left + logic::THUMB_INSET;
                            let top = highlight.top + (logic::THUMB_TITLE_H - logic::THUMB_ICON) / 2.0;
                            unsafe {
                                target.rt.DrawBitmap(
                                    &bitmap,
                                    Some(&rect(left, top, left + logic::THUMB_ICON, top + logic::THUMB_ICON)),
                                    1.0,
                                    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                    None,
                                );
                            }
                            if p.fallback(index) {
                                // Never enlarge a small source bitmap, including at fractional DPI.
                                let icon_size = (logic::THUMB_FALLBACK_ICON * scale)
                                    .round()
                                    .min(pixels.width.min(pixels.height) as f32)
                                    / scale;
                                let [left, top, right, bottom] = logic::thumbnail_preview_rect(&p.widths, index, scale);
                                let x = (((left + right - icon_size) / 2.0) * scale).round() / scale;
                                let y = (((top + bottom - icon_size) / 2.0) * scale).round() / scale;
                                unsafe {
                                    target.rt.DrawBitmap(
                                        &bitmap,
                                        Some(&rect(x, y, x + icon_size, y + icon_size)),
                                        1.0,
                                        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                        None,
                                    );
                                }
                            }
                        }
                        if hover == Some(index) {
                            let [left, top, right, bottom] =
                                logic::thumbnail_close_rect(&p.widths, index, dpi as f32 / 96.0);
                            if close_hover == Some(index) {
                                let inset = logic::THUMB_CLOSE_INSET;
                                unsafe {
                                    target.brush.SetColor(&palette.row_selected);
                                    target.rt.FillRoundedRectangle(
                                        &rounded(
                                            rect(left + inset, top + inset, right - inset, bottom - inset),
                                            TILE_RADIUS,
                                        ),
                                        &target.brush,
                                    );
                                }
                            }
                            unsafe {
                                target.brush.SetColor(&palette.text);
                            }
                            let x = (left + right) / 2.0;
                            let y = (top + bottom) / 2.0;
                            let half = logic::THUMB_CLOSE_GLYPH;
                            unsafe {
                                target.rt.DrawLine(
                                    windows_numerics::Vector2 {
                                        X: x - half,
                                        Y: y - half,
                                    },
                                    windows_numerics::Vector2 {
                                        X: x + half,
                                        Y: y + half,
                                    },
                                    &target.brush,
                                    1.0,
                                    None,
                                );
                                target.rt.DrawLine(
                                    windows_numerics::Vector2 {
                                        X: x + half,
                                        Y: y - half,
                                    },
                                    windows_numerics::Vector2 {
                                        X: x - half,
                                        Y: y + half,
                                    },
                                    &target.brush,
                                    1.0,
                                    None,
                                );
                            }
                        }
                    } else {
                        // "+N more" lines up with the titles beside it.
                        line.left = highlight.left + logic::THUMB_MORE_TEXT_INSET;
                        line.right = highlight.right - logic::THUMB_INSET;
                    }
                }
                unsafe {
                    let color = if previews.is_some() && hover != Some(index) && targets.get(index) != Some(&foreground)
                    {
                        D2D1_COLOR_F {
                            a: palette.text.a * logic::THUMB_MUTED_ALPHA,
                            ..palette.text
                        }
                    } else {
                        palette.text
                    };
                    target.brush.SetColor(&color);
                }
                let wide: Vec<u16> = row.encode_utf16().collect();
                unsafe {
                    target.rt.DrawText(
                        &wide,
                        if previews.is_some() {
                            &formats.thumb_row
                        } else {
                            &formats.row
                        },
                        &line,
                        &target.brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
            }
            Ok(())
        })
    }

    /// The window list's window size in DIPs.
    pub fn measure_windows(&self, rows: &[String]) -> Result<(f32, f32)> {
        let mut width = 0.0f32;
        for row in rows {
            let wide: Vec<u16> = row.encode_utf16().collect();
            unsafe {
                let layout = self
                    .shared
                    .dw
                    .CreateTextLayout(&wide, &self.formats.row, logic::LIST_TEXT_MAX, 1000.0)?;
                let mut metrics = DWRITE_TEXT_METRICS::default();
                layout.GetMetrics(&mut metrics)?;
                width = width.max(metrics.widthIncludingTrailingWhitespace);
            }
        }
        Ok((
            width.ceil().min(logic::LIST_TEXT_MAX) + 2.0 * logic::LIST_PAD.0,
            rows.len() as f32 * logic::LIST_ROW + 2.0 * logic::LIST_PAD.1,
        ))
    }

    /// Draws the desktop pill: a dot per desktop, the current one long, then its name.
    pub fn draw_desktops(
        &mut self,
        hwnd: HWND,
        dpi: u32,
        palette: &Palette,
        (current, count): (usize, usize),
        name: &str,
    ) -> Result<()> {
        self.paint(hwnd, dpi, palette, |target, formats| {
            background(target, palette, 1.0);
            let size = unsafe { target.rt.GetSize() };
            let middle = size.height / 2.0;
            let mut x = DESKTOP_PAD;
            for index in 0..count {
                let (width, color) = if index == current {
                    (DESKTOP_DOT_CURRENT, palette.text)
                } else {
                    (
                        DESKTOP_DOT,
                        D2D1_COLOR_F {
                            a: 0.35,
                            ..palette.text
                        },
                    )
                };
                unsafe {
                    target.brush.SetColor(&color);
                    target.rt.FillRoundedRectangle(
                        &rounded(
                            rect(x, middle - DESKTOP_DOT / 2.0, x + width, middle + DESKTOP_DOT / 2.0),
                            DESKTOP_DOT / 2.0,
                        ),
                        &target.brush,
                    );
                }
                x += width + DESKTOP_GAP;
            }
            unsafe { target.brush.SetColor(&palette.text) };
            let left = x - DESKTOP_GAP + DESKTOP_LABEL_GAP;
            text(
                &target.rt,
                &target.brush,
                &formats.tip,
                name,
                rect(left, TIP_PAD.1, size.width, size.height),
            );
            Ok(())
        })
    }

    /// The desktop pill's window size in DIPs.
    pub fn measure_desktops(&self, count: usize, name: &str) -> Result<(f32, f32)> {
        let (label, height) = self.measure_tip(name, 1000.0)?;
        let dots = count as f32 * (DESKTOP_DOT + DESKTOP_GAP) - DESKTOP_GAP + DESKTOP_DOT_CURRENT - DESKTOP_DOT;
        let label = label - 2.0 * TIP_PAD.0;
        Ok((2.0 * DESKTOP_PAD + dots + DESKTOP_LABEL_GAP + label, height))
    }

    /// Sizes the target to the window, then draws with `f` between BeginDraw and EndDraw.
    fn paint(
        &mut self,
        hwnd: HWND,
        dpi: u32,
        palette: &Palette,
        f: impl FnOnce(&mut Target, &Formats) -> Result<()>,
    ) -> Result<()> {
        unsafe {
            let mut client = RECT::default();
            GetClientRect(hwnd, &mut client)?;
            let size = D2D_SIZE_U {
                width: client.right.max(1) as u32,
                height: client.bottom.max(1) as u32,
            };
            if self.target.is_none() {
                let rt = self.shared.factory.CreateHwndRenderTarget(
                    &D2D1_RENDER_TARGET_PROPERTIES {
                        r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                        pixelFormat: D2D1_PIXEL_FORMAT {
                            format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                        },
                        ..Default::default()
                    },
                    &D2D1_HWND_RENDER_TARGET_PROPERTIES {
                        hwnd,
                        pixelSize: size,
                        presentOptions: D2D1_PRESENT_OPTIONS_IMMEDIATELY,
                    },
                )?;
                rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                self.target = Some(Target {
                    brush: rt.CreateSolidColorBrush(&palette.text, None)?,
                    rt,
                    bitmaps: HashMap::new(),
                    tray: HashMap::new(),
                    size,
                });
            }
            let target = self.target.as_mut().unwrap();
            if target.size.width != size.width || target.size.height != size.height {
                target.rt.Resize(&size)?;
                target.size = size;
            }
            target.rt.SetDpi(dpi as f32, dpi as f32);
            target.rt.BeginDraw();
            let drawn = f(target, &self.formats);
            let ended = target.rt.EndDraw(None, None);
            let result = drawn.and(ended);
            if result.as_ref().is_err_and(|e| e.code() == D2DERR_RECREATE_TARGET) {
                self.target = None;
                return Ok(());
            }
            result
        }
    }
}

/// A tooltip's text inset, in DIPs.
const TIP_PAD: (f32, f32) = (8.0, 5.0);
/// The desktop pill's dots and spacing, in DIPs.
const DESKTOP_PAD: f32 = 10.0;
const DESKTOP_DOT: f32 = 6.0;
const DESKTOP_DOT_CURRENT: f32 = 16.0;
const DESKTOP_GAP: f32 = 5.0;
const DESKTOP_LABEL_GAP: f32 = 9.0;

/// Reuses an app bitmap until its pixel allocation or render target changes.
fn app_bitmap(target: &mut Target, key: &str, pixels: &Arc<IconPixels>) -> Result<ID2D1Bitmap> {
    if target.bitmaps.get(key).is_none_or(|(old, _)| !Arc::ptr_eq(old, pixels)) {
        let bitmap = unsafe {
            target.rt.CreateBitmap(
                D2D_SIZE_U {
                    width: pixels.width,
                    height: pixels.height,
                },
                Some(pixels.bgra.as_ptr().cast()),
                pixels.width * 4,
                &D2D1_BITMAP_PROPERTIES {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                },
            )
        }?;
        target.bitmaps.insert(key.to_string(), (pixels.clone(), bitmap));
    }
    Ok(target.bitmaps[key].1.clone())
}

fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    }
}
fn rounded(rect: D2D_RECT_F, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT {
        rect,
        radiusX: radius,
        radiusY: radius,
    }
}

/// The rounded highlight behind a hovered or active slot or part.
fn tile(target: &Target, frame: &Frame, left: f32, right: f32, color: &D2D1_COLOR_F) {
    unsafe {
        target.brush.SetColor(color);
        target.rt.FillRoundedRectangle(
            &rounded(
                frame.snap_rect(
                    left,
                    TILE_TOP * frame.layout_scale,
                    right,
                    TILE_BOTTOM * frame.layout_scale,
                ),
                TILE_RADIUS * frame.layout_scale,
            ),
            &target.brush,
        );
    }
}

/// DWM rounds the corners and draws the backdrop; this only tints it.
fn background(target: &Target, palette: &Palette, layout_scale: f32) {
    crate::theme::paint_background(&target.rt, &target.brush, palette, 8.0 * layout_scale);
}

/// Draws a notification icon centered on (`x`, `y`). Its pixels are made
/// for this DPI, so they map one to one onto the screen.
fn tray_icon(target: &mut Target, dpi: u32, shown: &Shown, x: f32, y: f32, opacity: f32, zoom: f32) -> Result<()> {
    let Some(pixels) = &shown.pixels else { return Ok(()) };
    let key = shown.icon.key();
    let scale = dpi as f32 / 96.0;
    let stale = target.tray.get(&key).is_none_or(|(old, _)| !Arc::ptr_eq(old, pixels));
    unsafe {
        if stale {
            let bitmap = target.rt.CreateBitmap(
                D2D_SIZE_U {
                    width: pixels.width,
                    height: pixels.height,
                },
                Some(pixels.bgra.as_ptr().cast()),
                pixels.width * 4,
                &D2D1_BITMAP_PROPERTIES {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                },
            )?;
            target.tray.insert(key, (pixels.clone(), bitmap));
        }
        let (width, height) = (
            pixels.width as f32 / scale * motion::zoom(opacity) * zoom,
            pixels.height as f32 / scale * motion::zoom(opacity) * zoom,
        );
        let left = ((x - width / 2.0) * scale).round() / scale;
        let top = ((y - height / 2.0) * scale).round() / scale;
        target.rt.DrawBitmap(
            &target.tray[&key].1,
            Some(&rect(left, top, left + width, top + height)),
            opacity,
            D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            None,
        );
    }
    Ok(())
}

fn draw_app_bitmap(
    target: &mut Target,
    key: &str,
    pixels: &Arc<IconPixels>,
    area: D2D_RECT_F,
    opacity: f32,
) -> Result<()> {
    let stale = target.bitmaps.get(key).is_none_or(|(old, _)| !Arc::ptr_eq(old, pixels));
    if stale {
        let bitmap = unsafe {
            target.rt.CreateBitmap(
                D2D_SIZE_U {
                    width: pixels.width,
                    height: pixels.height,
                },
                Some(pixels.bgra.as_ptr().cast()),
                pixels.width * 4,
                &D2D1_BITMAP_PROPERTIES {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                },
            )?
        };
        target.bitmaps.insert(key.to_owned(), (pixels.clone(), bitmap));
    }
    unsafe {
        target.rt.DrawBitmap(
            &target.bitmaps[key].1,
            Some(&area),
            opacity,
            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
            None,
        );
    }
    Ok(())
}

fn draw_flyout(target: &mut Target, frame: &FlyoutFrame) -> Result<()> {
    background(target, frame.palette, 1.0);
    let shown: Vec<_> = frame.hidden.iter().filter_map(|&index| frame.tray.get(index)).collect();
    target.tray.retain(|key, _| {
        shown.iter().any(|shown| shown.icon.key() == *key)
            || frame.tray_exits.iter().any(|exit| exit.shown.icon.key() == *key)
    });
    let scale = frame.dpi as f32 / 96.0;
    let snap = |dip: f32| (dip * scale).round() / scale;
    let cell = logic::FLYOUT_CELL;
    let zoom = motion::flyout_settle(frame.open);
    let (grid_width, grid_height) = logic::flyout_size(frame.hidden.len().max(1));
    let center = |x: f32, y: f32| {
        (
            grid_width / 2.0 + (x - grid_width / 2.0) * zoom,
            grid_height / 2.0 + (y - grid_height / 2.0) * zoom,
        )
    };
    let now = Instant::now();
    for (index, icon) in shown.iter().enumerate() {
        let key = icon.icon.key();
        let (left, top, opacity) = frame.tray_motion.get(&key).map_or_else(
            || {
                let (left, top) = logic::flyout_cell(index);
                (left, top, 1.0)
            },
            |motion| {
                let (left, opacity, _) = motion.x.value(now);
                let (top, _, _) = motion.y.value(now);
                (left, top, opacity)
            },
        );
        let (hl, ht) = center(left, top);
        let (hr, hb) = center(left + cell, top + cell);
        if frame.hover == Some(index) {
            unsafe {
                target.brush.SetColor(&frame.palette.row_selected);
                target.rt.FillRoundedRectangle(
                    &rounded(
                        rect(snap(hl + 2.0), snap(ht + 2.0), snap(hr - 2.0), snap(hb - 2.0)),
                        TILE_RADIUS,
                    ),
                    &target.brush,
                );
            }
        }
        let (ix, iy) = center(left + cell / 2.0, top + cell / 2.0);
        tray_icon(target, frame.dpi, icon, ix, iy, opacity, zoom)?;
    }
    for exit in frame.tray_exits {
        let (left, opacity, _) = exit.motion.x.value(now);
        let (top, _, _) = exit.motion.y.value(now);
        let (ix, iy) = center(left + cell / 2.0, top + cell / 2.0);
        tray_icon(target, frame.dpi, &exit.shown, ix, iy, opacity, zoom)?;
    }
    Ok(())
}

/// A one-pixel vertical rule at `x`, between the apps and the status.
fn separator(target: &Target, frame: &Frame, x: f32) {
    let x = frame.snap(x);
    unsafe {
        target.brush.SetColor(&frame.palette.divider);
        target.rt.FillRectangle(
            &frame.snap_rect(
                x,
                17.0 * frame.layout_scale,
                x + frame.hairline(),
                39.0 * frame.layout_scale,
            ),
            &target.brush,
        );
    }
}

unsafe fn draw(target: &mut Target, formats: &Formats, frame: &Frame) -> Result<()> {
    unsafe {
        let Frame {
            palette: p,
            items,
            icons,
            app_icon_size,
            scroll,
            ..
        } = frame;
        let running = frame.count();
        if frame.layout.apps.divider() {
            separator(
                target,
                frame,
                frame.layout.left(frame.layout.apps.pinned + 1, frame.layout_scale)
                    - logic::separator_width(frame.layout_scale) / 2.0,
            );
        }
        let foreground = GetForegroundWindow().0 as isize;
        let now = Instant::now();
        target.bitmaps.retain(|key, _| icons.contains_key(key));
        for index in usize::from(!frame.layout.launcher)..=running {
            let x = frame.layout.left(index, frame.layout_scale);
            let slot = logic::slot(frame.layout_scale);
            let item = index.checked_sub(1).and_then(|i| items.get(i + scroll));
            let (draw_x, opacity) = item.map_or((x, 1.0), |item| {
                let identity = item.app.id.to_lowercase();
                frame.app_motion.get(&identity).map_or((x, 1.0), |motion| {
                    let (position, opacity, _) = motion.value(now);
                    let absolute_index = (index - 1 + scroll) as f32;
                    (
                        x + (position - absolute_index) * logic::SLOT * frame.layout_scale,
                        opacity,
                    )
                })
            });
            let active = item.is_some_and(|item| item.windows.iter().any(|window| window.hwnd == foreground));
            if active {
                let mut active_color = p.tile;
                active_color.a *= opacity;
                tile(
                    target,
                    frame,
                    draw_x + 2.0 * frame.layout_scale,
                    draw_x + slot - 2.0 * frame.layout_scale,
                    &active_color,
                );
            }
            let hover_progress = frame.hover_levels.get(index).copied().unwrap_or(0.0);
            if hover_progress > 0.0 {
                let eased = hover_progress * hover_progress * (3.0 - 2.0 * hover_progress);
                let mut color = p.row_selected;
                color.a *= eased;
                tile(
                    target,
                    frame,
                    x + 2.0 * frame.layout_scale,
                    x + slot - 2.0 * frame.layout_scale,
                    &color,
                );
            }
            let progress = hover_progress;
            let lift = 2.0 * crate::ease::smoothstep(progress);
            let icon_size = *app_icon_size * motion::zoom(opacity);
            let icon_top = ICON_CENTER_Y * frame.layout_scale - icon_size / 2.0 - lift * frame.layout_scale;
            let icon_rect = frame.snap_rect(
                draw_x + (slot - icon_size) / 2.0,
                icon_top,
                draw_x + (slot + icon_size) / 2.0,
                icon_top + icon_size,
            );
            let Some(item) = item else {
                // A quiet search affordance leaves the accent to the running indicator.
                target.brush.SetColor(&p.subtext);
                text(&target.rt, &target.brush, &formats.search, "\u{E721}", icon_rect);
                continue;
            };
            let fallback = item
                .app
                .path
                .as_ref()
                .map(|path| format!("exe:{}", path.to_lowercase()));
            let icon = icons
                .get_key_value(&item.app.id)
                .or_else(|| fallback.as_ref().and_then(|key| icons.get_key_value(key)));
            if let Some((key, pixels)) = icon {
                draw_app_bitmap(target, key, pixels, icon_rect, opacity)?;
            } else {
                let mut tile_color = p.tile;
                tile_color.a *= opacity;
                target.brush.SetColor(&tile_color);
                target.rt.FillRoundedRectangle(&rounded(icon_rect, 6.0), &target.brush);
                let mut text_color = p.text;
                text_color.a *= opacity;
                target.brush.SetColor(&text_color);
                let initial = item.app.name.chars().next().unwrap_or('?').to_uppercase().to_string();
                text(&target.rt, &target.brush, &formats.letter, &initial, icon_rect);
            }
            if !item.windows.is_empty() {
                // A dot for running apps, a longer accent dash for the foreground one, and
                // a second dot when the app has more than one window.
                const GAP: f32 = 2.0;
                let marks: &[f32] = match (active, item.windows.len() > 1) {
                    (false, false) => &[3.0],
                    (false, true) => &[3.0, 3.0],
                    (true, false) => &[12.0],
                    (true, true) => &[12.0, 3.0],
                };
                let total = marks.iter().sum::<f32>() + GAP * (marks.len() - 1) as f32;
                let mut left = draw_x + slot / 2.0 - total / 2.0 * frame.layout_scale;
                let mut indicator = if active { p.accent } else { p.subtext };
                indicator.a *= opacity;
                target.brush.SetColor(&indicator);
                for &width in marks {
                    target.rt.FillRoundedRectangle(
                        &rounded(
                            frame.snap_rect(
                                left,
                                INDICATOR_TOP * frame.layout_scale,
                                left + width * frame.layout_scale,
                                (INDICATOR_TOP + 3.0) * frame.layout_scale,
                            ),
                            1.5 * frame.layout_scale,
                        ),
                        &target.brush,
                    );
                    left += (width + GAP) * frame.layout_scale;
                }
            }
        }
        for exit in frame.app_exits {
            let (position, opacity, _) = exit.motion.value(now);
            if opacity <= 0.0 || position - (*scroll as f32) < -1.0 || position - *scroll as f32 > running as f32 {
                continue;
            }
            let slot = logic::slot(frame.layout_scale);
            let x = logic::left_scaled(1, frame.layout_scale)
                + (position - *scroll as f32) * logic::SLOT * frame.layout_scale;
            let size = *app_icon_size * motion::zoom(opacity);
            let top = ICON_CENTER_Y * frame.layout_scale - size / 2.0;
            let rect = frame.snap_rect(x + (slot - size) / 2.0, top, x + (slot + size) / 2.0, top + size);
            let fallback = exit
                .item
                .app
                .path
                .as_ref()
                .map(|path| format!("exe:{}", path.to_lowercase()));
            if let Some((key, pixels)) = icons
                .get_key_value(&exit.item.app.id)
                .or_else(|| fallback.as_ref().and_then(|key| icons.get_key_value(key)))
            {
                draw_app_bitmap(target, key, pixels, rect, opacity)?;
            } else {
                let mut tile_color = p.tile;
                tile_color.a *= opacity;
                target.brush.SetColor(&tile_color);
                target.rt.FillRoundedRectangle(&rounded(rect, 6.0), &target.brush);
                let mut text_color = p.text;
                text_color.a *= opacity;
                target.brush.SetColor(&text_color);
                let initial = exit
                    .item
                    .app
                    .name
                    .chars()
                    .next()
                    .unwrap_or('?')
                    .to_uppercase()
                    .to_string();
                text(&target.rt, &target.brush, &formats.letter, &initial, rect);
            }
        }
        Ok(())
    }
}

fn text(
    rt: &ID2D1HwndRenderTarget,
    brush: &ID2D1SolidColorBrush,
    format: &IDWriteTextFormat,
    text: &str,
    area: D2D_RECT_F,
) {
    let text: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        rt.DrawText(
            &text,
            format,
            &area,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

/// Segoe Fluent Icons speaker: muted, silent, or one to three waves.
fn volume_glyph(percent: u32, muted: bool) -> &'static str {
    match (muted, percent) {
        (true, _) => "\u{E74F}",
        (_, 0) => "\u{E992}",
        (_, 1..=33) => "\u{E993}",
        (_, 34..=66) => "\u{E994}",
        _ => "\u{E995}",
    }
}

/// Segoe Fluent Icons battery in tenths, from Battery0 (U+EBA0) or BatteryCharging0 (U+EBAB).
fn battery_glyph(percent: u32, charging: bool) -> String {
    let first = if charging { 0xEBAB } else { 0xEBA0 };
    char::from_u32(first + (percent.min(100) + 5) / 10).map_or_else(String::new, String::from)
}

/// A separator, the status matrix and the two-line clock.
fn draw_status(target: &mut Target, formats: &Formats, frame: &Frame) -> Result<()> {
    let Frame {
        palette: p,
        status,
        hover_part,
        hover_part_level,
        parts,
        ..
    } = frame;
    target.tray.retain(|key, _| {
        frame.tray.iter().any(|shown| shown.icon.key() == *key)
            || frame.tray_exits.iter().any(|exit| exit.shown.icon.key() == *key)
    });
    let mut previous_right = None;
    for (_, left, width) in frame.layout.sections(frame.layout_scale) {
        if previous_right.is_some_and(|right| left - right > logic::OWN_INNER_GAP * frame.layout_scale + 0.01) {
            separator(target, frame, left - logic::separator_width(frame.layout_scale) / 2.0);
        }
        previous_right = Some(left + width);
    }
    for &part in parts.iter() {
        let Some(left) = frame.layout.part_left(part, frame.layout_scale) else {
            continue;
        };
        let right = left + frame.layout.part_width(part, frame.layout_scale);
        if *hover_part == Some(part) && *hover_part_level > 0.0 {
            let mut color = p.row_selected;
            let eased = *hover_part_level * *hover_part_level * (3.0 - 2.0 * *hover_part_level);
            color.a *= eased;
            tile(
                target,
                frame,
                left + 2.0 * frame.layout_scale,
                right - 2.0 * frame.layout_scale,
                &color,
            );
        }
        if part == Part::Chevron && frame.flyout_open {
            tile(
                target,
                frame,
                left + 2.0 * frame.layout_scale,
                right - 2.0 * frame.layout_scale,
                &p.row_selected,
            );
        }
        match part {
            Part::Chevron => {
                unsafe { target.brush.SetColor(&p.text) };
                // Up opens the flyout and down closes it, as on the taskbar.
                let glyph = if frame.flyout_open { "\u{E70D}" } else { "\u{E70E}" };
                let area = rect(
                    left,
                    TILE_TOP * frame.layout_scale,
                    right,
                    TILE_BOTTOM * frame.layout_scale,
                );
                text(&target.rt, &target.brush, &formats.chevron, glyph, area);
                continue;
            }
            Part::Tray(index) => {
                if let Some(shown) = frame.inline.get(index).and_then(|&i| frame.tray.get(i)) {
                    let middle = (TILE_TOP + TILE_BOTTOM) / 2.0 * frame.layout_scale;
                    let motion = frame
                        .tray_motion
                        .get(&shown.icon.key())
                        .and_then(|motion| motion.inline);
                    let (position, opacity) = motion.map_or((index as f32, 1.0), |motion| {
                        let (position, opacity, _) = motion.value(Instant::now());
                        (position, opacity)
                    });
                    tray_icon(
                        target,
                        frame.dpi,
                        shown,
                        left + frame.layout.part_width(part, frame.layout_scale) / 2.0
                            + (position - index as f32) * logic::TRAY_W * frame.layout_scale,
                        middle,
                        opacity,
                        1.0,
                    )?;
                }
                continue;
            }
            _ => {}
        }
        let (rt, brush) = (&target.rt, &target.brush);
        let upper = rect(left, UPPER.0 * frame.layout_scale, right, UPPER.1 * frame.layout_scale);
        let lower = rect(left, LOWER.0 * frame.layout_scale, right, LOWER.1 * frame.layout_scale);
        unsafe {
            match part {
                Part::Status | Part::Icon(_) => {
                    let radios = frame.radios;
                    let volume = status.volume.map_or("\u{E767}", |v| volume_glyph(v.percent, v.muted));
                    let battery = status
                        .battery
                        .map_or_else(|| battery_glyph(0, false), |b| battery_glyph(b.percent, b.charging));
                    let wifi = super::status::wifi_icon(radios.read, radios.wired, radios.wifi.as_ref());
                    let bluetooth = super::status::bluetooth_icon(radios.read, radios.bluetooth.as_ref());
                    let cells = [
                        (volume, status.volume.is_some(), false),
                        (
                            battery.as_str(),
                            status.battery.is_some(),
                            status.battery.is_some_and(|b| b.percent <= 20 && !b.charging),
                        ),
                        // Until the first reading, the radios look present rather than missing.
                        (wifi.glyph, true, false),
                        (bluetooth.glyph, true, false),
                    ];
                    let group = match part {
                        Part::Icon(item) => logic::STATUS_ITEMS.map(|candidate| candidate == item),
                        _ => frame.layout.status.group,
                    };
                    for (item, mut x, y, size) in logic::status_cells(group) {
                        let own = matches!(part, Part::Icon(_));
                        if own {
                            x = ((right - left) / frame.layout_scale - size) / 2.0;
                        }
                        let i = item as usize;
                        // Exactly the stable upper/lower geometry, formats and colours.
                        if own && i < 2 {
                            let percent = if i == 0 {
                                status.volume.map(|v| v.percent)
                            } else {
                                status.battery.map(|b| b.percent)
                            };
                            if let Some(percent) = percent {
                                brush.SetColor(if cells[i].2 { &RED } else { &p.text });
                                text(rt, brush, &formats.glyph, cells[i].0, upper);
                                brush.SetColor(&p.subtext);
                                text(rt, brush, &formats.small, &format!("{percent}%"), lower);
                            }
                            continue;
                        }
                        let (glyph, present, low) = cells[i];
                        let full = size > logic::STATUS_CELL;
                        let detail = size / logic::STATUS_CELL;
                        let scale = frame.layout_scale;
                        let mut color = if low { RED } else { p.text };
                        let radio = match i {
                            2 => Some(wifi),
                            3 => Some(bluetooth),
                            _ => None,
                        };
                        let off = radio.is_some_and(|r| r.crossed);
                        if let Some(radio) = radio {
                            color.a *= radio.opacity;
                        } else if !present {
                            color.a *= 0.3;
                        }
                        brush.SetColor(&color);
                        text(
                            rt,
                            brush,
                            if own {
                                &formats.glyph
                            } else if full {
                                &formats.status_icon
                            } else {
                                &formats.matrix
                            },
                            glyph,
                            rect(
                                left + x * scale,
                                y * scale,
                                left + (x + size) * scale,
                                (y + size) * scale,
                            ),
                        );
                        {
                            if off {
                                use windows_numerics::Vector2;
                                rt.DrawLine(
                                    Vector2 {
                                        X: left + (x + 4.0 * detail) * scale,
                                        Y: (y + 16.0 * detail) * scale,
                                    },
                                    Vector2 {
                                        X: left + (x + 16.0 * detail) * scale,
                                        Y: (y + 4.0 * detail) * scale,
                                    },
                                    brush,
                                    scale,
                                    None,
                                );
                            } else if i == 3 && bluetooth.badge {
                                text(
                                    rt,
                                    brush,
                                    &formats.badge,
                                    "\u{E73E}",
                                    rect(
                                        left + (x + 12.0 * detail) * scale,
                                        (y + 12.0 * detail) * scale,
                                        left + (x + 20.0 * detail) * scale,
                                        (y + 20.0 * detail) * scale,
                                    ),
                                );
                            }
                        }
                    }
                }
                Part::Clock => {
                    brush.SetColor(&p.text);
                    text(rt, brush, &formats.time, &status.time, upper);
                    brush.SetColor(&p.subtext);
                    text(rt, brush, &formats.small, &status.date, lower);
                }
                Part::Chevron | Part::Tray(_) => {}
            }
        }
    }
    let inline_base = frame
        .layout
        .part_left(logic::Part::Tray(0), frame.layout_scale)
        .unwrap_or_default();
    {
        let base = inline_base;
        for exit in frame.tray_exits.iter().filter(|exit| exit.inline_position.is_some()) {
            let from = exit.inline_position.unwrap_or_default();
            let (position, opacity, _) = exit.motion.inline.unwrap_or(exit.motion.order).value(Instant::now());
            tray_icon(
                target,
                frame.dpi,
                &exit.shown,
                base + (position - from) * logic::TRAY_W * frame.layout_scale
                    + logic::TRAY_W * frame.layout_scale / 2.0,
                (TILE_TOP + TILE_BOTTOM) / 2.0 * frame.layout_scale,
                opacity,
                1.0,
            )?;
        }
    }
    Ok(())
}

const RED: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 0.91,
    g: 0.30,
    b: 0.27,
    a: 1.0,
};

#[cfg(test)]
mod own_width_tests {
    use super::*;

    #[test]
    fn percentage_measurement_is_cached_and_fits_stable_slots() -> Result<()> {
        let mut renderer = Renderer::new()?;
        for scale in [0.75, 1.0, 1.25, 2.0] {
            let width = renderer.percent_width(scale)?;
            assert!(width > 17.0 && width + 4.0 <= 46.0);
            assert_eq!(renderer.percent_width(scale)?, width);
        }
        Ok(())
    }
}
