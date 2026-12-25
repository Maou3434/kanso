use std::sync::Mutex;

use kanso_core::RgbaColor;
use kanso_ui::layout::compute_layout;
use kanso_ui::renderer::{D2dOverlayRenderer, RendererFault, SharedGpuContext, is_device_lost};
use kanso_ui::window::{OverlayEvent, OverlayWindow, SingleInstanceGuard};
use kanso_ui::{Align, DrawCmd, GlassAppearance, Insets, Rect, Spring, TextStyle, UiNode};
use windows::Win32::Foundation::{
    D2DERR_RECREATE_TARGET, E_INVALIDARG, E_OUTOFMEMORY, LPARAM, S_OK, WPARAM,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_DRIVER_INTERNAL_ERROR,
};
use windows::Win32::UI::WindowsAndMessaging::{RegisterWindowMessageW, SendMessageW};
use windows::core::PCWSTR;

static GPU_WIN_LOCK: Mutex<()> = Mutex::new(());

fn sample_glass() -> GlassAppearance {
    GlassAppearance {
        blur_sigma_pt: 5.5,
        bevel_pt: 11.0,
        refraction: 0.48,
        dispersion: 0.22,
        vibrancy: 1.45,
        is_dark: true,
        tint: RgbaColor::new(18, 20, 26, 40),
        specular_rim: RgbaColor::new(255, 255, 255, 140),
        border: RgbaColor::new(255, 255, 255, 45),
        border_width: 0.75,
        shadow_alpha: 0.35,
    }
}

#[test]
fn spring_bidirectional_retarget_and_extreme_dt_stability() {
    let mut s = Spring::snappy(0.0);
    s.set_target(1.0);
    for _ in 0..120 {
        s.step(1.0 / 60.0);
    }
    assert!(!s.is_animating());
    assert!((s.value - 1.0).abs() < 1e-4);

    // Mid-flight reversal
    s.set_target(0.0);
    for _ in 0..10 {
        s.step(1.0 / 60.0);
    }
    assert!(s.is_animating());
    s.set_target(0.25);
    for _ in 0..150 {
        s.step(1.0 / 60.0);
    }
    assert!(!s.is_animating());
    assert!((s.value - 0.25).abs() < 1e-4);

    // Extreme dt inputs never produce NaN or infinity
    s.set_target(1.0);
    for dt in [0.0, -5.0, 100.0] {
        let _ = s.step(dt);
        assert!(s.value.is_finite());
        assert!(s.velocity.is_finite());
    }
}

#[test]
fn layout_z_order_hit_testing_alignment_and_commands() {
    let glass = sample_glass();
    let root = UiNode::col()
        .size(600.0, 120.0)
        .pad(Insets::all(10.0))
        .justify(Align::SpaceBetween)
        .child(
            UiNode::row()
                .h(48.0)
                .gap(8.0)
                .align_items(Align::Center)
                .glass(glass)
                .radius(14.0)
                .hit_id("parent-pill")
                .child(
                    UiNode::icon("app-icon", 28.0)
                        .radius(6.0)
                        .with_fallback_badge("A", RgbaColor::rgb(37, 99, 235))
                        .hit_id("child-icon"),
                )
                .child(UiNode::label(
                    "Kanso UI",
                    TextStyle::new(12.0, 600, RgbaColor::rgb(255, 255, 255))
                        .centered()
                        .tabular(),
                )),
        )
        .child(
            UiNode::row()
                .h(32.0)
                .fill(RgbaColor::rgb(30, 40, 60))
                .border(1.0, RgbaColor::rgb(255, 255, 255))
                .radius(8.0)
                .hit_id("footer-btn"),
        );

    let res = compute_layout(&root, 600.0, 120.0);
    assert!(
        res.commands
            .iter()
            .any(|c| matches!(c, DrawCmd::GlassPill { .. }))
    );
    assert!(
        res.commands
            .iter()
            .any(|c| matches!(c, DrawCmd::Icon { .. }))
    );
    assert!(
        res.commands
            .iter()
            .any(|c| matches!(c, DrawCmd::Text { .. }))
    );
    assert!(
        res.commands
            .iter()
            .any(|c| matches!(c, DrawCmd::FillRoundedRect { .. }))
    );
    assert!(
        res.commands
            .iter()
            .any(|c| matches!(c, DrawCmd::StrokeRoundedRect { .. }))
    );

    let icon_region = res
        .hit_regions
        .iter()
        .find(|r| r.id == "child-icon")
        .expect("child-icon hit region");
    let hit = res
        .hit_test(
            icon_region.rect.x + icon_region.rect.w * 0.5,
            icon_region.rect.y + icon_region.rect.h * 0.5,
        )
        .expect("hit_test over child-icon");
    assert_eq!(hit.id, "child-icon", "topmost child must win hit_test");

    // Empty vertical middle gap between top row and bottom row must not be interactive
    assert!(!res.is_interactive_point(300.0, 68.0));
}

#[test]
fn single_instance_guard_exclusivity_and_release() {
    let name = format!(
        "Local\\KansoRegressionSingleInstance_{}",
        std::process::id()
    );
    let g1 = SingleInstanceGuard::acquire(&name).expect("first lock acquire");
    assert!(
        SingleInstanceGuard::acquire(&name).is_none(),
        "second concurrent acquire must fail"
    );
    drop(g1);
    let _g2 = SingleInstanceGuard::acquire(&name).expect("re-acquire after drop must succeed");
}

#[test]
fn d3d11_d2d_directcomposition_and_hlsl_liquid_glass_end_to_end() {
    let _guard = GPU_WIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let win = OverlayWindow::new("Kanso GPU Smoke", -32000, -32000, 640, 80, 1.0, true)
        .expect("create offscreen OverlayWindow");
    win.set_visible(false);

    let mut renderer =
        D2dOverlayRenderer::new(win.hwnd(), 640, 80, 1.0).expect("create D2dOverlayRenderer");
    assert!(
        renderer.has_liquid_glass(),
        "HLSL LiquidGlassPass must compile and initialize on D3D11"
    );

    // Upload synthetic 320x40 BGRA8 desktop backdrop strip
    let mut bgra = vec![0u8; 320 * 40 * 4];
    for (idx, px) in bgra.chunks_exact_mut(4).enumerate() {
        px[0] = (idx % 255) as u8;
        px[1] = ((idx / 3) % 255) as u8;
        px[2] = 64;
        px[3] = 255;
    }
    renderer.upload_backdrop_bgra(320, 40, &bgra);

    // Upload 64x64 RGBA icon
    let icon_rgba = vec![200u8; 64 * 64 * 4];
    renderer.upload_icon_rgba("smoke-icon".to_owned(), 64, &icon_rgba);
    assert!(renderer.has_icon("smoke-icon"));

    let style = TextStyle::new(12.0, 600, RgbaColor::rgb(248, 250, 255)).tabular();
    let (tw, th) = renderer.measure_text("12:34", style);
    assert!(tw > 0.0 && th > 0.0);

    let tree = UiNode::row()
        .size(640.0, 80.0)
        .pad(Insets::xy(12.0, 10.0))
        .justify(Align::Center)
        .align_items(Align::Center)
        .child(
            UiNode::row()
                .h(52.0)
                .pad(Insets::xy(12.0, 0.0))
                .gap(10.0)
                .radius(16.0)
                .glass(sample_glass())
                .align_items(Align::Center)
                .child(UiNode::icon("smoke-icon", 28.0).radius(6.0))
                .child(UiNode::label("12:34", style)),
        );

    let layout = compute_layout(&tree, 640.0, 80.0);
    assert!(!layout.commands.is_empty());
    renderer
        .render(&layout.commands, 640.0, 80.0)
        .expect("render standard frame");
    renderer
        .render_with_transform(&layout.commands, 640.0, 80.0, 4.0, 0.75)
        .expect("render transformed frame");

    renderer
        .resize(800, 96, 1.25)
        .expect("resize swapchain + DPI");
    renderer
        .render(&layout.commands, 640.0, 76.8)
        .expect("render after resize");

    // Issue #37 regression: overflowing pitch/dimensions, undersized buffers, and
    // CreateTexture2D failures (>16384 max D3D11 dimension) must NEVER call UpdateSubresource
    // against a stale mismatched texture or panic.
    renderer.upload_backdrop_bgra(u32::MAX, 1, &[]);
    renderer.upload_backdrop_bgra(0x4000_0001, 1, &[0u8; 64]);
    renderer.upload_backdrop_bgra(65_536, 65_536, &[0u8; 64]);
    renderer.upload_backdrop_bgra(32_768, 1, &vec![128u8; 32_768 * 4]);
    renderer.upload_icon_rgba("overflow-icon".to_owned(), u32::MAX, &[]);
    renderer.upload_icon_rgba("undersized-icon".to_owned(), 64, &[0u8; 16]);
    assert!(!renderer.has_icon("overflow-icon"));
    assert!(!renderer.has_icon("undersized-icon"));
    // Valid backdrop upload + render still succeeds cleanly afterwards.
    let valid_bgra = vec![200u8; 32 * 8 * 4];
    renderer.upload_backdrop_bgra(32, 8, &valid_bgra);
    renderer
        .render(&layout.commands, 640.0, 76.8)
        .expect("render after failed/valid backdrop uploads");

    // Also exercise Rect::contains edge boundary
    let r = Rect::new(10.0, 10.0, 20.0, 20.0);
    assert!(r.contains(10.0, 10.0));
    assert!(r.contains(30.0, 30.0));
    assert!(!r.contains(30.1, 15.0));
}

#[test]
fn issue_22_device_loss_classification_covers_d2d_and_dxgi_codes() {
    assert!(is_device_lost(D2DERR_RECREATE_TARGET));
    assert!(is_device_lost(DXGI_ERROR_DEVICE_REMOVED));
    assert!(is_device_lost(DXGI_ERROR_DEVICE_RESET));
    assert!(is_device_lost(DXGI_ERROR_DEVICE_HUNG));
    assert!(is_device_lost(DXGI_ERROR_DRIVER_INTERNAL_ERROR));

    assert!(!is_device_lost(S_OK));
    assert!(!is_device_lost(E_INVALIDARG));
    assert!(!is_device_lost(E_OUTOFMEMORY));
}

#[test]
fn issue_22_device_removed_reset_resize_failure_and_adapter_change_recovery() {
    let _guard = GPU_WIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let win = OverlayWindow::new(
        "Kanso GPU Recovery Test",
        -32000,
        -32000,
        640,
        80,
        1.0,
        true,
    )
    .expect("create offscreen OverlayWindow");
    win.set_visible(false);

    let mut renderer =
        D2dOverlayRenderer::new(win.hwnd(), 640, 80, 1.0).expect("create D2dOverlayRenderer");
    assert!(renderer.is_device_ready());
    assert_eq!(renderer.recovery_count(), 0);
    assert_eq!(renderer.dimensions_px(), (640, 80));

    let bgra = vec![140u8; 64 * 16 * 4];
    renderer.upload_backdrop_bgra(64, 16, &bgra);
    let icon_rgba = vec![220u8; 32 * 32 * 4];
    renderer.upload_icon_rgba("app-recovery".to_owned(), 32, &icon_rgba);
    assert!(renderer.has_icon("app-recovery"));

    let style = TextStyle::new(12.0, 600, RgbaColor::rgb(248, 250, 255));
    let tree = UiNode::row()
        .size(640.0, 80.0)
        .pad(Insets::xy(12.0, 10.0))
        .justify(Align::Center)
        .align_items(Align::Center)
        .child(
            UiNode::row()
                .h(52.0)
                .pad(Insets::xy(12.0, 0.0))
                .gap(8.0)
                .radius(16.0)
                .glass(sample_glass())
                .align_items(Align::Center)
                .child(UiNode::icon("app-recovery", 28.0).radius(6.0))
                .child(UiNode::label("Recovery", style)),
        );
    let layout = compute_layout(&tree, 640.0, 80.0);

    // 1. D2DERR_RECREATE_TARGET during EndDraw triggers full D3D11/D2D/DComp rebuild and preserves icons + glass.
    renderer.inject_fault(RendererFault::EndDraw(D2DERR_RECREATE_TARGET));
    renderer
        .render(&layout.commands, 640.0, 80.0)
        .expect("EndDraw D2DERR_RECREATE_TARGET must auto-recover");
    assert_eq!(renderer.recovery_count(), 1);
    assert!(renderer.is_device_ready());
    assert!(renderer.has_liquid_glass());
    assert!(renderer.has_icon("app-recovery"));

    // 2. DXGI Present device-lost errors (DEVICE_REMOVED, DEVICE_RESET, DEVICE_HUNG, DRIVER_INTERNAL_ERROR)
    // all cleanly release the prior DirectComposition target and rebuild without WINDOW_ALREADY_COMPOSED.
    for (idx, hr) in [
        DXGI_ERROR_DEVICE_REMOVED,
        DXGI_ERROR_DEVICE_RESET,
        DXGI_ERROR_DEVICE_HUNG,
        DXGI_ERROR_DRIVER_INTERNAL_ERROR,
    ]
    .into_iter()
    .enumerate()
    {
        renderer.inject_fault(RendererFault::Present(hr));
        renderer
            .render(&layout.commands, 640.0, 80.0)
            .unwrap_or_else(|e| panic!("Present fault {hr:?} must auto-recover, got {e:?}"));
        assert_eq!(renderer.recovery_count(), 2 + idx as u64);
        assert!(renderer.is_device_ready());
        assert!(renderer.has_icon("app-recovery"));
    }

    // 3. Non-device-lost error surfaces cleanly without tearing down the device.
    let recoveries_before = renderer.recovery_count();
    renderer.inject_fault(RendererFault::Present(E_OUTOFMEMORY));
    let err = renderer
        .render(&layout.commands, 640.0, 80.0)
        .expect_err("non-device-lost Present error must be surfaced");
    assert_eq!(err.code(), E_OUTOFMEMORY);
    assert_eq!(renderer.recovery_count(), recoveries_before);
    assert!(renderer.is_device_ready());

    // 4. Failed recovery (transient driver restart) returns a surfaced error without leaving broken COM state,
    // preserves newly uploaded icons in recovery storage, and automatically recovers on the next render!
    renderer.inject_fault(RendererFault::DeviceCreateOnce(DXGI_ERROR_DEVICE_REMOVED));
    let create_err = renderer
        .recover_device()
        .expect_err("injected recovery creation failure must surface error");
    assert_eq!(create_err.code(), DXGI_ERROR_DEVICE_REMOVED);
    assert!(!renderer.is_device_ready());
    assert!(!renderer.has_liquid_glass());
    // Uploading an icon while device is lost caches it for recovery without panicking.
    renderer.upload_icon_rgba("uploaded-while-lost".to_owned(), 32, &icon_rgba);
    assert!(!renderer.has_icon("uploaded-while-lost"));
    // Next render retries device creation, restores both icons + backdrop, and succeeds.
    renderer
        .render(&layout.commands, 640.0, 80.0)
        .expect("subsequent render after transient recovery failure must recover");
    assert!(renderer.is_device_ready());
    assert!(renderer.has_liquid_glass());
    assert!(renderer.has_icon("app-recovery"));
    assert!(renderer.has_icon("uploaded-while-lost"));

    // 5. Resize failures: real >16384 DXGI failure and injected E_OUTOFMEMORY must preserve prior
    // dimensions, rebind swapchain target, and keep subsequent renders working.
    let before_dims = renderer.dimensions_px();
    let before_scale = renderer.scale();
    assert!(
        renderer.resize(32_768, 32_768, 2.0).is_err(),
        "oversized swapchain resize (>16384) must return Err"
    );
    assert_eq!(renderer.dimensions_px(), before_dims);
    assert!((renderer.scale() - before_scale).abs() < 1e-4);
    assert!(
        renderer.is_device_ready(),
        "failed resize must rebind previous target"
    );
    renderer
        .render(&layout.commands, 640.0, 80.0)
        .expect("render must still succeed after failed oversized resize");

    renderer.inject_fault(RendererFault::ResizeBuffers(E_OUTOFMEMORY));
    let oom_resize = renderer
        .resize(720, 90, 1.25)
        .expect_err("injected OOM resize must return Err");
    assert_eq!(oom_resize.code(), E_OUTOFMEMORY);
    assert_eq!(renderer.dimensions_px(), before_dims);
    assert!(renderer.is_device_ready());

    // 6. Device-lost during ResizeBuffers triggers full recovery at the target dimensions.
    let recoveries_before_resize = renderer.recovery_count();
    renderer.inject_fault(RendererFault::ResizeBuffers(DXGI_ERROR_DEVICE_RESET));
    renderer
        .resize(800, 100, 1.25)
        .expect("device-lost during ResizeBuffers must recover at new dimensions");
    assert_eq!(renderer.recovery_count(), recoveries_before_resize + 1);
    assert_eq!(renderer.dimensions_px(), (800, 100));
    assert!((renderer.scale() - 1.25).abs() < 1e-4);
    assert!(renderer.is_device_ready());
    assert!(renderer.has_icon("app-recovery"));

    // 7. Adapter / display / DPI changes: StaleDisplayAdapter forces rebuild on handle_display_change
    // and resize, and multi-DPI transitions keep rendering cleanly.
    let recoveries_before_disp = renderer.recovery_count();
    assert!(
        !renderer
            .handle_display_change()
            .expect("healthy display check must succeed")
    );
    renderer.inject_fault(RendererFault::StaleDisplayAdapter);
    assert!(
        renderer
            .handle_display_change()
            .expect("stale adapter display change must recover"),
        "handle_display_change must report recovery on stale adapter"
    );
    assert_eq!(renderer.recovery_count(), recoveries_before_disp + 1);
    assert!(renderer.is_device_ready());
    assert!(renderer.has_icon("app-recovery"));

    for (w, h, scale) in [(960, 120, 1.5), (1280, 160, 2.0), (640, 80, 1.0)] {
        renderer
            .resize(w, h, scale)
            .unwrap_or_else(|e| panic!("DPI/resolution change {w}x{h}@{scale} failed: {e:?}"));
        renderer
            .render(&layout.commands, w as f32 / scale, h as f32 / scale)
            .expect("render after DPI/resolution change");
    }
}

#[test]
fn issue_20_explorer_restart_taskbar_created_message_emits_overlay_event() {
    let _guard = GPU_WIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let win = OverlayWindow::new(
        "Kanso Explorer Restart Test",
        -32000,
        -32000,
        320,
        48,
        1.0,
        false,
    )
    .expect("create offscreen OverlayWindow");
    win.set_visible(false);

    let msg_name: Vec<u16> = "TaskbarCreated\0".encode_utf16().collect();
    // SAFETY: Querying Windows' registered `TaskbarCreated` broadcast message ID and sending it
    // directly to our own hidden test HWND (never broadcasting to the live desktop).
    let tb_msg = unsafe { RegisterWindowMessageW(PCWSTR(msg_name.as_ptr())) };
    assert_ne!(
        tb_msg, 0,
        "RegisterWindowMessageW(TaskbarCreated) must succeed"
    );

    // SAFETY: Delivering the registered `TaskbarCreated` message to our own offscreen HWND.
    unsafe {
        let _ = SendMessageW(win.hwnd(), tb_msg, Some(WPARAM(0)), Some(LPARAM(0)));
    }

    let events = win.poll_events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, OverlayEvent::TaskbarCreated)),
        "OverlayWindow must emit OverlayEvent::TaskbarCreated on Explorer restart, got {events:?}"
    );
}

#[test]
fn issue_132_shared_gpu_context_multi_window_trim_prune_and_coordinated_recovery() {
    use std::collections::HashSet;

    let _guard = GPU_WIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let shared = SharedGpuContext::new().expect("SharedGpuContext init");
    let gen0 = shared.generation();

    let win_bar =
        OverlayWindow::new_secondary("Kanso Shared Bar", -32000, -32000, 320, 64, 1.0, true)
            .expect("bar hwnd");
    let win_studio =
        OverlayWindow::new_secondary("Kanso Shared Studio", -32000, -32000, 320, 240, 1.0, true)
            .expect("studio hwnd");

    let mut r_bar =
        D2dOverlayRenderer::new_with_shared(shared.clone(), win_bar.hwnd(), 320, 64, 1.0, true)
            .expect("bar renderer");
    let mut r_studio = D2dOverlayRenderer::new_with_shared(
        shared.clone(),
        win_studio.hwnd(),
        320,
        240,
        1.0,
        false,
    )
    .expect("studio renderer");

    assert!(r_bar.has_liquid_glass());
    assert!(
        !r_studio.has_liquid_glass(),
        "Studio renderer must skip LiquidGlassPass allocation"
    );
    assert_eq!(shared.generation(), gen0);

    let icon = vec![180u8; 8 * 8 * 4];
    r_bar.upload_icon_rgba("keep".to_owned(), 8, &icon);
    r_bar.upload_icon_rgba("closed".to_owned(), 8, &icon);
    assert!(r_bar.has_icon("keep"));
    assert!(r_bar.has_icon("closed"));

    let mut live = HashSet::new();
    live.insert("keep");
    r_bar.prune_inactive_icons(&live);
    assert!(r_bar.has_icon("keep"));
    assert!(
        !r_bar.has_icon("closed"),
        "closed app icon must be pruned from cache and recovery store"
    );

    let cmds = vec![DrawCmd::FillRoundedRect {
        rect: Rect::new(4.0, 4.0, 64.0, 32.0),
        radius: 6.0,
        color: RgbaColor::rgb(40, 80, 160),
    }];
    r_bar.render(&cmds, 320.0, 64.0).expect("bar render");
    r_studio.render(&cmds, 320.0, 240.0).expect("studio render");

    // Device loss on bar rebuilds the shared context once; studio rebinds without recreating it again.
    r_bar.inject_fault(RendererFault::Present(DXGI_ERROR_DEVICE_REMOVED));
    r_bar
        .render(&cmds, 320.0, 64.0)
        .expect("bar recovers shared device");
    let gen1 = shared.generation();
    assert_eq!(gen1, gen0 + 1);
    assert!(r_bar.has_icon("keep"));
    assert!(!r_bar.has_icon("closed"));

    r_studio
        .render(&cmds, 320.0, 240.0)
        .expect("studio rebinds to already-recovered shared device");
    assert_eq!(
        shared.generation(),
        gen1,
        "sibling renderer must reuse recovered shared device without a second rebuild"
    );

    // Dropping studio and trimming shared context keeps bar healthy.
    drop(r_studio);
    drop(win_studio);
    shared.trim();
    r_bar
        .render(&cmds, 320.0, 64.0)
        .expect("bar remains healthy after sibling drop and DXGI Trim");
}
