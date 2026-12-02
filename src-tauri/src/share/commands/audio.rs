//! Audio config, device enumeration, capture loop, and playout control
//! commands for Vault Share.

use std::sync::atomic::Ordering;

use tauri::State;

use crate::error::StableError;
use crate::share::audio::{self, AudioConfig, AudioDeviceInfo, AudioStreamState};
use crate::share::net;
use crate::share::state::ShareState;
use crate::share::store;
use crate::share::tls;

use super::{fail, find_peer_target_locked};

const RX_FRESH_MS: i64 = 1500;

/// Non-reentrant audio target resolution: acquires `ShareState` lock ONCE
/// and looks up via [`find_peer_target_locked`], falling back to the first
/// trusted peer when neither `want` nor `active_peer` is set.
pub(crate) fn resolve_audio_target(
    state: &ShareState,
    want: Option<&str>,
) -> Result<(String, u16, String), StableError> {
    let inner = state.lock()?;
    let direct = want.map(str::trim).filter(|s| !s.is_empty());
    if let Some(id) = direct {
        return find_peer_target_locked(&inner, id)
            .ok_or_else(|| fail(format!("share audio: peer '{id}' not reachable or not paired")));
    }
    if let Some(active) = inner.active_peer.as_deref() {
        if let Some(target) = find_peer_target_locked(&inner, active) {
            return Ok(target);
        }
    }
    if let Some(ctrl) = inner.controlled_by.as_deref() {
        if let Some(target) = find_peer_target_locked(&inner, ctrl) {
            return Ok(target);
        }
    }
    if let Some(first) = inner.trusted_peers.first() {
        if let Some(target) = find_peer_target_locked(&inner, &first.id) {
            return Ok(target);
        }
    }
    Err(fail(
        "share audio: no connected or paired peer found for audio stream",
    ))
}

fn build_audio_state(state: &ShareState) -> Result<AudioStreamState, StableError> {
    let inner = state.lock()?;
    let now = net::now_ms();
    let receiving = inner.audio_last_rx_ms > 0
        && now.saturating_sub(inner.audio_last_rx_ms) <= RX_FRESH_MS;
    Ok(AudioStreamState {
        streaming: inner.audio_streaming,
        receiving,
        queue_frames: inner.audio_queue_depth,
        last_error: inner.audio_last_error.clone(),
        capture_source: audio::capture_source_name().to_string(),
        output_volume: audio::LIVE_OUTPUT_VOLUME.load(Ordering::Relaxed),
        muted: audio::LIVE_OUTPUT_MUTED.load(Ordering::Relaxed),
        input_gain: audio::LIVE_INPUT_GAIN.load(Ordering::Relaxed),
        tx_level: audio::LIVE_TX_LEVEL.load(Ordering::Relaxed),
        rx_level: audio::LIVE_RX_LEVEL.load(Ordering::Relaxed),
        active_capture_device: audio::active_capture_device(),
        active_output_device: audio::active_output_device(),
    })
}

#[tauri::command]
pub async fn share_get_audio_config(
    state: State<'_, ShareState>,
) -> Result<AudioConfig, StableError> {
    Ok(state.lock()?.audio_config.clone())
}

#[tauri::command]
pub async fn share_set_audio_config(
    state: State<'_, ShareState>,
    config: AudioConfig,
) -> Result<AudioConfig, StableError> {
    // Validates parameter bounds without requiring capture sources so Server
    // receivers can persist `enabled: true` / `outputVolume` / `bidirectional`.
    config.validate()?;
    let (prev_out, should_stop) = {
        let mut inner = state.lock()?;
        let prev_out = inner.audio_config.output_device_id.clone();
        let should_stop = !config.enabled || (!config.share_system && !config.share_mic);
        inner.audio_config = config.clone();
        (prev_out, should_stop)
    };
    audio::set_playback_level(config.output_volume, config.muted);
    audio::set_input_gain(config.input_gain);
    audio::sync_ptt_hotkey(&config.ptt_hotkey);
    if !config.enabled {
        audio::stop_all_audio(&state);
    } else {
        if should_stop {
            let _ = audio::stop_capture_loop(&state);
        }
        if prev_out != config.output_device_id {
            audio::playout::notify_output_device_changed(
                state.inner().clone(),
                config.output_device_id.clone(),
            );
        }
    }
    store::persist_state(&state);
    Ok(config)
}

#[tauri::command]
pub async fn share_list_audio_devices() -> Result<Vec<AudioDeviceInfo>, StableError> {
    Ok(audio::list_device_infos())
}

#[tauri::command]
pub async fn share_get_audio_state(
    state: State<'_, ShareState>,
) -> Result<AudioStreamState, StableError> {
    build_audio_state(&state)
}

#[tauri::command]
pub async fn share_push_audio_batch(
    state: State<'_, ShareState>,
    peer_id: Option<String>,
    packets: Vec<String>,
) -> Result<usize, StableError> {
    let raw = audio::decode_batch_b64(&packets)?;
    if raw.is_empty() {
        return Ok(0);
    }
    let (ip, port, fp) = resolve_audio_target(&state, peer_id.as_deref())?;
    let own_id = tls::ensure_identity(&state)?;
    audio::send_audio_batch(
        &ip,
        port,
        &fp,
        &own_id.fingerprint,
        &raw,
        Some(&own_id),
    )
    .await?;
    Ok(raw.len())
}

#[tauri::command]
pub async fn share_start_audio_stream(
    state: State<'_, ShareState>,
    peer_id: Option<String>,
) -> Result<AudioStreamState, StableError> {
    {
        let inner = state.lock()?;
        if !inner.enabled {
            return Err(fail("share audio: enable Vault Share first"));
        }
        inner.audio_config.validate_capture()?;
    }
    let (ip, port, fp) = resolve_audio_target(&state, peer_id.as_deref())?;
    let own_id = tls::ensure_identity(&state)?;
    audio::spawn_capture_loop(state.inner().clone(), ip, port, fp, own_id.fingerprint.clone())?;
    build_audio_state(&state)
}

#[tauri::command]
pub async fn share_stop_audio_stream(
    state: State<'_, ShareState>,
) -> Result<AudioStreamState, StableError> {
    audio::stop_capture_loop(&state)?;
    build_audio_state(&state)
}

#[tauri::command]
pub async fn share_test_audio_output(state: State<'_, ShareState>) -> Result<(), StableError> {
    audio::playout::play_test_tone(&state)
}
