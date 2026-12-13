//! GPU-downscaled preview pipeline for `D3d11VideoConverter`.

use std::mem::ManuallyDrop;

use windows::{
    Win32::{
        Foundation::{E_FAIL, RECT},
        Graphics::{
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
                D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
                D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
                D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
                D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
                D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
                D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Resource, ID3D11Texture2D,
                ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
                ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
            },
            Dxgi::Common::{
                DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL,
                DXGI_SAMPLE_DESC,
            },
        },
    },
    core::{Interface, Result as WinResult},
};

use super::{D3d11VideoConverter, preview_dimensions};
use crate::screen_capture::{MAX_PREVIEW_BYTES, PreviewFrame};

pub(super) struct PreviewPipeline {
    width: u32,
    height: u32,
    rt: ID3D11Texture2D,
    staging: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    last_tex: (u32, u32, DXGI_FORMAT),
    last_content: (u32, u32),
}

impl D3d11VideoConverter {
    /// Capture a small CPU preview only when the local on-air card actually
    /// requests one. Scales down on the GPU first so only a small thumbnail
    /// (`<= max_width`) is ever staged back to CPU memory.
    pub(crate) fn capture_preview(
        &mut self,
        src: &ID3D11Texture2D,
        content_size: (u32, u32),
        max_width: u32,
    ) -> Option<PreviewFrame> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut src_desc) };
        let (tex_w, tex_h) = (src_desc.Width, src_desc.Height);
        if tex_w == 0 || tex_h == 0 {
            return None;
        }
        let content_w = content_size.0.clamp(1, tex_w);
        let content_h = content_size.1.clamp(1, tex_h);
        let (pw, ph) = preview_dimensions(content_w, content_h, max_width)?;

        let need_new = self.preview.as_ref().is_none_or(|p| {
            p.width != pw || p.height != ph || p.last_tex != (tex_w, tex_h, src_desc.Format)
        });
        if need_new {
            self.preview = self
                .create_preview_pipeline(
                    (tex_w, tex_h),
                    (content_w, content_h),
                    src_desc.Format,
                    pw,
                    ph,
                )
                .ok();
        } else if let Some(p) = self.preview.as_mut()
            && p.last_content != (content_w, content_h)
        {
            let src_rect = RECT {
                left: 0,
                top: 0,
                right: content_w as i32,
                bottom: content_h as i32,
            };
            unsafe {
                self.video_context.VideoProcessorSetStreamSourceRect(
                    &p.processor,
                    0,
                    true,
                    Some(&src_rect),
                );
            }
            p.last_content = (content_w, content_h);
        }
        let pipe = self.preview.as_mut()?;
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
        let input_view = input_view?;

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

    pub(crate) fn capture_preview_from_last_nv12(
        &mut self,
        max_width: u32,
    ) -> Option<PreviewFrame> {
        let idx = self.last_nv12_slot?;
        let tex = self.nv12_pool[idx].texture.clone();
        self.capture_preview(&tex, (self.dst_width, self.dst_height), max_width)
    }

    fn create_preview_pipeline(
        &self,
        tex_size: (u32, u32),
        content_size: (u32, u32),
        src_format: DXGI_FORMAT,
        pw: u32,
        ph: u32,
    ) -> WinResult<PreviewPipeline> {
        let (tex_w, tex_h) = tex_size;
        let (content_w, content_h) = content_size;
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
            InputWidth: tex_w,
            InputHeight: tex_h,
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
            right: content_w as i32,
            bottom: content_h as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: pw as i32,
            bottom: ph as i32,
        };
        // BT.709 input -> BT.709 full-range BGRA output (studio-range when input is NV12).
        let in_nominal = if src_format == DXGI_FORMAT_NV12 {
            super::NOMINAL_RANGE_16_235
        } else {
            super::NOMINAL_RANGE_0_255
        };
        let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: super::YCBCR_BT709 | in_nominal,
        };
        let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: super::YCBCR_BT709 | super::NOMINAL_RANGE_0_255,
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
            last_tex: (tex_w, tex_h, src_format),
            last_content: (content_w, content_h),
        })
    }
}
