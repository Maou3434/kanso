//! Zero-registry Windows Core Audio (WASAPI `IAudioEndpointVolume`) master volume & mute control.
//!
//! Reads and updates the default audio render endpoint purely in-memory via COM.

/// Snapshot of the default Windows master audio render endpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MasterAudioState {
    /// Master volume percentage (`0..=100`).
    pub volume_pct: u8,
    /// `true` when master audio output is muted.
    pub muted: bool,
    /// `true` when a live WASAPI render endpoint was queried successfully.
    pub available: bool,
}

/// Reads the current master volume (`0..=100`) and mute state from the default render endpoint.
#[must_use]
pub fn read_master_audio_state() -> MasterAudioState {
    #[cfg(target_os = "windows")]
    {
        win_imp::read_master_audio_state()
    }
    #[cfg(not(target_os = "windows"))]
    {
        MasterAudioState::default()
    }
}

/// Sets the master output volume scalar (`0.0..=1.0`) on the default render endpoint.
pub fn set_master_volume_scalar(level: f32) -> bool {
    let clamped = level.clamp(0.0, 1.0);
    #[cfg(target_os = "windows")]
    {
        win_imp::set_master_volume_scalar(clamped)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = clamped;
        false
    }
}

#[cfg(target_os = "windows")]
mod win_imp {
    use super::MasterAudioState;
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{
        IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
    };
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};

    fn default_endpoint_volume() -> Option<IAudioEndpointVolume> {
        // SAFETY: Standard WASAPI COM activation of the default audio render endpoint.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
            device
                .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
                .ok()
        }
    }

    pub fn read_master_audio_state() -> MasterAudioState {
        let Some(ep) = default_endpoint_volume() else {
            return MasterAudioState::default();
        };
        // SAFETY: Reading master scalar volume and mute flag from a live `IAudioEndpointVolume`.
        unsafe {
            let scalar = ep
                .GetMasterVolumeLevelScalar()
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            let muted = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            MasterAudioState {
                volume_pct: (scalar * 100.0).round().clamp(0.0, 100.0) as u8,
                muted,
                available: true,
            }
        }
    }

    pub fn set_master_volume_scalar(level: f32) -> bool {
        let Some(ep) = default_endpoint_volume() else {
            return false;
        };
        // SAFETY: Setting master scalar volume on a live `IAudioEndpointVolume` with null event context.
        unsafe {
            ep.SetMasterVolumeLevelScalar(level, std::ptr::null())
                .is_ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_audio_state_reads_valid_percentage_range() {
        let _ = crate::init_com_mta();
        let st = read_master_audio_state();
        assert!(st.volume_pct <= 100);
    }
}
