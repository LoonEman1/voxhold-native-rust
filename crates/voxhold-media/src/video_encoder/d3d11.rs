//! Windows D3D11 shared device, DXGI Device Manager, and GPU Video Processor
//! pipeline for zero-copy screen capture -> BGRA-to-NV12 conversion/scaling.

use std::mem::ManuallyDrop;

use windows::{
    Win32::{
        Foundation::{E_FAIL, RECT},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1},
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV,
                D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
                D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
                D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
                D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
                D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice,
                ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
                ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
                ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
                ID3D11VideoProcessorOutputView,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1,
            },
        },
        Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager},
    },
    core::{Interface, Result as WinResult},
};

use super::AdapterLuid;
use crate::screen_capture::{MAX_PREVIEW_BYTES, PreviewFrame};

/// Ring buffer size for output NV12 textures shared with the async hardware MFT.
const NV12_POOL_SLOTS: usize = 8;

/// Shared D3D11 device + Media Foundation DXGI device manager bound to one DXGI adapter.
pub(crate) struct D3d11Context {
    pub(crate) device: ID3D11Device,
    pub(crate) context: ID3D11DeviceContext,
    pub(crate) manager: IMFDXGIDeviceManager,
    pub(crate) _reset_token: u32,
}

impl D3d11Context {
    /// Open a multithread-protected D3D11 device on the exact adapter matching
    /// `adapter_luid` and bind it to a fresh `IMFDXGIDeviceManager`.
    pub(crate) fn open(adapter_luid: AdapterLuid) -> Result<Self, String> {
        let adapter = unsafe { find_adapter(adapter_luid) }.map_err(|err| {
            format!(
                "DXGI не нашёл адаптер {adapter_luid}: 0x{:08x}",
                err.code().0 as u32
            )
        })?;
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;

        let primary_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        let created = unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                primary_flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if created.is_err() {
            device = None;
            context = None;
            unsafe {
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            }
            .map_err(|err| format!("D3D11CreateDevice: 0x{:08x}", err.code().0 as u32))?;
        }

        let device = device.ok_or_else(|| "D3D11CreateDevice не вернул устройство.".to_string())?;
        let context = context.ok_or_else(|| "D3D11CreateDevice не вернул контекст.".to_string())?;

        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        // Verify video device capability up front so unsupported drivers fail
        // cleanly before starting capture.
        let _video: ID3D11VideoDevice = device
            .cast()
            .map_err(|_| "Драйвер D3D11 не поддерживает ID3D11VideoDevice.".to_string())?;

        let mut reset_token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager) }
            .map_err(|err| format!("MFCreateDXGIDeviceManager: 0x{:08x}", err.code().0 as u32))?;
        let manager =
            manager.ok_or_else(|| "MFCreateDXGIDeviceManager не вернул менеджер.".to_string())?;
        unsafe { manager.ResetDevice(&device, reset_token) }.map_err(|err| {
            format!(
                "IMFDXGIDeviceManager::ResetDevice: 0x{:08x}",
                err.code().0 as u32
            )
        })?;

        Ok(Self {
            device,
            context,
            manager,
            _reset_token: reset_token,
        })
    }
}

unsafe fn find_adapter(target: AdapterLuid) -> WinResult<IDXGIAdapter1> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }?;
    for index in 0..64u32 {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        let luid = AdapterLuid::new(desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart as u32);
        if luid == target {
            return Ok(adapter);
        }
    }
    Err(windows::core::Error::from_hresult(E_FAIL))
}

struct Nv12Slot {
    texture: ID3D11Texture2D,
    output_view: Option<ID3D11VideoProcessorOutputView>,
    baseline_refs: u32,
}

impl Nv12Slot {
    fn is_free(&self) -> bool {
        com_refcount(&self.texture) <= self.baseline_refs
    }
}

/// Measure the live COM reference count of a COM interface without changing it.
fn com_refcount<T: Interface>(obj: &T) -> u32 {
    unsafe {
        let unknown: &windows::core::IUnknown = std::mem::transmute(obj);
        let raw = unknown.as_raw();
        if raw.is_null() {
            return 0;
        }
        let added = ((*(*(raw as *const *const windows::core::IUnknown_Vtbl))).AddRef)(raw);
        let remaining = ((*(*(raw as *const *const windows::core::IUnknown_Vtbl))).Release)(raw);
        let _ = added;
        remaining
    }
}

struct PreviewPipeline {
    width: u32,
    height: u32,
    rt: ID3D11Texture2D,
    staging: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    last_src: (u32, u32),
    cached_input_view: Option<(usize, ID3D11VideoProcessorInputView)>,
}

/// GPU-only BGRA->NV12 scaling and color conversion using `ID3D11VideoProcessor`.
pub(crate) struct D3d11VideoConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    dst_width: u32,
    dst_height: u32,
    fps: u32,
    src_size: (u32, u32),
    enumerator: Option<ID3D11VideoProcessorEnumerator>,
    processor: Option<ID3D11VideoProcessor>,
    nv12_pool: Vec<Nv12Slot>,
    next_slot: usize,
    last_bgra: Option<ID3D11Texture2D>,
    last_bgra_size: (u32, u32),
    cached_input_view: Option<(usize, ID3D11VideoProcessorInputView)>,
    preview: Option<PreviewPipeline>,
}

impl D3d11VideoConverter {
    pub(crate) fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        dst_width: u32,
        dst_height: u32,
        fps: u32,
    ) -> Result<Self, String> {
        let video_device: ID3D11VideoDevice = device
            .cast()
            .map_err(|_| "Устройство D3D11 не поддерживает ID3D11VideoDevice.".to_string())?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .map_err(|_| "Контекст D3D11 не поддерживает ID3D11VideoContext.".to_string())?;

        let mut nv12_pool = Vec::with_capacity(NV12_POOL_SLOTS);
        for _ in 0..NV12_POOL_SLOTS {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: dst_width,
                Height: dst_height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
                .map_err(|err| format!("CreateTexture2D(NV12): 0x{:08x}", err.code().0 as u32))?;
            let texture =
                texture.ok_or_else(|| "CreateTexture2D(NV12) не вернул текстуру.".to_string())?;
            nv12_pool.push(Nv12Slot {
                texture,
                output_view: None,
                baseline_refs: 0,
            });
        }

        let mut converter = Self {
            device: device.clone(),
            context: context.clone(),
            video_device,
            video_context,
            dst_width,
            dst_height,
            fps: fps.max(1),
            src_size: (0, 0),
            enumerator: None,
            processor: None,
            nv12_pool,
            next_slot: 0,
            last_bgra: None,
            last_bgra_size: (0, 0),
            cached_input_view: None,
            preview: None,
        };
        // Pre-validate VideoProcessorEnumerator + OutputView creation on nominal
        // target size so any driver limitation is caught before stream.start.
        converter.ensure_processor(dst_width, dst_height)?;
        Ok(converter)
    }

    pub(crate) fn last_bgra_texture(&self) -> Option<&ID3D11Texture2D> {
        self.last_bgra.as_ref()
    }

    pub(crate) fn has_in_flight_slots(&self) -> bool {
        self.nv12_pool.iter().any(|slot| !slot.is_free())
    }

    /// Copy the captured WGC surface to a GPU-resident `DEFAULT` BGRA texture
    /// (`CopyResource`, zero CPU copy). Ensures static keepalive and
    /// `CreateVideoProcessorInputView` always work reliably.
    pub(crate) fn update_last_bgra(&mut self, src: &ID3D11Texture2D) -> Result<(), String> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut src_desc) };
        if src_desc.Width == 0 || src_desc.Height == 0 {
            return Err("Получен пустой кадр WGC (0x0).".into());
        }
        if self.last_bgra_size != (src_desc.Width, src_desc.Height) || self.last_bgra.is_none() {
            // Clear cached views and drop old texture before creating the replacement so
            // heap/COM pointer reuse cannot alias a stale `ID3D11VideoProcessorInputView`.
            self.cached_input_view = None;
            if let Some(p) = self.preview.as_mut() {
                p.cached_input_view = None;
            }
            self.last_bgra = None;
            let cache_desc = D3D11_TEXTURE2D_DESC {
                Width: src_desc.Width,
                Height: src_desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: src_desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&cache_desc, None, Some(&mut tex))
            }
            .map_err(|err| format!("CreateTexture2D(cache): 0x{:08x}", err.code().0 as u32))?;
            self.last_bgra = tex;
            self.last_bgra_size = (src_desc.Width, src_desc.Height);
        }
        if let Some(dst) = self.last_bgra.as_ref() {
            let dst_res: ID3D11Resource = dst.cast().map_err(|e| format!("{e:?}"))?;
            let src_res: ID3D11Resource = src.cast().map_err(|e| format!("{e:?}"))?;
            unsafe {
                self.context.CopyResource(&dst_res, &src_res);
            }
        }
        Ok(())
    }

    /// Convert `src` (GPU BGRA texture) directly to an NV12 `ID3D11Texture2D`
    /// from the recycled ring pool, scaling with aspect preservation on GPU.
    /// Returns `Ok(None)` when every pool slot is still held by the encoder.
    pub(crate) fn convert_bgra_to_nv12(
        &mut self,
        src: &ID3D11Texture2D,
    ) -> Result<Option<ID3D11Texture2D>, String> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut src_desc) };
        let (src_w, src_h) = (src_desc.Width, src_desc.Height);
        if src_w == 0 || src_h == 0 {
            return Ok(None);
        }
        self.ensure_processor(src_w, src_h)?;

        let mut picked = None;
        for offset in 0..self.nv12_pool.len() {
            let idx = (self.next_slot + offset) % self.nv12_pool.len();
            if self.nv12_pool[idx].is_free() {
                picked = Some(idx);
                break;
            }
        }
        let Some(slot_idx) = picked else {
            return Ok(None);
        };
        self.next_slot = (slot_idx + 1) % self.nv12_pool.len();

        let enumerator = self
            .enumerator
            .as_ref()
            .ok_or_else(|| "VideoProcessorEnumerator отсутствует.".to_string())?;
        let processor = self
            .processor
            .as_ref()
            .ok_or_else(|| "VideoProcessor отсутствует.".to_string())?;

        let src_key = src.as_raw() as usize;
        let input_view = if let Some((cached_key, cached_view)) = self.cached_input_view.as_ref()
            && *cached_key == src_key
        {
            cached_view.clone()
        } else {
            let src_res: ID3D11Resource = src.cast().map_err(|e| format!("{e:?}"))?;
            let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
            unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    &src_res,
                    enumerator,
                    &input_desc,
                    Some(&mut input_view),
                )
            }
            .map_err(|err| {
                format!(
                    "CreateVideoProcessorInputView: 0x{:08x}",
                    err.code().0 as u32
                )
            })?;
            let view = input_view
                .ok_or_else(|| "CreateVideoProcessorInputView не вернул view.".to_string())?;
            self.cached_input_view = Some((src_key, view.clone()));
            view
        };

        let output_view = self.nv12_pool[slot_idx]
            .output_view
            .as_ref()
            .ok_or_else(|| "NV12 OutputView отсутствует.".to_string())?;

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        };
        let blt_result = unsafe {
            self.video_context.VideoProcessorBlt(
                processor,
                output_view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        unsafe {
            ManuallyDrop::drop(&mut stream.pInputSurface);
        }
        blt_result.map_err(|err| format!("VideoProcessorBlt: 0x{:08x}", err.code().0 as u32))?;
        unsafe {
            self.context.Flush();
        }
        Ok(Some(self.nv12_pool[slot_idx].texture.clone()))
    }

    /// Capture a small CPU preview only when the local on-air card actually
    /// requests one. Scales down on the GPU first so only a small thumbnail
    /// (`<= max_width`) is ever staged back to CPU memory.
    pub(crate) fn capture_preview(
        &mut self,
        src: &ID3D11Texture2D,
        max_width: u32,
    ) -> Option<PreviewFrame> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut src_desc) };
        let (pw, ph) = preview_dimensions(src_desc.Width, src_desc.Height, max_width)?;

        if self.preview.as_ref().is_none_or(|p| {
            p.width != pw || p.height != ph || p.last_src != (src_desc.Width, src_desc.Height)
        }) {
            self.preview = self
                .create_preview_pipeline(src_desc.Width, src_desc.Height, pw, ph)
                .ok();
        }
        let pipe = self.preview.as_mut()?;
        let src_key = src.as_raw() as usize;
        let input_view = if let Some((cached_key, cached_view)) = pipe.cached_input_view.as_ref()
            && *cached_key == src_key
        {
            cached_view.clone()
        } else {
            let src_res: ID3D11Resource = src.cast().ok()?;
            let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
            unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    &src_res,
                    &pipe.enumerator,
                    &input_desc,
                    Some(&mut input_view),
                )
            }
            .ok()?;
            let view = input_view?;
            pipe.cached_input_view = Some((src_key, view.clone()));
            view
        };

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        };
        let blt = unsafe {
            self.video_context.VideoProcessorBlt(
                &pipe.processor,
                &pipe.output_view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        unsafe {
            ManuallyDrop::drop(&mut stream.pInputSurface);
        }
        blt.ok()?;

        let staging_res: ID3D11Resource = pipe.staging.cast().ok()?;
        let rt_res: ID3D11Resource = pipe.rt.cast().ok()?;
        unsafe {
            self.context.CopyResource(&staging_res, &rt_res);
        }

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(&staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .ok()?;
        let row_bytes = (pw as usize) * 4;
        let total = row_bytes.saturating_mul(ph as usize);
        let mut bgra = Vec::with_capacity(total);
        if !mapped.pData.is_null() && mapped.RowPitch >= row_bytes as u32 {
            let base = mapped.pData as *const u8;
            for y in 0..ph as usize {
                let row_ptr = unsafe { base.add(y * mapped.RowPitch as usize) };
                let slice = unsafe { std::slice::from_raw_parts(row_ptr, row_bytes) };
                bgra.extend_from_slice(slice);
            }
        }
        unsafe {
            self.context.Unmap(&staging_res, 0);
        }
        if bgra.len() != total || total > MAX_PREVIEW_BYTES {
            return None;
        }
        Some(PreviewFrame {
            width: pw,
            height: ph,
            bgra,
        })
    }

    fn ensure_processor(&mut self, src_w: u32, src_h: u32) -> Result<(), String> {
        if self.src_size == (src_w, src_h) && self.enumerator.is_some() && self.processor.is_some()
        {
            return Ok(());
        }
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: self.fps,
                Denominator: 1,
            },
            InputWidth: src_w,
            InputHeight: src_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: self.fps,
                Denominator: 1,
            },
            OutputWidth: self.dst_width,
            OutputHeight: self.dst_height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = unsafe {
            self.video_device
                .CreateVideoProcessorEnumerator(&content_desc)
        }
        .map_err(|err| {
            format!(
                "CreateVideoProcessorEnumerator: 0x{:08x}",
                err.code().0 as u32
            )
        })?;
        let processor = unsafe { self.video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|err| format!("CreateVideoProcessor: 0x{:08x}", err.code().0 as u32))?;

        let src_rect = RECT {
            left: 0,
            top: 0,
            right: src_w as i32,
            bottom: src_h as i32,
        };
        let (dl, dt, dr, db) = letterbox_rect(src_w, src_h, self.dst_width, self.dst_height);
        let dst_rect = RECT {
            left: dl,
            top: dt,
            right: dr,
            bottom: db,
        };
        let target_rect = RECT {
            left: 0,
            top: 0,
            right: self.dst_width as i32,
            bottom: self.dst_height as i32,
        };
        let bg = D3D11_VIDEO_COLOR {
            Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA {
                    R: 0.0,
                    G: 0.0,
                    B: 0.0,
                    A: 1.0,
                },
            },
        };
        // BT.709 sRGB full-range input -> BT.709 studio-range NV12 output.
        let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: (1 << 2) | (2 << 5),
        };
        let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: (1 << 2) | (1 << 5),
        };
        unsafe {
            self.video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            self.video_context
                .VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
            self.video_context
                .VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            self.video_context
                .VideoProcessorSetOutputBackgroundColor(&processor, false, &bg);
            self.video_context.VideoProcessorSetStreamSourceRect(
                &processor,
                0,
                true,
                Some(&src_rect),
            );
            self.video_context.VideoProcessorSetStreamDestRect(
                &processor,
                0,
                true,
                Some(&dst_rect),
            );
            self.video_context.VideoProcessorSetOutputTargetRect(
                &processor,
                true,
                Some(&target_rect),
            );
        }

        // Recreate NV12 output views against the new enumerator and record the
        // idle COM reference baseline of each texture before MF samples hold it.
        for slot in &mut self.nv12_pool {
            slot.output_view = None;
        }
        let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        for slot in &mut self.nv12_pool {
            let res: ID3D11Resource = slot.texture.cast().map_err(|e| format!("{e:?}"))?;
            let mut ov: Option<ID3D11VideoProcessorOutputView> = None;
            unsafe {
                self.video_device.CreateVideoProcessorOutputView(
                    &res,
                    &enumerator,
                    &ov_desc,
                    Some(&mut ov),
                )
            }
            .map_err(|err| {
                format!(
                    "CreateVideoProcessorOutputView(NV12): 0x{:08x}",
                    err.code().0 as u32
                )
            })?;
            slot.output_view = ov;
            // Measure baseline refcount strictly once (before any texture is
            // ever handed to the async MFT). Overwriting it during a dynamic
            // window resize would treat an in-flight MFT reference as idle.
            if slot.baseline_refs == 0 {
                slot.baseline_refs = com_refcount(&slot.texture);
            }
        }

        self.cached_input_view = None;
        self.enumerator = Some(enumerator);
        self.processor = Some(processor);
        self.src_size = (src_w, src_h);
        Ok(())
    }

    fn create_preview_pipeline(
        &self,
        src_w: u32,
        src_h: u32,
        pw: u32,
        ph: u32,
    ) -> WinResult<PreviewPipeline> {
        let rt_desc = D3D11_TEXTURE2D_DESC {
            Width: pw,
            Height: ph,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut rt: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&rt_desc, None, Some(&mut rt)) }?;
        let rt = rt.ok_or_else(|| windows::core::Error::from_hresult(E_FAIL))?;

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..rt_desc
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
        }?;
        let staging = staging.ok_or_else(|| windows::core::Error::from_hresult(E_FAIL))?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: self.fps,
                Denominator: 1,
            },
            InputWidth: src_w,
            InputHeight: src_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: self.fps,
                Denominator: 1,
            },
            OutputWidth: pw,
            OutputHeight: ph,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = unsafe {
            self.video_device
                .CreateVideoProcessorEnumerator(&content_desc)
        }?;
        let processor = unsafe { self.video_device.CreateVideoProcessor(&enumerator, 0) }?;
        let src_rect = RECT {
            left: 0,
            top: 0,
            right: src_w as i32,
            bottom: src_h as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: pw as i32,
            bottom: ph as i32,
        };
        unsafe {
            self.video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            self.video_context.VideoProcessorSetStreamSourceRect(
                &processor,
                0,
                true,
                Some(&src_rect),
            );
            self.video_context.VideoProcessorSetStreamDestRect(
                &processor,
                0,
                true,
                Some(&dst_rect),
            );
            self.video_context
                .VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
        }

        let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let rt_res: ID3D11Resource = rt.cast()?;
        let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe {
            self.video_device.CreateVideoProcessorOutputView(
                &rt_res,
                &enumerator,
                &ov_desc,
                Some(&mut output_view),
            )
        }?;
        let output_view = output_view.ok_or_else(|| windows::core::Error::from_hresult(E_FAIL))?;

        Ok(PreviewPipeline {
            width: pw,
            height: ph,
            rt,
            staging,
            output_view,
            enumerator,
            processor,
            last_src: (src_w, src_h),
            cached_input_view: None,
        })
    }
}

/// Compute centered aspect-preserving letterbox destination rectangle inside
/// `(dst_w, dst_h)` with even chroma alignment where possible.
pub(crate) fn letterbox_rect(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> (i32, i32, i32, i32) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return (0, 0, dst_w as i32, dst_h as i32);
    }
    let sw = u64::from(src_w);
    let sh = u64::from(src_h);
    let dw = u64::from(dst_w);
    let dh = u64::from(dst_h);
    let (fit_w, fit_h) = if sw * dh >= dw * sh {
        let mut h = ((dw * sh) / sw).max(1) as u32;
        if dst_h >= 2 && h < dst_h {
            h = (h & !1).max(2);
        }
        (dst_w, h.min(dst_h))
    } else {
        let mut w = ((dh * sw) / sh).max(1) as u32;
        if dst_w >= 2 && w < dst_w {
            w = (w & !1).max(2);
        }
        (w.min(dst_w), dst_h)
    };
    let left = ((dst_w - fit_w) / 2) & !1;
    let top = ((dst_h - fit_h) / 2) & !1;
    (
        left as i32,
        top as i32,
        (left + fit_w) as i32,
        (top + fit_h) as i32,
    )
}

/// Bounded preview dimensions matching aspect ratio and `MAX_PREVIEW_BYTES`.
pub(crate) fn preview_dimensions(src_w: u32, src_h: u32, max_w: u32) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 || max_w == 0 {
        return None;
    }
    let pw = src_w.min(max_w).max(1);
    let ph = ((u64::from(src_h) * u64::from(pw)) / u64::from(src_w)).max(1) as u32;
    let bytes = usize::try_from(pw).ok().and_then(|w| {
        usize::try_from(ph)
            .ok()
            .and_then(|h| w.checked_mul(h)?.checked_mul(4))
    })?;
    (bytes <= MAX_PREVIEW_BYTES).then_some((pw, ph))
}

/// True when a D3D11/DXGI error string carries `DXGI_ERROR_DEVICE_REMOVED` or
/// `DXGI_ERROR_DEVICE_RESET`.
pub(crate) fn is_device_lost_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("0x887a0005") || lower.contains("0x887a0007")
}

#[cfg(test)]
mod tests {
    use super::{is_device_lost_error, letterbox_rect, preview_dimensions};
    use crate::screen_capture::{MAX_PREVIEW_BYTES, MAX_PREVIEW_WIDTH};

    #[test]
    fn letterbox_preserves_aspect_ratio_and_bounds() {
        assert_eq!(letterbox_rect(1920, 1080, 1920, 1080), (0, 0, 1920, 1080));
        // 21:9 (2560x1080) inside 16:9 (1920x1080) -> height scaled to ~810, centered vertically.
        let (l, t, r, b) = letterbox_rect(2560, 1080, 1920, 1080);
        assert_eq!(l, 0);
        assert_eq!(r, 1920);
        assert!(t > 100 && b < 1000 && (r - l) > (b - t));
        // Portrait 1080x1920 inside 1920x1080 -> width scaled and centered horizontally.
        let (l, t, r, b) = letterbox_rect(1080, 1920, 1920, 1080);
        assert_eq!(t, 0);
        assert_eq!(b, 1080);
        assert!(l > 600 && r < 1350 && (r - l) < 700);
    }

    #[test]
    fn preview_dimensions_stay_bounded() {
        assert_eq!(preview_dimensions(0, 1080, MAX_PREVIEW_WIDTH), None);
        assert_eq!(
            preview_dimensions(1920, 1080, MAX_PREVIEW_WIDTH),
            Some((640, 360))
        );
        let (w, h) = preview_dimensions(3840, 2160, MAX_PREVIEW_WIDTH).unwrap();
        assert!(w <= MAX_PREVIEW_WIDTH);
        assert!((w as usize) * (h as usize) * 4 <= MAX_PREVIEW_BYTES);
    }

    #[test]
    fn device_lost_error_detects_dxgi_removal_and_reset() {
        assert!(is_device_lost_error("VideoProcessorBlt: 0x887a0005"));
        assert!(is_device_lost_error("CreateTexture2D: 0x887A0007"));
        assert!(!is_device_lost_error("VideoProcessorBlt: 0x80070057"));
    }
}
