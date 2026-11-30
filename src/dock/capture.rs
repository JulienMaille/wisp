//! Live window previews through Windows.Graphics.Capture.
//!
//! DWM thumbnails are black for windows with `WS_EX_NOREDIRECTIONBITMAP`
//! (Chromium/Electron apps). WGC captures the composed output instead. WGC
//! uses free-threaded frame pools, managed by an MTA worker. Finished frames
//! are handed back to the dock thread without blocking its message loop.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow};
use windows::core::{Interface, Ref};

use crate::indexer::IconPixels;

enum Command {
    Start {
        hwnd: isize,
        popup: usize,
        width: u32,
        height: u32,
    },
    Shutdown,
}

struct Stream {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    token: i64,
    active: Arc<Mutex<bool>>,
}

/// A WGC worker plus the frames it has produced, read by the dock thread.
pub struct Capture {
    commands: Sender<Command>,
    latest: Arc<Mutex<HashMap<isize, Arc<IconPixels>>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Capture {
    pub fn new() -> Option<Self> {
        let (command_tx, command_rx) = channel::<Command>();
        let latest = Arc::new(Mutex::new(HashMap::new()));
        let frames = latest.clone();
        let thread = std::thread::Builder::new()
            .name("wisp-wgc".into())
            .spawn(move || worker(command_rx, frames))
            .ok()?;
        Some(Self {
            commands: command_tx,
            latest,
            thread: Some(thread),
        })
    }

    pub fn start(&mut self, hwnd: isize, popup: usize, width: u32, height: u32) {
        let _ = self.commands.send(Command::Start {
            hwnd,
            popup,
            width,
            height,
        });
    }

    pub fn frame(&self, hwnd: isize) -> Option<Arc<IconPixels>> {
        self.latest.lock().ok()?.get(&hwnd).cloned()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

fn worker(commands: Receiver<Command>, frames: Arc<Mutex<HashMap<isize, Arc<IconPixels>>>>) {
    if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
        return;
    }
    let _apartment = Apartment;
    let mut streams: HashMap<isize, Stream> = HashMap::new();
    let mut device = None;
    if unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            Default::default(),
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }
    .is_err()
    {
        return;
    }
    let Some(device) = device else { return };
    let context = match unsafe { device.GetImmediateContext() } {
        Ok(context) => context,
        Err(_) => {
            return;
        }
    };
    let context = Arc::new(Mutex::new(context));
    let dxgi: IDXGIDevice = match device.cast() {
        Ok(dxgi) => dxgi,
        Err(_) => {
            return;
        }
    };
    let d3d: IDirect3DDevice =
        match unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }.and_then(|value| value.cast()) {
            Ok(d3d) => d3d,
            Err(_) => {
                return;
            }
        };

    loop {
        match commands.recv_timeout(Duration::from_millis(16)) {
            Ok(Command::Start {
                hwnd,
                popup,
                width,
                height,
            }) => {
                if streams.contains_key(&hwnd) {
                    continue;
                }
                start_stream(
                    &mut streams,
                    &d3d,
                    &device,
                    &context,
                    &frames,
                    hwnd,
                    popup,
                    width,
                    height,
                );
            }
            Ok(Command::Shutdown) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        let stale: Vec<_> = streams
            .keys()
            .copied()
            .filter(|&hwnd| {
                let source = HWND(hwnd as _);
                !unsafe { IsWindow(Some(source)) }.as_bool() || unsafe { IsIconic(source) }.as_bool()
            })
            .collect();
        for hwnd in stale {
            stop_stream(&mut streams, hwnd);
            if let Ok(mut latest) = frames.lock() {
                latest.remove(&hwnd);
            }
        }
    }
    let keys: Vec<isize> = streams.keys().copied().collect();
    for hwnd in keys {
        stop_stream(&mut streams, hwnd);
    }
}

#[allow(clippy::too_many_arguments)]
fn start_stream(
    streams: &mut HashMap<isize, Stream>,
    d3d: &IDirect3DDevice,
    device: &ID3D11Device,
    context: &Arc<Mutex<ID3D11DeviceContext>>,
    frames: &Arc<Mutex<HashMap<isize, Arc<IconPixels>>>>,
    hwnd: isize,
    popup: usize,
    width: u32,
    height: u32,
) {
    let Ok(interop) = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>() else {
        return;
    };
    let item: GraphicsCaptureItem = match unsafe { interop.CreateForWindow(HWND(hwnd as _)) } {
        Ok(item) => item,
        Err(_) => return,
    };
    let full = match item.Size() {
        Ok(size) => size,
        Err(_) => return,
    };
    if full.Width <= 0 || full.Height <= 0 {
        return;
    }
    let pool = match Direct3D11CaptureFramePool::CreateFreeThreaded(
        d3d,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        full,
    ) {
        Ok(pool) => pool,
        Err(_) => return,
    };
    let device = device.clone();
    let context = context.clone();
    let sink = frames.clone();
    let clock = Mutex::new((std::time::Instant::now(), full));
    let staging = Mutex::new(None);
    let active = Arc::new(Mutex::new(true));
    let running = active.clone();
    let handler = TypedEventHandler::new(
        move |sender: Ref<Direct3D11CaptureFramePool>, _: Ref<windows::core::IInspectable>| {
            let Ok(running) = running.lock() else { return Ok(()) };
            if !*running {
                return Ok(());
            }
            let Some(pool) = (*sender).as_ref() else { return Ok(()) };
            let frame = match pool.TryGetNextFrame() {
                Ok(frame) => frame,
                Err(_) => {
                    return Ok(());
                }
            };
            struct CloseFrame(windows::Graphics::Capture::Direct3D11CaptureFrame);
            impl Drop for CloseFrame {
                fn drop(&mut self) {
                    let _ = self.0.Close();
                }
            }
            let frame = CloseFrame(frame);
            let now = std::time::Instant::now();
            let Ok(mut previous) = clock.lock() else { return Ok(()) };
            if now.duration_since(previous.0) < Duration::from_millis(80) {
                return Ok(());
            }
            previous.0 = now;
            let size = frame.0.ContentSize().ok();
            let resized = size.filter(|size| size.Width > 0 && size.Height > 0 && *size != previous.1);
            if let Some(size) = resized {
                previous.1 = size;
            }
            drop(previous);
            let Ok(mut staging) = staging.lock() else { return Ok(()) };
            let pixels = context
                .lock()
                .ok()
                .and_then(|context| copy_frame(&device, &context, &frame.0, &mut staging, width, height));
            if let Some(pixels) = pixels {
                if let Ok(mut latest) = sink.lock() {
                    latest.insert(hwnd, Arc::new(pixels));
                }
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::InvalidateRect(
                        Some(HWND(popup as *mut core::ffi::c_void)),
                        None,
                        false,
                    );
                }
            }
            drop(frame);
            if let Some(size) = resized
                && let Ok(capture_device) = device
                    .cast::<IDXGIDevice>()
                    .and_then(|dxgi| unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast::<IDirect3DDevice>() })
            {
                let _ = pool.Recreate(&capture_device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size);
            }
            Ok(())
        },
    );
    let token = match pool.FrameArrived(&handler) {
        Ok(token) => token,
        Err(_) => {
            let _ = pool.Close();
            return;
        }
    };
    let session = match pool.CreateCaptureSession(&item) {
        Ok(session) => session,
        Err(_) => {
            let _ = pool.RemoveFrameArrived(token);
            let _ = pool.Close();
            return;
        }
    };
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(false);
    if session.StartCapture().is_err() {
        let _ = session.Close();
        let _ = pool.RemoveFrameArrived(token);
        let _ = pool.Close();
        return;
    }
    streams.insert(
        hwnd,
        Stream {
            pool,
            session,
            token,
            active,
        },
    );
}

fn stop_stream(streams: &mut HashMap<isize, Stream>, hwnd: isize) {
    if let Some(stream) = streams.remove(&hwnd) {
        // Wait for the last callback before releasing the popup or frame storage.
        if let Ok(mut active) = stream.active.lock() {
            *active = false;
        }
        let _ = stream.session.Close();
        let _ = stream.pool.RemoveFrameArrived(stream.token);
        let _ = stream.pool.Close();
    }
}

/// Copies a WGC frame into CPU-readable BGRA pixels, downsampled to the tile.
fn copy_frame(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    frame: &windows::Graphics::Capture::Direct3D11CaptureFrame,
    staging: &mut Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    target_w: u32,
    target_h: u32,
) -> Option<IconPixels> {
    unsafe {
        let surface: windows::Graphics::DirectX::Direct3D11::IDirect3DSurface = frame.Surface().ok()?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast().ok()?;
        let texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D = access.GetInterface().ok()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        if desc.Width == 0 || desc.Height == 0 || target_w == 0 || target_h == 0 {
            return None;
        }
        let mut staging_desc = desc;
        staging_desc.Usage = D3D11_USAGE_STAGING;
        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        staging_desc.BindFlags = Default::default();
        staging_desc.MiscFlags = Default::default();
        let recreate = staging.as_ref().is_none_or(|texture| {
            let mut old = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut old);
            old.Width != desc.Width || old.Height != desc.Height || old.Format != desc.Format
        });
        if recreate {
            *staging = None;
            device.CreateTexture2D(&staging_desc, None, Some(staging)).ok()?;
        }
        let staging = staging.as_ref()?;
        context.CopyResource(staging, &texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).ok()?;
        let content = frame.ContentSize().ok();
        let sw = content.map_or(desc.Width, |s| (s.Width.max(1) as u32).min(desc.Width)) as usize;
        let sh = content.map_or(desc.Height, |s| (s.Height.max(1) as u32).min(desc.Height)) as usize;
        let (dw, dh) = (target_w as usize, target_h as usize);
        let mut bgra = vec![0u8; dw * dh * 4];
        for alpha in bgra.iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
        let (fit_w, fit_h) = super::logic::preview_fit(sw, sh, dw, dh);
        let (left, top) = ((dw - fit_w) / 2, (dh - fit_h) / 2);
        for y in 0..fit_h {
            let sy = (y * sh / fit_h).min(sh - 1);
            let src_row = (mapped.pData as *const u8).add(sy * mapped.RowPitch as usize);
            for x in 0..fit_w {
                let sx = (x * sw / fit_w).min(sw - 1);
                let src = src_row.add(sx * 4);
                let offset = ((y + top) * dw + x + left) * 4;
                let dst = &mut bgra[offset..offset + 4];
                std::ptr::copy_nonoverlapping(src, dst.as_mut_ptr(), 4);
                dst[3] = 255;
            }
        }
        context.Unmap(staging, 0);
        Some(IconPixels {
            width: target_w,
            height: target_h,
            bgra,
        })
    }
}
