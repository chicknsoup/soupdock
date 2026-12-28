//! D3D11 + HLSL procedural live wallpaper renderer (4 built-in presets with
//! live WASAPI audio reactivity and album-art accent tinting).

use std::{mem::size_of, sync::OnceLock};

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
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC,
                D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE,
                D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
                D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DYNAMIC,
                D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT, D3D11CreateDevice, ID3D11Buffer,
                ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
                ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
                },
                DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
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
    /// Panoramic world-space offset of this monitor relative to the virtual desktop
    /// origin (normalized by reference display height), so multi-monitor setups
    /// form one expansive continuous scene instead of duplicating per display.
    pub monitor_offset: [f32; 2],
    pub display_index: f32,
    pub _pad: f32,
    /// Single panoramic world-space position of the Moon shared across all displays.
    pub moon_pos: [f32; 2],
    /// Current synodic lunar phase in `[0.0, 1.0)` (0 = New Moon, 0.5 = Full Moon).
    pub moon_phase: f32,
    pub _pad2: f32,
}

/// Hardware D3D11 device + DXGI factory used by the Shader live wallpaper
/// engine on the dedicated wallpaper thread (single-threaded, no MT lock).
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

        // SAFETY: Standard single-threaded D3D11 device creation with valid pointers.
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

        let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice returned null device"))?;
        let context = context.ok_or_else(|| anyhow!("D3D11CreateDevice returned null context"))?;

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
        let (rw, rh) = cap_shader_resolution(width, height);
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: rw,
            Height: rh,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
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
            width: rw,
            height: rh,
        })
    }
}

/// Caps internal shader render target dimensions to at most 1920x1080 while
/// preserving the display's exact aspect ratio (including portrait & ultrawide)
/// so DWM stretches cleanly via `DXGI_SCALING_STRETCH` without distortion.
fn cap_shader_resolution(width: u32, height: u32) -> (u32, u32) {
    let w = width.max(1);
    let h = height.max(1);
    let long = w.max(h) as f32;
    let short = w.min(h) as f32;
    let scale = (1920.0 / long).min(1080.0 / short).min(1.0);
    let rw = ((w as f32 * scale).round() as u32).max(1);
    let rh = ((h as f32 * scale).round() as u32).max(1);
    (rw, rh)
}

/// One monitor's swapchain and render target view.
pub struct SwapChainSurface {
    pub swapchain: IDXGISwapChain1,
    pub rtv: ID3D11RenderTargetView,
    pub width: u32,
    pub height: u32,
}

impl SwapChainSurface {
    pub fn present(&self) -> Result<()> {
        // SAFETY: Presents the rendered frame to DWM without blocking on vsync
        // since the wallpaper loop already paces to `fps_cap`.
        // `HRESULT::ok()` succeeds for `S_OK` and `DXGI_STATUS_OCCLUDED`, while
        // surfacing `DXGI_ERROR_DEVICE_REMOVED` / `DXGI_ERROR_DEVICE_RESET` so
        // the worker thread can rebuild the D3D11 runtime.
        unsafe {
            self.swapchain
                .Present(0, windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0))
                .ok()
                .context("DXGI swapchain Present failed")
        }
    }
}

/// Compiled HLSL pipelines for all 9 built-in procedural wallpaper presets.
pub struct ShaderEngine {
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
    _moon_srv: ID3D11ShaderResourceView,
    _moon_sampler: ID3D11SamplerState,
}

static VS_BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();
static PS_AURORA_BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();
static PS_MESH_BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();
static PS_WAVES_BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();
static PS_STARFIELD_BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();
static PS_SAKURA_BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();
static PS_LIQUID_BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();
static PS_CYBER_BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();
static PS_RAIN_BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();
static PS_SNOWFALL_BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();

impl ShaderEngine {
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<Self> {
        let vs_bytes = cached_bytecode(&VS_BYTECODE, HLSL_COMMON_VS, "vs_main", "vs_5_0")?;
        let mut vs = None;
        unsafe {
            device.CreateVertexShader(vs_bytes, None, Some(&mut vs))?;
        }
        let vs = vs.ok_or_else(|| anyhow!("CreateVertexShader returned null"))?;

        let ps_aurora = create_ps(device, &PS_AURORA_BYTECODE, HLSL_AURORA)?;
        let ps_mesh = create_ps(device, &PS_MESH_BYTECODE, HLSL_MESH_GRADIENT)?;
        let ps_waves = create_ps(device, &PS_WAVES_BYTECODE, HLSL_AUDIO_WAVES)?;
        let ps_starfield = create_ps(device, &PS_STARFIELD_BYTECODE, HLSL_STARFIELD)?;
        let ps_sakura = create_ps(device, &PS_SAKURA_BYTECODE, HLSL_SAKURA_NIGHT)?;
        let ps_liquid = create_ps(device, &PS_LIQUID_BYTECODE, HLSL_LIQUID_GLASS)?;
        let ps_cyber = create_ps(device, &PS_CYBER_BYTECODE, HLSL_CYBER_GRID)?;
        let ps_rain = create_ps(device, &PS_RAIN_BYTECODE, HLSL_RAIN_GLASS)?;
        let ps_snowfall = create_ps(device, &PS_SNOWFALL_BYTECODE, HLSL_SNOWFALL)?;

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

        let (moon_srv, moon_sampler) = create_moon_texture(device)?;

        // Bind invariant pipeline state once on this dedicated single-threaded context.
        // SAFETY: `vs`, `cbuffer`, `moon_srv`, and `moon_sampler` are valid D3D11 objects created on `device`.
        unsafe {
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&vs, None);
            context.PSSetConstantBuffers(0, Some(&[Some(cbuffer.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(moon_srv.clone())]));
            context.PSSetSamplers(0, Some(&[Some(moon_sampler.clone())]));
        }

        Ok(Self {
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
            _moon_srv: moon_srv,
            _moon_sampler: moon_sampler,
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
            context.PSSetShader(ps, None);
            context.Draw(3, 0);
        }

        surface.present()?;
        Ok(())
    }
}

const MOON_PNG_BYTES: &[u8] = include_bytes!("../../../../assets/moon.png");

fn decode_moon_rgba() -> Result<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(MOON_PNG_BYTES));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .context("failed to read moon.png header")?;
    let buf_size = reader
        .output_buffer_size()
        .ok_or_else(|| anyhow!("moon.png output buffer size overflow"))?;
    let mut buf = vec![0u8; buf_size];
    let info = reader
        .next_frame(&mut buf)
        .context("failed to decode moon.png frame")?;
    let src = &buf[..info.buffer_size()];
    let pixels = (info.width as usize) * (info.height as usize);
    let rgba = match info.color_type {
        png::ColorType::Rgba => src.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(pixels * 4);
            for chunk in src.as_chunks::<3>().0 {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(pixels * 4);
            for &g in src {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(pixels * 4);
            for chunk in src.as_chunks::<2>().0 {
                out.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            out
        }
        other => anyhow::bail!("unsupported moon.png color type: {other:?}"),
    };
    Ok((info.width, info.height, rgba))
}

fn create_moon_texture(
    device: &ID3D11Device,
) -> Result<(ID3D11ShaderResourceView, ID3D11SamplerState)> {
    let (width, height, rgba) = decode_moon_rgba()?;
    let tex_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init_data = D3D11_SUBRESOURCE_DATA {
        pSysMem: rgba.as_ptr().cast(),
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    };

    let mut tex = None;
    let mut srv = None;
    let mut sampler = None;
    // SAFETY: `rgba` is a valid RGBA8 buffer of `width * height * 4` bytes for `CreateTexture2D`.
    unsafe {
        device
            .CreateTexture2D(&tex_desc, Some(&init_data), Some(&mut tex))
            .context("CreateTexture2D failed for moon texture")?;
        let tex = tex.ok_or_else(|| anyhow!("CreateTexture2D returned null"))?;
        device
            .CreateShaderResourceView(&tex, None, Some(&mut srv))
            .context("CreateShaderResourceView failed for moon texture")?;

        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        device
            .CreateSamplerState(&sampler_desc, Some(&mut sampler))
            .context("CreateSamplerState failed for moon texture")?;
    }

    let srv = srv.ok_or_else(|| anyhow!("CreateShaderResourceView returned null"))?;
    let sampler = sampler.ok_or_else(|| anyhow!("CreateSamplerState returned null"))?;
    Ok((srv, sampler))
}

fn create_ps(
    device: &ID3D11Device,
    cache: &OnceLock<Vec<u8>>,
    src: &str,
) -> Result<ID3D11PixelShader> {
    let bytes = cached_bytecode(cache, src, "ps_main", "ps_5_0")?;
    let mut ps = None;
    unsafe {
        device.CreatePixelShader(bytes, None, Some(&mut ps))?;
    }
    ps.ok_or_else(|| anyhow!("CreatePixelShader returned null"))
}

fn cached_bytecode<'a>(
    slot: &'a OnceLock<Vec<u8>>,
    src: &str,
    entry: &str,
    target: &str,
) -> Result<&'a [u8]> {
    if let Some(bytes) = slot.get() {
        return Ok(bytes.as_slice());
    }
    let blob = compile_hlsl(src, entry, target)?;
    let bytes = blob_bytes(&blob).to_vec();
    Ok(slot.get_or_init(|| bytes).as_slice())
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
    float2 u_offset;
    float  u_display_idx;
    float  u_pad;
};

float hash21(float2 p) {
    p = p - floor(p * (1.0 / 2048.0)) * 2048.0;
    float3 p3 = frac(float3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return frac((p3.x + p3.y) * p3.z);
}

float wrap_angle(float a) {
    return a - 6.28318530718 * floor(a * 0.15915494309);
}

float wrap_grid(float v) {
    return v - floor(v * (1.0 / 2048.0)) * 2048.0;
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
    p.x = p.x * (u_res.x / max(u_res.y, 1.0)) + u_offset.x;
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
        float wave = sin(p.x * (1.8 + fi * 0.6) + wrap_angle(t * (1.1 + fi * 0.35) + fi * 2.1)) * 0.14;
        float n = noise(float2(p.x * 2.2 + wrap_grid(t * 0.5) + fi * 3.0, uv.y * 1.4 - wrap_grid(t * 0.2)));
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
    float2 u_offset;
    float  u_display_idx;
    float  u_pad;
};

float hash21(float2 p) {
    p = p - floor(p * (1.0 / 2048.0)) * 2048.0;
    float3 p3 = frac(float3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return frac((p3.x + p3.y) * p3.z);
}

float wrap_angle(float a) {
    return a - 6.28318530718 * floor(a * 0.15915494309);
}

float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float t = u_time * 0.28;
    float aspect = u_res.x / max(u_res.y, 1.0);
    float2 p = (uv - 0.5) * float2(aspect, 1.0) + u_offset * 0.35;

    float2 c0 = float2(sin(wrap_angle(t * 0.7)) * 0.55, cos(wrap_angle(t * 0.5)) * 0.35);
    float2 c1 = float2(cos(wrap_angle(t * 0.6 + 1.4)) * 0.60, sin(wrap_angle(t * 0.8 + 0.7)) * 0.38);
    float2 c2 = float2(sin(wrap_angle(t * 0.5 + 3.1)) * 0.45, cos(wrap_angle(t * 0.7 + 2.2)) * 0.42);
    float2 c3 = float2(cos(wrap_angle(t * 0.9 + 4.5)) * 0.50, sin(wrap_angle(t * 0.4 + 3.8)) * 0.32);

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
    float2 u_offset;
    float  u_display_idx;
    float  u_pad;
};

float hash21(float2 p) {
    p = p - floor(p * (1.0 / 2048.0)) * 2048.0;
    float3 p3 = frac(float3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return frac((p3.x + p3.y) * p3.z);
}

float wrap_angle(float a) {
    return a - 6.28318530718 * floor(a * 0.15915494309);
}

float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float2 p = uv * 2.0 - 1.0;
    p.x = p.x * (u_res.x / max(u_res.y, 1.0)) + u_offset.x * 1.4;

    float energy = max(0.12, u_audio);
    float3 col = lerp(float3(0.03, 0.03, 0.06), float3(0.06, 0.05, 0.11), 1.0 - abs(p.y));

    float3 primary = lerp(float3(0.20, 0.78, 0.95), u_accent, u_has_accent * 0.75);
    float3 secondary = lerp(float3(0.85, 0.30, 0.75), u_accent.gbr, u_has_accent * 0.55);

    for (int i = 0; i < 5; i++) {
        float fi = float(i);
        float freq = 1.6 + fi * 0.55;
        float speed = u_time * (1.1 + fi * 0.25);
        float ph1 = wrap_angle(speed + fi * 1.3);
        float ph2 = wrap_angle(-speed * 0.8);
        float amp = (0.14 + 0.32 * energy) * (1.0 - fi * 0.12);
        float y = sin(p.x * freq + ph1) * amp
                + cos(p.x * (freq * 1.7) + ph2) * amp * 0.35;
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
Texture2D    t_moon : register(t0);
SamplerState s_moon : register(s0);

cbuffer Params : register(b0) {
    float2 u_res;
    float  u_time;
    float  u_audio;
    float3 u_accent;
    float  u_has_accent;
    float2 u_offset;
    float  u_display_idx;
    float  u_pad;
    float2 u_moon_pos;
    float  u_moon_phase;
    float  u_pad2;
};

float hash21(float2 p) {
    p = p - floor(p * (1.0 / 2048.0)) * 2048.0;
    float3 p3 = frac(float3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return frac((p3.x + p3.y) * p3.z);
}

float wrap_angle(float a) {
    return a - 6.28318530718 * floor(a * 0.15915494309);
}

float wrap_grid(float v) {
    return v - floor(v * (1.0 / 2048.0)) * 2048.0;
}

float vnoise(float2 p) {
    float2 i = floor(p);
    float2 f = frac(p);
    float2 u = f * f * (3.0 - 2.0 * f);
    float a = hash21(i);
    float b = hash21(i + float2(1.0, 0.0));
    float c = hash21(i + float2(0.0, 1.0));
    float d = hash21(i + float2(1.0, 1.0));
    return lerp(lerp(a, b, u.x), lerp(c, d, u.x), u.y);
}

float fbm4(float2 p) {
    float2x2 rot = float2x2(0.80, 0.60, -0.60, 0.80);
    float v = 0.0;
    float a = 0.5;
    [unroll]
    for (int i = 0; i < 4; i++) {
        v += a * vnoise(p);
        p = mul(rot, p) * 2.03 + float2(17.1, 31.7);
        a *= 0.5;
    }
    return v;
}

// Two thin, wispy night-cloud layers in panoramic world space drifting slowly with parallax.
float thin_clouds(float2 pw, float t) {
    // High thin cirrus wisps (slower drift)
    float2 drift1 = float2(-wrap_grid(t * 0.0085), wrap_grid(t * 0.0012));
    float2 p1 = pw * float2(1.05, 2.15) + drift1;
    float warp1 = fbm4(p1 * 0.7 + float2(3.1, 7.4));
    float n1 = fbm4(p1 + float2(warp1 * 0.65, -warp1 * 0.35));
    float c1 = smoothstep(0.42, 0.82, n1);

    // Lower soft mist veil (slightly faster drift for gentle depth parallax)
    float2 drift2 = float2(-wrap_grid(t * 0.0155), wrap_grid(t * 0.0020));
    float2 p2 = pw * float2(0.70, 1.40) + drift2 + float2(19.3, -8.7);
    float n2 = fbm4(p2 + float2(warp1 * 0.40, 0.0));
    float c2 = smoothstep(0.45, 0.84, n2);

    return saturate(c1 * 0.34 + c2 * 0.38);
}

float star_layer(float2 uv, float scale, float speed, float t) {
    float2 p = uv * scale + float2(wrap_grid(t * speed), wrap_grid(t * speed * 0.25));
    float2 id = floor(p);
    float2 gv = frac(p) - 0.5;
    float rnd = hash21(id);
    if (rnd < 0.82) return 0.0;
    float2 offset = float2(hash21(id + 11.7) - 0.5, hash21(id + 29.3) - 0.5) * 0.65;
    float d = length(gv - offset);
    float twinkle = 0.65 + 0.35 * sin(wrap_angle(t * (2.0 + rnd * 5.0) + rnd * 60.0));
    float size = lerp(0.018, 0.048, frac(rnd * 17.3));
    return smoothstep(size, 0.0, d) * twinkle;
}

float comet_streak(float2 p, float t, float period, float offset, float seed) {
    float local_t = t + offset;
    float cycle = floor(local_t / period);
    float frac_t = frac(local_t / period);
    // Active for ~20% of each cycle so comets feel spontaneous.
    float active = frac_t / 0.20;
    if (active > 1.0) return 0.0;

    float r1 = hash21(float2(cycle + seed, seed * 3.17));
    float r2 = hash21(float2(cycle * 1.7 + seed, seed * 7.91));
    float r3 = hash21(float2(cycle * 2.3 + seed, seed * 13.37));

    // Randomize direction: left->right OR right->left, varied steepness.
    float dir_sign = (r3 > 0.5) ? 1.0 : -1.0;
    float2 dir = normalize(float2(dir_sign * lerp(0.55, 1.0, r2), lerp(0.22, 0.72, r1)));
    float start_x = (dir_sign > 0.0) ? lerp(-0.85, 0.25, r1) : lerp(-0.25, 0.85, r1);
    float2 start = float2(start_x, lerp(-0.48, -0.04, r2));

    float travel = lerp(1.10, 1.65, r3);
    float2 head = start + dir * (active * travel);

    float2 rel = p - head;
    float along = dot(rel, dir);      // <= 0 along the trailing tail
    float perp = abs(dot(rel, float2(-dir.y, dir.x)));

    float tail_len = 0.24 + 0.16 * r1;
    float env = sin(active * 3.14159265);

    // Bright glowing head + soft coma halo
    float head_dist = length(rel);
    float head_glow = exp(-head_dist * 125.0) * 1.55 + exp(-head_dist * 28.0) * 0.35;

    // Tapered tail strictly behind the head
    float in_tail = step(along, 0.0) * smoothstep(-tail_len, 0.0, along);
    float taper = saturate(1.0 + along / tail_len);
    float tail_width = lerp(0.0012, 0.0052, taper);
    float tail = in_tail * exp(-perp / tail_width) * (taper * taper) * 0.92;

    return (head_glow + tail) * env;
}

float3 hero_star_layer(float2 p, float t) {
    float2 q = p * 5.2 + float2(wrap_grid(t * 0.025), wrap_grid(t * 0.008));
    float2 base_id = floor(q);
    float2 base_gv = frac(q) - 0.5;
    float3 acc = float3(0.0, 0.0, 0.0);

    // Sample 3x3 neighboring cells so bright halos & diffraction spikes never
    // clip against a single grid cell's square boundary.
    [unroll]
    for (int oy = -1; oy <= 1; oy++) {
        [unroll]
        for (int ox = -1; ox <= 1; ox++) {
            float2 nb = float2(float(ox), float(oy));
            float2 id = base_id + nb;

            float cell_seed = hash21(id + 91.3);
            float life_len = lerp(5.5, 14.0, cell_seed);
            float time_shifted = t + cell_seed * 47.3;
            float cycle = floor(time_shifted / life_len);
            float life_u = frac(time_shifted / life_len);

            float rnd = hash21(id + cycle * 19.73 + 11.1);
            if (rnd < 0.72) continue;

            float2 off = float2(
                hash21(id + cycle * 31.1 + 17.1) - 0.5,
                hash21(id + cycle * 47.7 + 43.9) - 0.5
            ) * 0.62;
            float2 d = base_gv - nb - off;
            float dist = length(d);
            if (dist > 1.15) continue;

            float life_env = smoothstep(0.0, 0.18, life_u) * smoothstep(1.0, 0.80, life_u);
            float radial_fade = smoothstep(1.15, 0.25, dist);

            float f1 = lerp(1.7, 4.9, frac(rnd * 7.3));
            float f2 = lerp(3.1, 8.7, frac(rnd * 13.9));
            float f3 = lerp(0.6, 1.9, frac(rnd * 29.1));
            float tw = 0.50
                     + 0.25 * sin(wrap_angle(t * f1 + rnd * 51.0))
                     + 0.16 * sin(wrap_angle(t * f2 + rnd * 23.0))
                     + 0.09 * cos(wrap_angle(t * f3 + rnd * 89.0));
            float sparkle = saturate(tw) * life_env * radial_fade;
            float glint = pow(saturate(tw), 3.0) * life_env;

            float star_size = lerp(0.75, 1.35, frac(rnd * 19.3));
            float core = exp(-dist * (34.0 / star_size)) * 1.30 + exp(-dist * (11.0 / star_size)) * 0.34;
            float spike_len = lerp(18.0, 7.0, glint) / star_size;
            float sx = exp(-abs(d.y) * 95.0) * exp(-abs(d.x) * spike_len);
            float sy = exp(-abs(d.x) * 95.0) * exp(-abs(d.y) * spike_len);
            float2 dr = float2(d.x + d.y, d.x - d.y) * 0.7071;
            float diag = (exp(-abs(dr.y) * 125.0) * exp(-abs(dr.x) * (spike_len * 1.6))
                        + exp(-abs(dr.x) * 125.0) * exp(-abs(dr.y) * (spike_len * 1.6))) * 0.32;

            float intensity = (core + (sx + sy) * (0.45 + 0.55 * glint) + diag * glint) * sparkle;

            float temp = frac(rnd * 23.7);
            float3 tint = (temp < 0.33)
                ? float3(1.0, 0.90, 0.74)
                : ((temp < 0.66) ? float3(0.95, 0.98, 1.0) : float3(0.74, 0.88, 1.0));
            acc += tint * intensity;
        }
    }
    return acc;
}

float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float2 p = (uv - 0.5) * float2(u_res.x / max(u_res.y, 1.0), 1.0);
    float2 pw = p + u_offset;
    float t = u_time * 0.18;

    // Deep cosmos + faint nebula glow (panoramic across displays)
    float3 sky_bg = float3(0.015, 0.02, 0.045);
    float3 neb_col = lerp(float3(0.18, 0.25, 0.58), u_accent, u_has_accent * 0.6);
    float2 np = p + float2(sin(u_display_idx * 2.1) * 0.35, cos(u_display_idx * 1.7) * 0.18);
    float neb = exp(-dot(np - float2(0.25, -0.1), np - float2(0.25, -0.1)) * 2.2)
              + 0.7 * exp(-dot(np + float2(0.35, 0.18), np + float2(0.35, 0.18)) * 2.8);
    sky_bg += neb_col * neb * (0.24 + u_audio * 0.25);

    float s1 = star_layer(pw, 18.0, 0.18, t);
    float s2 = star_layer(pw, 32.0, 0.10, t + 13.0);
    float s3 = star_layer(pw, 52.0, 0.05, t + 27.0);

    float3 stars_col = float3(0.88, 0.93, 1.0) * (s1 * 0.95 + s2 * 0.65 + s3 * 0.40);

    // Larger twinkling hero stars with 4-point diffraction spikes (unique per display)
    stars_col += hero_star_layer(pw, u_time) * (0.85 + u_audio * 0.25);

    // Independent spontaneous shooting stars / comets on every display
    float ds = u_display_idx * 29.7;
    float dt_off = u_display_idx * 2.3;
    float c1 = comet_streak(p, u_time, 6.5, 1.2 + dt_off, 11.3 + ds);
    float c2 = comet_streak(p, u_time, 10.5, 5.8 + dt_off * 1.3, 37.9 + ds);
    float c3 = comet_streak(p, u_time, 15.0, 11.4 + dt_off * 0.7, 73.1 + ds);
    float3 comet_tint = lerp(float3(0.76, 0.90, 1.0), u_accent * 0.5 + 0.5, u_has_accent * 0.4);
    stars_col += comet_tint * (c1 + c2 * 0.85 + c3 * 0.75);

    // Unique panoramic Moon across all monitors with accurate lunar-calendar phase.
    // Only the sunlit crescent/gibbous face is drawn; the unlit side blends
    // transparently into the night sky without any dark silhouette cutout.
    float2 moon_rel = pw - u_moon_pos;
    float moon_dist = length(moon_rel);
    float moon_r = 0.078;
    float phase_angle = u_moon_phase * 6.28318530718;
    float fullness = 0.5 - 0.5 * cos(phase_angle);
    float halo_strength = 0.12 + 0.88 * fullness;

    float disc = smoothstep(moon_r, moon_r - 0.0024, moon_dist);
    float visible_moon = 0.0;
    float3 moon_lit = float3(0.0, 0.0, 0.0);

    if (moon_dist < moon_r * 1.04) {
        float2 muv = moon_rel / moon_r;
        float r2 = dot(muv, muv);
        float nz = sqrt(max(0.0, 1.0 - r2));
        float3 nrm = float3(muv.x, muv.y, nz);

        // Sample real lunar photograph (inset 0.492 to avoid black corner bleed at limb)
        float2 moon_uv = muv * 0.492 + 0.5;
        float3 moon_tex = t_moon.SampleLevel(s_moon, moon_uv, 0).rgb;
        float3 moon_albedo = moon_tex * float3(1.02, 0.99, 0.93);

        // Northern-hemisphere sun direction: 0 = New, 0.25 = First Qtr (right lit),
        // 0.5 = Full, 0.75 = Last Qtr (left lit), slight tilt matching mid-low latitudes.
        float3 sun_dir = normalize(float3(sin(phase_angle), -0.14, -cos(phase_angle)));
        float ndl = dot(nrm, sun_dir);

        // Soft lunar terminator mask: 0 on the unlit side (not drawn), 1 on the sunlit face.
        float lit_mask = smoothstep(-0.04, 0.14, ndl);
        float lit_shade = lerp(0.70, 1.0, pow(saturate(ndl), 0.35));
        float limb = lerp(0.84, 1.0, pow(nz, 0.28));
        moon_lit = moon_albedo * lit_shade * limb * 0.94;
        visible_moon = disc * lit_mask;
    }

    // Only the sunlit moon face occludes stars behind it; unlit side stays transparent sky.
    float3 col = sky_bg + stars_col * (1.0 - visible_moon * 0.96);
    if (visible_moon > 0.0) {
        col = lerp(col, max(col, moon_lit), visible_moon);
    }

    // Soft atmospheric lunar halo radiating smoothly without cutting a dark circle on the unlit side
    float halo = (exp(-moon_dist * 9.0) * 0.26 + exp(-moon_dist * 2.8) * 0.08) * (1.0 - visible_moon);
    float3 halo_col = lerp(float3(0.70, 0.80, 0.96), float3(0.88, 0.91, 0.98), fullness * 0.4);
    col += halo_col * halo * halo_strength;

    // Thin, slowly drifting panoramic night clouds visible across all monitors
    float clouds = thin_clouds(pw, u_time);
    col *= (1.0 - clouds * 0.24);

    float3 cloud_base = lerp(
        float3(0.18, 0.23, 0.36),
        u_accent * 0.25 + float3(0.14, 0.18, 0.30),
        u_has_accent * 0.35
    );
    float moon_scatter = (exp(-moon_dist * 2.2) * 0.52 + exp(-moon_dist * 6.0) * 0.65)
                       * halo_strength * (1.0 - visible_moon * 0.65);
    float silver_edge = clouds * (1.0 - clouds) * 3.5;
    float3 cloud_lit = cloud_base * clouds * (0.52 + u_audio * 0.12)
                     + float3(0.76, 0.86, 1.0) * moon_scatter * (clouds * 0.42 + silver_edge * 0.18);
    col += cloud_lit;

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
    float2 u_offset;
    float  u_display_idx;
    float  u_pad;
};

float hash21(float2 p) {
    p = p - floor(p * (1.0 / 2048.0)) * 2048.0;
    float3 p3 = frac(float3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return frac((p3.x + p3.y) * p3.z);
}

float wrap_angle(float a) {
    return a - 6.28318530718 * floor(a * 0.15915494309);
}

float wrap_grid(float v) {
    return v - floor(v * (1.0 / 2048.0)) * 2048.0;
}

// Returns float2(alpha, rose_grad) for a realistic notched sakura petal silhouette.
float2 sakura_petal_shape(float2 d, float soft) {
    // Normalize into [-1, 1] petal space: base at y = +1, notched top lobes at y = -1.
    float u = d.x;
    float v = d.y;
    if (abs(u) > 1.1 || abs(v) > 1.1) return float2(0.0, 0.0);

    // Teardrop width profile: narrow tapered base (+1), full rounded lobes (-0.45)
    float v_clamped = clamp(v, -0.999, 0.999);
    float width = 0.64 * clamp(1.0 - 0.52 * v, 0.08, 1.42) * sqrt(saturate(1.0 - v_clamped * v_clamped));
    // Classic V-shaped sakura notch at top center (v < -0.45)
    float un = u / 0.19;
    float notch = (v < -0.42) ? (0.30 * exp(-(un * un)) * saturate((-v - 0.42) / 0.58)) : 0.0;

    float edge_x = 1.0 - abs(u) / max(width, 0.001);
    float edge_top = v - (-0.95 + notch);
    float edge_bot = 0.95 - v;
    float mask = smoothstep(-soft, soft + 0.08, min(edge_x, min(edge_top * 2.2, edge_bot * 2.2)));
    float rose = saturate((v + 0.25) * 0.75);
    return float2(mask, rose);
}

// Smoothly changing, non-repeating horizontal wind integral so petals drift
// right, pause, or reverse direction gently over time without jumping.
float wind_integral(float t) {
    return 1.35 * sin(wrap_angle(t * 0.19))
         + 0.75 * cos(wrap_angle(t * 0.31 + 1.4))
         + 0.45 * sin(wrap_angle(t * 0.53 + 2.7));
}

float2 petal_layer(float2 p, float scale, float wind_mul, float speed_y, float soft, float density_cut, float t, float seed) {
    float wx = wind_integral(t + seed * 0.13) * wind_mul;
    float2 q = p * scale - float2(wx, wrap_grid(t * speed_y));
    float2 id = floor(q);
    float2 gv = frac(q) - 0.5;
    float rnd = hash21(id + seed);
    if (rnd < density_cut) return float2(0.0, 0.0);

    // Individual speed & flutter variation per petal within its cell
    float flutter_f = lerp(0.8, 2.2, frac(rnd * 11.7));
    float2 drift = float2(
        sin(wrap_angle(t * flutter_f + rnd * 22.0)) * 0.24,
        cos(wrap_angle(t * (flutter_f * 0.78) + rnd * 15.0)) * 0.22
    );
    float2 d = gv - drift;

    // Rotate + 3D tumbling foreshortening
    float spin = lerp(0.9, 2.8, frac(rnd * 23.1)) * (rnd > 0.94 ? -1.0 : 1.0);
    float ang = wrap_angle(t * spin + rnd * 31.4);
    float ca = cos(ang), sa = sin(ang);
    d = float2(d.x * ca - d.y * sa, d.x * sa + d.y * ca);
    float tilt = 0.38 + 0.62 * abs(cos(wrap_angle(t * (1.2 + frac(rnd * 7.1) * 2.2) + rnd * 19.0)));
    float pet_scale = lerp(5.4, 8.2, frac(rnd * 17.3));
    d = float2(d.x * pet_scale, (d.y * pet_scale) / tilt);

    return sakura_petal_shape(d, soft);
}

float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float aspect = u_res.x / max(u_res.y, 1.0);
    float2 p = (uv - 0.5) * float2(aspect, 1.0);

    // Moonlit night sky gradient
    float3 sky = lerp(float3(0.025, 0.045, 0.12), float3(0.09, 0.13, 0.27), uv.y);

    // Subtle twinkling stars in upper sky (panoramic across displays)
    float2 pw = p + u_offset;
    float2 sq = pw * 28.0;
    float sr = hash21(floor(sq));
    if (sr > 0.92 && uv.y < 0.62) {
        float sd = length(frac(sq) - 0.5);
        float tw = 0.5 + 0.5 * sin(wrap_angle(u_time * (2.0 + sr * 4.0) + sr * 40.0));
        sky += float3(0.85, 0.92, 1.0) * smoothstep(0.09, 0.0, sd) * tw * 0.65;
    }

    // Full moon on primary display so multi-monitor feels like one vast night sky
    float3 col = sky;
    if (u_display_idx < 0.5) {
        float2 moon_pos = float2(0.38 * aspect * 0.5, -0.22);
        float md = length(p - moon_pos);
        float moon = smoothstep(0.115, 0.108, md);
        float halo = exp(-md * 4.8) * (0.42 + u_audio * 0.15) + exp(-md * 1.9) * 0.18;
        col += float3(0.75, 0.85, 1.0) * halo + float3(0.95, 0.97, 1.0) * moon;
    }

    // Layered panoramic mountain silhouettes + valley mist
    float mx = uv.x + u_offset.x * 0.55;
    float m1 = 0.64 + 0.06 * sin(mx * 5.2 + 0.8) + 0.03 * cos(mx * 11.4);
    float m2 = 0.74 + 0.05 * sin(mx * 7.8 + 2.4) + 0.025 * sin(mx * 15.0);
    col = lerp(col, float3(0.06, 0.09, 0.18), smoothstep(m1 - 0.008, m1 + 0.008, uv.y));
    col += float3(0.32, 0.42, 0.62) * exp(-abs(uv.y - (m1 + 0.05)) * 18.0) * 0.25;
    col = lerp(col, float3(0.03, 0.05, 0.11), smoothstep(m2 - 0.006, m2 + 0.006, uv.y));

    // 4 sparse parallax layers with varied fall speeds & shifting wind direction
    float t = u_time * 0.34;
    float2 p4 = petal_layer(pw, 16.0, 0.45, 0.26, 0.06, 0.90, t, 63.7);
    float2 p3 = petal_layer(pw, 11.5, 0.72, 0.44, 0.05, 0.89, t, 41.3);
    float2 p2 = petal_layer(pw,  7.8, 1.05, 0.68, 0.04, 0.91, t, 17.7);
    float2 p1 = petal_layer(pw,  4.6, 1.45, 0.95, 0.22, 0.94, t,  3.1);

    float3 tip_pink = lerp(float3(1.0, 0.89, 0.94), u_accent * 0.35 + float3(0.65, 0.58, 0.62), u_has_accent * 0.3);
    float3 base_rose = lerp(float3(0.96, 0.52, 0.70), u_accent * 0.55 + float3(0.45, 0.25, 0.35), u_has_accent * 0.35);

    col = lerp(col, lerp(tip_pink, base_rose, p4.y) * 0.68, p4.x * 0.60);
    col = lerp(col, lerp(tip_pink, base_rose, p3.y) * 0.85, p3.x * 0.78);
    col = lerp(col, lerp(tip_pink, base_rose, p2.y) * 1.00, p2.x * 0.92);
    col = lerp(col, lerp(tip_pink, base_rose, p1.y) * 1.06, p1.x * 0.65);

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
    float2 u_offset;
    float  u_display_idx;
    float  u_pad;
};

float hash21(float2 p) {
    p = p - floor(p * (1.0 / 2048.0)) * 2048.0;
    float3 p3 = frac(float3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return frac((p3.x + p3.y) * p3.z);
}

float wrap_angle(float a) {
    return a - 6.28318530718 * floor(a * 0.15915494309);
}

float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float aspect = u_res.x / max(u_res.y, 1.0);
    float2 p = ((uv - 0.5) * float2(aspect, 1.0) + u_offset * 0.6) * 2.2;
    float t = u_time * 0.32;

    // Domain-warped fluid ripples
    float2 q = p;
    for (int i = 1; i <= 4; i++) {
        float fi = float(i);
        q.x += (0.35 / fi) * sin(fi * q.y * 1.4 + wrap_angle(t * (0.9 + fi * 0.25)));
        q.y += (0.35 / fi) * cos(fi * q.x * 1.4 - wrap_angle(t * (0.8 + fi * 0.2)));
    }

    float wave = sin(q.x * 2.4 + q.y * 2.1 + wrap_angle(t));
    float caustic = pow(saturate(0.5 + 0.5 * cos(q.x * 3.8 - q.y * 3.2)), 5.0);

    float3 base_a = lerp(float3(0.06, 0.14, 0.28), u_accent * 0.45, u_has_accent * 0.55);
    float3 base_b = lerp(float3(0.14, 0.38, 0.58), u_accent * 0.85, u_has_accent * 0.60);
    float3 highlight = lerp(float3(0.72, 0.92, 1.0), u_accent * 0.5 + 0.5, u_has_accent * 0.4);

    float3 col = lerp(base_a, base_b, 0.5 + 0.5 * wave);
    col += highlight * caustic * (0.48 + u_audio * 0.45);
    col += float3(0.45, 0.35, 0.75) * (0.5 + 0.5 * sin(q.y * 2.0 - wrap_angle(t))) * 0.16;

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
    float2 u_offset;
    float  u_display_idx;
    float  u_pad;
};

float hash21(float2 p) {
    p = p - floor(p * (1.0 / 2048.0)) * 2048.0;
    float3 p3 = frac(float3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return frac((p3.x + p3.y) * p3.z);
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
        float gz = z * 2.2 - frac(u_time * 1.4);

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
    float2 u_offset;
    float  u_display_idx;
    float  u_pad;
};

float hash21(float2 p) {
    p = p - floor(p * (1.0 / 2048.0)) * 2048.0;
    float3 p3 = frac(float3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return frac((p3.x + p3.y) * p3.z);
}

float wrap_angle(float a) {
    return a - 6.28318530718 * floor(a * 0.15915494309);
}

float wrap_grid(float v) {
    return v - floor(v * (1.0 / 2048.0)) * 2048.0;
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

// Fine, natural falling raindrop layer with per-drop speed, length, and slant.
float rain_layer(float2 uv, float cols, float rows, float speed, float slant, float t, float seed) {
    float2 p = float2(uv.x * cols + uv.y * slant * cols, uv.y * rows - wrap_grid(t * speed));
    float2 id = floor(p);
    float2 gv = frac(p);
    float rnd = hash21(id + seed);
    if (rnd < 0.58) return 0.0;

    // Slight per-column offset and drop length variation
    float x_pos = 0.15 + 0.70 * frac(rnd * 17.31);
    float drop_len = lerp(0.35, 0.85, frac(rnd * 31.7));
    float y_start = (1.0 - drop_len) * frac(rnd * 13.1);

    float dx = abs(gv.x - x_pos);
    float thickness = lerp(0.018, 0.042, frac(rnd * 7.9));
    float in_y = smoothstep(y_start, y_start + drop_len * 0.85, gv.y)
               * smoothstep(y_start + drop_len, y_start + drop_len * 0.88, gv.y);
    return smoothstep(thickness, 0.0, dx) * in_y * lerp(0.35, 1.0, rnd);
}

// Subtle expanding splash ripples on the wet water/ground plane at the bottom.
float water_ripples(float2 uv, float t) {
    float water_y = saturate((uv.y - 0.78) / 0.22);
    if (water_y <= 0.0) return 0.0;
    // Perspective foreshortening on the ground plane
    float2 gp = float2(uv.x * 16.0, water_y * 6.5);
    float2 id = floor(gp);
    float2 gv = frac(gp) - 0.5;
    float rnd = hash21(id + 77.3);
    if (rnd < 0.45) return 0.0;

    float cycle = frac(t * lerp(0.55, 1.05, rnd) + rnd * 19.0);
    float2 off = (float2(frac(rnd * 13.7), frac(rnd * 29.3)) - 0.5) * 0.45;
    float2 d = (gv - off) * float2(1.0, 2.4); // elliptical perspective ring
    float r = length(d);
    float ring_r = cycle * 0.42;
    float ring = exp(-abs(r - ring_r) * 48.0) * (1.0 - cycle) * smoothstep(0.0, 0.08, cycle);
    return ring * smoothstep(0.0, 0.18, water_y);
}

float4 ps_main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float t = u_time;

    // Deep stormy night sky with slow-drifting rain clouds (panoramic across displays)
    float2 ruv = float2(uv.x + u_offset.x * 0.65, uv.y);
    float n1 = noise(float2(ruv.x * 3.5 + wrap_grid(t * 0.03), ruv.y * 2.2));
    float n2 = noise(float2(ruv.x * 7.0 + wrap_grid(t * 0.05), ruv.y * 4.5 - wrap_grid(t * 0.01)));
    float clouds = n1 * 0.65 + n2 * 0.35;

    float3 sky_top = float3(0.015, 0.024, 0.046);
    float3 sky_hor = lerp(float3(0.045, 0.070, 0.115), u_accent * 0.25 + float3(0.035, 0.055, 0.095), u_has_accent * 0.35);
    float3 col = lerp(sky_top, sky_hor, pow(saturate(uv.y / 0.78), 1.4));
    col += float3(0.04, 0.06, 0.09) * clouds * smoothstep(0.80, 0.10, uv.y);

    // Subtle distant lightning sheet flash in the clouds every ~11s
    float l_cycle = frac((t + u_display_idx * 3.7) / 11.5);
    float ld1 = (l_cycle - 0.12) * 42.0;
    float ld2 = (l_cycle - 0.145) * 55.0;
    float flash = exp(-(ld1 * ld1)) * 0.55
                + exp(-(ld2 * ld2)) * 0.35;
    col += float3(0.32, 0.42, 0.62) * flash * clouds * smoothstep(0.75, 0.05, uv.y);

    // Distant dark rain-soaked horizon hills & soft ambient mist
    float ridge = 0.76 + 0.025 * sin(ruv.x * 5.0 + 0.6) + 0.012 * cos(ruv.x * 13.0);
    float is_ground = smoothstep(ridge - 0.006, ridge + 0.006, uv.y);
    float3 ground_col = lerp(float3(0.018, 0.026, 0.045), float3(0.032, 0.046, 0.075), saturate((uv.y - 0.76) / 0.24));
    col = lerp(col, ground_col, is_ground);
    // Soft low rain mist along the horizon
    col += float3(0.10, 0.15, 0.22) * exp(-abs(uv.y - 0.77) * 20.0) * (0.45 + u_audio * 0.25);

    // 4 realistic parallax layers of falling night rain (subtle wind slant)
    float slant = 0.11 + 0.03 * sin(wrap_angle(t * 0.25));
    float r_far  = rain_layer(ruv, 110.0, 4.5, 4.2, slant, t, 11.3);
    float r_mid1 = rain_layer(ruv,  72.0, 3.6, 5.8, slant, t, 29.7);
    float r_mid2 = rain_layer(ruv,  46.0, 2.8, 7.6, slant, t, 53.1);
    float r_near = rain_layer(ruv,  26.0, 2.1, 9.8, slant, t, 83.9);

    float3 rain_tint = float3(0.68, 0.78, 0.90);
    float rain = r_far * 0.14 + r_mid1 * 0.22 + r_mid2 * 0.32 + r_near * 0.42;
    col += rain_tint * rain * (0.85 + flash * 0.75 + u_audio * 0.20);

    // Expanding raindrop ripples on the wet ground/water plane
    float rip = water_ripples(ruv, t);
    col += float3(0.42, 0.56, 0.72) * rip * (0.45 + flash * 0.5);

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
    float2 u_offset;
    float  u_display_idx;
    float  u_pad;
};

float hash21(float2 p) {
    p = p - floor(p * (1.0 / 2048.0)) * 2048.0;
    float3 p3 = frac(float3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return frac((p3.x + p3.y) * p3.z);
}

float wrap_angle(float a) {
    return a - 6.28318530718 * floor(a * 0.15915494309);
}

float wrap_grid(float v) {
    return v - floor(v * (1.0 / 2048.0)) * 2048.0;
}

float snow_layer(float2 p, float scale, float speed_y, float wind_x, float soft, float t, float seed) {
    float2 q = p * scale - float2(wrap_grid(t * wind_x), wrap_grid(t * speed_y));
    float2 id = floor(q);
    float2 gv = frac(q) - 0.5;
    float rnd = hash21(id + seed);
    if (rnd < 0.72) return 0.0;

    float2 sway = float2(
        sin(wrap_angle(t * (0.9 + rnd * 1.1) + rnd * 25.0)) * 0.26,
        cos(wrap_angle(t * (0.7 + rnd * 0.8) + rnd * 17.0)) * 0.14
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

    // Distant snow-dusted mountain silhouette (panoramic across displays)
    float2 pw = p + u_offset;
    float sx = uv.x + u_offset.x * 0.6;
    float ridge1 = 0.73 + 0.045 * sin(sx * 4.6 + 1.1) + 0.02 * cos(sx * 11.0);
    float ridge2 = 0.82 + 0.035 * sin(sx * 6.8 + 3.0) + 0.015 * sin(sx * 16.0);
    col = lerp(col, float3(0.07, 0.11, 0.20), smoothstep(ridge1 - 0.008, ridge1 + 0.008, uv.y));
    col = lerp(col, float3(0.04, 0.07, 0.14), smoothstep(ridge2 - 0.006, ridge2 + 0.006, uv.y));

    // 4 parallax layers of drifting snowflakes (far crisp -> foreground soft bokeh)
    float t = u_time * 0.30;
    float f4 = snow_layer(pw, 26.0, 0.42, 0.18, 0.02, t, 7.1);
    float f3 = snow_layer(pw, 16.0, 0.65, 0.30, 0.03, t, 23.4);
    float f2 = snow_layer(pw, 10.0, 0.92, 0.45, 0.05, t, 51.9);
    float f1 = snow_layer(pw,  5.5, 1.35, 0.68, 0.11, t, 89.3);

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
        if let Err(err) = compile_hlsl(HLSL_COMMON_VS, "vs_main", "vs_5_0") {
            panic!("HLSL VS failed: {err}");
        }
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

    #[test]
    fn moon_png_decodes_cleanly() {
        let (w, h, rgba) = decode_moon_rgba()
            .unwrap_or_else(|err| panic!("embedded moon.png should decode: {err}"));
        assert_eq!((w, h), (512, 512));
        assert_eq!(rgba.len(), (w * h * 4) as usize);
    }

    #[test]
    fn cap_shader_resolution_preserves_aspect_ratio() {
        assert_eq!(cap_shader_resolution(1920, 1080), (1920, 1080));
        assert_eq!(cap_shader_resolution(1280, 720), (1280, 720));
        assert_eq!(cap_shader_resolution(3840, 2160), (1920, 1080));
        assert_eq!(cap_shader_resolution(2560, 1440), (1920, 1080));
        assert_eq!(cap_shader_resolution(1440, 2560), (1080, 1920));
        assert_eq!(cap_shader_resolution(3440, 1440), (1920, 804));
    }
}
