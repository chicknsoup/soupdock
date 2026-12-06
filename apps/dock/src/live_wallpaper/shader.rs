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

/// Compiled HLSL pipelines for all 9 built-in procedural wallpaper presets.
pub struct ShaderEngine {
    vs: ID3D11VertexShader,
    ps_aurora: ID3D11PixelShader,
    ps_mesh: ID3D11PixelShader,
    ps_waves: ID3D11PixelShader,
    ps_starfield: ID3D11PixelShader,
    ps_sakura: ID3D11PixelShader,
    ps_liquid: ID3D11PixelShader,
    ps_cyber: ID3D11PixelShader,
    ps_rain: ID3D11PixelShader,
    ps_snowfall: ID3D11PixelShader,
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
        let ps_sakura = create_ps(device, HLSL_SAKURA_NIGHT)?;
        let ps_liquid = create_ps(device, HLSL_LIQUID_GLASS)?;
        let ps_cyber = create_ps(device, HLSL_CYBER_GRID)?;
        let ps_rain = create_ps(device, HLSL_RAIN_GLASS)?;
        let ps_snowfall = create_ps(device, HLSL_SNOWFALL)?;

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
            ps_sakura,
            ps_liquid,
            ps_cyber,
            ps_rain,
            ps_snowfall,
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
            ShaderPreset::SakuraNight => &self.ps_sakura,
            ShaderPreset::LiquidGlass => &self.ps_liquid,
            ShaderPreset::CyberGrid => &self.ps_cyber,
            ShaderPreset::RainGlass => &self.ps_rain,
            ShaderPreset::Snowfall => &self.ps_snowfall,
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

float comet_streak(float2 p, float t, float period, float offset, float seed) {
    float local_t = t + offset;
    float cycle = floor(local_t / period);
    float frac_t = frac(local_t / period);
    // Active for ~22% of each cycle so comets feel natural and uncrowded.
    float active = frac_t / 0.22;
    if (active > 1.0) return 0.0;

    float r1 = hash21(float2(cycle + seed, seed * 3.17));
    float r2 = hash21(float2(cycle * 1.7 + seed, seed * 7.91));
    float2 start = float2(lerp(-0.65, 0.75, r1), lerp(-0.46, -0.05, r2));
    float2 dir = normalize(float2(lerp(0.75, 1.0, r2), lerp(0.28, 0.55, r1)));
    float travel = 1.35;
    float2 head = start + dir * (active * travel);

    float2 rel = p - head;
    float along = dot(rel, dir);      // <= 0 along the trailing tail
    float perp = abs(dot(rel, float2(-dir.y, dir.x)));

    float tail_len = 0.28 + 0.14 * r1;
    float env = sin(active * 3.14159265);

    // Bright glowing head + soft coma halo
    float head_dist = length(rel);
    float head_glow = exp(-head_dist * 120.0) * 1.6 + exp(-head_dist * 28.0) * 0.35;

    // Tapered tail strictly behind the head
    float in_tail = step(along, 0.0) * smoothstep(-tail_len, 0.0, along);
    float taper = saturate(1.0 + along / tail_len);
    float tail_width = lerp(0.0012, 0.0055, taper);
    float tail = in_tail * exp(-perp / tail_width) * (taper * taper) * 0.95;

    return (head_glow + tail) * env;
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

    // Periodic shooting stars / comets streaking diagonally across the sky
    float c1 = comet_streak(p, u_time, 6.5, 1.2, 11.3);
    float c2 = comet_streak(p, u_time, 10.5, 5.8, 37.9);
    float c3 = comet_streak(p, u_time, 15.0, 11.4, 73.1);
    float3 comet_tint = lerp(float3(0.76, 0.90, 1.0), u_accent * 0.5 + 0.5, u_has_accent * 0.4);
    col += comet_tint * (c1 + c2 * 0.85 + c3 * 0.75);

    col += (hash21(pos.xy) - 0.5) / 255.0;
    return float4(saturate(col), 1.0);
}
"#;

const HLSL_SAKURA_NIGHT: &str = r#"
cbuffer Params : register(b0) {
    float2 u_res;
    float  u_time;
    float  u_audio;
    float3 u_accent;
    float  u_has_accent;
};

float hash21(float2 p) {
    p = frac(p * float2(127.1, 311.7));
    p += dot(p, p + 34.23);
    return frac(p.x * p.y);
}

float petal_layer(float2 p, float scale, float speed_x, float speed_y, float t, float seed) {
    float2 q = p * scale - float2(t * speed_x, t * speed_y);
    float2 id = floor(q);
    float2 gv = frac(q) - 0.5;
    float rnd = hash21(id + seed);
    if (rnd < 0.78) return 0.0;

    float2 drift = float2(
        sin(t * (1.2 + rnd * 1.5) + rnd * 20.0) * 0.22,
        cos(t * (1.0 + rnd * 1.3) + rnd * 15.0) * 0.18
    );
    float2 d = gv - drift;
    float ang = t * (1.5 + rnd * 2.5) + rnd * 30.0;
    float ca = cos(ang), sa = sin(ang);
    d = float2(d.x * ca - d.y * sa, d.x * sa + d.y * ca);
    // Elongated petal silhouette
    d.x *= 1.8;
    float r = length(d);
    return smoothstep(0.11, 0.03, r);
}

float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float aspect = u_res.x / max(u_res.y, 1.0);
    float2 p = (uv - 0.5) * float2(aspect, 1.0);

    // Moonlit night sky gradient
    float3 sky = lerp(float3(0.03, 0.05, 0.13), float3(0.10, 0.14, 0.28), uv.y);

    // Full moon + silver halo in upper right
    float2 moon_pos = float2(0.38 * aspect * 0.5, -0.22);
    float md = length(p - moon_pos);
    float moon = smoothstep(0.115, 0.108, md);
    float halo = exp(-md * 4.8) * (0.42 + u_audio * 0.15) + exp(-md * 1.9) * 0.18;
    float3 col = sky + float3(0.75, 0.85, 1.0) * halo + float3(0.95, 0.97, 1.0) * moon;

    // Layered distant mountain silhouettes
    float m1 = 0.64 + 0.06 * sin(uv.x * 5.2 + 0.8) + 0.03 * cos(uv.x * 11.4);
    float m2 = 0.74 + 0.05 * sin(uv.x * 7.8 + 2.4) + 0.025 * sin(uv.x * 15.0);
    col = lerp(col, float3(0.06, 0.09, 0.18), smoothstep(m1 - 0.008, m1 + 0.008, uv.y));
    // Soft valley mist between ridges
    col += float3(0.32, 0.42, 0.62) * exp(-abs(uv.y - (m1 + 0.05)) * 18.0) * 0.25;
    col = lerp(col, float3(0.03, 0.05, 0.11), smoothstep(m2 - 0.006, m2 + 0.006, uv.y));

    // Falling glowing cherry blossom petals (3 parallax layers, blowing left -> right)
    float t = u_time * 0.35;
    float p1 = petal_layer(p, 7.0, 1.35, 0.72, t, 3.1);
    float p2 = petal_layer(p, 12.0, 0.95, 0.52, t, 17.7);
    float p3 = petal_layer(p, 19.0, 0.60, 0.35, t, 41.3);

    float3 pink = lerp(float3(1.0, 0.74, 0.86), u_accent * 0.4 + float3(0.6, 0.45, 0.55), u_has_accent * 0.35);
    col = lerp(col, pink * 0.75, p3 * 0.65);
    col = lerp(col, pink * 0.95, p2 * 0.85);
    col = lerp(col, pink * 1.10, p1 * 0.92);

    col += (hash21(pos.xy) - 0.5) / 255.0;
    return float4(saturate(col), 1.0);
}
"#;

const HLSL_LIQUID_GLASS: &str = r#"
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
    float aspect = u_res.x / max(u_res.y, 1.0);
    float2 p = (uv - 0.5) * float2(aspect, 1.0) * 2.2;
    float t = u_time * 0.32;

    // Domain-warped fluid ripples
    float2 q = p;
    for (int i = 1; i <= 4; i++) {
        float fi = float(i);
        q.x += (0.35 / fi) * sin(fi * q.y * 1.4 + t * (0.9 + fi * 0.25));
        q.y += (0.35 / fi) * cos(fi * q.x * 1.4 - t * (0.8 + fi * 0.2));
    }

    float wave = sin(q.x * 2.4 + q.y * 2.1 + t);
    float caustic = pow(saturate(0.5 + 0.5 * cos(q.x * 3.8 - q.y * 3.2)), 5.0);

    float3 base_a = lerp(float3(0.06, 0.14, 0.28), u_accent * 0.45, u_has_accent * 0.55);
    float3 base_b = lerp(float3(0.14, 0.38, 0.58), u_accent * 0.85, u_has_accent * 0.60);
    float3 highlight = lerp(float3(0.72, 0.92, 1.0), u_accent * 0.5 + 0.5, u_has_accent * 0.4);

    float3 col = lerp(base_a, base_b, 0.5 + 0.5 * wave);
    col += highlight * caustic * (0.48 + u_audio * 0.45);
    col += float3(0.45, 0.35, 0.75) * (0.5 + 0.5 * sin(q.y * 2.0 - t)) * 0.16;

    col += (hash21(pos.xy) - 0.5) / 255.0;
    return float4(saturate(col), 1.0);
}
"#;

const HLSL_CYBER_GRID: &str = r#"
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
    float aspect = u_res.x / max(u_res.y, 1.0);
    float horizon = 0.54;
    float3 col = float3(0.0, 0.0, 0.0);

    float3 neon_pink = lerp(float3(1.0, 0.18, 0.58), u_accent, u_has_accent * 0.45);
    float3 neon_cyan = float3(0.12, 0.85, 0.98);

    if (uv.y < horizon) {
        // Retro twilight sky
        float sky_t = uv.y / horizon;
        col = lerp(float3(0.04, 0.02, 0.14), float3(0.28, 0.06, 0.34), pow(sky_t, 1.6));

        // Striped synthwave sunset sun
        float2 sp = float2((uv.x - 0.5) * aspect, uv.y - (horizon - 0.14));
        float sd = length(sp);
        float sun_r = 0.21 + u_audio * 0.015;
        if (sd < sun_r) {
            float cut = step(0.18, frac((uv.y - horizon) * 34.0)) + step(uv.y, horizon - 0.18);
            float3 sun_col = lerp(float3(1.0, 0.85, 0.28), float3(1.0, 0.16, 0.52), saturate((sp.y + sun_r) / (2.0 * sun_r)));
            col = lerp(col, sun_col, saturate(cut) * smoothstep(sun_r, sun_r - 0.008, sd));
        }
        col += neon_pink * exp(-sd * 4.5) * 0.35;

        // Silhouette mountains at horizon
        float ridge = horizon - 0.045 * abs(sin(uv.x * 9.5 + 1.2)) - 0.025 * abs(cos(uv.x * 19.0));
        col = lerp(col, float3(0.05, 0.02, 0.12), smoothstep(ridge - 0.004, ridge + 0.004, uv.y));
    } else {
        // Perspective 3D scrolling neon grid
        float depth = max(uv.y - horizon, 0.004);
        float z = 0.22 / depth;
        float gx = (uv.x - 0.5) * aspect * z * 2.2;
        float gz = z * 2.2 - u_time * 1.4;

        float line_x = abs(frac(gx - 0.5) - 0.5) / max(fwidth(gx), 0.001);
        float line_z = abs(frac(gz - 0.5) - 0.5) / max(fwidth(gz), 0.001);
        float grid = 1.0 - min(min(line_x, line_z), 1.0);
        float fade = smoothstep(0.0, 0.12, depth);

        col = float3(0.03, 0.01, 0.08);
        col += lerp(neon_pink, neon_cyan, saturate(depth * 2.0)) * grid * fade * (0.95 + u_audio * 0.5);
        col += neon_pink * exp(-depth * 18.0) * 0.65;
    }

    col += (hash21(pos.xy) - 0.5) / 255.0;
    return float4(saturate(col), 1.0);
}
"#;

const HLSL_RAIN_GLASS: &str = r#"
cbuffer Params : register(b0) {
    float2 u_res;
    float  u_time;
    float  u_audio;
    float3 u_accent;
    float  u_has_accent;
};

float hash21(float2 p) {
    p = frac(p * float2(127.1, 311.7));
    p += dot(p, p + 34.23);
    return frac(p.x * p.y);
}

float rain_streaks(float2 p, float cols, float speed, float t, float seed) {
    float2 q = float2(p.x * cols + p.y * 1.2, p.y * 3.5 - t * speed);
    float2 id = floor(q);
    float2 gv = frac(q);
    float rnd = hash21(id + seed);
    if (rnd < 0.68) return 0.0;
    float x_off = 0.2 + 0.6 * frac(rnd * 17.3);
    float dx = abs(gv.x - x_off);
    float streak = smoothstep(0.055, 0.0, dx) * smoothstep(0.0, 0.85, gv.y) * smoothstep(1.0, 0.88, gv.y);
    return streak * (0.4 + 0.6 * rnd);
}

float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float aspect = u_res.x / max(u_res.y, 1.0);
    float2 p = (uv - 0.5) * float2(aspect, 1.0);

    // Dark rainy city night base
    float3 col = lerp(float3(0.02, 0.035, 0.07), float3(0.05, 0.07, 0.12), uv.y);

    // Warm & cool out-of-focus city bokeh lights
    float2 bokeh_pos[6] = {
        float2(-0.55, 0.10), float2(-0.22, -0.05), float2(0.08, 0.16),
        float2(0.36, -0.08), float2(0.62, 0.14), float2(-0.38, 0.24)
    };
    float3 bokeh_col[6] = {
        float3(0.95, 0.55, 0.25), float3(0.25, 0.65, 0.95), float3(0.90, 0.35, 0.55),
        float3(0.30, 0.80, 0.72), float3(0.98, 0.72, 0.35), float3(0.55, 0.42, 0.95)
    };
    for (int i = 0; i < 6; i++) {
        float fi = float(i);
        float2 bp = bokeh_pos[i] + float2(sin(u_time * 0.12 + fi) * 0.04, cos(u_time * 0.10 + fi) * 0.02);
        float d = length(p - bp);
        float disc = smoothstep(0.14, 0.04, d) * (0.28 + 0.10 * sin(u_time * 0.8 + fi * 2.1));
        float3 bc = (i == 1 && u_has_accent > 0.5) ? u_accent : bokeh_col[i];
        col += bc * disc * (1.0 + u_audio * 0.35);
    }

    // Layered shimmering rain streaks
    float r1 = rain_streaks(p, 26.0, 2.8, u_time, 5.1);
    float r2 = rain_streaks(p, 44.0, 2.0, u_time, 19.4);
    float r3 = rain_streaks(p, 68.0, 1.4, u_time, 47.8);
    col += float3(0.72, 0.84, 0.98) * (r1 * 0.42 + r2 * 0.28 + r3 * 0.16);

    col += (hash21(pos.xy) - 0.5) / 255.0;
    return float4(saturate(col), 1.0);
}
"#;

const HLSL_SNOWFALL: &str = r#"
cbuffer Params : register(b0) {
    float2 u_res;
    float  u_time;
    float  u_audio;
    float3 u_accent;
    float  u_has_accent;
};

float hash21(float2 p) {
    p = frac(p * float2(127.1, 311.7));
    p += dot(p, p + 34.23);
    return frac(p.x * p.y);
}

float snow_layer(float2 p, float scale, float speed_y, float wind_x, float soft, float t, float seed) {
    float2 q = p * scale - float2(t * wind_x, t * speed_y);
    float2 id = floor(q);
    float2 gv = frac(q) - 0.5;
    float rnd = hash21(id + seed);
    if (rnd < 0.72) return 0.0;

    float2 sway = float2(
        sin(t * (0.9 + rnd * 1.1) + rnd * 25.0) * 0.26,
        cos(t * (0.7 + rnd * 0.8) + rnd * 17.0) * 0.14
    );
    float d = length(gv - sway);
    float rad = lerp(0.055, 0.125, frac(rnd * 13.7));
    return smoothstep(rad + soft, rad * 0.25, d) * lerp(0.55, 1.0, rnd);
}

float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float aspect = u_res.x / max(u_res.y, 1.0);
    float2 p = (uv - 0.5) * float2(aspect, 1.0);

    // Serene winter midnight-blue gradient
    float3 top_col = float3(0.025, 0.045, 0.105);
    float3 hor_col = lerp(float3(0.09, 0.16, 0.28), u_accent * 0.35 + float3(0.06, 0.10, 0.18), u_has_accent * 0.4);
    float3 col = lerp(top_col, hor_col, pow(uv.y, 1.35));

    // Soft moonlit winter mist glow near the horizon
    col += float3(0.45, 0.62, 0.85) * exp(-abs(uv.y - 0.72) * 8.0) * (0.18 + u_audio * 0.15);

    // Distant snow-dusted mountain silhouette
    float ridge1 = 0.73 + 0.045 * sin(uv.x * 4.6 + 1.1) + 0.02 * cos(uv.x * 11.0);
    float ridge2 = 0.82 + 0.035 * sin(uv.x * 6.8 + 3.0) + 0.015 * sin(uv.x * 16.0);
    col = lerp(col, float3(0.07, 0.11, 0.20), smoothstep(ridge1 - 0.008, ridge1 + 0.008, uv.y));
    col = lerp(col, float3(0.04, 0.07, 0.14), smoothstep(ridge2 - 0.006, ridge2 + 0.006, uv.y));

    // 4 parallax layers of drifting snowflakes (far crisp -> foreground soft bokeh)
    float t = u_time * 0.30;
    float f4 = snow_layer(p, 26.0, 0.42, 0.18, 0.02, t, 7.1);
    float f3 = snow_layer(p, 16.0, 0.65, 0.30, 0.03, t, 23.4);
    float f2 = snow_layer(p, 10.0, 0.92, 0.45, 0.05, t, 51.9);
    float f1 = snow_layer(p,  5.5, 1.35, 0.68, 0.11, t, 89.3);

    float3 snow_tint = float3(0.92, 0.96, 1.0);
    col += snow_tint * (f4 * 0.40 + f3 * 0.60 + f2 * 0.80 + f1 * 0.55);

    col += (hash21(pos.xy) - 0.5) / 255.0;
    return float4(saturate(col), 1.0);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_hlsl_shaders_compile() {
        compile_hlsl(HLSL_COMMON_VS, "vs_main", "vs_5_0").expect("VS failed");
        for (name, src) in [
            ("aurora", HLSL_AURORA),
            ("mesh", HLSL_MESH_GRADIENT),
            ("waves", HLSL_AUDIO_WAVES),
            ("starfield", HLSL_STARFIELD),
            ("sakura", HLSL_SAKURA_NIGHT),
            ("liquid", HLSL_LIQUID_GLASS),
            ("cyber", HLSL_CYBER_GRID),
            ("rain", HLSL_RAIN_GLASS),
            ("snowfall", HLSL_SNOWFALL),
        ] {
            compile_hlsl(src, "ps_main", "ps_5_0")
                .unwrap_or_else(|err| panic!("HLSL preset `{name}` failed: {err}"));
        }
    }
}
