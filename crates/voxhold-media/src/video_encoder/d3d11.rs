//! Windows D3D11 shared device, DXGI Device Manager, and GPU Video Processor
//! pipeline for zero-copy screen capture -> BGRA-to-NV12 conversion/scaling.

use std::mem::ManuallyDrop;

use windows::{
    Win32::{
        Foundation::{E_FAIL, RECT},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1},
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV,
                D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_COLOR,
                D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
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
                Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC},
                CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1,
            },
        },
        Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager},
    },
    core::{Interface, Result as WinResult},
};

use super::AdapterLuid;
use crate::screen_capture::MAX_PREVIEW_BYTES;

mod preview;
use preview::PreviewPipeline;

/// Ring buffer size for output NV12 textures shared with the async hardware MFT.
const NV12_POOL_SLOTS: usize = 8;
pub(super) const YCBCR_BT709: u32 = 1 << 2;
pub(super) const NOMINAL_RANGE_16_235: u32 = 1 << 4;
pub(super) const NOMINAL_RANGE_0_255: u32 = 2 << 4;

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

/// GPU-only BGRA->NV12 scaling and color conversion using `ID3D11VideoProcessor`.
pub(crate) struct D3d11VideoConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    dst_width: u32,
    dst_height: u32,
    fps: u32,
    src_tex_size: (u32, u32),
    src_content_size: (u32, u32),
    enumerator: Option<ID3D11VideoProcessorEnumerator>,
    processor: Option<ID3D11VideoProcessor>,
    nv12_pool: Vec<Nv12Slot>,
    next_slot: usize,
    last_nv12_slot: Option<usize>,
    black_nv12: Option<ID3D11Texture2D>,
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
            src_tex_size: (0, 0),
            src_content_size: (0, 0),
            enumerator: None,
            processor: None,
            nv12_pool,
            next_slot: 0,
            last_nv12_slot: None,
            black_nv12: None,
            preview: None,
        };
        // Pre-validate VideoProcessorEnumerator + OutputView creation on nominal
        // target size so any driver limitation is caught before stream.start.
        converter.ensure_processor((dst_width, dst_height), (dst_width, dst_height))?;
        Ok(converter)
    }

    pub(crate) fn has_in_flight_slots(&self) -> bool {
        self.nv12_pool.iter().any(|slot| !slot.is_free())
    }

    pub(crate) fn has_last_frame(&self) -> bool {
        self.last_nv12_slot.is_some()
    }

    fn pick_free_slot(&mut self) -> Option<usize> {
        for offset in 0..self.nv12_pool.len() {
            let idx = (self.next_slot + offset) % self.nv12_pool.len();
            if self.nv12_pool[idx].is_free() {
                self.next_slot = (idx + 1) % self.nv12_pool.len();
                return Some(idx);
            }
        }
        None
    }

    /// Re-use the last converted NV12 pool texture for `STATIC_KEEPALIVE` with
    /// zero BGRA copy or redundant `VideoProcessorBlt` when idle.
    pub(crate) fn keepalive_nv12(&mut self) -> Result<Option<ID3D11Texture2D>, String> {
        let Some(last_idx) = self.last_nv12_slot else {
            return Ok(None);
        };
        if self.nv12_pool[last_idx].is_free() {
            return Ok(Some(self.nv12_pool[last_idx].texture.clone()));
        }
        let Some(free_idx) = self.pick_free_slot() else {
            return Ok(None);
        };
        let dst_res: ID3D11Resource = self.nv12_pool[free_idx]
            .texture
            .cast()
            .map_err(|e| format!("{e:?}"))?;
        let src_res: ID3D11Resource = self.nv12_pool[last_idx]
            .texture
            .cast()
            .map_err(|e| format!("{e:?}"))?;
        unsafe {
            self.context.CopyResource(&dst_res, &src_res);
        }
        self.last_nv12_slot = Some(free_idx);
        Ok(Some(self.nv12_pool[free_idx].texture.clone()))
    }

    /// Synthesize a black NV12 keepalive frame (used when starting on an
    /// already-minimized `IsIconic` window before any WGC frame arrives).
    pub(crate) fn dark_keepalive_nv12(&mut self) -> Result<Option<ID3D11Texture2D>, String> {
        let Some(free_idx) = self.pick_free_slot() else {
            return Ok(None);
        };
        if self.black_nv12.is_none() {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: self.dst_width,
                Height: self.dst_height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.map_err(|err| {
                format!("CreateTexture2D(dark NV12): 0x{:08x}", err.code().0 as u32)
            })?;
            let tex = tex.ok_or_else(|| "CreateTexture2D(dark NV12) вернул None.".to_string())?;
            let luma = (self.dst_width as usize).saturating_mul(self.dst_height as usize);
            let chroma = luma / 2;
            let mut black = vec![0x10u8; luma + chroma];
            black[luma..].fill(0x80);
            let res: ID3D11Resource = tex.cast().map_err(|e| format!("{e:?}"))?;
            unsafe {
                self.context.UpdateSubresource(
                    &res,
                    0,
                    None,
                    black.as_ptr() as *const _,
                    self.dst_width,
                    0,
                );
            }
            self.black_nv12 = Some(tex);
        }
        if let Some(black) = self.black_nv12.as_ref() {
            let dst_res: ID3D11Resource = self.nv12_pool[free_idx]
                .texture
                .cast()
                .map_err(|e| format!("{e:?}"))?;
            let src_res: ID3D11Resource = black.cast().map_err(|e| format!("{e:?}"))?;
            unsafe {
                self.context.CopyResource(&dst_res, &src_res);
            }
        }
        Ok(Some(self.nv12_pool[free_idx].texture.clone()))
    }

    /// Convert `src` (WGC GPU BGRA texture) directly to an NV12 `ID3D11Texture2D`
    /// from the recycled ring pool, cropping to `content_size` and scaling with
    /// aspect preservation on GPU without an intermediate full-res `CopyResource`
    /// or per-frame `Flush()`.
    ///
    /// Returns `Ok(None)` when every pool slot is still held by the encoder.
    pub(crate) fn convert_bgra_to_nv12(
        &mut self,
        src: &ID3D11Texture2D,
        content_size: (u32, u32),
    ) -> Result<Option<ID3D11Texture2D>, String> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut src_desc) };
        let (tex_w, tex_h) = (src_desc.Width, src_desc.Height);
        if tex_w == 0 || tex_h == 0 {
            return Ok(None);
        }
        let content_w = content_size.0.clamp(1, tex_w);
        let content_h = content_size.1.clamp(1, tex_h);
        self.ensure_processor((tex_w, tex_h), (content_w, content_h))?;

        let Some(slot_idx) = self.pick_free_slot() else {
            return Ok(None);
        };

        let enumerator = self
            .enumerator
            .as_ref()
            .ok_or_else(|| "VideoProcessorEnumerator отсутствует.".to_string())?;
        let processor = self
            .processor
            .as_ref()
            .ok_or_else(|| "VideoProcessor отсутствует.".to_string())?;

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
        let input_view = input_view
            .ok_or_else(|| "CreateVideoProcessorInputView не вернул view.".to_string())?;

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
        self.last_nv12_slot = Some(slot_idx);
        Ok(Some(self.nv12_pool[slot_idx].texture.clone()))
    }

    fn ensure_processor(
        &mut self,
        tex_size: (u32, u32),
        content_size: (u32, u32),
    ) -> Result<(), String> {
        let (tex_w, tex_h) = tex_size;
        let (content_w, content_h) = content_size;
        if self.src_tex_size == tex_size && self.enumerator.is_some() && self.processor.is_some() {
            if self.src_content_size != content_size
                && let Some(processor) = self.processor.as_ref()
            {
                let src_rect = RECT {
                    left: 0,
                    top: 0,
                    right: content_w as i32,
                    bottom: content_h as i32,
                };
                let (dl, dt, dr, db) =
                    letterbox_rect(content_w, content_h, self.dst_width, self.dst_height);
                let dst_rect = RECT {
                    left: dl,
                    top: dt,
                    right: dr,
                    bottom: db,
                };
                unsafe {
                    self.video_context.VideoProcessorSetStreamSourceRect(
                        processor,
                        0,
                        true,
                        Some(&src_rect),
                    );
                    self.video_context.VideoProcessorSetStreamDestRect(
                        processor,
                        0,
                        true,
                        Some(&dst_rect),
                    );
                }
                self.src_content_size = content_size;
            }
            return Ok(());
        }
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: self.fps,
                Denominator: 1,
            },
            InputWidth: tex_w,
            InputHeight: tex_h,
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
            right: content_w as i32,
            bottom: content_h as i32,
        };
        let (dl, dt, dr, db) =
            letterbox_rect(content_w, content_h, self.dst_width, self.dst_height);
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
        // `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` packs Nominal_Range at bits 4..=5.
        let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: YCBCR_BT709 | NOMINAL_RANGE_0_255,
        };
        let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: YCBCR_BT709 | NOMINAL_RANGE_16_235,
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

        self.enumerator = Some(enumerator);
        self.processor = Some(processor);
        self.src_tex_size = tex_size;
        self.src_content_size = content_size;
        Ok(())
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

    #[test]
    fn video_processor_color_space_packs_nominal_range_in_bits_4_5() {
        let full = super::YCBCR_BT709 | super::NOMINAL_RANGE_0_255;
        let studio = super::YCBCR_BT709 | super::NOMINAL_RANGE_16_235;
        assert_eq!(full, 0x24);
        assert_eq!(studio, 0x14);
        assert_eq!(full >> 6, 0, "reserved bits 6..31 must stay zero");
        assert_eq!(studio >> 6, 0, "reserved bits 6..31 must stay zero");
    }
}
