//! Structured error types for `kanso-ui`.
//!
//! Distinguishes recoverable GPU/rendering transitions (e.g. device-lost recovery or shader
//! fallback) from fatal initialization failures without exposing sensitive window titles or paths.

use thiserror::Error;

const D2DERR_RECREATE_TARGET_CODE: i32 = 0x8899_000C_u32 as i32;
const DXGI_ERROR_DEVICE_REMOVED_CODE: i32 = 0x887A_0005_u32 as i32;
const DXGI_ERROR_DEVICE_HUNG_CODE: i32 = 0x887A_0006_u32 as i32;
const DXGI_ERROR_DEVICE_RESET_CODE: i32 = 0x887A_0007_u32 as i32;
const DXGI_ERROR_DRIVER_INTERNAL_ERROR_CODE: i32 = 0x887A_0020_u32 as i32;

/// Structured error type for `kanso-ui` window creation, GPU device setup, and rendering.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum UiError {
    #[error("window creation failed during {context} (hresult={code:?})")]
    WindowCreate {
        context: &'static str,
        code: Option<i32>,
    },
    #[error("GPU device initialization failed during {context} (hresult={code:?})")]
    GpuDeviceInit {
        context: &'static str,
        code: Option<i32>,
    },
    #[error("swapchain initialization failed during {context} (hresult={code:?})")]
    SwapChainInit {
        context: &'static str,
        code: Option<i32>,
    },
    #[error("GPU device lost (hresult={code:#010x}); pipeline recreation required")]
    DeviceLost { code: i32 },
    #[error("HLSL shader stage {stage} fell back to software/ambient path")]
    ShaderCompileFallback { stage: &'static str },
    #[error("render operation failed during {context} (hresult={code:?})")]
    RenderFailed {
        context: &'static str,
        code: Option<i32>,
    },
    #[error("invalid surface dimensions {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
}

impl UiError {
    /// Returns `true` when callers can recover (e.g., recreate GPU resources or fall back).
    #[must_use]
    pub const fn is_recoverable(&self) -> bool {
        matches!(
            self,
            Self::DeviceLost { .. }
                | Self::ShaderCompileFallback { .. }
                | Self::RenderFailed { .. }
        )
    }

    /// Maps a raw Win32/DXGI/Direct2D `HRESULT` code into a structured [`UiError`], promoting
    /// device-lost and recreate-target codes to [`Self::DeviceLost`].
    #[must_use]
    pub const fn from_hresult(context: &'static str, code: i32) -> Self {
        match code {
            D2DERR_RECREATE_TARGET_CODE
            | DXGI_ERROR_DEVICE_REMOVED_CODE
            | DXGI_ERROR_DEVICE_HUNG_CODE
            | DXGI_ERROR_DEVICE_RESET_CODE
            | DXGI_ERROR_DRIVER_INTERNAL_ERROR_CODE => Self::DeviceLost { code },
            _ => Self::RenderFailed {
                context,
                code: Some(code),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_error_classifies_recoverable_vs_fatal_and_maps_device_lost() {
        assert!(UiError::DeviceLost { code: 0 }.is_recoverable());
        assert!(UiError::ShaderCompileFallback { stage: "pixel" }.is_recoverable());
        assert!(
            UiError::RenderFailed {
                context: "present",
                code: Some(1)
            }
            .is_recoverable()
        );
        assert!(
            !UiError::WindowCreate {
                context: "create_window",
                code: None
            }
            .is_recoverable()
        );
        assert!(
            !UiError::GpuDeviceInit {
                context: "d3d11",
                code: Some(-1)
            }
            .is_recoverable()
        );
        assert!(
            !UiError::SwapChainInit {
                context: "swapchain",
                code: None
            }
            .is_recoverable()
        );
        assert!(
            !UiError::InvalidDimensions {
                width: 0,
                height: 0
            }
            .is_recoverable()
        );

        for code in [
            D2DERR_RECREATE_TARGET_CODE,
            DXGI_ERROR_DEVICE_REMOVED_CODE,
            DXGI_ERROR_DEVICE_HUNG_CODE,
            DXGI_ERROR_DEVICE_RESET_CODE,
            DXGI_ERROR_DRIVER_INTERNAL_ERROR_CODE,
        ] {
            let err = UiError::from_hresult("end_draw", code);
            assert_eq!(err, UiError::DeviceLost { code });
            assert!(err.is_recoverable());
        }

        let other = UiError::from_hresult("end_draw", -2_147_467_259);
        assert!(matches!(other, UiError::RenderFailed { .. }));
        assert!(!other.to_string().contains("C:\\"));
    }
}
