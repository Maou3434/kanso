//! Native Windows **Direct3D 11 + Direct2D + DirectWrite + DirectComposition** renderer.
//!
//! Designed for ultra-low RAM (`~23–37 MB` resident) and true iOS-style Liquid Glass:
//! - Exact-sized `DXGI_ALPHA_MODE_PREMULTIPLIED` swapchain bound to `IDCompositionVisual`
//! - Real-time D3D11 HLSL Liquid Glass optical refraction pass with ambient fallback
//! - Reused `ID2D1SolidColorBrush` (zero per-draw COM brush churn)
//! - DirectWrite `IDWriteTextLayout` measurement + OpenType `'tnum'` tabular figures
//! - Automatic `D2DERR_RECREATE_TARGET` / `DXGI_ERROR_DEVICE_REMOVED` recovery

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::rc::Rc;

use kanso_core::RgbaColor;
use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, HWND};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BEZIER_SEGMENT,
    D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED,
    D2D1_FIGURE_END_OPEN, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_LARGE, D2D1_ARC_SIZE_SMALL,
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_CAP_STYLE_ROUND, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_ELLIPSE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_INTERPOLATION_MODE_LINEAR, D2D1_LINE_JOIN_ROUND,
    D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES1, D2D1_SWEEP_DIRECTION_CLOCKWISE,
    D2D1CreateFactory, ID2D1Bitmap1, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1,
    ID2D1SolidColorBrush, ID2D1StrokeStyle,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_FEATURE, DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection,
    IDWriteTextFormat, IDWriteTextLayout, IDWriteTypography,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_DRIVER_INTERNAL_ERROR, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIDevice3,
    IDXGIFactory2, IDXGISurface, IDXGISwapChain1,
};
use windows::core::{BOOL, HRESULT, Interface, PCWSTR, Result as WinResult};
use windows_numerics::{Matrix3x2, Vector2};

use crate::layout::{
    DrawCmd, GlassAppearance, Rect, TextAlign, TextFont, TextStyle, VectorShape, estimate_text_size,
};
use crate::liquid_glass::{LiquidGlassPass, SharedLiquidGlassPipeline};

#[inline]
fn to_d2d_color(c: RgbaColor, opacity_scale: f32) -> D2D1_COLOR_F {
    let [r, g, b, a] = c.to_f32_array();
    D2D1_COLOR_F {
        r,
        g,
        b,
        a: (a * opacity_scale).clamp(0.0, 1.0),
    }
}

#[inline]
fn to_d2d_rect(r: Rect) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.x,
        top: r.y,
        right: r.x + r.w,
        bottom: r.y + r.h,
    }
}

/// Returns `true` for Direct2D / DXGI error codes that indicate GPU device loss,
/// driver reset/hang, or render-target recreation requiring full pipeline rebuild.
#[inline]
#[must_use]
pub fn is_device_lost(hr: HRESULT) -> bool {
    hr == D2DERR_RECREATE_TARGET
        || hr == DXGI_ERROR_DEVICE_REMOVED
        || hr == DXGI_ERROR_DEVICE_RESET
        || hr == DXGI_ERROR_DEVICE_HUNG
        || hr == DXGI_ERROR_DRIVER_INTERNAL_ERROR
}

/// One-shot fault injection points used to verify device-loss, resize-failure,
/// and adapter/display-change recovery deterministically without crashing the host GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RendererFault {
    /// Fail the next Direct2D `EndDraw` with the given `HRESULT` (e.g. `D2DERR_RECREATE_TARGET`).
    EndDraw(HRESULT),
    /// Fail the next DXGI `SwapChain::Present` with the given `HRESULT` (e.g. `DXGI_ERROR_DEVICE_REMOVED`).
    Present(HRESULT),
    /// Fail the next DXGI `SwapChain::ResizeBuffers` with the given `HRESULT`.
    ResizeBuffers(HRESULT),
    /// Fail the next `GpuResources::create` attempt during recovery (simulating transient driver restart).
    DeviceCreateOnce(HRESULT),
    /// Simulate a non-current `IDXGIFactory2` (`IsCurrent() == false`) after an adapter/display change.
    StaleDisplayAdapter,
}

#[derive(Hash, PartialEq, Eq, Clone, Copy)]
struct TextFormatKey {
    size_tenths: u32,
    weight: u16,
    align: u8,
    font: TextFont,
}

/// Shared process-wide (UI-thread) Direct3D 11 + Direct2D + DirectWrite + DirectComposition
/// device bundle owned by [`SharedGpuContext`].
///
/// Fields are declared in child-before-parent order so Rust releases dependent COM factories
/// and shaders before their owning DXGI/D3D11 device.
struct SharedDeviceState {
    liquid_glass_pipeline: Option<Rc<SharedLiquidGlassPipeline>>,
    dcomp: IDCompositionDevice,
    d2d_device: ID2D1Device,
    d2d_factory: ID2D1Factory1,
    dxgi_factory: IDXGIFactory2,
    d3d_ctx: ID3D11DeviceContext,
    d3d_device: ID3D11Device,
}

impl SharedDeviceState {
    fn create() -> WinResult<Self> {
        // SAFETY: Initializing one shared D3D11, Direct2D, and DirectComposition device stack.
        unsafe {
            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut d3d_device: Option<ID3D11Device> = None;
            let mut d3d_ctx: Option<ID3D11DeviceContext> = None;
            let hr = D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut d3d_device),
                None,
                Some(&mut d3d_ctx),
            );
            if hr.is_err() {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut d3d_device),
                    None,
                    Some(&mut d3d_ctx),
                )?;
            }
            let d3d_device = d3d_device.expect("D3D11 device created");
            let d3d_ctx = d3d_ctx.expect("D3D11 immediate context created");
            let dxgi_device: IDXGIDevice = d3d_device.cast()?;
            let dxgi_adapter = dxgi_device.GetAdapter()?;
            let dxgi_factory: IDXGIFactory2 = dxgi_adapter.GetParent()?;

            let d2d_factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d2d_device = d2d_factory.CreateDevice(&dxgi_device)?;
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi_device)?;
            let liquid_glass_pipeline = SharedLiquidGlassPipeline::new(&d3d_device).ok();

            Ok(Self {
                liquid_glass_pipeline,
                dcomp,
                d2d_device,
                d2d_factory,
                dxgi_factory,
                d3d_ctx,
                d3d_device,
            })
        }
    }

    fn is_adapter_stale_or_removed(&self) -> bool {
        // SAFETY: Querying DXGI factory currency and D3D11 device-removed status on live COM handles.
        unsafe {
            !self.dxgi_factory.IsCurrent().as_bool()
                || self.d3d_device.GetDeviceRemovedReason().is_err()
        }
    }

    fn trim(&self) {
        // SAFETY: Calls `IDXGIDevice3::Trim()` so DXGI/D3D11 releases idle driver scratch buffers.
        unsafe {
            if let Ok(dxgi3) = self.d3d_device.cast::<IDXGIDevice3>() {
                dxgi3.Trim();
            }
        }
    }
}

struct SharedGpuInner {
    device: Option<SharedDeviceState>,
    dwrite: IDWriteFactory,
    tabular_typography: Option<IDWriteTypography>,
    /// Resolved native Windows system icon font (`Segoe Fluent Icons` on Win11, `Segoe MDL2 Assets` fallback).
    icon_font_family: Vec<u16>,
    generation: u64,
}

/// UI-thread shared D3D11 + Direct2D + DirectWrite + DirectComposition context reused across
/// all Kanso overlays (`Taskbar`, `Notch`, `Quick Search`, `Studio`) to avoid multiplying
/// WDDM driver stacks and shader states.
#[derive(Clone)]
pub struct SharedGpuContext(Rc<RefCell<SharedGpuInner>>);

impl SharedGpuContext {
    /// Creates a new shared GPU/DirectWrite/DirectComposition context.
    pub fn new() -> WinResult<Self> {
        let device = SharedDeviceState::create()?;
        // SAFETY: Initializing DirectWrite factory, OpenType `'tnum'`, and probing system icon font.
        let (dwrite, tabular_typography, icon_font_family) = unsafe {
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let typo = dwrite.CreateTypography().ok();
            if let Some(ref t) = typo {
                let _ = t.AddFontFeature(DWRITE_FONT_FEATURE {
                    nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES,
                    parameter: 1,
                });
            }
            let fluent_w: Vec<u16> = "Segoe Fluent Icons\0".encode_utf16().collect();
            let mut has_fluent = false;
            let mut col: Option<IDWriteFontCollection> = None;
            if dwrite.GetSystemFontCollection(&mut col, false).is_ok()
                && let Some(c) = col
            {
                let mut idx = 0u32;
                let mut exists = BOOL(0);
                if c.FindFamilyName(PCWSTR(fluent_w.as_ptr()), &mut idx, &mut exists)
                    .is_ok()
                    && exists.as_bool()
                {
                    has_fluent = true;
                }
            }
            let icon_family = if has_fluent {
                fluent_w
            } else {
                "Segoe MDL2 Assets\0".encode_utf16().collect()
            };
            (dwrite, typo, icon_family)
        };
        Ok(Self(Rc::new(RefCell::new(SharedGpuInner {
            device: Some(device),
            dwrite,
            tabular_typography,
            icon_font_family,
            generation: 1,
        }))))
    }

    /// Returns the monotonic device-generation counter incremented on every shared device rebuild.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.0.borrow().generation
    }

    /// Calls `IDXGIDevice3::Trim()` to release idle driver scratch memory without affecting state.
    pub fn trim(&self) {
        if let Some(ref dev) = self.0.borrow().device {
            dev.trim();
        }
    }

    fn recreate_device(&self) -> WinResult<u64> {
        // Release the prior shared device first so DXGI/DComp handles tear down cleanly.
        self.0.borrow_mut().device = None;
        let new_dev = SharedDeviceState::create()?;
        let mut inner = self.0.borrow_mut();
        inner.device = Some(new_dev);
        inner.generation = inner.generation.saturating_add(1);
        Ok(inner.generation)
    }

    fn drop_device(&self) {
        self.0.borrow_mut().device = None;
    }

    fn has_device(&self) -> bool {
        self.0.borrow().device.is_some()
    }
}

/// Per-window GPU/DirectComposition resources bound to a shared [`SharedGpuContext`].
///
/// Fields are declared in child-before-parent order so dependent surfaces and visuals drop
/// before their swapchain and owning device context.
struct GpuResources {
    liquid_glass: Option<LiquidGlassPass>,
    target_bitmap: Option<ID2D1Bitmap1>,
    rtv: Option<ID3D11RenderTargetView>,
    solid_brush: ID2D1SolidColorBrush,
    round_stroke: Option<ID2D1StrokeStyle>,
    dc: ID2D1DeviceContext,
    dcomp_visual: IDCompositionVisual,
    dcomp_target: IDCompositionTarget,
    swap_chain: IDXGISwapChain1,
    dcomp: IDCompositionDevice,
    dxgi_factory: IDXGIFactory2,
    d3d_ctx: ID3D11DeviceContext,
    d3d_device: ID3D11Device,
}

impl Drop for GpuResources {
    fn drop(&mut self) {
        // SAFETY: Explicitly unbind D2D/D3D11 render targets and detach DirectComposition
        // visual/target from the HWND before releasing COM references so a subsequent
        // `CreateTargetForHwnd` during device-loss recovery never collides with a stale tree.
        unsafe {
            self.dc.SetTarget(None);
            self.target_bitmap = None;
            self.rtv = None;
            self.d3d_ctx.OMSetRenderTargets(None, None);
            self.liquid_glass = None;
            let _ = self.dcomp_visual.SetContent(None);
            let _ = self.dcomp_target.SetRoot(None);
            let _ = self.dcomp.Commit();
            self.d3d_ctx.Flush();
        }
    }
}

impl GpuResources {
    fn create_from_shared(
        shared: &SharedDeviceState,
        hwnd: HWND,
        width_px: u32,
        height_px: u32,
        scale: f32,
        enable_liquid_glass: bool,
    ) -> WinResult<Self> {
        // SAFETY: Creating per-HWND composition swapchain, D2D context, and DComp target on shared devices.
        unsafe {
            let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width_px,
                Height: height_px,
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
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };
            let swap_chain = shared.dxgi_factory.CreateSwapChainForComposition(
                &shared.d3d_device,
                &sc_desc,
                None,
            )?;

            let dc = shared
                .d2d_device
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let solid_brush = dc.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 1.0,
                },
                None,
            )?;

            let round_stroke = shared
                .d2d_factory
                .CreateStrokeStyle(
                    &D2D1_STROKE_STYLE_PROPERTIES1 {
                        startCap: D2D1_CAP_STYLE_ROUND,
                        endCap: D2D1_CAP_STYLE_ROUND,
                        lineJoin: D2D1_LINE_JOIN_ROUND,
                        ..Default::default()
                    },
                    None,
                )
                .ok()
                .and_then(|s| s.cast::<ID2D1StrokeStyle>().ok());

            let dcomp_target = shared.dcomp.CreateTargetForHwnd(hwnd, true)?;
            let dcomp_visual = shared.dcomp.CreateVisual()?;
            dcomp_visual.SetContent(&swap_chain)?;
            dcomp_target.SetRoot(&dcomp_visual)?;
            shared.dcomp.Commit()?;

            let liquid_glass = if enable_liquid_glass {
                shared
                    .liquid_glass_pipeline
                    .as_ref()
                    .map(|pipe| {
                        LiquidGlassPass::from_shared(
                            &shared.d3d_device,
                            &shared.d3d_ctx,
                            Rc::clone(pipe),
                        )
                    })
                    .or_else(|| LiquidGlassPass::new(&shared.d3d_device, &shared.d3d_ctx).ok())
            } else {
                None
            };

            let mut res = Self {
                liquid_glass,
                target_bitmap: None,
                rtv: None,
                solid_brush,
                round_stroke,
                dc,
                dcomp_visual,
                dcomp_target,
                swap_chain,
                dcomp: shared.dcomp.clone(),
                dxgi_factory: shared.dxgi_factory.clone(),
                d3d_ctx: shared.d3d_ctx.clone(),
                d3d_device: shared.d3d_device.clone(),
            };
            res.bind_swapchain_target(scale)?;
            Ok(res)
        }
    }

    fn is_adapter_stale_or_removed(&self) -> bool {
        // SAFETY: Querying DXGI factory currency and D3D11 device-removed status on live COM handles.
        unsafe {
            !self.dxgi_factory.IsCurrent().as_bool()
                || self.d3d_device.GetDeviceRemovedReason().is_err()
        }
    }

    fn bind_swapchain_target(&mut self, scale: f32) -> WinResult<()> {
        // SAFETY: Binding backbuffer 0 of our composition swapchain for both D3D11 RTV and D2D1.
        unsafe {
            self.dc.SetTarget(None);
            self.target_bitmap = None;
            self.rtv = None;

            let backbuf_tex: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            self.d3d_device
                .CreateRenderTargetView(&backbuf_tex, None, Some(&mut rtv))?;
            self.rtv = rtv;

            let surface: IDXGISurface = backbuf_tex.cast()?;
            let dpi = 96.0 * scale;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ..Default::default()
            };
            let bmp = self
                .dc
                .CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
            self.dc.SetTarget(&bmp);
            self.dc.SetDpi(dpi, dpi);
            self.target_bitmap = Some(bmp);
            Ok(())
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TextCacheKey {
    text: String,
    size_tenths: u32,
    weight: u16,
    align: u8,
    tabular_nums: bool,
    font: TextFont,
}

const MAX_TEXT_LAYOUT_CACHE: usize = 256;
const MAX_ICON_CACHE: usize = 256;
const MAX_TEXT_FORMAT_CACHE: usize = 64;

/// Hardware-accelerated D3D11 Liquid Glass + Direct2D + DirectComposition overlay renderer.
pub struct D2dOverlayRenderer {
    hwnd: HWND,
    /// Declared BEFORE `gpu` so `ID2D1Bitmap1` icon textures always drop before their owning D2D/D3D11 device.
    icon_cache: HashMap<String, ID2D1Bitmap1>,
    /// FIFO insertion order for bounded eviction of `icon_cache` and `icon_recovery_store`.
    icon_order: VecDeque<String>,
    gpu: Option<GpuResources>,
    shared: SharedGpuContext,
    device_gen: u64,
    enable_liquid_glass: bool,
    /// Lightweight premultiplied-BGRA copy retained only so icons survive GPU device-lost recovery.
    icon_recovery_store: HashMap<String, (u32, Vec<u8>)>,
    text_formats: HashMap<TextFormatKey, IDWriteTextFormat>,
    /// Cached DirectWrite layouts + measured `(w, h)` so `measure_text` and `draw_text`
    /// reuse the same COM object instead of allocating UTF-16 + `IDWriteTextLayout` twice per label.
    text_layout_cache: HashMap<TextCacheKey, (IDWriteTextLayout, f32, f32)>,
    utf16_scratch: Vec<u16>,
    pill_scratch: Vec<(Rect, f32, GlassAppearance)>,
    width_px: u32,
    height_px: u32,
    scale: f32,
    recovery_count: u64,
    pending_fault: Option<RendererFault>,
}

impl Drop for D2dOverlayRenderer {
    fn drop(&mut self) {
        self.icon_cache.clear();
        self.gpu = None;
    }
}

impl D2dOverlayRenderer {
    /// Creates a renderer returning a structured [`crate::UiError`] classifying invalid
    /// dimensions, device-lost HRESULTs, and initialization failures.
    pub fn try_new_ui(
        hwnd: HWND,
        width_px: u32,
        height_px: u32,
        scale: f32,
    ) -> Result<Self, crate::UiError> {
        if width_px == 0 || height_px == 0 {
            return Err(crate::UiError::InvalidDimensions {
                width: width_px,
                height: height_px,
            });
        }
        Self::new(hwnd, width_px, height_px, scale).map_err(|err| {
            let code = err.code().0;
            let mapped = crate::UiError::from_hresult("renderer_init", code);
            if matches!(mapped, crate::UiError::DeviceLost { .. }) {
                mapped
            } else {
                crate::UiError::GpuDeviceInit {
                    context: "renderer_init",
                    code: Some(code),
                }
            }
        })
    }

    /// Creates a new D3D11 + Liquid Glass + Direct2D + DirectComposition pipeline attached to `hwnd`.
    pub fn new(hwnd: HWND, width_px: u32, height_px: u32, scale: f32) -> WinResult<Self> {
        let shared = SharedGpuContext::new()?;
        Self::new_with_shared(shared, hwnd, width_px, height_px, scale, true)
    }

    /// Creates a lightweight per-HWND renderer reusing an existing [`SharedGpuContext`].
    ///
    /// Pass `enable_liquid_glass = false` for non-glass windows (e.g. Kanso Studio) to skip
    /// allocating a `LiquidGlassPass` and backdrop texture.
    pub fn new_with_shared(
        shared: SharedGpuContext,
        hwnd: HWND,
        width_px: u32,
        height_px: u32,
        scale: f32,
        enable_liquid_glass: bool,
    ) -> WinResult<Self> {
        let width_px = width_px.max(1);
        let height_px = height_px.max(1);
        let scale = scale.max(1.0);

        let (gpu, device_gen) = {
            let inner = shared.0.borrow();
            let dev = match inner.device {
                Some(ref d) => d,
                None => {
                    drop(inner);
                    let _ = shared.recreate_device()?;
                    return Self::new_with_shared(
                        shared,
                        hwnd,
                        width_px,
                        height_px,
                        scale,
                        enable_liquid_glass,
                    );
                }
            };
            let g = GpuResources::create_from_shared(
                dev,
                hwnd,
                width_px,
                height_px,
                scale,
                enable_liquid_glass,
            )?;
            (g, inner.generation)
        };

        Ok(Self {
            hwnd,
            icon_cache: HashMap::new(),
            icon_order: VecDeque::new(),
            gpu: Some(gpu),
            shared,
            device_gen,
            enable_liquid_glass,
            icon_recovery_store: HashMap::new(),
            text_formats: HashMap::new(),
            text_layout_cache: HashMap::new(),
            utf16_scratch: Vec::with_capacity(128),
            pill_scratch: Vec::with_capacity(8),
            width_px,
            height_px,
            scale,
            recovery_count: 0,
            pending_fault: None,
        })
    }

    /// Returns a clone of the underlying [`SharedGpuContext`].
    #[must_use]
    pub fn shared_context(&self) -> SharedGpuContext {
        self.shared.clone()
    }

    /// Trims idle DXGI/D3D11 driver scratch memory on the shared GPU device.
    pub fn trim(&self) {
        self.shared.trim();
    }

    /// Evicts cached icons not present in `live_keys` (keeping `icon_cache`, `icon_recovery_store`,
    /// and `icon_order` strictly synchronized) to avoid pinning BGRA copies of closed apps.
    pub fn prune_inactive_icons(&mut self, live_keys: &HashSet<&str>) {
        if self.icon_recovery_store.is_empty() && self.icon_cache.is_empty() {
            return;
        }
        self.icon_cache
            .retain(|k, _| live_keys.contains(k.as_str()));
        self.icon_recovery_store
            .retain(|k, _| live_keys.contains(k.as_str()));
        self.icon_order
            .retain(|k| self.icon_recovery_store.contains_key(k));
    }

    /// Arms a one-shot fault-injection trigger for device-loss / resize / display-change verification.
    pub fn inject_fault(&mut self, fault: RendererFault) {
        self.pending_fault = Some(fault);
    }

    /// Returns how many times the GPU/DirectComposition pipeline has been recreated after recovery.
    #[must_use]
    pub fn recovery_count(&self) -> u64 {
        self.recovery_count
    }

    /// Returns `true` when the GPU device and bound swapchain render targets are healthy and ready.
    #[must_use]
    pub fn is_device_ready(&self) -> bool {
        self.gpu
            .as_ref()
            .is_some_and(|g| g.rtv.is_some() && g.target_bitmap.is_some())
    }

    /// Returns the renderer's committed physical pixel dimensions `(width_px, height_px)`.
    #[must_use]
    pub fn dimensions_px(&self) -> (u32, u32) {
        (self.width_px, self.height_px)
    }

    /// Returns the renderer's committed DPI scale factor.
    #[must_use]
    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// Returns `true` when the D3D11 HLSL Liquid Glass pass compiled and initialized successfully.
    #[must_use]
    pub fn has_liquid_glass(&self) -> bool {
        self.gpu.as_ref().is_some_and(|g| g.liquid_glass.is_some())
    }

    /// Returns the active DXGI adapter description string (e.g. GPU model or WARP software adapter).
    #[must_use]
    pub fn adapter_name(&self) -> Option<String> {
        let gpu = self.gpu.as_ref()?;
        let dxgi_device: IDXGIDevice = gpu.d3d_device.cast().ok()?;
        // SAFETY: Querying adapter metadata from a live `IDXGIDevice` / `IDXGIAdapter`.
        let desc = unsafe {
            let adapter = dxgi_device.GetAdapter().ok()?;
            adapter.GetDesc().ok()?
        };
        let end = desc
            .Description
            .iter()
            .position(|&u| u == 0)
            .unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..end])
            .trim()
            .to_owned();
        (!name.is_empty()).then_some(name)
    }

    /// Checks whether the DXGI adapter/factory became stale or the D3D11 device was removed
    /// (e.g. after monitor hotplug, GPU switch, or RDP transition) and rebuilds the pipeline if needed.
    ///
    /// Returns `Ok(true)` when a full recovery occurred, `Ok(false)` when the current device is still valid.
    pub fn handle_display_change(&mut self) -> WinResult<bool> {
        let fault_stale = matches!(self.pending_fault, Some(RendererFault::StaleDisplayAdapter));
        if fault_stale {
            self.pending_fault = None;
        }
        let needs_recovery = fault_stale
            || self
                .gpu
                .as_ref()
                .is_none_or(GpuResources::is_adapter_stale_or_removed);
        if needs_recovery {
            self.recover_device()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Rebuilds D3D11/Direct2D/DirectComposition resources after `D2DERR_RECREATE_TARGET`,
    /// DXGI device removal/reset/hang, or display-adapter invalidation.
    ///
    /// Releases all prior COM objects (including `IDCompositionTarget` on `self.hwnd` and cached
    /// `ID2D1Bitmap1` textures) BEFORE creating the new device so `CreateTargetForHwnd` never
    /// collides with a stale DirectComposition tree. If recreation fails, `self.gpu` remains
    /// `None` (no half-initialized resources or leaked targets) and subsequent `render` / `resize`
    /// calls retry recovery automatically.
    pub fn recover_device(&mut self) -> WinResult<()> {
        self.icon_cache.clear();
        self.gpu = None;

        if let Some(RendererFault::DeviceCreateOnce(hr)) = self.pending_fault {
            self.pending_fault = None;
            self.shared.drop_device();
            return Err(windows::core::Error::from(hr));
        }

        // Coordinate recovery across sibling overlays: rebuild the shared device only if no
        // sibling already rebuilt it (or if the shared device is currently missing/stale).
        let need_shared_rebuild = {
            let inner = self.shared.0.borrow();
            match inner.device {
                None => true,
                Some(ref dev) => {
                    self.device_gen == inner.generation || dev.is_adapter_stale_or_removed()
                }
            }
        };
        if need_shared_rebuild {
            let _ = self.shared.recreate_device()?;
        }

        let (new_gpu, new_gen) = {
            let inner = self.shared.0.borrow();
            let dev = inner
                .device
                .as_ref()
                .ok_or_else(|| windows::core::Error::from(D2DERR_RECREATE_TARGET))?;
            let g = GpuResources::create_from_shared(
                dev,
                self.hwnd,
                self.width_px,
                self.height_px,
                self.scale,
                self.enable_liquid_glass,
            )?;
            (g, inner.generation)
        };
        self.gpu = Some(new_gpu);
        self.device_gen = new_gen;
        self.recovery_count = self.recovery_count.saturating_add(1);

        let stored: Vec<(String, u32, Vec<u8>)> = self
            .icon_recovery_store
            .iter()
            .map(|(k, (sz, buf))| (k.clone(), *sz, buf.clone()))
            .collect();
        for (key, sz, premul_bgra) in stored {
            self.upload_premul_bgra_bitmap(key, sz, &premul_bgra);
        }
        Ok(())
    }

    /// Resizes the composition swapchain if the physical pixel bounds or DPI scale changed.
    ///
    /// Transactional: only updates cached `width_px`/`height_px`/`scale` after `ResizeBuffers`,
    /// `bind_swapchain_target`, and `dcomp.Commit` all succeed, triggers full device recovery on
    /// device-loss or stale adapter, and attempts to rebind the previous swapchain target on
    /// non-device-lost failure so the renderer is never left headless.
    pub fn resize(&mut self, width_px: u32, height_px: u32, scale: f32) -> WinResult<()> {
        let width_px = width_px.max(1);
        let height_px = height_px.max(1);
        let scale = scale.max(1.0);

        let prev_w = self.width_px;
        let prev_h = self.height_px;
        let prev_scale = self.scale;

        let fault_stale = matches!(self.pending_fault, Some(RendererFault::StaleDisplayAdapter));
        if fault_stale {
            self.pending_fault = None;
        }
        let need_full_recreate = fault_stale
            || self
                .gpu
                .as_ref()
                .is_none_or(GpuResources::is_adapter_stale_or_removed);
        if need_full_recreate {
            self.width_px = width_px;
            self.height_px = height_px;
            self.scale = scale;
            let recover_res = self.recover_device();
            if recover_res.is_err() {
                self.width_px = prev_w;
                self.height_px = prev_h;
                self.scale = prev_scale;
            }
            return recover_res;
        }

        let has_injected_resize_fault =
            matches!(self.pending_fault, Some(RendererFault::ResizeBuffers(_)));
        if !has_injected_resize_fault
            && self.is_device_ready()
            && self.width_px == width_px
            && self.height_px == height_px
            && (self.scale - scale).abs() < 0.001
        {
            return Ok(());
        }

        let injected_resize_err = match self.pending_fault {
            Some(RendererFault::ResizeBuffers(hr)) => {
                self.pending_fault = None;
                Some(windows::core::Error::from(hr))
            }
            _ => None,
        };

        let res = {
            let gpu = self.gpu.as_mut().expect("gpu verified Some above");
            // SAFETY: Detaching D2D/D3D11 targets and flushing deferred immediate-context releases
            // BEFORE `IDXGISwapChain::ResizeBuffers` so backbuffer 0 has zero outstanding refs.
            unsafe {
                gpu.dc.SetTarget(None);
                gpu.target_bitmap = None;
                gpu.rtv = None;
                gpu.d3d_ctx.OMSetRenderTargets(None, None);
                gpu.d3d_ctx.Flush();
                if let Some(err) = injected_resize_err {
                    Err(err)
                } else {
                    gpu.swap_chain.ResizeBuffers(
                        2,
                        width_px,
                        height_px,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        Default::default(),
                    )
                }
            }
        };
        if let Err(err) = res {
            if is_device_lost(err.code()) {
                self.width_px = width_px;
                self.height_px = height_px;
                self.scale = scale;
                let recover_res = self.recover_device();
                if recover_res.is_err() {
                    self.width_px = prev_w;
                    self.height_px = prev_h;
                    self.scale = prev_scale;
                }
                return recover_res;
            }
            // Attempt to restore previous swapchain binding so subsequent frames can still render.
            // Some DXGI implementations discard existing backbuffers on a failed `ResizeBuffers`;
            // if a direct rebind fails, resize back to `(prev_w, prev_h)` and rebind, falling back
            // to a full pipeline rebuild at `(prev_w, prev_h, prev_scale)` if needed.
            let restored = if let Some(ref mut gpu) = self.gpu {
                if gpu.bind_swapchain_target(prev_scale).is_ok() {
                    true
                } else {
                    // SAFETY: Flushing deferred D3D11 releases and restoring previous valid
                    // swapchain dimensions after a failed resize.
                    let rollback_res = unsafe {
                        gpu.dc.SetTarget(None);
                        gpu.target_bitmap = None;
                        gpu.rtv = None;
                        gpu.d3d_ctx.OMSetRenderTargets(None, None);
                        gpu.d3d_ctx.Flush();
                        gpu.swap_chain.ResizeBuffers(
                            2,
                            prev_w,
                            prev_h,
                            DXGI_FORMAT_B8G8R8A8_UNORM,
                            Default::default(),
                        )
                    };
                    rollback_res
                        .and_then(|()| gpu.bind_swapchain_target(prev_scale))
                        .and_then(|()| {
                            // SAFETY: Re-committing DirectComposition after rollback resize.
                            unsafe { gpu.dcomp.Commit() }
                        })
                        .is_ok()
                }
            } else {
                false
            };
            if !restored {
                let _ = self.recover_device();
            }
            return Err(err);
        }

        let bind_res = {
            let gpu = self.gpu.as_mut().expect("gpu verified Some above");
            gpu.bind_swapchain_target(scale)
        };
        if let Err(err) = bind_res {
            if is_device_lost(err.code()) {
                self.width_px = width_px;
                self.height_px = height_px;
                self.scale = scale;
                let recover_res = self.recover_device();
                if recover_res.is_err() {
                    self.width_px = prev_w;
                    self.height_px = prev_h;
                    self.scale = prev_scale;
                }
                return recover_res;
            }
            // ResizeBuffers succeeded, so update dimensions to match the live backbuffer.
            self.width_px = width_px;
            self.height_px = height_px;
            return Err(err);
        }

        // `bind_swapchain_target(scale)` succeeded (`dc.SetDpi(96 * scale)` is now active);
        // keep `self.scale` synchronized even if `dcomp.Commit()` subsequently fails.
        self.width_px = width_px;
        self.height_px = height_px;
        self.scale = scale;

        let commit_res = {
            let gpu = self.gpu.as_mut().expect("gpu verified Some above");
            // SAFETY: Committing DirectComposition visual tree after resize.
            unsafe { gpu.dcomp.Commit() }
        };
        if let Err(err) = commit_res {
            if is_device_lost(err.code()) {
                let recover_res = self.recover_device();
                if recover_res.is_err() {
                    self.width_px = prev_w;
                    self.height_px = prev_h;
                    self.scale = prev_scale;
                }
                return recover_res;
            }
            return Err(err);
        }

        Ok(())
    }

    /// Uploads a raw top-down `BGRA8` desktop backdrop strip for Liquid Glass Snell refraction.
    pub fn upload_backdrop_bgra(&mut self, width: u32, height: u32, bgra: &[u8]) {
        let Some(row_pitch) = width.checked_mul(4) else {
            return;
        };
        let Some(needed) = (row_pitch as usize).checked_mul(height as usize) else {
            return;
        };
        if width == 0 || height == 0 || bgra.len() < needed {
            return;
        }
        if let Some(ref mut gpu) = self.gpu
            && let Some(ref mut lg) = gpu.liquid_glass
        {
            let _ = lg.upload_backdrop(&gpu.d3d_device, &gpu.d3d_ctx, width, height, bgra);
        }
    }

    /// Returns whether an icon key is already uploaded to the GPU bitmap cache.
    #[must_use]
    pub fn has_icon(&self, key: &str) -> bool {
        self.icon_cache.contains_key(key)
    }

    /// Uploads a straight-RGBA icon (`size × size`) into the premultiplied-BGRA GPU cache.
    pub fn upload_icon_rgba(&mut self, key: String, size: u32, rgba: &[u8]) {
        let Some(row_pitch) = size.checked_mul(4) else {
            return;
        };
        let Some(expected) = (row_pitch as usize).checked_mul(size as usize) else {
            return;
        };
        if size == 0 || rgba.len() < expected {
            return;
        }
        let mut premul_bgra = Vec::with_capacity(expected);
        for px in rgba[..expected].chunks_exact(4) {
            let a = u16::from(px[3]);
            let r = ((u16::from(px[0]) * a + 127) / 255) as u8;
            let g = ((u16::from(px[1]) * a + 127) / 255) as u8;
            let b = ((u16::from(px[2]) * a + 127) / 255) as u8;
            premul_bgra.extend_from_slice(&[b, g, r, px[3]]);
        }
        // Keep the icon in `icon_recovery_store` when upload succeeded OR when the GPU is
        // temporarily lost (`None`) so `recover_device` can restore it; skip only when a live
        // `CreateBitmap` call explicitly failed (`Some(false)`).
        if self.upload_premul_bgra_bitmap(key.clone(), size, &premul_bgra) == Some(false) {
            return;
        }
        let is_new = !self.icon_recovery_store.contains_key(&key);
        if is_new {
            while self.icon_recovery_store.len() >= MAX_ICON_CACHE {
                let Some(evicted) = self.icon_order.pop_front() else {
                    self.icon_cache.clear();
                    self.icon_recovery_store.clear();
                    break;
                };
                self.icon_cache.remove(&evicted);
                self.icon_recovery_store.remove(&evicted);
            }
            self.icon_order.push_back(key.clone());
        }
        self.icon_recovery_store.insert(key, (size, premul_bgra));
    }

    /// Uploads a premultiplied-BGRA icon bitmap into `icon_cache`.
    ///
    /// Returns `Some(true)` on success, `Some(false)` if `CreateBitmap` failed on a live GPU
    /// (or dimensions were invalid), and `None` if `self.gpu` is temporarily absent during recovery.
    fn upload_premul_bgra_bitmap(
        &mut self,
        key: String,
        size: u32,
        premul_bgra: &[u8],
    ) -> Option<bool> {
        let pitch = size.checked_mul(4)?;
        let expected = (pitch as usize).checked_mul(size as usize)?;
        if size == 0 || premul_bgra.len() < expected {
            return Some(false);
        }
        let Some(ref gpu) = self.gpu else {
            return None;
        };
        // SAFETY: Creating a premultiplied-BGRA GPU bitmap for crisp icon rendering;
        // `premul_bgra` is bounds-checked for at least `size * size * 4` bytes.
        unsafe {
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                ..Default::default()
            };
            if let Ok(bmp) = gpu.dc.CreateBitmap(
                D2D_SIZE_U {
                    width: size,
                    height: size,
                },
                Some(premul_bgra.as_ptr().cast::<c_void>()),
                pitch,
                &props,
            ) {
                self.icon_cache.insert(key, bmp);
                Some(true)
            } else {
                Some(false)
            }
        }
    }

    fn get_or_create_text_format(&mut self, style: TextStyle) -> Option<IDWriteTextFormat> {
        let key = TextFormatKey {
            size_tenths: (style.size_pt * 10.0).round() as u32,
            weight: style.weight,
            align: match style.align {
                TextAlign::Leading => 0,
                TextAlign::Center => 1,
                TextAlign::Trailing => 2,
            },
            font: style.font,
        };
        if let Some(fmt) = self.text_formats.get(&key) {
            return Some(fmt.clone());
        }

        let (dwrite, family_ptr) = {
            let inner = self.shared.0.borrow();
            let ui_family: Vec<u16> = "Segoe UI Variable Text\0".encode_utf16().collect();
            let ptr = match style.font {
                TextFont::Ui => ui_family.as_ptr(),
                TextFont::Icons => inner.icon_font_family.as_ptr(),
            };
            // Keep `ui_family` alive until `CreateTextFormat` returns.
            let locale: Vec<u16> = "en-us\0".encode_utf16().collect();
            // SAFETY: Creating a cached DirectWrite text format object.
            let fmt = unsafe {
                let fmt = inner
                    .dwrite
                    .CreateTextFormat(
                        PCWSTR(ptr),
                        None,
                        DWRITE_FONT_WEIGHT(i32::from(style.weight)),
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        style.size_pt,
                        PCWSTR(locale.as_ptr()),
                    )
                    .ok()?;
                let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                let _ = fmt.SetTextAlignment(match style.align {
                    TextAlign::Leading => DWRITE_TEXT_ALIGNMENT_LEADING,
                    TextAlign::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                    TextAlign::Trailing => DWRITE_TEXT_ALIGNMENT_TRAILING,
                });
                fmt
            };
            (fmt, ())
        };
        let _ = family_ptr;
        if self.text_formats.len() >= MAX_TEXT_FORMAT_CACHE {
            self.text_formats.clear();
        }
        self.text_formats.insert(key, dwrite.clone());
        Some(dwrite)
    }

    fn text_cache_key(text: &str, style: TextStyle) -> TextCacheKey {
        TextCacheKey {
            text: text.to_owned(),
            size_tenths: (style.size_pt * 10.0).round() as u32,
            weight: style.weight,
            align: match style.align {
                TextAlign::Leading => 0,
                TextAlign::Center => 1,
                TextAlign::Trailing => 2,
            },
            tabular_nums: style.tabular_nums,
            font: style.font,
        }
    }

    fn get_or_build_cached_text_layout(
        &mut self,
        text: &str,
        style: TextStyle,
    ) -> Option<(IDWriteTextLayout, f32, f32)> {
        let key = Self::text_cache_key(text, style);
        if let Some(entry) = self.text_layout_cache.get(&key) {
            return Some(entry.clone());
        }

        let fmt = self.get_or_create_text_format(style)?;
        self.utf16_scratch.clear();
        self.utf16_scratch.extend(text.encode_utf16());

        // SAFETY: Creating a DirectWrite layout from `utf16_scratch`, optionally applying `'tnum'`,
        // and measuring its metrics once for both layout and rendering.
        let built = {
            let inner = self.shared.0.borrow();
            unsafe {
                let layout = inner
                    .dwrite
                    .CreateTextLayout(&self.utf16_scratch, &fmt, 4096.0, 256.0)
                    .ok()?;
                if style.tabular_nums
                    && let Some(ref typo) = inner.tabular_typography
                {
                    let range = DWRITE_TEXT_RANGE {
                        startPosition: 0,
                        length: self.utf16_scratch.len() as u32,
                    };
                    let _ = layout.SetTypography(typo, range);
                }
                let mut metrics = DWRITE_TEXT_METRICS::default();
                let (w, h) = if layout.GetMetrics(&mut metrics).is_ok() {
                    (
                        (metrics.widthIncludingTrailingWhitespace.ceil() + 2.0).max(8.0),
                        metrics.height.ceil().max((style.size_pt * 1.25).ceil()),
                    )
                } else {
                    estimate_text_size(text, style)
                };
                (layout, w, h)
            }
        };

        if self.text_layout_cache.len() >= MAX_TEXT_LAYOUT_CACHE {
            self.text_layout_cache.clear();
        }
        self.text_layout_cache.insert(key, built.clone());
        Some(built)
    }

    /// Measures exact rendered `(width_pt, height_pt)` via cached DirectWrite `IDWriteTextLayout::GetMetrics`.
    #[must_use]
    pub fn measure_text(&mut self, text: &str, style: TextStyle) -> (f32, f32) {
        if let Some((_, w, h)) = self.get_or_build_cached_text_layout(text, style) {
            return (w, h);
        }
        estimate_text_size(text, style)
    }

    /// Renders a flattened draw list with no translation and full opacity.
    pub fn render(
        &mut self,
        commands: &[DrawCmd],
        canvas_w_pt: f32,
        canvas_h_pt: f32,
    ) -> WinResult<()> {
        self.render_with_transform(commands, canvas_w_pt, canvas_h_pt, 0.0, 1.0)
    }

    /// Renders a frame and captures the premultiplied `BGRA8` backbuffer pixels `(width_px, height_px, bgra)`
    /// prior to `Present` (safe under `DXGI_SWAP_EFFECT_FLIP_DISCARD`) for headless visual inspection.
    pub fn render_and_capture_bgra(
        &mut self,
        commands: &[DrawCmd],
        canvas_w_pt: f32,
        canvas_h_pt: f32,
    ) -> WinResult<(u32, u32, Vec<u8>)> {
        if self.gpu.is_none()
            || !self.shared.has_device()
            || self.device_gen != self.shared.generation()
        {
            self.recover_device()?;
        }
        let mut out = Vec::new();
        match self.render_once(commands, canvas_w_pt, canvas_h_pt, 0.0, 1.0, Some(&mut out)) {
            Ok(()) => {}
            Err(err) if is_device_lost(err.code()) => {
                self.recover_device()?;
                out.clear();
                self.render_once(commands, canvas_w_pt, canvas_h_pt, 0.0, 1.0, Some(&mut out))?;
            }
            Err(err) => return Err(err),
        }
        Ok((self.width_px, self.height_px, out))
    }

    /// Renders a flattened draw list with a smooth vertical slide offset (`y_offset_pt`)
    /// and global opacity (`0.0..=1.0`), recovering automatically on device loss.
    pub fn render_with_transform(
        &mut self,
        commands: &[DrawCmd],
        canvas_w_pt: f32,
        canvas_h_pt: f32,
        y_offset_pt: f32,
        global_opacity: f32,
    ) -> WinResult<()> {
        if self.gpu.is_none()
            || !self.shared.has_device()
            || self.device_gen != self.shared.generation()
        {
            self.recover_device()?;
        }
        match self.render_once(
            commands,
            canvas_w_pt,
            canvas_h_pt,
            y_offset_pt,
            global_opacity,
            None,
        ) {
            Ok(()) => Ok(()),
            Err(err) if is_device_lost(err.code()) => {
                self.recover_device()?;
                self.render_once(
                    commands,
                    canvas_w_pt,
                    canvas_h_pt,
                    y_offset_pt,
                    global_opacity,
                    None,
                )
            }
            Err(err) => Err(err),
        }
    }

    fn draw_glass_pills_range(
        &mut self,
        commands: &[DrawCmd],
        canvas_w_pt: f32,
        canvas_h_pt: f32,
        y_offset_pt: f32,
        opacity: f32,
    ) -> bool {
        self.pill_scratch.clear();
        for c in commands {
            if let DrawCmd::GlassPill {
                rect,
                radius,
                appearance,
            } = c
            {
                self.pill_scratch.push((*rect, *radius, *appearance));
            }
        }
        if self.pill_scratch.is_empty() {
            return true;
        }
        let Some(ref mut gpu) = self.gpu else {
            return false;
        };
        let Some(ref rtv) = gpu.rtv else {
            return false;
        };
        let Some(ref mut lg) = gpu.liquid_glass else {
            return false;
        };
        lg.draw_pills(
            &gpu.d3d_ctx,
            rtv,
            self.width_px,
            self.height_px,
            canvas_w_pt,
            canvas_h_pt,
            y_offset_pt,
            opacity,
            &self.pill_scratch,
        )
    }

    fn draw_d2d_batch(
        &mut self,
        commands: &[DrawCmd],
        y_offset_pt: f32,
        opacity: f32,
        glass_drawn: bool,
    ) -> WinResult<()> {
        if commands.is_empty() {
            return Ok(());
        }
        let dc = self
            .gpu
            .as_ref()
            .ok_or_else(|| windows::core::Error::from(D2DERR_RECREATE_TARGET))?
            .dc
            .clone();
        let solid_brush = self
            .gpu
            .as_ref()
            .expect("gpu verified Some above")
            .solid_brush
            .clone();
        // SAFETY: Direct2D foreground/background batch onto the active composition swapchain backbuffer.
        unsafe {
            dc.BeginDraw();
            dc.SetTransform(&Matrix3x2 {
                M11: 1.0,
                M12: 0.0,
                M21: 0.0,
                M22: 1.0,
                M31: 0.0,
                M32: y_offset_pt,
            });

            let mut clip_depth = 0usize;
            for cmd in commands {
                match cmd {
                    DrawCmd::PushClip { rect } => {
                        dc.PushAxisAlignedClip(
                            &to_d2d_rect(*rect),
                            D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                        );
                        clip_depth += 1;
                    }
                    DrawCmd::PopClip => {
                        if clip_depth > 0 {
                            dc.PopAxisAlignedClip();
                            clip_depth -= 1;
                        }
                    }
                    DrawCmd::GlassPill {
                        rect,
                        radius,
                        appearance,
                    } => {
                        if !glass_drawn {
                            let rr = D2D1_ROUNDED_RECT {
                                rect: to_d2d_rect(*rect),
                                radiusX: *radius,
                                radiusY: *radius,
                            };
                            solid_brush
                                .SetColor(&to_d2d_color(appearance.tint.with_alpha(0.75), opacity));
                            dc.FillRoundedRectangle(&rr, &solid_brush);
                            solid_brush.SetColor(&to_d2d_color(appearance.border, opacity));
                            dc.DrawRoundedRectangle(
                                &rr,
                                &solid_brush,
                                appearance.border_width,
                                None,
                            );
                        }
                    }
                    DrawCmd::FillRoundedRect {
                        rect,
                        radius,
                        color,
                    } => {
                        let rr = D2D1_ROUNDED_RECT {
                            rect: to_d2d_rect(*rect),
                            radiusX: *radius,
                            radiusY: *radius,
                        };
                        solid_brush.SetColor(&to_d2d_color(*color, opacity));
                        dc.FillRoundedRectangle(&rr, &solid_brush);
                    }
                    DrawCmd::StrokeRoundedRect {
                        rect,
                        radius,
                        width,
                        color,
                    } => {
                        let rr = D2D1_ROUNDED_RECT {
                            rect: to_d2d_rect(*rect),
                            radiusX: *radius,
                            radiusY: *radius,
                        };
                        solid_brush.SetColor(&to_d2d_color(*color, opacity));
                        dc.DrawRoundedRectangle(&rr, &solid_brush, *width, None);
                    }
                    DrawCmd::Icon {
                        rect,
                        icon_key,
                        fallback_letter,
                        radius,
                    } => {
                        if let Some(bmp) = self.icon_cache.get(icon_key) {
                            let dst = to_d2d_rect(*rect);
                            dc.DrawBitmap(
                                bmp,
                                Some(&dst),
                                opacity,
                                D2D1_INTERPOLATION_MODE_LINEAR,
                                None,
                                None,
                            );
                        } else if let Some((letter, bg)) = fallback_letter {
                            let rr = D2D1_ROUNDED_RECT {
                                rect: to_d2d_rect(*rect),
                                radiusX: (*radius).max(7.0),
                                radiusY: (*radius).max(7.0),
                            };
                            solid_brush.SetColor(&to_d2d_color(*bg, opacity));
                            dc.FillRoundedRectangle(&rr, &solid_brush);

                            let style = TextStyle::new(
                                (rect.h * 0.48).clamp(10.0, 14.0),
                                700,
                                RgbaColor::rgb(255, 255, 255),
                            )
                            .centered();
                            self.draw_text(&dc, &solid_brush, *rect, letter, style, opacity);
                        }
                    }
                    DrawCmd::Text { rect, text, style } => {
                        self.draw_text(&dc, &solid_brush, *rect, text, *style, opacity);
                    }
                    DrawCmd::VectorShape { rect, shape, color } => {
                        if self.gpu.is_some() {
                            let d2d_factory = self
                                .shared
                                .0
                                .borrow()
                                .device
                                .as_ref()
                                .map(|d| d.d2d_factory.clone());
                            if let (Some(factory), Some(gpu)) = (d2d_factory, self.gpu.as_ref()) {
                                draw_vector_shape(
                                    &factory,
                                    &dc,
                                    &solid_brush,
                                    gpu.round_stroke.as_ref(),
                                    *rect,
                                    *shape,
                                    *color,
                                    opacity,
                                );
                            }
                        }
                    }
                }
            }

            while clip_depth > 0 {
                dc.PopAxisAlignedClip();
                clip_depth -= 1;
            }
            dc.SetTransform(&Matrix3x2::identity());
            dc.EndDraw(None, None)?;
            if let Some(RendererFault::EndDraw(hr)) = self.pending_fault {
                self.pending_fault = None;
                return Err(windows::core::Error::from(hr));
            }
            Ok(())
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_once(
        &mut self,
        commands: &[DrawCmd],
        canvas_w_pt: f32,
        canvas_h_pt: f32,
        y_offset_pt: f32,
        global_opacity: f32,
        capture_out: Option<&mut Vec<u8>>,
    ) -> WinResult<()> {
        let opacity = global_opacity.clamp(0.0, 1.0);
        let scale = self.scale;

        {
            let gpu = self
                .gpu
                .as_mut()
                .ok_or_else(|| windows::core::Error::from(D2DERR_RECREATE_TARGET))?;
            if gpu.rtv.is_none() || gpu.target_bitmap.is_none() {
                gpu.bind_swapchain_target(scale)?;
            }
            // SAFETY: Clear backbuffer before executing interleaved HLSL glass and D2D passes.
            unsafe {
                let clear = [0.0f32, 0.0, 0.0, 0.0];
                if let Some(ref rtv) = gpu.rtv {
                    gpu.d3d_ctx.ClearRenderTargetView(rtv, &clear);
                }
            }
        }

        if opacity > 0.005 {
            // Execute alternating D3D11 HLSL glass runs and Direct2D runs in exact command order
            // so interleaved layers (e.g. a glass popover over D2D text) composite in true z-order.
            for run in partition_render_passes(commands) {
                match run {
                    RenderPassRun::Glass(range) => {
                        let glass_drawn = self.draw_glass_pills_range(
                            &commands[range.clone()],
                            canvas_w_pt,
                            canvas_h_pt,
                            y_offset_pt,
                            opacity,
                        );
                        if !glass_drawn {
                            // Fallback frosted fill/border only when HLSL glass did not draw.
                            self.draw_d2d_batch(&commands[range], y_offset_pt, opacity, false)?;
                        }
                    }
                    RenderPassRun::D2d(range) => {
                        self.draw_d2d_batch(&commands[range], y_offset_pt, opacity, true)?;
                    }
                }
            }
        }

        if let Some(RendererFault::Present(hr)) = self.pending_fault {
            self.pending_fault = None;
            return Err(windows::core::Error::from(hr));
        }

        let gpu = self
            .gpu
            .as_ref()
            .ok_or_else(|| windows::core::Error::from(D2DERR_RECREATE_TARGET))?;
        if let Some(out) = capture_out {
            let w = self.width_px;
            let h = self.height_px;
            // SAFETY: Staging backbuffer 0 onto CPU-readable memory prior to `Present` so
            // `FLIP_DISCARD` does not invalidate the rendered pixels.
            unsafe {
                let backbuf: ID3D11Texture2D = gpu.swap_chain.GetBuffer(0)?;
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging: Option<ID3D11Texture2D> = None;
                gpu.d3d_device
                    .CreateTexture2D(&desc, None, Some(&mut staging))?;
                let staging = staging.expect("staging texture");
                gpu.d3d_ctx.CopyResource(&staging, &backbuf);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                gpu.d3d_ctx
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let row_bytes = (w as usize) * 4;
                out.clear();
                out.reserve(row_bytes * (h as usize));
                let base = mapped.pData.cast::<u8>();
                for row in 0..(h as usize) {
                    let row_slice = std::slice::from_raw_parts(
                        base.add(row * (mapped.RowPitch as usize)),
                        row_bytes,
                    );
                    out.extend_from_slice(row_slice);
                }
                gpu.d3d_ctx.Unmap(&staging, 0);
            }
        }
        // SAFETY: Presenting the composition swapchain frame.
        unsafe {
            gpu.swap_chain.Present(1, Default::default()).ok()?;
            Ok(())
        }
    }

    fn draw_text(
        &mut self,
        dc: &ID2D1DeviceContext,
        solid_brush: &ID2D1SolidColorBrush,
        rect: Rect,
        text: &str,
        style: TextStyle,
        opacity: f32,
    ) {
        let Some((layout, _, _)) = self.get_or_build_cached_text_layout(text, style) else {
            return;
        };
        // SAFETY: Updating box bounds on our cached DirectWrite layout and drawing with reused brush.
        unsafe {
            let _ = layout.SetMaxWidth(rect.w.max(1.0));
            let _ = layout.SetMaxHeight(rect.h.max(1.0));
            solid_brush.SetColor(&to_d2d_color(style.color, opacity));
            let draw_opts = match style.font {
                TextFont::Ui => D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                TextFont::Icons => D2D1_DRAW_TEXT_OPTIONS_CLIP,
            };
            dc.DrawTextLayout(
                Vector2 {
                    X: rect.x,
                    Y: rect.y,
                },
                &layout,
                solid_brush,
                draw_opts,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_vector_shape(
    factory: &ID2D1Factory1,
    dc: &ID2D1DeviceContext,
    solid_brush: &ID2D1SolidColorBrush,
    round_stroke: Option<&ID2D1StrokeStyle>,
    rect: Rect,
    shape: VectorShape,
    color: RgbaColor,
    opacity: f32,
) {
    // SAFETY: Building transient Direct2D `ID2D1PathGeometry1` on the UI thread with valid coordinates.
    unsafe {
        match shape {
            VectorShape::NotchEarLeft => {
                let Ok(geom) = factory.CreatePathGeometry() else {
                    return;
                };
                let Ok(sink) = geom.Open() else {
                    return;
                };
                let (x, y, w, h) = (rect.x, rect.y, rect.w.max(1.0), rect.h.max(1.0));
                sink.BeginFigure(Vector2 { X: x, Y: y }, D2D1_FIGURE_BEGIN_FILLED);
                sink.AddLine(Vector2 { X: x + w, Y: y });
                sink.AddLine(Vector2 { X: x + w, Y: y + h });
                sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                    point1: Vector2 {
                        X: x + w,
                        Y: y + h * 0.35,
                    },
                    point2: Vector2 {
                        X: x + w * 0.65,
                        Y: y,
                    },
                    point3: Vector2 { X: x, Y: y },
                });
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                if sink.Close().is_ok() {
                    solid_brush.SetColor(&to_d2d_color(color, opacity));
                    dc.FillGeometry(&geom, solid_brush, None);
                }
            }
            VectorShape::NotchEarRight => {
                let Ok(geom) = factory.CreatePathGeometry() else {
                    return;
                };
                let Ok(sink) = geom.Open() else {
                    return;
                };
                let (x, y, w, h) = (rect.x, rect.y, rect.w.max(1.0), rect.h.max(1.0));
                sink.BeginFigure(Vector2 { X: x, Y: y }, D2D1_FIGURE_BEGIN_FILLED);
                sink.AddLine(Vector2 { X: x + w, Y: y });
                sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                    point1: Vector2 {
                        X: x + w * 0.35,
                        Y: y,
                    },
                    point2: Vector2 {
                        X: x,
                        Y: y + h * 0.35,
                    },
                    point3: Vector2 { X: x, Y: y + h },
                });
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                if sink.Close().is_ok() {
                    solid_brush.SetColor(&to_d2d_color(color, opacity));
                    dc.FillGeometry(&geom, solid_brush, None);
                }
            }
            VectorShape::ArcRing {
                fraction,
                stroke_width,
            } => {
                let sw = stroke_width.clamp(1.0, 4.0);
                let cx = rect.x + rect.w * 0.5;
                let cy = rect.y + rect.h * 0.5;
                let r = (rect.w.min(rect.h) * 0.5 - sw * 0.5).max(1.5);
                let ellipse = D2D1_ELLIPSE {
                    point: Vector2 { X: cx, Y: cy },
                    radiusX: r,
                    radiusY: r,
                };
                solid_brush.SetColor(&to_d2d_color(color.with_alpha(0.22), opacity));
                dc.DrawEllipse(&ellipse, solid_brush, sw, None);

                let frac = fraction.clamp(0.0, 1.0);
                if frac <= 0.01 {
                    return;
                }
                solid_brush.SetColor(&to_d2d_color(color, opacity));
                if frac >= 0.995 {
                    dc.DrawEllipse(&ellipse, solid_brush, sw, None);
                    return;
                }
                let Ok(geom) = factory.CreatePathGeometry() else {
                    return;
                };
                let Ok(sink) = geom.Open() else {
                    return;
                };
                let start = Vector2 { X: cx, Y: cy - r };
                let angle = frac * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
                let end = Vector2 {
                    X: cx + r * angle.cos(),
                    Y: cy + r * angle.sin(),
                };
                sink.BeginFigure(start, D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddArc(&D2D1_ARC_SEGMENT {
                    point: end,
                    size: D2D_SIZE_F {
                        width: r,
                        height: r,
                    },
                    rotationAngle: 0.0,
                    sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                    arcSize: if frac > 0.5 {
                        D2D1_ARC_SIZE_LARGE
                    } else {
                        D2D1_ARC_SIZE_SMALL
                    },
                });
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
                if sink.Close().is_ok() {
                    dc.DrawGeometry(&geom, solid_brush, sw, round_stroke);
                }
            }
        }
    }
}

/// Contiguous render-pass run preserving exact z-order across interleaved HLSL glass and D2D commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenderPassRun {
    Glass(std::ops::Range<usize>),
    D2d(std::ops::Range<usize>),
}

/// Partitions `commands` into maximal contiguous runs of [`DrawCmd::GlassPill`] vs non-glass D2D
/// commands so interleaved layers (e.g. `[Glass_1, Text_1, Glass_2, Text_2]`) composite in exact order.
#[must_use]
pub fn partition_render_passes(commands: &[DrawCmd]) -> Vec<RenderPassRun> {
    let mut runs = Vec::new();
    let mut i = 0usize;
    while i < commands.len() {
        let is_glass = matches!(commands[i], DrawCmd::GlassPill { .. });
        let start = i;
        i += 1;
        while i < commands.len() && matches!(commands[i], DrawCmd::GlassPill { .. }) == is_glass {
            i += 1;
        }
        if is_glass {
            runs.push(RenderPassRun::Glass(start..i));
        } else {
            runs.push(RenderPassRun::D2d(start..i));
        }
    }
    runs
}

/// Returns the index of the first [`DrawCmd::GlassPill`] so opaque background primitives before it
/// render beneath the HLSL glass pass instead of painting over it.
#[must_use]
pub fn first_glass_pill_index(commands: &[DrawCmd]) -> Option<usize> {
    commands
        .iter()
        .position(|cmd| matches!(cmd, DrawCmd::GlassPill { .. }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_glass() -> GlassAppearance {
        GlassAppearance {
            blur_sigma_pt: 2.6,
            bevel_pt: 10.0,
            refraction: 0.5,
            dispersion: 0.25,
            vibrancy: 1.5,
            is_dark: true,
            tint: RgbaColor::new(16, 18, 26, 32),
            specular_rim: RgbaColor::new(255, 255, 255, 180),
            border: RgbaColor::new(255, 255, 255, 60),
            border_width: 0.75,
            shadow_alpha: 0.35,
        }
    }

    #[test]
    fn first_glass_pill_index_distinguishes_overlay_and_studio_lists() {
        assert_eq!(first_glass_pill_index(&[]), None);

        let rect = Rect::new(0.0, 0.0, 100.0, 40.0);
        let overlay = [
            DrawCmd::GlassPill {
                rect,
                radius: 12.0,
                appearance: dummy_glass(),
            },
            DrawCmd::Text {
                rect,
                text: "Kanso".into(),
                style: TextStyle::new(12.0, 600, RgbaColor::rgb(255, 255, 255)),
            },
        ];
        assert_eq!(first_glass_pill_index(&overlay), Some(0));

        let studio = [
            DrawCmd::FillRoundedRect {
                rect,
                radius: 0.0,
                color: RgbaColor::rgb(16, 19, 27),
            },
            DrawCmd::FillRoundedRect {
                rect,
                radius: 12.0,
                color: RgbaColor::rgb(26, 40, 68),
            },
            DrawCmd::GlassPill {
                rect,
                radius: 14.0,
                appearance: dummy_glass(),
            },
        ];
        assert_eq!(first_glass_pill_index(&studio), Some(2));
    }

    #[test]
    fn partition_render_passes_preserves_interleaved_glass_and_d2d_z_order() {
        assert!(partition_render_passes(&[]).is_empty());
        let rect = Rect::new(0.0, 0.0, 100.0, 40.0);
        let glass_cmd = || DrawCmd::GlassPill {
            rect,
            radius: 12.0,
            appearance: dummy_glass(),
        };
        let text_cmd = || DrawCmd::Text {
            rect,
            text: "Item".into(),
            style: TextStyle::new(12.0, 500, RgbaColor::rgb(255, 255, 255)),
        };

        let interleaved = [
            glass_cmd(),
            text_cmd(),
            glass_cmd(),
            glass_cmd(),
            text_cmd(),
        ];
        assert_eq!(
            partition_render_passes(&interleaved),
            vec![
                RenderPassRun::Glass(0..1),
                RenderPassRun::D2d(1..2),
                RenderPassRun::Glass(2..4),
                RenderPassRun::D2d(4..5),
            ]
        );
    }

    #[test]
    fn upload_backdrop_bgra_does_not_retain_duplicate_cpu_copy() {
        let win = crate::window::OverlayWindow::new_secondary(
            "Kanso Backdrop No-Dup Test",
            -32_000,
            -32_000,
            160,
            48,
            1.0,
            true,
        )
        .expect("secondary test window");
        let mut renderer =
            D2dOverlayRenderer::new(win.hwnd(), 160, 48, 1.0).expect("renderer init");

        let frame_a = vec![0x33u8; 160 * 48 * 4];
        let frame_b = vec![0x77u8; 160 * 48 * 4];
        renderer.upload_backdrop_bgra(160, 48, &frame_a);
        renderer.upload_backdrop_bgra(160, 48, &frame_b);
        assert!(renderer.has_liquid_glass());

        // Oversized width (> 16384 D3D11 limit) must fail cleanly without crashing or poisoning glass.
        let oversized = vec![0x99u8; 32_768 * 4];
        renderer.upload_backdrop_bgra(32_768, 1, &oversized);
        assert!(renderer.has_liquid_glass());
    }

    #[test]
    fn icon_and_text_format_caches_are_bounded_and_skip_failed_uploads() {
        let win = crate::window::OverlayWindow::new_secondary(
            "Kanso Cache Bounds Test",
            -32_000,
            -32_000,
            160,
            48,
            1.0,
            true,
        )
        .expect("secondary test window");
        let mut renderer =
            D2dOverlayRenderer::new(win.hwnd(), 160, 48, 1.0).expect("renderer init");

        // Bounding icon_cache & icon_recovery_store at MAX_ICON_CACHE.
        let rgba = vec![255u8; 4 * 4 * 4];
        for i in 0..(MAX_ICON_CACHE + 25) {
            renderer.upload_icon_rgba(format!("icon-{i}"), 4, &rgba);
        }
        assert!(renderer.icon_cache.len() <= MAX_ICON_CACHE);
        assert!(renderer.icon_recovery_store.len() <= MAX_ICON_CACHE);
        assert!(
            !renderer.has_icon("icon-0"),
            "oldest icon should be evicted"
        );
        assert!(
            renderer.has_icon(&format!("icon-{}", MAX_ICON_CACHE + 24)),
            "newest icon should remain cached"
        );

        // Bounding text_formats at MAX_TEXT_FORMAT_CACHE.
        for i in 0..(MAX_TEXT_FORMAT_CACHE + 16) {
            let style = TextStyle::new(8.0 + (i as f32) * 0.2, 500, RgbaColor::rgb(255, 255, 255));
            let _ = renderer.get_or_create_text_format(style);
        }
        assert!(renderer.text_formats.len() <= MAX_TEXT_FORMAT_CACHE);

        // Invalid/truncated uploads must NOT insert into icon_recovery_store, while uploads
        // during transient device loss (`gpu == None`) remain cached (and bounded) for recovery.
        let prev_store_len = renderer.icon_recovery_store.len();
        renderer.upload_icon_rgba("bad-icon".to_owned(), 4, &[0u8; 4]);
        assert!(!renderer.icon_recovery_store.contains_key("bad-icon"));
        assert_eq!(renderer.icon_recovery_store.len(), prev_store_len);

        renderer.icon_cache.clear();
        renderer.gpu = None;
        renderer.upload_icon_rgba("while-lost-icon".to_owned(), 4, &rgba);
        assert!(renderer.icon_recovery_store.contains_key("while-lost-icon"));
        assert!(renderer.icon_recovery_store.len() <= MAX_ICON_CACHE);
    }

    #[test]
    fn issue76_rapid_resize_and_scale_transitions_flush_and_stay_synced() {
        let win = crate::window::OverlayWindow::new_secondary(
            "Kanso Resize Flush Test",
            -32_000,
            -32_000,
            240,
            64,
            1.0,
            true,
        )
        .expect("secondary test window");
        let mut renderer =
            D2dOverlayRenderer::new(win.hwnd(), 240, 64, 1.0).expect("renderer init");

        for (w, h, s) in [
            (320u32, 80u32, 1.25f32),
            (480, 96, 1.5),
            (200, 60, 2.0),
            (240, 64, 1.0),
        ] {
            renderer.resize(w, h, s).expect("resize with D3D11 Flush");
            assert_eq!(renderer.dimensions_px(), (w, h));
            assert!((renderer.scale() - s).abs() < 1e-4);
            assert!(renderer.is_device_ready());
        }
    }

    #[test]
    fn issue78_failed_backdrop_upload_preserves_valid_gpu_backdrop_and_trim_is_safe() {
        let win = crate::window::OverlayWindow::new_secondary(
            "Kanso Backdrop Preserve Test",
            -32_000,
            -32_000,
            160,
            48,
            1.0,
            true,
        )
        .expect("secondary test window");
        let mut renderer =
            D2dOverlayRenderer::new(win.hwnd(), 160, 48, 1.0).expect("renderer init");

        let valid = vec![0x42u8; 64 * 16 * 4];
        renderer.upload_backdrop_bgra(64, 16, &valid);
        let oversized = vec![0x99u8; 32_768 * 4];
        renderer.upload_backdrop_bgra(32_768, 1, &oversized);
        renderer.trim();
        assert!(renderer.has_liquid_glass());
        assert!(renderer.is_device_ready());
    }

    #[test]
    fn issue79_zero_sized_glass_pill_emits_no_phantom_shadow_pixels() {
        let win = crate::window::OverlayWindow::new_secondary(
            "Kanso Zero Pill Test",
            -32_000,
            -32_000,
            128,
            64,
            1.0,
            true,
        )
        .expect("secondary test window");
        let mut renderer =
            D2dOverlayRenderer::new(win.hwnd(), 128, 64, 1.0).expect("renderer init");
        let appearance = GlassAppearance {
            blur_sigma_pt: 5.0,
            bevel_pt: 12.0,
            refraction: 0.6,
            dispersion: 0.15,
            vibrancy: 1.15,
            tint: RgbaColor::new(20, 24, 34, 150),
            specular_rim: RgbaColor::new(255, 255, 255, 110),
            border: RgbaColor::new(255, 255, 255, 44),
            border_width: 1.0,
            shadow_alpha: 0.55,
            is_dark: true,
        };
        let cmds = vec![
            DrawCmd::GlassPill {
                rect: Rect::new(64.0, 32.0, 0.0, 20.0),
                radius: 10.0,
                appearance,
            },
            DrawCmd::GlassPill {
                rect: Rect::new(64.0, 32.0, 40.0, 0.0),
                radius: 10.0,
                appearance,
            },
        ];
        let (_, _, pixels) = renderer
            .render_and_capture_bgra(&cmds, 128.0, 64.0)
            .expect("capture zero-sized glass pill render");
        assert!(
            pixels.iter().all(|&b| b == 0),
            "zero-sized GlassPill must not render phantom drop shadow pixels"
        );
    }
}
