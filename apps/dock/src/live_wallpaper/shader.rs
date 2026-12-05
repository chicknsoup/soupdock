//! D3D11 + HLSL procedural live wallpaper renderer (4 built-in presets with
//! live WASAPI audio reactivity and album-art accent tinting).

use std::mem::size_of;

use anyhow::{Context, Result, anyhow};
use muelle_config::ShaderPreset;
use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
                Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile},
                ID3DBlob,
            },
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
                D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT, D3D11CreateDevice, ID3D11Buffer, ID3D11Device,
                ID3D11DeviceContext, ID3D11Multithread, ID3D11PixelShader, ID3D11RenderTargetView,
                ID3D11Texture2D, ID3D11VertexShader,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIDevice, IDXGIFactory2,
                IDXGISwapChain1,
            },
        },
    },
    core::{Interface, PCSTR},
};

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ShaderParams {
    pub resolution: [f32; 2],
    pub time: f32,
    pub audio_peak: f32,
    pub accent_rgb: [f32; 3],
    pub has_accent: f32,
}

/// Shared hardware D3D11 device + DXGI factory used by both Shader and Video
/// live wallpaper engines on the dedicated wallpaper thread.
pub struct D3dDevice {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub factory: IDXGIFactory2,
}

impl D3dDevice {
    pub fn new() -> Result<Self> {
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device = None;
        let mut context = None;

        // Try with VIDEO_SUPPORT first (required by Media Foundation DXGI device manager).
        // SAFETY: Standard D3D11 device creation with valid pointers.
        let created = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if created.is_err() {
            // Fallback without VIDEO_SUPPORT if the adapter lacks video decode caps.
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    windows::Win32::Foundation::HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .context("failed to create D3D11 hardware device for live wallpaper")?;
            }
        }

        let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice returned null device"))?;
        let context = context.ok_or_else(|| anyhow!("D3D11CreateDevice returned null context"))?;

        // Enable multithread protection so Media Foundation can safely transfer video frames.
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let dxgi_device: IDXGIDevice = device.cast()?;
        let adapter: IDXGIAdapter = unsafe { dxgi_device.GetAdapter()? };
        let factory: IDXGIFactory2 = unsafe { adapter.GetParent()? };

        Ok(Self {
            device,
            context,
            factory,
        })
    }

    pub fn create_swapchain(
        &self,
        hwnd: HWND,
        width: u32,
        height: u32,
    ) -> Result<SwapChainSurface> {
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width.max(1),
            Height: height.max(1),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            ..Default::default()
        };

        // SAFETY: `hwnd` is a live child window owned by this thread.
        let swapchain = unsafe {
            self.factory
                .CreateSwapChainForHwnd(&self.device, hwnd, &desc, None, None)
                .context("CreateSwapChainForHwnd failed for live wallpaper")?
        };

        let backbuffer: ID3D11Texture2D = unsafe { swapchain.GetBuffer(0)? };
        let mut rtv = None;
        unsafe {
            self.device
                .CreateRenderTargetView(&backbuffer, None, Some(&mut rtv))?;
        }
        let rtv = rtv.ok_or_else(|| anyhow!("CreateRenderTargetView returned null"))?;

        Ok(SwapChainSurface {
            swapchain,
            rtv,
            width: width.max(1),
            height: height.max(1),
        })
    }
}

/// One monitor's swapchain and render target view.
pub struct SwapChainSurface {
    pub swapchain: IDXGISwapChain1,
    pub rtv: ID3D11RenderTargetView,
    pub width: u32,
    pub height: u32,
}

impl SwapChainSurface {
    pub fn present(&self) {
        // SAFETY: Presents the rendered frame to DWM without blocking on vsync
        // since the wallpaper loop already paces to `fps_cap`.
        unsafe {
            let _ = self
                .swapchain
                .Present(0, windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0));
        }
    }
}

/// Compiled HLSL pipelines for all 4 built-in procedural wallpaper presets.
pub struct ShaderEngine {
    vs: ID3D11VertexShader,
    ps_aurora: ID3D11PixelShader,
    ps_mesh: ID3D11PixelShader,
    ps_waves: ID3D11PixelShader,
    ps_starfield: ID3D11PixelShader,
    cbuffer: ID3D11Buffer,
}

impl ShaderEngine {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let vs_blob = compile_hlsl(HLSL_COMMON_VS, "vs_main", "vs_5_0")?;
        let mut vs = None;
        unsafe {
            device.CreateVertexShader(blob_bytes(&vs_blob), None, Some(&mut vs))?;
        }
        let vs = vs.ok_or_else(|| anyhow!("CreateVertexShader returned null"))?;

        let ps_aurora = create_ps(device, HLSL_AURORA)?;
        let ps_mesh = create_ps(device, HLSL_MESH_GRADIENT)?;
        let ps_waves = create_ps(device, HLSL_AUDIO_WAVES)?;
        let ps_starfield = create_ps(device, HLSL_STARFIELD)?;

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<ShaderParams>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut cbuffer = None;
        unsafe {
            device.CreateBuffer(&cb_desc, None, Some(&mut cbuffer))?;
        }
        let cbuffer = cbuffer.ok_or_else(|| anyhow!("CreateBuffer returned null"))?;

        Ok(Self {
            vs,
            ps_aurora,
            ps_mesh,
            ps_waves,
            ps_starfield,
            cbuffer,
        })
    }

    pub fn render(
        &self,
        context: &ID3D11DeviceContext,
        surface: &SwapChainSurface,
        preset: ShaderPreset,
        params: ShaderParams,
    ) -> Result<()> {
        let ps = match preset {
            ShaderPreset::Aurora => &self.ps_aurora,
            ShaderPreset::MeshGradient => &self.ps_mesh,
            ShaderPreset::AudioWaves => &self.ps_waves,
            ShaderPreset::Starfield => &self.ps_starfield,
        };

        // SAFETY: All D3D11 calls run on the dedicated live wallpaper thread.
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(
                &self.cbuffer,
                0,
                D3D11_MAP_WRITE_DISCARD,
                0,
                Some(&mut mapped),
            )?;
            std::ptr::copy_nonoverlapping(
                &params as *const ShaderParams,
                mapped.pData.cast::<ShaderParams>(),
                1,
            );
            context.Unmap(&self.cbuffer, 0);

            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: surface.width as f32,
                Height: surface.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            context.RSSetViewports(Some(&[vp]));
            context.OMSetRenderTargets(Some(&[Some(surface.rtv.clone())]), None);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vs, None);
            context.PSSetShader(ps, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.cbuffer.clone())]));
            context.Draw(3, 0);
        }

        surface.present();
        Ok(())
    }
}

fn create_ps(device: &ID3D11Device, src: &str) -> Result<ID3D11PixelShader> {
    let blob = compile_hlsl(src, "ps_main", "ps_5_0")?;
    let mut ps = None;
    unsafe {
        device.CreatePixelShader(blob_bytes(&blob), None, Some(&mut ps))?;
    }
    ps.ok_or_else(|| anyhow!("CreatePixelShader returned null"))
}

fn compile_hlsl(source: &str, entry: &str, target: &str) -> Result<ID3DBlob> {
    let entry_c = std::ffi::CString::new(entry)?;
    let target_c = std::ffi::CString::new(target)?;
    let mut code = None;
    let mut errors = None;

    // SAFETY: `source`, `entry_c`, and `target_c` are valid buffers for `D3DCompile`.
    let hr = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry_c.as_ptr().cast()),
            PCSTR(target_c.as_ptr().cast()),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(err) = hr {
        let msg = errors
            .as_ref()
            .map(|b| String::from_utf8_lossy(blob_bytes(b)).into_owned())
            .unwrap_or_default();
        return Err(anyhow!(
            "HLSL compile error ({entry}/{target}): {err}: {msg}"
        ));
    }
    code.ok_or_else(|| anyhow!("D3DCompile returned null bytecode"))
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: `GetBufferPointer` and `GetBufferSize` describe the valid bytecode slice.
    unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    }
}

const HLSL_COMMON_VS: &str = r#"
struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut vs_main(uint id : SV_VertexID) {
    VSOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.uv = uv;
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}
"#;

const HLSL_AURORA: &str = r#"
cbuffer Params : register(b0) {
    float2 u_res;
    float  u_time;
    float  u_audio;
    float3 u_accent;
    float  u_has_accent;
};

float hash21(float2 p) {
    p = frac(p * float2(234.34, 435.345));
    p += dot(p, p + 34.23);
    return frac(p.x * p.y);
}

float noise(float2 p) {
    float2 i = floor(p);
    float2 f = frac(p);
    f = f * f * (3.0 - 2.0 * f);
    float a = hash21(i);
    float b = hash21(i + float2(1.0, 0.0));
    float c = hash21(i + float2(0.0, 1.0));
    float d = hash21(i + float2(1.0, 1.0));
    return lerp(lerp(a, b, f.x), lerp(c, d, f.x), f.y);
}

float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float2 p = uv;
    p.x *= u_res.x / max(u_res.y, 1.0);
    float t = u_time * 0.22;
    float pulse = 1.0 + u_audio * 0.65;

    // Deep northern night sky
    float3 sky = lerp(float3(0.02, 0.03, 0.08), float3(0.04, 0.07, 0.14), 1.0 - uv.y);

    // Three flowing aurora curtains
    float3 col = sky;
    float3 c1 = lerp(float3(0.10, 0.85, 0.62), u_accent, u_has_accent * 0.55);
    float3 c2 = lerp(float3(0.32, 0.45, 0.96), u_accent * 0.8 + float3(0.2, 0.1, 0.35), u_has_accent * 0.45);
    float3 c3 = float3(0.65, 0.25, 0.85);

    for (int i = 0; i < 3; i++) {
        float fi = float(i);
        float wave = sin(p.x * (1.8 + fi * 0.6) + t * (1.1 + fi * 0.35) + fi * 2.1) * 0.14;
        float n = noise(float2(p.x * 2.2 + t * 0.5 + fi * 3.0, uv.y * 1.4 - t * 0.2));
        float band = exp(-abs(uv.y - (0.34 + fi * 0.11 + wave + (n - 0.5) * 0.18)) * (7.5 - fi * 1.2));
        float vertical = smoothstep(0.05, 0.65, 1.0 - uv.y) * (0.55 + 0.45 * n);
        float3 tint = (i == 0) ? c1 : ((i == 1) ? c2 : c3);
        col += tint * band * vertical * 0.52 * pulse;
    }

    // Subtle dither to eliminate 8-bit gradient banding
    col += (hash21(pos.xy) - 0.5) / 255.0;
    return float4(saturate(col), 1.0);
}
"#;

const HLSL_MESH_GRADIENT: &str = r#"
cbuffer Params : register(b0) {
    float2 u_res;
    float  u_time;
    float  u_audio;
    float3 u_accent;
    float  u_has_accent;
};

float hash21(float2 p) {
    p = frac(p * float2(127.1, 311.7));
    p += dot(p, p + 19.19);
    return frac(p.x * p.y);
}

float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float t = u_time * 0.28;
    float aspect = u_res.x / max(u_res.y, 1.0);
    float2 p = (uv - 0.5) * float2(aspect, 1.0);

    float2 c0 = float2(sin(t * 0.7) * 0.55, cos(t * 0.5) * 0.35);
    float2 c1 = float2(cos(t * 0.6 + 1.4) * 0.60, sin(t * 0.8 + 0.7) * 0.38);
    float2 c2 = float2(sin(t * 0.5 + 3.1) * 0.45, cos(t * 0.7 + 2.2) * 0.42);
    float2 c3 = float2(cos(t * 0.9 + 4.5) * 0.50, sin(t * 0.4 + 3.8) * 0.32);

    float w0 = exp(-dot(p - c0, p - c0) * 2.4);
    float w1 = exp(-dot(p - c1, p - c1) * 2.2);
    float w2 = exp(-dot(p - c2, p - c2) * 2.6);
    float w3 = exp(-dot(p - c3, p - c3) * 2.0);

    float3 col0 = lerp(float3(0.11, 0.35, 0.82), u_accent, u_has_accent * 0.65);
    float3 col1 = float3(0.68, 0.20, 0.62);
    float3 col2 = float3(0.08, 0.62, 0.72);
    float3 col3 = float3(0.92, 0.42, 0.30);

    float3 base = float3(0.05, 0.06, 0.12);
    float wsum = w0 + w1 + w2 + w3 + 0.35;
    float3 col = (col0 * w0 + col1 * w1 + col2 * w2 + col3 * w3 + base * 0.35) / wsum;
    col *= (0.95 + u_audio * 0.28);

    col += (hash21(pos.xy) - 0.5) / 255.0;
    return float4(saturate(col), 1.0);
}
"#;

const HLSL_AUDIO_WAVES: &str = r#"
cbuffer Params : register(b0) {
    float2 u_res;
    float  u_time;
    float  u_audio;
    float3 u_accent;
    float  u_has_accent;
};

float hash21(float2 p) {
    p = frac(p * float2(123.34, 456.21));
    p += dot(p, p + 45.32);
    return frac(p.x * p.y);
}

float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float2 p = uv * 2.0 - 1.0;
    p.x *= u_res.x / max(u_res.y, 1.0);

    float energy = max(0.12, u_audio);
    float3 col = lerp(float3(0.03, 0.03, 0.06), float3(0.06, 0.05, 0.11), 1.0 - abs(p.y));

    float3 primary = lerp(float3(0.20, 0.78, 0.95), u_accent, u_has_accent * 0.75);
    float3 secondary = lerp(float3(0.85, 0.30, 0.75), u_accent.gbr, u_has_accent * 0.55);

    for (int i = 0; i < 5; i++) {
        float fi = float(i);
        float freq = 1.6 + fi * 0.55;
        float speed = u_time * (1.1 + fi * 0.25);
        float amp = (0.14 + 0.32 * energy) * (1.0 - fi * 0.12);
        float y = sin(p.x * freq + speed + fi * 1.3) * amp
                + cos(p.x * (freq * 1.7) - speed * 0.8) * amp * 0.35;
        float dist = abs(p.y - y);
        float glow = (0.010 + 0.018 * energy) / (dist + 0.015);
        float3 tint = lerp(primary, secondary, fi / 4.0);
        col += tint * glow * 0.28;
    }

    // Soft center vignette
    col *= 1.0 - 0.18 * dot(uv - 0.5, uv - 0.5);
    col += (hash21(pos.xy) - 0.5) / 255.0;
    return float4(saturate(col), 1.0);
}
"#;

const HLSL_STARFIELD: &str = r#"
cbuffer Params : register(b0) {
    float2 u_res;
    float  u_time;
    float  u_audio;
    float3 u_accent;
    float  u_has_accent;
};

float hash21(float2 p) {
    p = frac(p * float2(123.34, 456.21));
    p += dot(p, p + 45.32);
    return frac(p.x * p.y);
}

float star_layer(float2 uv, float scale, float speed, float t) {
    float2 p = uv * scale + float2(t * speed, t * speed * 0.25);
    float2 id = floor(p);
    float2 gv = frac(p) - 0.5;
    float rnd = hash21(id);
    if (rnd < 0.82) return 0.0;
    float2 offset = float2(hash21(id + 11.7) - 0.5, hash21(id + 29.3) - 0.5) * 0.65;
    float d = length(gv - offset);
    float twinkle = 0.65 + 0.35 * sin(t * (2.0 + rnd * 5.0) + rnd * 60.0);
    float size = lerp(0.018, 0.048, frac(rnd * 17.3));
    return smoothstep(size, 0.0, d) * twinkle;
}

float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float2 p = (uv - 0.5) * float2(u_res.x / max(u_res.y, 1.0), 1.0);
    float t = u_time * 0.18;

    // Deep cosmos + faint nebula glow
    float3 col = float3(0.015, 0.02, 0.045);
    float3 neb_col = lerp(float3(0.18, 0.25, 0.58), u_accent, u_has_accent * 0.6);
    float neb = exp(-dot(p - float2(0.25, -0.1), p - float2(0.25, -0.1)) * 2.2)
              + 0.7 * exp(-dot(p + float2(0.35, 0.18), p + float2(0.35, 0.18)) * 2.8);
    col += neb_col * neb * (0.24 + u_audio * 0.25);

    float s1 = star_layer(p, 18.0, 0.18, t);
    float s2 = star_layer(p, 32.0, 0.10, t + 13.0);
    float s3 = star_layer(p, 52.0, 0.05, t + 27.0);

    col += float3(0.88, 0.93, 1.0) * (s1 * 0.95 + s2 * 0.65 + s3 * 0.40);
    col += (hash21(pos.xy) - 0.5) / 255.0;
    return float4(saturate(col), 1.0);
}
"#;
