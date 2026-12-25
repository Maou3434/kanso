//! Real-time D3D11 HLSL **iPhone / iOS 26 Liquid Glass** optical refraction pass.
//!
//! Renders rounded-rectangle SDF glass islands directly onto the composition swapchain backbuffer
//! with Snell's Law curved edge refraction, RGB chromatic dispersion, backdrop vibrancy boost,
//! sheer architectural tint, seamless ambient drop shadow, and 360° directional Fresnel caustics.

use std::ffi::c_void;
use std::rc::Rc;
use std::sync::OnceLock;

use windows::Win32::Foundation::{FreeLibrary, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BUFFER_DESC,
    D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE,
    D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAP_WRITE_DISCARD,
    D3D11_MAPPED_SUBRESOURCE, D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC,
    D3D11_SAMPLER_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT, ID3D11BlendState, ID3D11Buffer, ID3D11Device,
    ID3D11DeviceContext, ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{HRESULT, Interface, PCSTR, Result as WinResult, s, w};

use crate::layout::{GlassAppearance, Rect};

const LIQUID_GLASS_HLSL: &str = r#"
Texture2D backdropTex : register(t0);
SamplerState linearClamp : register(s0);

cbuffer GlassConstants : register(b0) {
    float4 canvas_and_tex;   // xy = canvas_pt, zw = inv_backdrop_px
    float4 pill_rect;        // xy = pill origin_pt, zw = pill size_pt
    float4 optics;           // x = radius_pt, y = bevel_pt, z = refraction, w = dispersion
    float4 blur_vib_op;      // x = blur_pt, y = vibrancy, z = shadow_alpha, w = global_opacity
    float4 tint_rgba;        // rgba
    float4 rim_rgba;         // rgba
    float4 border_rgba;      // rgb, w = border_width_pt
    float4 border_alpha_pad; // x = border_alpha, y = is_dark, zw = unused
};

struct VSOut {
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};

VSOut vs_main(uint vid : SV_VertexID) {
    VSOut o;
    float2 pos = float2((vid == 1) ? 3.0 : -1.0, (vid == 2) ? -3.0 : 1.0);
    o.pos = float4(pos, 0.0, 1.0);
    o.uv = float2(pos.x * 0.5 + 0.5, 0.5 - pos.y * 0.5);
    return o;
}

float sdRoundedBox(float2 p, float2 half_size, float r) {
    float2 q = abs(p) - half_size + r;
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

float2 sdRoundedBoxGrad(float2 p, float2 half_size, float r) {
    float eps = 0.75;
    float dx = sdRoundedBox(p + float2(eps, 0.0), half_size, r) - sdRoundedBox(p - float2(eps, 0.0), half_size, r);
    float dy = sdRoundedBox(p + float2(0.0, eps), half_size, r) - sdRoundedBox(p - float2(0.0, eps), half_size, r);
    float2 g = float2(dx, dy);
    float len = max(length(g), 1e-4);
    return g / len;
}

float3 sampleBlurred(float2 uv, float blur_pt, float2 canvas_pt) {
    float3 acc = backdropTex.SampleLevel(linearClamp, saturate(uv), 0.0).rgb;
    if (blur_pt > 0.35) {
        float2 step_uv = blur_pt / max(canvas_pt, float2(1.0, 1.0));
        acc *= 0.22;

        const float2 ring1[6] = {
            float2( 1.000,  0.000), float2( 0.500,  0.866), float2(-0.500,  0.866),
            float2(-1.000,  0.000), float2(-0.500, -0.866), float2( 0.500, -0.866)
        };
        const float2 ring2[6] = {
            float2( 0.866,  0.500), float2( 0.000,  1.000), float2(-0.866,  0.500),
            float2(-0.866, -0.500), float2( 0.000, -1.000), float2( 0.866, -0.500)
        };

        [unroll]
        for (int i = 0; i < 6; i++) {
            acc += backdropTex.SampleLevel(linearClamp, saturate(uv + ring1[i] * step_uv * 0.55), 0.0).rgb * 0.08;
            acc += backdropTex.SampleLevel(linearClamp, saturate(uv + ring2[i] * step_uv * 1.15), 0.0).rgb * 0.05;
        }
    }
    return acc;
}

float3 boostVibrancy(float3 rgb, float sat_boost, float is_dark) {
    float luma = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    float3 boosted = lerp(float3(luma, luma, luma), rgb, sat_boost);
    boosted = saturate(boosted + (is_dark > 0.5 ? 0.035 : 0.015));
    return boosted;
}

float4 ps_main(VSOut i) : SV_TARGET {
    float2 canvas_pt = canvas_and_tex.xy;
    float2 p_pt = i.uv * canvas_pt;

    float2 half_size = pill_rect.zw * 0.5;
    float2 center = pill_rect.xy + half_size;
    float2 local = p_pt - center;
    float radius = min(optics.x, min(half_size.x, half_size.y));

    float d = sdRoundedBox(local, half_size, radius);
    float global_op = blur_vib_op.w;

    // Continuous ambient shadow (no hard cutoff seam at d == 1.0)
    float2 sh_local = local - float2(0.0, 2.5);
    float d_sh = sdRoundedBox(sh_local, half_size, radius);
    float sh_a = exp(-max(d_sh, 0.0) * 0.32) * blur_vib_op.z * 0.55 * global_op;

    // Smooth anti-aliased glass silhouette mask
    float aa = 1.0 - smoothstep(-0.75, 0.75, d);
    if (aa <= 0.001) {
        if (sh_a < 0.002) discard;
        return float4(0.0, 0.0, 0.0, sh_a);
    }

    // Curved Liquid Glass lens rim profile
    float bevel = max(optics.y, 2.0);
    float edge_t = smoothstep(-bevel, 0.0, d);
    float curve = pow(edge_t, 1.85);
    float2 grad = sdRoundedBoxGrad(local, half_size, radius);

    // Snell's Law curved edge refraction + subtle center lens magnification
    float refract_px = optics.z * 26.0 * curve;
    float2 center_mag = (local / max(half_size, float2(1.0, 1.0))) * (optics.z * 2.2);
    float2 refract_uv = i.uv - (grad * refract_px + center_mag) / max(canvas_pt, float2(1.0, 1.0));

    // RGB chromatic prism dispersion along the curved bevel
    float disp_px = optics.w * 7.5 * curve;
    float2 disp_uv = (grad * disp_px) / max(canvas_pt, float2(1.0, 1.0));

    float blur_pt = blur_vib_op.x;
    // Sample the 13-tap blurred base once, then apply lightweight chromatic channel dispersion
    // (15 texture fetches instead of 39 per bevel pixel) with identical optical prism caustics.
    float3 col = sampleBlurred(refract_uv, blur_pt, canvas_pt);
    if (disp_px > 0.08) {
        float r_shift = backdropTex.SampleLevel(linearClamp, saturate(refract_uv + disp_uv), 0.0).r;
        float b_shift = backdropTex.SampleLevel(linearClamp, saturate(refract_uv - disp_uv), 0.0).b;
        float disp_mix = smoothstep(0.08, 2.5, disp_px) * 0.65;
        col.r = lerp(col.r, r_shift, disp_mix);
        col.b = lerp(col.b, b_shift, disp_mix);
    }

    // Apple-style backdrop vibrancy
    col = boostVibrancy(col, blur_vib_op.y, border_alpha_pad.y);

    // Sheer architectural tint wash
    col = lerp(col, tint_rgba.rgb, saturate(tint_rgba.a));

    // Directional 360-degree Liquid Glass Fresnel specular caustics
    float2 light_dir = normalize(float2(-0.45, -0.89));
    float ndl_top = saturate(dot(grad, light_dir));
    float ndl_bot = saturate(dot(grad, -light_dir));
    float rim_band = smoothstep(-2.4, -0.1, d) * (1.0 - smoothstep(-0.1, 0.8, d));
    float inner_sheen = pow(edge_t, 2.6) * (0.28 + 0.72 * ndl_top);
    float caustic = (rim_band * (0.35 + 0.95 * pow(ndl_top, 1.6) + 0.42 * pow(ndl_bot, 2.2)) + inner_sheen * 0.30);
    col += rim_rgba.rgb * (caustic * rim_rgba.a);

    // Subtle top-down liquid dome gloss gradient
    float dome = saturate(1.0 - (local.y + half_size.y) / max(pill_rect.w, 1.0));
    col += rim_rgba.rgb * (pow(dome, 3.0) * 0.075 * rim_rgba.a);

    // Crisp outer hairline border
    float bw = max(border_rgba.w, 0.5);
    float border_mask = smoothstep(-bw - 0.5, -bw * 0.35, d) * aa;
    col = lerp(col, border_rgba.rgb, border_mask * border_alpha_pad.x);

    // Seamless Porter-Duff source-over composite of glass over ambient drop shadow
    float glass_a = aa * global_op;
    float3 premul_rgb = saturate(col) * glass_a;
    float out_a = glass_a + sh_a * (1.0 - glass_a);
    return float4(premul_rgb, out_a);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct GlassConstants {
    canvas_and_tex: [f32; 4],
    pill_rect: [f32; 4],
    optics: [f32; 4],
    blur_vib_op: [f32; 4],
    tint_rgba: [f32; 4],
    rim_rgba: [f32; 4],
    border_rgba: [f32; 4],
    border_alpha_pad: [f32; 4],
}

/// Synthesizes a subtle ambient `BGRA8` fallback strip so glass pills always render cleanly
/// even if desktop capture fails or the desktop behind the bar is pure black.
fn synthesize_fallback_bgra(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        let ny = y as f32 / height.max(1) as f32;
        for x in 0..width {
            let nx = x as f32 / width.max(1) as f32;
            let wave = (nx * std::f32::consts::TAU).sin() * 0.5 + 0.5;
            let r = (24.0 + wave * 28.0) as u8;
            let g = (38.0 + wave * 42.0 + (1.0 - ny) * 18.0) as u8;
            let b = (62.0 + (1.0 - wave) * 48.0 + (1.0 - ny) * 20.0) as u8;
            out.extend_from_slice(&[b, g, r, 255]);
        }
    }
    out
}

/// Device-level compiled HLSL shaders and immutable D3D11 pipeline state shared across overlays.
pub struct SharedLiquidGlassPipeline {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cbuf: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    rasterizer: ID3D11RasterizerState,
    _not_send_sync: std::marker::PhantomData<*const ()>,
}

/// D3D11 optical Liquid Glass shader pass sharing the renderer's `ID3D11Device` and pipeline state.
///
/// `!Send + !Sync` because `draw_pills` mutates the dynamic constant buffer and interacts with
/// the non-thread-safe D3D11 immediate context.
pub struct LiquidGlassPass {
    pipeline: Rc<SharedLiquidGlassPipeline>,
    backdrop_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView)>,
    _not_send_sync: std::marker::PhantomData<*const ()>,
}

const D3DCOMPILE_OPTIMIZATION_LEVEL3: u32 = 1 << 15;

type D3DCompileFn = unsafe extern "system" fn(
    psrcdata: *const c_void,
    srcdatasize: usize,
    psourcename: PCSTR,
    pdefines: *const c_void,
    pinclude: *mut c_void,
    pentrypoint: PCSTR,
    ptarget: PCSTR,
    flags1: u32,
    flags2: u32,
    ppcode: *mut *mut c_void,
    pperrormsgs: *mut *mut c_void,
) -> HRESULT;

struct LibraryGuard(HMODULE);

impl Drop for LibraryGuard {
    fn drop(&mut self) {
        // SAFETY: Releases the `d3dcompiler_47.dll` module handle acquired by `LoadLibraryW`
        // after all `ID3DBlob` COM interfaces created by it have already been dropped.
        unsafe {
            let _ = FreeLibrary(self.0);
        }
    }
}

fn compile_hlsl_dynamic_raw(entry: &[u8], target: &[u8]) -> WinResult<(Vec<u8>, String)> {
    // SAFETY: Dynamically loads `d3dcompiler_47.dll`, resolves `D3DCompile`, copies bytecode and
    // any diagnostic message into owned Rust buffers, and drops both `ID3DBlob` instances strictly
    // inside the inner scope BEFORE `LibraryGuard` calls `FreeLibrary`.
    let _lib = unsafe { LibraryGuard(LoadLibraryW(w!("d3dcompiler_47.dll"))?) };
    let sym = unsafe { GetProcAddress(_lib.0, s!("D3DCompile")) }.ok_or_else(|| {
        windows::core::Error::from(HRESULT::from_win32(127)) // ERROR_PROC_NOT_FOUND
    })?;
    // SAFETY: `D3DCompile` ABI matches `windows::Win32::Graphics::Direct3D::Fxc::D3DCompile`.
    let d3d_compile: D3DCompileFn = unsafe { std::mem::transmute(sym) };

    let (bytecode, warnings) = {
        let mut raw_code: *mut c_void = std::ptr::null_mut();
        let mut raw_err: *mut c_void = std::ptr::null_mut();
        // SAFETY: Compiling embedded ASCII HLSL source via dynamically loaded `d3dcompiler_47.dll`.
        let hr = unsafe {
            d3d_compile(
                LIQUID_GLASS_HLSL.as_ptr().cast::<c_void>(),
                LIQUID_GLASS_HLSL.len(),
                PCSTR::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                PCSTR(entry.as_ptr()),
                PCSTR(target.as_ptr()),
                D3DCOMPILE_OPTIMIZATION_LEVEL3,
                0,
                &mut raw_code,
                &mut raw_err,
            )
        };
        // Wrap returned COM pointers immediately so they drop before `_lib` unloads the DLL.
        let code_blob: Option<ID3DBlob> =
            (!raw_code.is_null()).then(|| unsafe { ID3DBlob::from_raw(raw_code) });
        let err_blob: Option<ID3DBlob> =
            (!raw_err.is_null()).then(|| unsafe { ID3DBlob::from_raw(raw_err) });
        let warnings = err_blob
            .as_ref()
            .map(|b| unsafe {
                let bytes = std::slice::from_raw_parts(
                    b.GetBufferPointer().cast::<u8>(),
                    b.GetBufferSize(),
                );
                String::from_utf8_lossy(bytes).into_owned()
            })
            .unwrap_or_default();
        hr.ok()?;
        let code = code_blob.ok_or_else(|| windows::core::Error::from(HRESULT(-2147467259)))?;
        let bytes = unsafe {
            std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
                .to_vec()
        };
        (bytes, warnings)
    };
    drop(_lib);
    Ok((bytecode, warnings))
}

fn cached_shader_bytecode() -> WinResult<&'static (Vec<u8>, Vec<u8>)> {
    static SHADER_BYTECODE: OnceLock<Result<(Vec<u8>, Vec<u8>), i32>> = OnceLock::new();
    let res = SHADER_BYTECODE.get_or_init(|| {
        let vs = compile_hlsl_dynamic_raw(b"vs_main\0", b"vs_5_0\0")
            .map(|(b, _)| b)
            .map_err(|e| e.code().0)?;
        let ps = compile_hlsl_dynamic_raw(b"ps_main\0", b"ps_5_0\0")
            .map(|(b, _)| b)
            .map_err(|e| e.code().0)?;
        Ok((vs, ps))
    });
    match res {
        Ok(pair) => Ok(pair),
        Err(code) => Err(windows::core::Error::from(HRESULT(*code))),
    }
}

impl SharedLiquidGlassPipeline {
    /// Compiles (once per process, unloading `d3dcompiler_47.dll` immediately) and creates shared
    /// D3D11 Liquid Glass shaders and immutable pipeline state objects for `device`.
    pub fn new(device: &ID3D11Device) -> WinResult<Rc<Self>> {
        let (vs_bytes, ps_bytes) = cached_shader_bytecode()?;

        // SAFETY: Creating D3D11 vertex/pixel shaders, constant buffer, sampler, and alpha blend state.
        unsafe {
            let mut vs: Option<ID3D11VertexShader> = None;
            device.CreateVertexShader(vs_bytes, None, Some(&mut vs))?;
            let vs = vs.expect("vertex shader");

            let mut ps: Option<ID3D11PixelShader> = None;
            device.CreatePixelShader(ps_bytes, None, Some(&mut ps))?;
            let ps = ps.expect("pixel shader");

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<GlassConstants>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut cbuf: Option<ID3D11Buffer> = None;
            device.CreateBuffer(&cb_desc, None, Some(&mut cbuf))?;
            let cbuf = cbuf.expect("constant buffer");

            let samp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler: Option<ID3D11SamplerState> = None;
            device.CreateSamplerState(&samp_desc, Some(&mut sampler))?;
            let sampler = sampler.expect("sampler state");

            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend: Option<ID3D11BlendState> = None;
            device.CreateBlendState(&blend_desc, Some(&mut blend))?;
            let blend = blend.expect("blend state");

            let rast_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ScissorEnable: true.into(),
                ..Default::default()
            };
            let mut rasterizer: Option<ID3D11RasterizerState> = None;
            device.CreateRasterizerState(&rast_desc, Some(&mut rasterizer))?;
            let rasterizer = rasterizer.expect("rasterizer state");

            Ok(Rc::new(Self {
                vs,
                ps,
                cbuf,
                sampler,
                blend,
                rasterizer,
                _not_send_sync: std::marker::PhantomData,
            }))
        }
    }
}

impl LiquidGlassPass {
    /// Creates a Liquid Glass pass sharing an already-initialized [`SharedLiquidGlassPipeline`].
    pub fn from_shared(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        pipeline: Rc<SharedLiquidGlassPipeline>,
    ) -> Self {
        let mut this = Self {
            pipeline,
            backdrop_tex: None,
            _not_send_sync: std::marker::PhantomData,
        };
        // Pre-seed an ambient fallback strip so glass pills are never invisible before capture.
        let fallback = synthesize_fallback_bgra(64, 16);
        let _ = this.upload_backdrop(device, ctx, 64, 16, &fallback);
        this
    }

    /// Compiles the HLSL Liquid Glass shaders, initializes D3D11 state, and uploads a fallback texture.
    pub fn new(device: &ID3D11Device, ctx: &ID3D11DeviceContext) -> WinResult<Self> {
        let pipeline = SharedLiquidGlassPipeline::new(device)?;
        Ok(Self::from_shared(device, ctx, pipeline))
    }

    /// Uploads raw top-down `BGRA8` desktop pixels into the D3D11 shader resource texture.
    ///
    /// Returns `true` if the upload succeeded. On failure, any previously valid backdrop texture
    /// is left intact so transient VRAM pressure or oversized dimensions never poison live glass.
    #[must_use]
    pub fn upload_backdrop(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> bool {
        let Some(row_pitch) = width.checked_mul(4) else {
            return false;
        };
        let Some(needed) = (row_pitch as usize).checked_mul(height as usize) else {
            return false;
        };
        // Enforce D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION (16384) explicitly so adapters/WARP
        // drivers that permit >16K textures cannot allocate oversized backdrop surfaces.
        const MAX_BACKDROP_DIM: u32 = 16_384;
        if width == 0
            || height == 0
            || width > MAX_BACKDROP_DIM
            || height > MAX_BACKDROP_DIM
            || bgra.len() < needed
        {
            return false;
        }
        let reuse = self
            .backdrop_tex
            .as_ref()
            .is_some_and(|(w, h, _, _)| *w == width && *h == height);

        // SAFETY: Creating or updating our single reusable BGRA8 desktop strip texture.
        unsafe {
            if !reuse {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex: Option<ID3D11Texture2D> = None;
                if device.CreateTexture2D(&desc, None, Some(&mut tex)).is_err() {
                    return false;
                }
                let Some(tex) = tex else {
                    return false;
                };
                let mut srv: Option<ID3D11ShaderResourceView> = None;
                if device
                    .CreateShaderResourceView(&tex, None, Some(&mut srv))
                    .is_err()
                {
                    return false;
                }
                let Some(srv) = srv else {
                    return false;
                };
                // Replace the live texture ONLY after both texture and SRV creation succeeded.
                self.backdrop_tex = Some((width, height, tex, srv));
            }
            if let Some((tex_w, tex_h, ref tex, _)) = self.backdrop_tex {
                if tex_w != width || tex_h != height {
                    return false;
                }
                ctx.UpdateSubresource(tex, 0, None, bgra.as_ptr().cast::<c_void>(), row_pitch, 0);
                return true;
            }
        }
        false
    }

    /// Draws all Liquid Glass islands directly onto `rtv`. Returns `true` if pills were rendered.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_pills(
        &mut self,
        ctx: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        width_px: u32,
        height_px: u32,
        canvas_w_pt: f32,
        canvas_h_pt: f32,
        y_offset_pt: f32,
        global_opacity: f32,
        pills: &[(Rect, f32, GlassAppearance)],
    ) -> bool {
        let Some((bw, bh, _, ref srv)) = self.backdrop_tex else {
            return false;
        };
        if pills.is_empty() || global_opacity <= 0.005 {
            return true;
        }

        // SAFETY: Standard D3D11 draw pass on the active swapchain render target view.
        unsafe {
            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: width_px as f32,
                Height: height_px as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            ctx.RSSetViewports(Some(&[vp]));
            ctx.RSSetState(&self.pipeline.rasterizer);
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.OMSetBlendState(&self.pipeline.blend, None, 0xFFFF_FFFF);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&self.pipeline.vs, None);
            ctx.PSSetShader(&self.pipeline.ps, None);
            ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.pipeline.sampler.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.pipeline.cbuf.clone())]));

            let sx = width_px as f32 / canvas_w_pt.max(1.0);
            let sy = height_px as f32 / canvas_h_pt.max(1.0);
            // Ambient drop shadow decays below 0.002 by ~20 pt; pad scissor generously.
            const SHADOW_PAD_PT: f32 = 22.0;

            for &(rect, radius, app) in pills {
                if rect.w <= 0.0 || rect.h <= 0.0 {
                    continue;
                }
                let py = rect.y + y_offset_pt;
                let left = ((rect.x - SHADOW_PAD_PT) * sx).floor() as i32;
                let top = ((py - SHADOW_PAD_PT) * sy).floor() as i32;
                let right = ((rect.x + rect.w + SHADOW_PAD_PT) * sx).ceil() as i32;
                let bottom = ((py + rect.h + SHADOW_PAD_PT + 4.0) * sy).ceil() as i32;
                let scissor = RECT {
                    left: left.clamp(0, width_px as i32),
                    top: top.clamp(0, height_px as i32),
                    right: right.clamp(0, width_px as i32),
                    bottom: bottom.clamp(0, height_px as i32),
                };
                if scissor.right <= scissor.left || scissor.bottom <= scissor.top {
                    continue;
                }

                let tint = app.tint.to_f32_array();
                let rim = app.specular_rim.to_f32_array();
                let border = app.border.to_f32_array();
                let constants = GlassConstants {
                    canvas_and_tex: [
                        canvas_w_pt,
                        canvas_h_pt,
                        1.0 / (bw as f32).max(1.0),
                        1.0 / (bh as f32).max(1.0),
                    ],
                    pill_rect: [rect.x, py, rect.w, rect.h],
                    optics: [radius, app.bevel_pt, app.refraction, app.dispersion],
                    blur_vib_op: [
                        app.blur_sigma_pt,
                        app.vibrancy,
                        app.shadow_alpha,
                        global_opacity,
                    ],
                    tint_rgba: tint,
                    rim_rgba: rim,
                    border_rgba: [border[0], border[1], border[2], app.border_width],
                    border_alpha_pad: [border[3], if app.is_dark { 1.0 } else { 0.0 }, 0.0, 0.0],
                };

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if ctx
                    .Map(
                        &self.pipeline.cbuf,
                        0,
                        D3D11_MAP_WRITE_DISCARD,
                        0,
                        Some(&mut mapped),
                    )
                    .is_ok()
                {
                    std::ptr::copy_nonoverlapping(
                        &constants as *const GlassConstants,
                        mapped.pData.cast::<GlassConstants>(),
                        1,
                    );
                    ctx.Unmap(&self.pipeline.cbuf, 0);
                    ctx.RSSetScissorRects(Some(&[scissor]));
                    ctx.Draw(3, 0);
                }
            }

            // Unbind RTV/SRV/scissor cleanly before Direct2D draws on top of the same backbuffer.
            ctx.RSSetState(None);
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanso_core::RgbaColor;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    #[test]
    fn glass_constants_satisfy_d3d11_16_byte_alignment() {
        assert_eq!(std::mem::size_of::<GlassConstants>() % 16, 0);
        assert_eq!(std::mem::size_of::<GlassConstants>(), 128);
    }

    #[test]
    fn liquid_glass_pass_handles_missing_backdrop_invalid_uploads_and_scissor_draw() {
        let levels = [D3D_FEATURE_LEVEL_11_0];
        let mut dev = None;
        let mut ctx = None;
        // SAFETY: Creating a headless D3D11 device (hardware or WARP fallback) for unit testing.
        let created = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )
            .or_else(|_| {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )
            })
        };
        assert!(created.is_ok(), "D3D11 device creation must succeed");
        let dev = dev.expect("d3d device");
        let ctx = ctx.expect("d3d context");

        let mut pass = LiquidGlassPass::new(&dev, &ctx).expect("HLSL LiquidGlassPass init");

        let desc = D3D11_TEXTURE2D_DESC {
            Width: 128,
            Height: 64,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        let mut rtv = None;
        // SAFETY: Valid D3D11 texture and RTV creation on our test device.
        unsafe {
            dev.CreateTexture2D(&desc, None, Some(&mut tex))
                .expect("rtv tex");
            dev.CreateRenderTargetView(tex.as_ref().unwrap(), None, Some(&mut rtv))
                .expect("rtv");
        }
        let rtv = rtv.expect("rtv");

        let pill = (
            Rect::new(10.0, 8.0, 100.0, 44.0),
            16.0,
            GlassAppearance {
                blur_sigma_pt: 5.0,
                bevel_pt: 14.0,
                refraction: 0.7,
                dispersion: 0.25,
                vibrancy: 1.15,
                tint: RgbaColor::new(20, 24, 34, 150),
                specular_rim: RgbaColor::new(255, 255, 255, 110),
                border: RgbaColor::new(255, 255, 255, 44),
                border_width: 1.0,
                shadow_alpha: 0.35,
                is_dark: true,
            },
        );

        // LiquidGlassPass seeds a built-in ambient fallback backdrop so pills are never invisible.
        assert!(pass.draw_pills(&ctx, &rtv, 128, 64, 128.0, 64.0, 0.0, 1.0, &[pill]));

        // Invalid/zero/truncated backdrop uploads must be ignored cleanly without clearing fallback.
        assert!(!pass.upload_backdrop(&dev, &ctx, 0, 32, &[0u8; 64]));
        assert!(!pass.upload_backdrop(&dev, &ctx, 32, 0, &[0u8; 64]));
        assert!(!pass.upload_backdrop(&dev, &ctx, 32, 32, &[0u8; 16]));
        assert!(pass.draw_pills(&ctx, &rtv, 128, 64, 128.0, 64.0, 0.0, 1.0, &[pill]));

        // Valid backdrop upload enables drawing (empty pills, zero opacity, nominal, and offscreen).
        let bgra = vec![0x80u8; 64 * 32 * 4];
        assert!(pass.upload_backdrop(&dev, &ctx, 64, 32, &bgra));
        assert!(pass.draw_pills(&ctx, &rtv, 128, 64, 128.0, 64.0, 0.0, 1.0, &[]));
        assert!(pass.draw_pills(&ctx, &rtv, 128, 64, 128.0, 64.0, 0.0, 0.0, &[pill]));
        assert!(pass.draw_pills(&ctx, &rtv, 128, 64, 128.0, 64.0, 0.0, 1.0, &[pill]));
        let offscreen = (Rect::new(-500.0, -500.0, 40.0, 40.0), 8.0, pill.2);
        assert!(pass.draw_pills(&ctx, &rtv, 128, 64, 128.0, 64.0, 0.0, 1.0, &[offscreen]));

        // Failed oversized texture creation (> 16384 max D3D11 dimension) must preserve prior
        // valid backdrop texture instead of poisoning `backdrop_tex` to None.
        let oversized = vec![0u8; 32_768 * 4];
        assert!(!pass.upload_backdrop(&dev, &ctx, 32_768, 1, &oversized));
        assert_eq!(
            pass.backdrop_tex.as_ref().map(|(w, h, _, _)| (*w, *h)),
            Some((64, 32))
        );
        assert!(pass.draw_pills(&ctx, &rtv, 128, 64, 128.0, 64.0, 0.0, 1.0, &[pill]));
    }

    #[test]
    fn issue78_liquid_glass_pass_is_neither_send_nor_sync() {
        struct NotSend<T>(std::marker::PhantomData<T>);
        impl<T: Send> NotSend<T> {
            const IS_SEND: bool = true;
        }
        trait DefaultNotSend {
            const IS_SEND: bool = false;
        }
        impl<T> DefaultNotSend for NotSend<T> {}

        struct NotSync<T>(std::marker::PhantomData<T>);
        impl<T: Sync> NotSync<T> {
            const IS_SYNC: bool = true;
        }
        trait DefaultNotSync {
            const IS_SYNC: bool = false;
        }
        impl<T> DefaultNotSync for NotSync<T> {}

        assert!(NotSend::<u32>::IS_SEND);
        assert!(NotSync::<u32>::IS_SYNC);
        assert!(!NotSend::<LiquidGlassPass>::IS_SEND);
        assert!(!NotSync::<LiquidGlassPass>::IS_SYNC);
    }

    #[test]
    fn issue79_hlsl_uses_sample_level_continuous_dispersion_and_compiles_cleanly() {
        assert!(!LIQUID_GLASS_HLSL.contains("backdropTex.Sample("));
        assert!(LIQUID_GLASS_HLSL.contains("backdropTex.SampleLevel("));
        assert!(LIQUID_GLASS_HLSL.contains("smoothstep(0.08,"));

        let (ps_bytes, msg) =
            compile_hlsl_dynamic_raw(b"ps_main\0", b"ps_5_0\0").expect("ps_main must compile");
        assert!(!ps_bytes.is_empty());
        assert!(
            msg.trim().is_empty(),
            "expected zero FXC warnings for ps_main, got: {msg}"
        );
    }

    #[test]
    fn d3dcompiler_is_unloaded_after_compilation() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        let _ = cached_shader_bytecode().expect("shader bytecode must compile and cache");
        let (bytes, _) =
            compile_hlsl_dynamic_raw(b"vs_main\0", b"vs_5_0\0").expect("vs_main must compile");
        assert!(!bytes.is_empty());
        // SAFETY: Querying whether `d3dcompiler_47.dll` remains mapped in the current process.
        let loaded = unsafe { GetModuleHandleW(w!("d3dcompiler_47.dll")) };
        assert!(
            loaded.is_err(),
            "d3dcompiler_47.dll must be unloaded after HLSL compilation finishes"
        );
    }
}
