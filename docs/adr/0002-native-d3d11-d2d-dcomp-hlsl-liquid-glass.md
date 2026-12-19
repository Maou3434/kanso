# ADR-0002: Native D3D11 + Direct2D + DirectComposition + HLSL Liquid Glass Engine

- **Status**: Accepted
- **Date**: 2026-12-11

## Context

The initial prototype (`legacy/lappy-taskbar`, built on Rune + `wgpu` DX12) consumed ~231 MB of resident GPU/CPU memory and carried large transitive dependencies, undermining Kanso's goal of a tiny resident Windows daemon.

## Decision

Replace the `wgpu` DX12 stack with a dedicated native Win32/DirectX UI engine (`crates/kanso-ui`):

- Exact-sized `DXGI_ALPHA_MODE_PREMULTIPLIED` swapchain bound to `IDCompositionVisual` (`WS_EX_NOREDIRECTIONBITMAP`).
- Custom D3D11 HLSL `LiquidGlassPass` (scissor-clipped per glass pill) rendering analytical `sdRoundedBox` Snell refraction, RGB chromatic dispersion, vibrancy, and Fresnel caustics directly onto the backbuffer.
- Direct2D + DirectWrite (`IDWriteTextLayout` cache + OpenType `'tnum'`) composited on top, driven by `taffy` flexbox layout and pure-Rust critically-damped `Spring` physics.
- Dedicated `DesktopStripCapturer` instances for taskbar and Dynamic Notch (`WDA_EXCLUDEFROMCAPTURE` enforced to prevent screen-capture feedback loops).

## Consequences

- **Positive**: Cuts resident daemon memory from ~231 MB to ~23–37 MB, release binary to ~2.9 MB, and idle CPU to `0%` via kernel blocking waits.
- **Negative / Tradeoffs**: Requires explicit D3D11/DXGI device-lost recovery (`D2DERR_RECREATE_TARGET`, `d3d_ctx.Flush()` before `ResizeBuffers`) and strict renderer-before-HWND drop ordering.
- **Enforcement**: `apps/kanso-bench --check-budgets` enforces GPU overlay private-memory delta (`<= 128 MB`), layout latency (`<= 5 ms`), and release binary size (`<= 5.0 MB`) in CI.
