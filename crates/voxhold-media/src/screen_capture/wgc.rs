//! Windows Graphics Capture (`GraphicsCaptureSession`) GPU frame source.
//!
//! Captures monitors and windows directly into `ID3D11Texture2D` surfaces on
//! the encoder's shared D3D11 device without any CPU pixel copy.

use std::{
    ffi::c_void,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use windows::{
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{
            Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
            GraphicsCaptureSession,
        },
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::{HWND, LPARAM, RECT, RPC_E_CHANGED_MODE},
        Graphics::{
            Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Texture2D},
            Dxgi::IDXGIDevice,
            Gdi::{
                EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
            },
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
            RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
        },
        UI::WindowsAndMessaging::IsWindow,
    },
    core::{BOOL, IInspectable, Interface},
};

use super::{
    CaptureFailure, MonitorIdentity, MonitorRect, ScreenSource, SourceKind, windows::wide_to_string,
};

/// One acquired WGC frame whose underlying pool slot is released immediately
/// on drop.
pub(crate) struct WgcFrame {
    pub(crate) texture: ID3D11Texture2D,
    /// Valid content extent inside `texture` (clamped to `1..=tex_desc.Width/Height`).
    /// When a captured window shrinks before `frame_pool.Recreate` settles, this
    /// is smaller than `texture` so the converter crops out uninitialized padding.
    pub(crate) content_size: (u32, u32),
    frame: Direct3D11CaptureFrame,
}

impl Drop for WgcFrame {
    fn drop(&mut self) {
        let _ = self.frame.Close();
    }
}

/// Live Windows Graphics Capture session producing GPU `ID3D11Texture2D` frames.
pub(crate) struct WgcCapture {
    item: GraphicsCaptureItem,
    winrt_device: IDirect3DDevice,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    closed: Arc<AtomicBool>,
    frame_ready: Arc<AtomicBool>,
    arrived_token: i64,
    closed_token: i64,
}

impl WgcCapture {
    pub(crate) fn start(source: &ScreenSource, d3d_device: &ID3D11Device) -> Result<Self, String> {
        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(
                |err| {
                    format!(
                        "Windows Graphics Capture недоступен на этой системе: 0x{:08x}",
                        err.code().0 as u32
                    )
                },
            )?;

        let item: GraphicsCaptureItem = match source.kind {
            SourceKind::Monitor => {
                let identity = source
                    .monitor
                    .as_ref()
                    .ok_or_else(|| "Идентификатор монитора для WGC не подтверждён.".to_string())?;
                let hmonitor = resolve_hmonitor(identity).map_err(str::to_string)?;
                unsafe { interop.CreateForMonitor(hmonitor) }.map_err(|err| {
                    format!(
                        "WGC CreateForMonitor не удался: 0x{:08x}",
                        err.code().0 as u32
                    )
                })?
            }
            SourceKind::Window => {
                let hwnd = HWND(source.id as *mut c_void);
                if hwnd.0.is_null() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
                    return Err("Выбранное окно больше не существует.".into());
                }
                unsafe { interop.CreateForWindow(hwnd) }.map_err(|err| {
                    format!(
                        "WGC CreateForWindow не удался: 0x{:08x}",
                        err.code().0 as u32
                    )
                })?
            }
        };

        let size = item.Size().map_err(|err| {
            format!(
                "WGC GraphicsCaptureItem::Size: 0x{:08x}",
                err.code().0 as u32
            )
        })?;
        if size.Width <= 0 || size.Height <= 0 {
            return Err("Выбранный источник имеет нулевой размер.".into());
        }

        let dxgi_device: IDXGIDevice = d3d_device
            .cast()
            .map_err(|err| format!("ID3D11Device -> IDXGIDevice: 0x{:08x}", err.code().0 as u32))?;
        let winrt_inspectable: IInspectable =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }.map_err(|err| {
                format!(
                    "CreateDirect3D11DeviceFromDXGIDevice: 0x{:08x}",
                    err.code().0 as u32
                )
            })?;
        let winrt_device: IDirect3DDevice = winrt_inspectable
            .cast()
            .map_err(|err| format!("IDirect3DDevice cast: 0x{:08x}", err.code().0 as u32))?;

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|err| {
            format!(
                "Direct3D11CaptureFramePool::CreateFreeThreaded: 0x{:08x}",
                err.code().0 as u32
            )
        })?;

        let closed = Arc::new(AtomicBool::new(false));
        let frame_ready = Arc::new(AtomicBool::new(false));
        let closed_flag = closed.clone();
        let ready_flag = frame_ready.clone();

        let arrived_token = frame_pool
            .FrameArrived(
                &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
                    ready_flag.store(true, Ordering::Release);
                    Ok(())
                }),
            )
            .map_err(|err| format!("WGC FrameArrived: 0x{:08x}", err.code().0 as u32))?;

        let closed_token = item
            .Closed(
                &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                    closed_flag.store(true, Ordering::Release);
                    Ok(())
                }),
            )
            .map_err(|err| format!("WGC Item::Closed: 0x{:08x}", err.code().0 as u32))?;

        let session = frame_pool.CreateCaptureSession(&item).map_err(|err| {
            let _ = frame_pool.RemoveFrameArrived(arrived_token);
            let _ = item.RemoveClosed(closed_token);
            format!("WGC CreateCaptureSession: 0x{:08x}", err.code().0 as u32)
        })?;

        let _ = session.SetIsCursorCaptureEnabled(true);
        // Disable yellow capture border on Windows 11 when supported; ignored on Win10.
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture().map_err(|err| {
            let _ = session.Close();
            let _ = frame_pool.RemoveFrameArrived(arrived_token);
            let _ = item.RemoveClosed(closed_token);
            let _ = frame_pool.Close();
            format!("WGC StartCapture: 0x{:08x}", err.code().0 as u32)
        })?;

        Ok(Self {
            item,
            winrt_device,
            frame_pool,
            session,
            pool_size: size,
            closed,
            frame_ready,
            arrived_token,
            closed_token,
        })
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Best-effort Win11 24H2+ (`IGraphicsCaptureSession5`) frame-rate cap so DWM
    /// does not composite 144-240 Hz capture frames for a 30/60 FPS stream.
    /// Ignored cleanly on older Windows builds where `IGraphicsCaptureSession5` is absent.
    pub(crate) fn set_min_update_interval(&self, interval: std::time::Duration) {
        let ticks = (interval.as_nanos() / 100).clamp(1, i64::MAX as u128) as i64;
        let _ = self
            .session
            .SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: ticks });
    }

    /// Take the newest queued WGC frame if any is ready, closing older queued
    /// frames immediately so the 2-slot capture pool never stalls.
    pub(crate) fn try_next_frame(&mut self) -> Result<Option<WgcFrame>, CaptureFailure> {
        if self.closed.load(Ordering::Acquire) {
            return Err(CaptureFailure::Permanent);
        }
        // Clear `frame_ready` BEFORE draining `TryGetNextFrame` so a concurrent
        // `FrameArrived` event is never overwritten by a trailing `store(false)`.
        self.frame_ready.store(false, Ordering::SeqCst);
        let mut newest: Option<Direct3D11CaptureFrame> = None;
        for _ in 0..8 {
            match self.frame_pool.TryGetNextFrame() {
                Ok(frame) => {
                    if let Some(prev) = newest.replace(frame) {
                        let _ = prev.Close();
                    }
                }
                Err(_) => break,
            }
        }
        let Some(frame) = newest else {
            return Ok(None);
        };
        let raw_content_size = frame.ContentSize().ok();
        if let Some(content_size) = raw_content_size
            && content_size.Width > 0
            && content_size.Height > 0
            && content_size != self.pool_size
        {
            self.pool_size = content_size;
            let _ = self.frame_pool.Recreate(
                &self.winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                content_size,
            );
        }
        let Ok(surface) = frame.Surface() else {
            let _ = frame.Close();
            return Err(CaptureFailure::Temporary);
        };
        let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>() else {
            let _ = frame.Close();
            return Err(CaptureFailure::Permanent);
        };
        let Ok(texture) = (unsafe { access.GetInterface::<ID3D11Texture2D>() }) else {
            let _ = frame.Close();
            return Err(CaptureFailure::Temporary);
        };
        let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut tex_desc) };
        if tex_desc.Width == 0 || tex_desc.Height == 0 {
            let _ = frame.Close();
            return Err(CaptureFailure::Temporary);
        }
        let content_size = match raw_content_size {
            Some(cs) if cs.Width > 0 && cs.Height > 0 => (
                (cs.Width as u32).clamp(1, tex_desc.Width),
                (cs.Height as u32).clamp(1, tex_desc.Height),
            ),
            _ => (tex_desc.Width, tex_desc.Height),
        };
        Ok(Some(WgcFrame {
            texture,
            content_size,
            frame,
        }))
    }
}

struct RoInitGuard {
    uninit: bool,
}

impl RoInitGuard {
    fn enter() -> Self {
        match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
            Ok(()) => Self { uninit: true },
            Err(err) if err.code() == RPC_E_CHANGED_MODE => Self { uninit: false },
            Err(_) => Self { uninit: false },
        }
    }
}

impl Drop for RoInitGuard {
    fn drop(&mut self) {
        if self.uninit {
            unsafe {
                RoUninitialize();
            }
        }
    }
}

/// Lightweight WGC / Win32 inspection for GPU quality-change preflight.
///
/// Validates the target monitor or window and reads its size without spawning
/// `libwebrtc::DesktopCapturer` or converting a desktop frame on the CPU.
/// Returns `Ok(None)` when WGC is unavailable on this host so callers can
/// fall back to `ScreenCapture::start`.
pub(crate) fn preflight_source(source: &ScreenSource) -> Result<Option<(u32, u32)>, String> {
    let _ro = RoInitGuard::enter();
    let Ok(interop) = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
    else {
        return Ok(None);
    };
    let item: GraphicsCaptureItem = match source.kind {
        SourceKind::Monitor => {
            let identity = source
                .monitor
                .as_ref()
                .ok_or_else(|| "Идентификатор монитора для WGC не подтверждён.".to_string())?;
            let hmonitor = resolve_hmonitor(identity).map_err(str::to_string)?;
            unsafe { interop.CreateForMonitor(hmonitor) }.map_err(|err| {
                format!(
                    "WGC CreateForMonitor не удался: 0x{:08x}",
                    err.code().0 as u32
                )
            })?
        }
        SourceKind::Window => {
            let hwnd = HWND(source.id as *mut c_void);
            if hwnd.0.is_null() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
                return Err("Выбранное окно больше не существует.".into());
            }
            unsafe { interop.CreateForWindow(hwnd) }.map_err(|err| {
                format!(
                    "WGC CreateForWindow не удался: 0x{:08x}",
                    err.code().0 as u32
                )
            })?
        }
    };
    let size = item.Size().map_err(|err| {
        format!(
            "WGC GraphicsCaptureItem::Size: 0x{:08x}",
            err.code().0 as u32
        )
    })?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err("Выбранный источник имеет нулевой размер.".into());
    }
    Ok(Some((size.Width as u32, size.Height as u32)))
}

impl Drop for WgcCapture {
    fn drop(&mut self) {
        let _ = self.frame_pool.RemoveFrameArrived(self.arrived_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

/// Resolve the live Win32 `HMONITOR` matching a confirmed [`MonitorIdentity`]
/// by device name and exact bounds/work rects so a topology change fails cleanly.
fn resolve_hmonitor(identity: &MonitorIdentity) -> Result<HMONITOR, &'static str> {
    struct State {
        target: String,
        matches: Vec<(HMONITOR, MonitorRect, MonitorRect)>,
    }

    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _dc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let state = unsafe { &mut *(lparam.0 as *mut State) };
        let mut info = MONITORINFOEXW {
            monitorInfo: MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        if unsafe {
            GetMonitorInfoW(
                monitor,
                &mut info as *mut MONITORINFOEXW as *mut MONITORINFO,
            )
            .as_bool()
        } {
            let device = wide_to_string(&info.szDevice);
            if device == state.target {
                let r = info.monitorInfo.rcMonitor;
                let w = info.monitorInfo.rcWork;
                state.matches.push((
                    monitor,
                    MonitorRect::new(
                        r.left,
                        r.top,
                        (r.right - r.left).max(0) as u32,
                        (r.bottom - r.top).max(0) as u32,
                    ),
                    MonitorRect::new(
                        w.left,
                        w.top,
                        (w.right - w.left).max(0) as u32,
                        (w.bottom - w.top).max(0) as u32,
                    ),
                ));
            }
        }
        BOOL(1)
    }

    let mut state = State {
        target: identity.device.clone(),
        matches: Vec::new(),
    };
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut state as *mut _ as isize),
        );
    }
    if state.matches.is_empty() {
        return Err("Выбранный монитор больше не подключён.");
    }
    if state.matches.len() > 1 {
        return Err("Несколько мониторов совпали с выбранным идентификатором.");
    }
    let (hmonitor, bounds, work) = state.matches[0];
    if bounds != identity.bounds || work != identity.work {
        return Err("Расположение или разрешение монитора изменилось.");
    }
    Ok(hmonitor)
}
