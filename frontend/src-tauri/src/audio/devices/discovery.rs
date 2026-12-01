use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use log::error;

use super::configuration::{AudioDevice, DeviceType};
use super::platform;

/// List all available audio devices on the system
pub async fn list_audio_devices() -> Result<Vec<AudioDevice>> {
    let host = cpal::default_host();

    // Platform-specific device enumeration
    let mut devices = {
        #[cfg(target_os = "windows")]
        {
            platform::configure_windows_audio(&host)?
        }

        #[cfg(target_os = "linux")]
        {
            platform::configure_linux_audio(&host)?
        }

        #[cfg(target_os = "macos")]
        {
            platform::configure_macos_audio(&host)?
        }
    };

    // Add any additional devices from the default host
    if let Ok(other_devices) = host.devices() {
        for device in other_devices {
            if let Ok(name) = device.name() {
                if !devices.iter().any(|d| d.name == name) {
                    devices.push(AudioDevice::new(name, DeviceType::Output));
                }
            }
        }
    }

    Ok(devices)
}

/// Trigger audio permission request on platforms that require it
/// Returns Ok(true) if permission is granted, Ok(false) if denied, Err if something went wrong
pub fn trigger_audio_permission() -> Result<bool> {
    use log::info;

    let host = cpal::default_host();
    let device = match host.default_input_device() {
        Some(d) => d,
        None => {
            info!("[trigger_audio_permission] No default input device found - permission likely denied");
            return Ok(false);
        }
    };

    let config = match device.default_input_config() {
        Ok(c) => c,
        Err(e) => {
            info!("[trigger_audio_permission] Failed to get input config: {} - permission likely denied", e);
            return Ok(false);
        }
    };

    // Build and start an input stream to trigger the permission request
    let stream = match device.build_input_stream(
        &config.into(),
        |_data: &[f32], _: &cpal::InputCallbackInfo| {
            // Do nothing, we just want to trigger the permission request
        },
        |err| error!("Error in audio stream: {}", err),
        None,
    ) {
        Ok(s) => s,
        Err(e) => {
            info!("[trigger_audio_permission] Failed to build input stream: {} - permission likely denied", e);
            return Ok(false);
        }
    };

    // Start the stream to actually trigger the permission dialog
    if let Err(e) = stream.play() {
        info!("[trigger_audio_permission] Failed to play stream: {} - permission likely denied", e);
        return Ok(false);
    }

    // Sleep briefly to allow the permission dialog to appear and for stream to actually work
    std::thread::sleep(std::time::Duration::from_millis(500));

    // If we got here, permission was granted
    info!("[trigger_audio_permission] Stream played successfully - permission granted");

    // Stop the stream
    drop(stream);

    Ok(true)
}

const MIC_PERMISSION_DENIED: &str = "Microphone permission not granted. Please allow microphone access in \
     System Settings > Privacy & Security > Microphone, then try again.";

/// How long the test stream may take before the start gives up instead of hanging.
const TEST_STREAM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// What macOS says about this app using the microphone.
#[derive(Debug, Clone, Copy, PartialEq)]
enum MicPermission {
    Granted,
    Denied,
    /// Not asked yet, or the answer couldn't be read.
    Unknown,
}

#[derive(Debug, PartialEq)]
enum MicCheck {
    Pass,
    Fail,
    /// Open a short test stream: it also shows the system permission prompt.
    TestStream,
}

fn mic_check_for(permission: MicPermission) -> MicCheck {
    match permission {
        MicPermission::Granted => MicCheck::Pass,
        MicPermission::Denied => MicCheck::Fail,
        MicPermission::Unknown => MicCheck::TestStream,
    }
}

#[cfg(target_os = "macos")]
fn mic_permission() -> MicPermission {
    use cidre::av;
    match av::CaptureDevice::authorization_status_for_media_type(av::MediaType::audio()) {
        Ok(av::AuthorizationStatus::Authorized) => MicPermission::Granted,
        Ok(av::AuthorizationStatus::Denied | av::AuthorizationStatus::Restricted) => MicPermission::Denied,
        Ok(av::AuthorizationStatus::NotDetermined) | Err(_) => MicPermission::Unknown,
    }
}

#[cfg(not(target_os = "macos"))]
fn mic_permission() -> MicPermission {
    MicPermission::Unknown
}

/// Fails the record-start path loudly on a denied mic instead of recording dead audio.
///
/// Asks macOS for the permission rather than opening a stream: a stream grabs the *default* input,
/// often a Bluetooth headset in use by the call, and closing it can deadlock inside the Bluetooth
/// audio driver, hanging the start forever. The bounded test stream is left for when macOS hasn't
/// asked yet (its prompt comes up then) and for other platforms.
pub async fn verify_microphone_access() -> anyhow::Result<()> {
    use log::info;

    match mic_check_for(mic_permission()) {
        MicCheck::Pass => {
            info!("[verify_microphone_access] microphone permission granted");
            Ok(())
        }
        MicCheck::Fail => Err(anyhow::anyhow!(MIC_PERMISSION_DENIED)),
        MicCheck::TestStream => match tokio::time::timeout(TEST_STREAM_TIMEOUT, verify_with_test_stream()).await {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!(
                "The microphone didn't respond in {} s; the audio system may be stuck. Restart meetily and try again.",
                TEST_STREAM_TIMEOUT.as_secs()
            )),
        },
    }
}

/// A TCC denial can still let an input stream be *created*, but its callback then never fires:
/// granted fires in <100ms, denied times out at 5s.
async fn verify_with_test_stream() -> anyhow::Result<()> {
    use log::{info, warn};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    tokio::task::spawn_blocking(|| {
        let host = cpal::default_host();
        let Some(device) = host.default_input_device() else {
            // Let device resolution handle the existing system-audio-only fallback.
            info!("[verify_microphone_access] No microphone device found; skipping access check");
            return Ok(());
        };

        let config = device
            .default_input_config()
            .map_err(|e| anyhow::anyhow!("Failed to get microphone config: {}", e))?;

        let callback_fired = Arc::new(AtomicBool::new(false));
        let callback_fired_clone = callback_fired.clone();

        let stream = device
            .build_input_stream(
                &config.into(),
                move |_data: &[f32], _: &cpal::InputCallbackInfo| {
                    callback_fired_clone.store(true, Ordering::SeqCst);
                },
                |err| warn!("[verify_microphone_access] test stream error: {}", err),
                None,
            )
            .map_err(|e| anyhow::anyhow!("Cannot access microphone: {}", e))?;

        stream
            .play()
            .map_err(|e| anyhow::anyhow!("Cannot start microphone: {}", e))?;

        // Wait up to 5s for the first callback.
        for _ in 0..50 {
            if callback_fired.load(Ordering::SeqCst) {
                drop(stream);
                info!("[verify_microphone_access] microphone access verified");
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        drop(stream);
        Err(anyhow::anyhow!(MIC_PERMISSION_DENIED))
    })
    .await
    .map_err(|e| anyhow::anyhow!("Microphone verification task failed: {}", e))?
}

#[cfg(test)]
mod mic_check_tests {
    use super::*;

    #[test]
    fn a_granted_or_denied_permission_needs_no_test_stream() {
        assert_eq!(mic_check_for(MicPermission::Granted), MicCheck::Pass);
        assert_eq!(mic_check_for(MicPermission::Denied), MicCheck::Fail);
    }

    #[test]
    fn the_test_stream_is_only_for_an_unknown_permission() {
        assert_eq!(mic_check_for(MicPermission::Unknown), MicCheck::TestStream);
    }
}
