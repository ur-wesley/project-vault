pub mod capture;
pub mod clipboard;
pub mod audio;
pub mod commands;
pub mod discovery;
pub mod forward;
pub(crate) mod forward_cursor;
pub mod frames;
pub mod input;
pub mod keys;
pub mod net;
pub mod pairing;
pub mod reverse;
#[cfg(test)]
pub mod sim;
pub mod state;
pub mod store;
pub mod tls;

pub use state::{ShareMode, ShareState, DEFAULT_SHARE_PORT};

/// Hydrate persisted share identity, trusted peers, layout, conditions,
/// and audio config from `app_dir`, sync runtime atomics, and spawn the
/// share runtime loops when `enabled && mode != ShareMode::Off`.
pub fn init_and_autostart(app_dir: std::path::PathBuf, state: ShareState) {
    store::init_state_from_dir(&state, app_dir);
    let (should_start, lock_hotkey, vol, muted, gain, ptt) = state
        .lock()
        .map(|inner| {
            (
                inner.enabled && inner.mode != ShareMode::Off,
                inner.conditions.lock_hotkey.clone(),
                inner.audio_config.output_volume,
                inner.audio_config.muted,
                inner.audio_config.input_gain,
                inner.audio_config.ptt_hotkey.clone(),
            )
        })
        .unwrap_or((false, String::new(), 100, false, 100, String::new()));
    capture::set_lock_vk(capture::parse_lock_vk(&lock_hotkey));
    audio::set_playback_level(vol, muted);
    audio::set_input_gain(gain);
    audio::sync_ptt_hotkey(&ptt);
    if should_start {
        tauri::async_runtime::spawn(async move {
            if let Err(e) = commands::start_runtime_loops(&state).await {
                eprintln!("[share] autostart skipped: {e}");
            }
        });
    }
}
