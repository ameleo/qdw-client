// SPDX-License-Identifier: GPL-3.0-only

//! Draws the guest's pictures with Direct3D 11 into a flip-model swap chain.
//!
//! A picture arrives as three planes (Y, U, V; the chroma at half or full size), uploaded as
//! textures; a pixel shader converts to RGB (BT.709, limited range, as the server encodes) and
//! the sampler scales, letterboxed in black. The hardware decoder's NV12 pictures (AYUV in
//! 4:4:4) are copied on the GPU out of its texture, which goes back to it, and drawn the same
//! way. Nothing is
//! converted or stretched on the CPU.

use anyhow::{Context, Result, anyhow};
use log::{info, warn};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, HWND, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_COMPARISON_NEVER,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11PixelShader,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_NONE, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
    IDXGISwapChain1, IDXGISwapChain2,
};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::{Interface, PCSTR, s};

/// The shaders: a triangle covering the viewport, and the YUV to RGB conversion.
const SHADERS: &str = r"
struct V { float4 pos : SV_Position; float2 uv : TEXCOORD0; };

V vs(uint id : SV_VertexID) {
    V v;
    v.uv = float2((id << 1) & 2, id & 2);
    v.pos = float4(v.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return v;
}

Texture2D<float> Y : register(t0);
Texture2D<float> U : register(t1);
Texture2D<float> Vp : register(t2);
Texture2D<float2> UV : register(t1);
Texture2D<float4> VUYA : register(t0);
SamplerState linear_clamp : register(s0);

// BT.709, limited range.
float4 rgb(float y, float u, float v) {
    y = (y - 16.0 / 255.0) * (255.0 / 219.0);
    u = (u - 128.0 / 255.0) * (255.0 / 224.0);
    v = (v - 128.0 / 255.0) * (255.0 / 224.0);
    return float4(saturate(float3(
        y + 1.5748 * v,
        y - 0.1873 * u - 0.4681 * v,
        y + 1.8556 * u)), 1);
}

// Three planes, from libwebrtc's software decoder.
float4 ps(V i) : SV_Target {
    return rgb(Y.Sample(linear_clamp, i.uv), U.Sample(linear_clamp, i.uv),
               Vp.Sample(linear_clamp, i.uv));
}

// NV12, from the hardware decoder: luma, then interleaved chroma at half size.
float4 ps_nv12(V i) : SV_Target {
    float2 c = UV.Sample(linear_clamp, i.uv);
    return rgb(Y.Sample(linear_clamp, i.uv), c.x, c.y);
}

// AYUV, from the hardware decoder in 4:4:4: one plane, read as RGBA it is V, U, Y, A.
float4 ps_ayuv(V i) : SV_Target {
    float4 c = VUYA.Sample(linear_clamp, i.uv);
    return rgb(c.b, c.g, c.r);
}
";

/// A decoded picture: three 8-bit planes, each with its row pitch.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub chroma_width: u32,
    pub chroma_height: u32,
    pub planes: [(Vec<u8>, u32); 3],
}

/// A picture to draw: planes from the software decoder, or a texture from the hardware one.
pub enum Frame {
    Planes(Picture),
    Decoded(crate::decoder::Decoded),
}

impl Frame {
    pub fn size(&self) -> (u32, u32) {
        match self {
            Frame::Planes(p) => (p.width, p.height),
            Frame::Decoded(d) => (d.width, d.height),
        }
    }
}

/// The textures of the planes, for one picture size.
struct Planes {
    size: (u32, u32, u32, u32),
    textures: [ID3D11Texture2D; 3],
    views: [Option<ID3D11ShaderResourceView>; 3],
}

/// The copy of the hardware decoder's latest picture, for one picture size and layout: NV12
/// (its luma and chroma views) or AYUV (one view).
struct Copied {
    size: (u32, u32),
    layout: crate::decoder::Layout,
    texture: ID3D11Texture2D,
    views: Vec<Option<ID3D11ShaderResourceView>>,
}

/// Which pictures were uploaded last.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Showing {
    Nothing,
    Planes,
    Copied,
}

pub struct Renderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// Released by hand in `drop`, before the context is flushed (see there).
    swap_chain: std::mem::ManuallyDrop<IDXGISwapChain1>,
    target: Option<ID3D11RenderTargetView>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    ps_nv12: ID3D11PixelShader,
    ps_ayuv: ID3D11PixelShader,
    sampler: Option<ID3D11SamplerState>,
    planes: Option<Planes>,
    copied: Option<Copied>,
    showing: Showing,
    /// Signalled when the screen can take a new frame: a frame drawn before would wait for it,
    /// in `Present` or at the next call on the device, and the hardware decoders, which share
    /// the device, with it.
    ready: HANDLE,
    /// `ready` was waited for and no frame drawn since: the next one is drawn at once.
    taken: bool,
    /// A frame waits for `ready`: the latest picture, drawn when the screen takes it.
    pub late: bool,
}

/// The swap chain's flags, the same at its creation and at each resize.
const SWAP_CHAIN_FLAGS: DXGI_SWAP_CHAIN_FLAG = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;

struct Shared(ID3D11Device, ID3D11DeviceContext);
// SAFETY: the device is multithread protected; its immediate context is used by the window's
// thread only (the decoder goes through Media Foundation's device manager).
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

/// The process's Direct3D 11 device, shared by the window and the hardware decoders: on the
/// GPU, or on Direct3D's software rasterizer without one. A device the system removed (a
/// driver reset or update, a GPU switch) is replaced by a new one, which the renderers and
/// decoders made on the old one take when they are made again.
pub fn shared_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    static SHARED: std::sync::Mutex<Option<Result<Shared, String>>> = std::sync::Mutex::new(None);
    let mut shared = SHARED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(Ok(Shared(d, _))) = shared.as_ref()
        && let Err(e) = removed(d)
    {
        warn!("Direct3D 11 device lost ({e}): a new one is made");
        *shared = None;
    }
    let shared = shared.get_or_insert_with(|| {
        device(D3D_DRIVER_TYPE_HARDWARE)
            .or_else(|e| {
                warn!("no Direct3D 11 GPU device ({e:#}): software rasterizer");
                device(D3D_DRIVER_TYPE_WARP)
            })
            .map(|(d, c)| {
                // SAFETY: a plain call on the device we made.
                if let Ok(m) = d.cast::<ID3D11Multithread>() {
                    let _ = unsafe { m.SetMultithreadProtected(true) };
                }
                Shared(d, c)
            })
            .map_err(|e| format!("{e:#}"))
    });
    match shared {
        Ok(Shared(d, c)) => Ok((d.clone(), c.clone())),
        Err(e) => Err(anyhow!("no Direct3D 11 device: {e}")),
    }
}

/// Why `device` was removed by the system, if it was: it is then of no use any more.
pub fn removed(device: &ID3D11Device) -> windows::core::Result<()> {
    // SAFETY: a plain query on a device we hold.
    unsafe { device.GetDeviceRemovedReason() }
}

impl Renderer {
    /// A renderer for `hwnd` on the shared device.
    pub fn new(hwnd: HWND) -> Result<Self> {
        let (device, context) = shared_device()?;
        // SAFETY: COM calls on interfaces we own; the window is ours.
        unsafe {
            let adapter = device.cast::<IDXGIDevice>()?.GetAdapter()?;
            let description = adapter.GetDesc()?;
            let name = String::from_utf16_lossy(&description.Description);
            info!("drawing with {}", name.trim_end_matches('\0'));
            let factory: IDXGIFactory2 = adapter.GetParent()?;
            let swap_chain = factory.CreateSwapChainForHwnd(
                &device,
                hwnd,
                &DXGI_SWAP_CHAIN_DESC1 {
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_NONE,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    Flags: SWAP_CHAIN_FLAGS.0 as u32,
                    ..Default::default()
                },
                None,
                None,
            )?;
            // One frame in flight at most: the window draws only when the screen takes it,
            // the latest picture then, and never waits for the screen meanwhile.
            let latency = swap_chain.cast::<IDXGISwapChain2>()?;
            latency.SetMaximumFrameLatency(1)?;
            let ready = latency.GetFrameLatencyWaitableObject();
            // Alt+Enter goes to the guest; full screen is ours.
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            let vs_code = compile(s!("vs"), s!("vs_4_0"))?;
            let ps_code = compile(s!("ps"), s!("ps_4_0"))?;
            let mut vs = None;
            device.CreateVertexShader(bytes(&vs_code), None, Some(&mut vs))?;
            let mut ps = None;
            device.CreatePixelShader(bytes(&ps_code), None, Some(&mut ps))?;
            let ps_nv12_code = compile(s!("ps_nv12"), s!("ps_4_0"))?;
            let mut ps_nv12 = None;
            device.CreatePixelShader(bytes(&ps_nv12_code), None, Some(&mut ps_nv12))?;
            let ps_ayuv_code = compile(s!("ps_ayuv"), s!("ps_4_0"))?;
            let mut ps_ayuv = None;
            device.CreatePixelShader(bytes(&ps_ayuv_code), None, Some(&mut ps_ayuv))?;
            let mut sampler = None;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            Ok(Self {
                device,
                context,
                swap_chain: std::mem::ManuallyDrop::new(swap_chain),
                target: None,
                vs: vs.context("no vertex shader")?,
                ps: ps.context("no pixel shader")?,
                ps_nv12: ps_nv12.context("no NV12 pixel shader")?,
                ps_ayuv: ps_ayuv.context("no AYUV pixel shader")?,
                sampler,
                planes: None,
                copied: None,
                showing: Showing::Nothing,
                ready,
                taken: false,
                late: false,
            })
        }
    }

    /// Takes a new picture.
    pub fn upload(&mut self, frame: &Frame) -> Result<()> {
        match frame {
            Frame::Planes(p) => self.upload_planes(p)?,
            Frame::Decoded(d) => self.upload_decoded(d)?,
        }
        Ok(())
    }

    /// Copies the hardware decoder's picture out of its texture, which goes back to it.
    fn upload_decoded(&mut self, decoded: &crate::decoder::Decoded) -> Result<()> {
        // NV12 copies go by whole chroma samples; AYUV has one per pixel.
        let size = match decoded.layout {
            crate::decoder::Layout::Nv12 => (decoded.width & !1, decoded.height & !1),
            crate::decoder::Layout::Ayuv => (decoded.width, decoded.height),
        };
        if size.0 == 0 || size.1 == 0 {
            return Ok(());
        }
        // A picture decoded on a device that was replaced cannot be copied on this one.
        // SAFETY: a plain query on the decoder's texture.
        if unsafe { decoded.texture.GetDevice() }.ok().as_ref() != Some(&self.device) {
            return Ok(());
        }
        if self.copied.as_ref().map(|c| (c.size, c.layout)) != Some((size, decoded.layout)) {
            self.copied = Some(self.copied(size, decoded.layout)?);
        }
        let copied = self.copied.as_ref().context("no copy texture")?;
        // SAFETY: a GPU copy between textures of the device, within both.
        unsafe {
            self.context.CopySubresourceRegion(
                &copied.texture,
                0,
                0,
                0,
                0,
                &decoded.texture,
                decoded.subresource,
                Some(&D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: size.0,
                    bottom: size.1,
                    back: 1,
                }),
            );
        }
        self.showing = Showing::Copied;
        Ok(())
    }

    /// The texture a decoded picture of `size` and `layout` is copied to, with its views.
    fn copied(&self, size: (u32, u32), layout: crate::decoder::Layout) -> Result<Copied> {
        let (format, view_formats): (DXGI_FORMAT, &[DXGI_FORMAT]) = match layout {
            crate::decoder::Layout::Nv12 => (
                DXGI_FORMAT_NV12,
                &[DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM],
            ),
            crate::decoder::Layout::Ayuv => (DXGI_FORMAT_AYUV, &[DXGI_FORMAT_R8G8B8A8_UNORM]),
        };
        let mut texture = None;
        // SAFETY: plain creations with valid descriptions.
        unsafe {
            self.device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: size.0,
                    Height: size.1,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut texture),
            )?;
            let texture = texture.context("no copy texture")?;
            let mut views: Vec<Option<ID3D11ShaderResourceView>> = vec![None; view_formats.len()];
            for (&format, view) in view_formats.iter().zip(&mut views) {
                self.device.CreateShaderResourceView(
                    &texture,
                    Some(&D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: format,
                        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_SRV {
                                MostDetailedMip: 0,
                                MipLevels: 1,
                            },
                        },
                    }),
                    Some(view),
                )?;
            }
            Ok(Copied {
                size,
                layout,
                texture,
                views,
            })
        }
    }

    /// Takes a picture of the software decoder: its planes go to the GPU.
    fn upload_planes(&mut self, picture: &Picture) -> Result<()> {
        self.showing = Showing::Planes;
        let size = (
            picture.width,
            picture.height,
            picture.chroma_width,
            picture.chroma_height,
        );
        if self.planes.as_ref().map(|p| p.size) != Some(size) {
            self.planes = Some(self.planes(size)?);
        }
        let planes = self.planes.as_ref().context("no planes")?;
        for (texture, (data, pitch)) in planes.textures.iter().zip(&picture.planes) {
            // SAFETY: the data covers the texture's rows at this pitch (checked when the
            // picture was made).
            unsafe {
                self.context
                    .UpdateSubresource(texture, 0, None, data.as_ptr().cast(), *pitch, 0);
            }
        }
        Ok(())
    }

    fn planes(&self, size: (u32, u32, u32, u32)) -> Result<Planes> {
        let (w, h, cw, ch) = size;
        let texture = |width: u32, height: u32| -> Result<ID3D11Texture2D> {
            let mut texture = None;
            // SAFETY: a plain creation with a valid description.
            unsafe {
                self.device.CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: width,
                        Height: height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_R8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut texture),
                )?;
            }
            texture.context("no texture")
        };
        let textures = [texture(w, h)?, texture(cw, ch)?, texture(cw, ch)?];
        let mut views: [Option<ID3D11ShaderResourceView>; 3] = Default::default();
        for (texture, view) in textures.iter().zip(&mut views) {
            // SAFETY: a view of a texture we just made.
            unsafe {
                self.device
                    .CreateShaderResourceView(texture, None, Some(view))?;
            }
        }
        Ok(Planes {
            size,
            textures,
            views,
        })
    }

    /// Whether the screen takes a frame now. The wait is taken: it holds until a frame is
    /// drawn.
    pub fn ready(&mut self) -> bool {
        // SAFETY: a wait of no time on the swap chain's own object.
        self.taken = self.taken || unsafe { WaitForSingleObject(self.ready, 0) == WAIT_OBJECT_0 };
        self.taken
    }

    /// The object signalled when the screen takes a frame, for a message loop to wait on; `None`
    /// when the wait is taken already.
    pub fn waitable(&self) -> Option<HANDLE> {
        (!self.taken).then_some(self.ready)
    }

    /// The object of [`Self::waitable`] was waited for.
    pub fn take_ready(&mut self) {
        self.taken = true;
    }

    /// The window's client area changed size.
    pub fn resize(&mut self) -> Result<()> {
        self.target = None;
        // SAFETY: no view of the buffers is left; size 0 takes the window's.
        unsafe {
            self.context.OMSetRenderTargets(None, None);
            self.swap_chain
                .ResizeBuffers(0, 0, 0, DXGI_FORMAT_UNKNOWN, SWAP_CHAIN_FLAGS)?;
        }
        Ok(())
    }

    /// Draws the latest picture letterboxed at (x, y, width, height) in a black client area of
    /// `client` size, and presents it, once [`Self::ready`] said so. An error means the device
    /// is gone: make a new renderer.
    pub fn draw(&mut self, client: (i32, i32), at: (i32, i32, i32, i32)) -> Result<()> {
        // SAFETY: COM calls on our device, context and swap chain, on the window's thread.
        unsafe {
            let description = self.swap_chain.GetDesc1()?;
            if (description.Width as i32, description.Height as i32) != client {
                self.resize()?;
            }
            if self.target.is_none() {
                let buffer: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
                let mut target = None;
                self.device
                    .CreateRenderTargetView(&buffer, None, Some(&mut target))?;
                self.target = target;
            }
            let target = self.target.clone().context("no render target")?;
            self.context
                .ClearRenderTargetView(&target, &[0.0, 0.0, 0.0, 1.0]);
            let source = match self.showing {
                Showing::Planes => self.planes.as_ref().map(|p| (&self.ps, p.views.to_vec())),
                Showing::Copied => self.copied.as_ref().map(|c| {
                    let shader = match c.layout {
                        crate::decoder::Layout::Nv12 => &self.ps_nv12,
                        crate::decoder::Layout::Ayuv => &self.ps_ayuv,
                    };
                    (shader, c.views.clone())
                }),
                Showing::Nothing => None,
            };
            if let Some((shader, views)) = source {
                let (x, y, w, h) = at;
                self.context.OMSetRenderTargets(Some(&[Some(target)]), None);
                self.context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: x as f32,
                    TopLeftY: y as f32,
                    Width: w as f32,
                    Height: h as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]));
                self.context
                    .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                self.context.VSSetShader(&self.vs, None);
                self.context.PSSetShader(shader, None);
                self.context.PSSetShaderResources(0, Some(&views));
                self.context
                    .PSSetSamplers(0, Some(std::slice::from_ref(&self.sampler)));
                self.context.Draw(3, 0);
            }
            // No wait for the vertical blank: the screen was ready for this frame.
            self.swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
        }
        self.taken = false;
        self.late = false;
        Ok(())
    }
}

impl Drop for Renderer {
    /// A window has one flip-model swap chain at most, and the old one is destroyed only once
    /// nothing refers to it and the context is flushed: the shared context still binds this
    /// renderer's back buffer and views, so without this a new renderer for the same window
    /// fails to make its swap chain (DXGI_ERROR_ACCESS_DENIED), for good.
    fn drop(&mut self) {
        self.target = None;
        self.planes = None;
        self.copied = None;
        // SAFETY: the swap chain's object, ours to close, once.
        let _ = unsafe { CloseHandle(self.ready) };
        // SAFETY: the swap chain is dropped once, here, and never used after; the context
        // calls are plain ones on the window's thread, which owns the renderers. Every draw
        // binds its whole state again, so clearing it is harmless to the other renderers.
        unsafe {
            std::mem::ManuallyDrop::drop(&mut self.swap_chain);
            self.context.ClearState();
            self.context.Flush();
        }
    }
}

fn device(driver: D3D_DRIVER_TYPE) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    // Video support, for the hardware decoders on the same device; without it if refused (the
    // software rasterizer has no video).
    for flags in [
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    ] {
        // SAFETY: plain creation with valid out-pointers.
        let made = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if made.is_ok() {
            break;
        }
    }
    Ok((
        device.context("no device")?,
        context.context("no device context")?,
    ))
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut code = None;
    let mut errors = None;
    // SAFETY: the source outlives the call; valid out-pointers.
    let compiled = unsafe {
        D3DCompile(
            SHADERS.as_ptr().cast(),
            SHADERS.len(),
            None,
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = compiled {
        let message = errors.map_or_else(String::new, |b| {
            String::from_utf8_lossy(bytes(&b)).into_owned()
        });
        return Err(anyhow!("shader not compiled: {e} {message}"));
    }
    code.context("no shader code")
}

fn bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: the blob owns this many bytes for its lifetime.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}
