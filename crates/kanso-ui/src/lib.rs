//! Lightweight native Windows overlay UI engine for **Kanso**.
//!
//! - [`anim`]: Pure Rust damped spring physics for smooth pop-out and auto-hide transitions.
//! - [`layout`]: Pure Rust declarative flexbox tree (`taffy`), hit-testing, and flattened draw commands.
//! - [`liquid_glass`]: D3D11 HLSL Liquid Glass optical refraction pass (Snell bevel bending,
//!   RGB chromatic dispersion, backdrop vibrancy boost, and 360° Fresnel caustics).
//! - [`renderer`]: Native D3D11 + Direct2D + DirectWrite + DirectComposition GPU compositor
//!   combining the HLSL Liquid Glass pass with crisp foreground UI and cached `64×64` icons.
//! - [`window`]: Click-through DirectComposition overlay window (`WS_EX_NOREDIRECTIONBITMAP`),
//!   native Win32 popup menus, and system tray controller.

pub mod anim;
pub mod error;
pub mod layout;

#[cfg(target_os = "windows")]
pub mod liquid_glass;

#[cfg(target_os = "windows")]
pub mod renderer;

#[cfg(target_os = "windows")]
pub mod window;

#[cfg(target_os = "windows")]
pub use window::OverlayKey;

pub use anim::Spring;
pub use error::UiError;
pub use layout::{
    Align, Axis, DrawCmd, GlassAppearance, HitRegion, Insets, LayoutResult, Rect, TextAlign,
    TextFont, TextStyle, UiNode, VectorShape,
};
