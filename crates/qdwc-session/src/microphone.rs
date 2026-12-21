// SPDX-License-Identifier: GPL-3.0-only

//! Windows' consent for the microphone. The microphone is recorded through WASAPI, which never
//! asks: a packaged app is then refused it, its switch off in the privacy settings. A
//! MediaCapture for audio asks, as the cameras' does, and Windows remembers the answer.

use std::sync::Once;

use log::{info, warn};
use windows::Media::Capture::{
    MediaCapture, MediaCaptureInitializationSettings, StreamingCaptureMode,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

static ASKED: Once = Once::new();

/// Asks Windows once for the microphone, away from the caller's thread: its prompt waits for
/// the user.
pub fn ask() {
    ASKED.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("microphone-access".into())
            .spawn(|| match initialize() {
                Ok(()) => info!("microphone: allowed by Windows"),
                Err(e) => warn!("microphone: refused by Windows ({e}), see its privacy settings"),
            });
        if let Err(e) = spawned {
            warn!("microphone: cannot ask Windows: {e}");
        }
    });
}

fn initialize() -> windows::core::Result<()> {
    // SAFETY: joining the multithreaded apartment, on a thread of its own.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let settings = MediaCaptureInitializationSettings::new()?;
    settings.SetStreamingCaptureMode(StreamingCaptureMode::Audio)?;
    let capture = MediaCapture::new()?;
    capture.InitializeWithSettingsAsync(&settings)?.join()?;
    capture.Close()
}
