//! Core abstractions for the **Kanso** Windows UI customization framework.
//!
//! Provides shared color primitives ([`RgbaColor`], [`ThemeAccent`]), module reporting
//! ([`ApplyReport`]), and the [`CustomizerModule`] lifecycle trait.
//!
//! ```
//! use kanso_core::RgbaColor;
//!
//! let c = RgbaColor::rgb(56, 189, 248).with_alpha(0.5);
//! assert_eq!(c.r, 56);
//! assert_eq!(c.a, 128);
//! ```

/// Straight-alpha 8-bit RGBA color with conversion to Win32 `ABGR`, `COLORREF`, and normalized floats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RgbaColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl RgbaColor {
    /// Creates a new RGBA color.
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Creates an opaque RGB color (`a = 255`).
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Returns a copy with alpha scaled from normalized `0.0..=1.0`.
    #[must_use]
    pub fn with_alpha(self, alpha: f32) -> Self {
        let clamped = alpha.clamp(0.0, 1.0);
        let a = (clamped * 255.0).round() as u8;
        Self { a, ..self }
    }

    /// Packs into `0xAABBGGRR` (`DWORD`).
    #[must_use]
    pub const fn to_abgr_u32(self) -> u32 {
        ((self.a as u32) << 24)
            | ((self.b as u32) << 16)
            | ((self.g as u32) << 8)
            | (self.r as u32)
    }

    /// Packs into `0x00BBGGRR` (`COLORREF`).
    #[must_use]
    pub const fn to_colorref(self) -> u32 {
        ((self.b as u32) << 16) | ((self.g as u32) << 8) | (self.r as u32)
    }

    /// Packs into `0xRRGGBB` (`u32`) RGB color word.
    #[must_use]
    pub const fn to_rgb_hex_u32(self) -> u32 {
        ((self.r as u32) << 16) | ((self.g as u32) << 8) | (self.b as u32)
    }

    /// Converts to normalized `[r, g, b, a]` in `0.0..=1.0`.
    #[must_use]
    pub fn to_f32_array(self) -> [f32; 4] {
        [
            f32::from(self.r) / 255.0,
            f32::from(self.g) / 255.0,
            f32::from(self.b) / 255.0,
            f32::from(self.a) / 255.0,
        ]
    }

    /// Formats as `#RRGGBB` hex string.
    #[must_use]
    pub fn to_hex_rgb(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }
}

/// Curated semantic accent definition used across Kanso modules.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThemeAccent {
    pub index: usize,
    pub id: &'static str,
    pub name: &'static str,
    /// Base tint color for dark glass surfaces.
    pub tint: RgbaColor,
    /// Bright UI highlight color for active indicators and focus borders.
    pub highlight: RgbaColor,
    /// Perceptual accent hue in degrees (`0.0..360.0`).
    pub oklch_hue: f32,
}

/// The 6 built-in Kanso semantic accents.
pub const ACCENT_PALETTE: [ThemeAccent; 6] = [
    ThemeAccent {
        index: 0,
        id: "obsidian",
        name: "Obsidian",
        tint: RgbaColor::rgb(20, 23, 31),
        highlight: RgbaColor::rgb(148, 163, 184),
        oklch_hue: 255.0,
    },
    ThemeAccent {
        index: 1,
        id: "cyber-cyan",
        name: "Cyber Cyan",
        tint: RgbaColor::rgb(10, 38, 54),
        highlight: RgbaColor::rgb(6, 182, 212),
        oklch_hue: 210.0,
    },
    ThemeAccent {
        index: 2,
        id: "royal-blue",
        name: "Royal Blue",
        tint: RgbaColor::rgb(15, 29, 64),
        highlight: RgbaColor::rgb(59, 130, 246),
        oklch_hue: 250.0,
    },
    ThemeAccent {
        index: 3,
        id: "emerald",
        name: "Emerald Glass",
        tint: RgbaColor::rgb(10, 42, 34),
        highlight: RgbaColor::rgb(16, 185, 129),
        oklch_hue: 160.0,
    },
    ThemeAccent {
        index: 4,
        id: "amber",
        name: "Sunset Amber",
        tint: RgbaColor::rgb(52, 30, 12),
        highlight: RgbaColor::rgb(245, 158, 11),
        oklch_hue: 70.0,
    },
    ThemeAccent {
        index: 5,
        id: "violet",
        name: "Violet Pulse",
        tint: RgbaColor::rgb(36, 18, 62),
        highlight: RgbaColor::rgb(139, 92, 246),
        oklch_hue: 295.0,
    },
];

/// Returns the [`ThemeAccent`] for a given index, clamping out-of-range indices to `0`.
#[must_use]
pub const fn accent_by_index(index: usize) -> ThemeAccent {
    if index < ACCENT_PALETTE.len() {
        ACCENT_PALETTE[index]
    } else {
        ACCENT_PALETTE[0]
    }
}

/// Diagnostic result returned after applying or restoring a customizer module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyReport {
    pub module_id: &'static str,
    pub windows_affected: usize,
    pub simulated: bool,
    pub abgr_color: u32,
    pub summary: String,
}

/// Unified contract implemented by every Kanso desktop customizer module.
pub trait CustomizerModule {
    /// Stable machine identifier (e.g. `"taskbar"`).
    fn id(&self) -> &'static str;

    /// Human-readable display title.
    fn name(&self) -> &'static str;

    /// Short description of what this module customizes.
    fn description(&self) -> &'static str;

    /// Whether customization is currently active.
    fn is_enabled(&self) -> bool;

    /// Applies the module's current configuration to the Windows shell.
    fn apply(&mut self) -> Result<ApplyReport, String>;

    /// Restores the unmodified stock Windows state for this module's targets.
    fn restore_default(&mut self) -> Result<ApplyReport, String>;

    /// Returns the most recent [`ApplyReport`], if any.
    fn last_report(&self) -> Option<&ApplyReport>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_packs_to_win32_abgr_and_colorref() {
        let color = RgbaColor::new(0x12, 0x34, 0x56, 0x78);
        assert_eq!(color.to_abgr_u32(), 0x7856_3412);
        assert_eq!(color.to_colorref(), 0x0056_3412);
        assert_eq!(color.to_hex_rgb(), "#123456");
    }

    #[test]
    fn with_alpha_clamps_and_scales_cleanly() {
        let base = RgbaColor::rgb(10, 20, 30);
        assert_eq!(base.with_alpha(0.0).a, 0);
        assert_eq!(base.with_alpha(1.0).a, 255);
        assert_eq!(base.with_alpha(0.5).a, 128);
        assert_eq!(base.with_alpha(2.5).a, 255);
    }
}
