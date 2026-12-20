//! Windows 10/11 Now Playing media session adapter via WinRT
//! `GlobalSystemMediaTransportControlsSessionManager` (GSMTC), with `SendInput` fallback.
//!
//! Designed to live on its own dedicated background worker thread so cross-process COM IPC
//! (`TryGetMediaPropertiesAsync().join()`) can never stall taskbar window enumeration or UI rendering.

use crate::actions;

/// Transport command dispatched to the active Windows media session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaCommand {
    TogglePlayPause,
    Next,
    Prev,
}

/// Snapshot of the currently active system media session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaSnapshot {
    pub title: String,
    pub artist: String,
    pub app_name: String,
    pub is_playing: bool,
    pub has_session: bool,
    /// Decoded `64 × 64` RGBA album art thumbnail (present only when track artwork is available).
    pub thumbnail_rgba: Option<Vec<u8>>,
}

/// Formats common Windows AppUserModelIDs (Spotify, Chrome, Edge, Apple Music, VLC, Media Player)
/// into concise user-facing labels using token-level matching so unrelated apps (e.g. `"Frozen"`,
/// `"Ryzen"`, `"Knowledge"`) are never misclassified by loose substring collisions.
#[must_use]
pub fn friendly_media_app_name(aumid: &str) -> String {
    let lower = aumid.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| matches!(c, '\\' | '/' | '!' | '.' | '_' | '-' | ' '))
        .filter(|t| !t.is_empty())
        .collect();

    let has_token = |needle: &str| tokens.contains(&needle);

    if has_token("spotify") || has_token("spotifyab") || has_token("spotifymusic") {
        return "Spotify".to_owned();
    }
    if has_token("chrome") || has_token("chromium") || has_token("googlechrome") {
        return "Chrome".to_owned();
    }
    if has_token("msedge") || has_token("microsoftedge") || has_token("edge") {
        return "Edge".to_owned();
    }
    if has_token("firefox") || has_token("zen") || has_token("zenbrowser") {
        return "Browser".to_owned();
    }
    if has_token("applemusic")
        || has_token("appleinc")
        || has_token("itunes")
        || (has_token("apple") && has_token("music"))
    {
        return "Apple Music".to_owned();
    }
    if has_token("vlc") || has_token("videolan") {
        return "VLC".to_owned();
    }
    if has_token("zunemusic") || has_token("zune") || has_token("mediaplayer") {
        return "Media Player".to_owned();
    }
    let stem = aumid
        .rsplit(['\\', '/', '!', '.'])
        .find(|part| {
            !part.is_empty()
                && !part.eq_ignore_ascii_case("exe")
                && !part.eq_ignore_ascii_case("app")
        })
        .unwrap_or("Media");
    stem.chars().take(16).collect()
}

#[cfg(target_os = "windows")]
const ASYNC_TIMEOUT_MS: u64 = 500;

/// Waits for a WinRT `IAsyncOperation` up to `ASYNC_TIMEOUT_MS` without blocking forever on a hung app.
#[cfg(target_os = "windows")]
macro_rules! wait_async_op {
    ($op_result:expr) => {{
        match $op_result {
            Ok(op) => {
                let deadline =
                    std::time::Instant::now() + std::time::Duration::from_millis(ASYNC_TIMEOUT_MS);
                loop {
                    match op.Status() {
                        Ok(status) if status.0 == 0 => {
                            if std::time::Instant::now() >= deadline {
                                let _ = op.Cancel();
                                break None;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Ok(status) if status.0 == 1 => break op.GetResults().ok(),
                        _ => break None,
                    }
                }
            }
            Err(_) => None,
        }
    }};
}

/// Stateful GSMTC session poller and command executor (run exclusively on its own worker thread).
pub struct MediaSessionPoller {
    #[cfg(target_os = "windows")]
    manager: Option<windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager>,
    #[cfg(target_os = "windows")]
    cached_art_key: Option<(String, String)>,
    #[cfg(target_os = "windows")]
    cached_art_rgba: Option<Vec<u8>>,
}

impl Default for MediaSessionPoller {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaSessionPoller {
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "windows")]
            manager: None,
            #[cfg(target_os = "windows")]
            cached_art_key: None,
            #[cfg(target_os = "windows")]
            cached_art_rgba: None,
        }
    }

    #[cfg(target_os = "windows")]
    fn ensure_manager(
        &mut self,
    ) -> Option<&windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager> {
        use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager;
        if self.manager.is_none() {
            self.manager =
                wait_async_op!(GlobalSystemMediaTransportControlsSessionManager::RequestAsync());
        }
        self.manager.as_ref()
    }

    /// Queries the current active media session metadata and playback state.
    #[must_use]
    pub fn poll(&mut self) -> MediaSnapshot {
        #[cfg(target_os = "windows")]
        {
            use windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus;
            let Some(mgr) = self.ensure_manager() else {
                return MediaSnapshot::default();
            };
            let session = match mgr.GetCurrentSession() {
                Ok(s) => s,
                Err(err) => {
                    // Reset cached COM manager on RPC/COM disconnection errors (non-S_OK HRESULT)
                    // so the next poll cleanly re-acquires a live GSMTC session manager.
                    if err.code().0 != 0 {
                        self.manager = None;
                    }
                    return MediaSnapshot::default();
                }
            };

            let is_playing = session
                .GetPlaybackInfo()
                .ok()
                .and_then(|info| info.PlaybackStatus().ok())
                .is_some_and(|st| {
                    st == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
                });

            let app_name = session
                .SourceAppUserModelId()
                .ok()
                .map(|s| friendly_media_app_name(&s.to_string()))
                .unwrap_or_else(|| "Media".to_owned());

            let props_opt = wait_async_op!(session.TryGetMediaPropertiesAsync());
            let (title, artist) = props_opt
                .as_ref()
                .map(|props| {
                    let t = props.Title().map(|s| s.to_string()).unwrap_or_default();
                    let a = props.Artist().map(|s| s.to_string()).unwrap_or_default();
                    (t.trim().to_owned(), a.trim().to_owned())
                })
                .unwrap_or_default();

            let art_key = if title.is_empty() {
                None
            } else {
                Some((title.clone(), artist.clone()))
            };
            if art_key != self.cached_art_key {
                self.cached_art_key = art_key;
                self.cached_art_rgba = props_opt
                    .as_ref()
                    .and_then(decode_gsmtc_thumbnail_rgba);
            }

            MediaSnapshot {
                title,
                artist,
                app_name,
                is_playing,
                has_session: true,
                thumbnail_rgba: self.cached_art_rgba.clone(),
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            MediaSnapshot::default()
        }
    }

    /// Executes a transport command against the active GSMTC session, falling back to media keys.
    pub fn execute_command(&mut self, cmd: MediaCommand) {
        #[cfg(target_os = "windows")]
        let handled = match self.ensure_manager().map(|mgr| mgr.GetCurrentSession()) {
            Some(Ok(session)) => match cmd {
                MediaCommand::TogglePlayPause => wait_async_op!(session.TryTogglePlayPauseAsync()),
                MediaCommand::Next => wait_async_op!(session.TrySkipNextAsync()),
                MediaCommand::Prev => wait_async_op!(session.TrySkipPreviousAsync()),
            }
            .unwrap_or(false),
            Some(Err(err)) => {
                if err.code().0 != 0 {
                    self.manager = None;
                }
                false
            }
            None => false,
        };
        #[cfg(not(target_os = "windows"))]
        let handled = false;

        if !handled {
            match cmd {
                MediaCommand::TogglePlayPause => actions::media_play_pause(),
                MediaCommand::Next => actions::media_next(),
                MediaCommand::Prev => actions::media_prev(),
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn decode_gsmtc_thumbnail_rgba(
    props: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties,
) -> Option<Vec<u8>> {
    use windows::Storage::Streams::DataReader;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICImagingFactory,
        WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
        WICDecodeMetadataCacheOnLoad,
    };
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::UI::Shell::SHCreateMemStream;

    let thumb_ref = props.Thumbnail().ok()?;
    let stream = wait_async_op!(thumb_ref.OpenReadAsync())?;
    let size_u64 = stream.Size().ok()?;
    if size_u64 == 0 || size_u64 > 2 * 1024 * 1024 {
        return None;
    }
    let size = size_u64 as u32;
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    let loaded = wait_async_op!(reader.LoadAsync(size))?;
    if loaded == 0 {
        return None;
    }
    let mut raw = vec![0u8; loaded as usize];
    reader.ReadBytes(&mut raw).ok()?;

    const ART_SIZE: u32 = crate::windows::ICON_EXPORT_SIZE;
    // SAFETY: Decoding an in-memory image buffer via WIC into a `64 × 64` RGBA pixel buffer.
    unsafe {
        let mem_stream = SHCreateMemStream(Some(&raw))?;
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let decoder = factory
            .CreateDecoderFromStream(
                &mem_stream,
                std::ptr::null(),
                WICDecodeMetadataCacheOnLoad,
            )
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let scaler = factory.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&frame, ART_SIZE, ART_SIZE, WICBitmapInterpolationModeFant)
            .ok()?;
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        let stride = ART_SIZE * 4;
        let mut rgba = vec![0u8; (stride * ART_SIZE) as usize];
        converter.CopyPixels(std::ptr::null(), stride, &mut rgba).ok()?;
        Some(rgba)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_common_aumids_cleanly() {
        assert_eq!(
            friendly_media_app_name("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"),
            "Spotify"
        );
        assert_eq!(friendly_media_app_name("chrome.exe"), "Chrome");
        assert_eq!(
            friendly_media_app_name("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"),
            "Media Player"
        );
        // Unrelated app names containing substrings "zen"/"edge"/"apple" must NOT be mislabeled.
        assert_eq!(friendly_media_app_name("Frozen.exe"), "Frozen");
        assert_eq!(friendly_media_app_name("RyzenMaster.exe"), "RyzenMaster");
        assert_eq!(friendly_media_app_name("Knowledge.exe"), "Knowledge");
        assert_eq!(friendly_media_app_name("Pineapple.exe"), "Pineapple");
        assert_eq!(friendly_media_app_name("msedge.exe"), "Edge");
        assert_eq!(friendly_media_app_name("zen.exe"), "Browser");
    }
}
