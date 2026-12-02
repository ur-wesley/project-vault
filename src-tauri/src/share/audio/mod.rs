//! Real-time audio relay: Stereo 48 kHz Opus (64-128 kbps), persistent
//! binary mTLS audio stream, WASAPI/CoreAudio loopback + mic mixing,
//! lock-free SPSC ring buffer with prime/underrun hysteresis, and optional
//! bidirectional mode.

pub mod capture;
pub mod codec;
pub mod playout;
pub mod ring;
#[cfg(windows)]
pub mod win_loopback;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;

use crate::error::{codes, StableError};
use crate::share::frames::{read_wire_frame, WireFrame};
use crate::share::state::{ShareMode, ShareState};

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u8 = 2;
pub const AUDIO_BITRATE: i32 = 96_000;
pub const FRAME_SAMPLES_PER_CH: usize = 960; // 20 ms @ 48 kHz
pub const MAX_PACKET_BYTES: usize = 4000;
pub const MAX_BATCH_PACKETS: usize = 8;

pub static LIVE_OUTPUT_VOLUME: AtomicU8 = AtomicU8::new(100);
pub static LIVE_OUTPUT_MUTED: AtomicBool = AtomicBool::new(false);
pub static LIVE_INPUT_GAIN: AtomicU8 = AtomicU8::new(100);
pub static LIVE_TX_LEVEL: AtomicU8 = AtomicU8::new(0);
pub static LIVE_RX_LEVEL: AtomicU8 = AtomicU8::new(0);

static ACTIVE_CAPTURE_DEVICE: OnceLock<Mutex<String>> = OnceLock::new();
static ACTIVE_OUTPUT_DEVICE: OnceLock<Mutex<String>> = OnceLock::new();

pub(crate) fn set_active_capture_device(label: String) {
    if let Ok(mut g) = ACTIVE_CAPTURE_DEVICE
        .get_or_init(|| Mutex::new(String::new()))
        .lock()
    {
        *g = label;
    }
}

pub(crate) fn set_active_output_device(label: String) {
    if let Ok(mut g) = ACTIVE_OUTPUT_DEVICE
        .get_or_init(|| Mutex::new(String::new()))
        .lock()
    {
        *g = label;
    }
}

pub fn active_capture_device() -> String {
    ACTIVE_CAPTURE_DEVICE
        .get_or_init(|| Mutex::new(String::new()))
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

pub fn active_output_device() -> String {
    ACTIVE_OUTPUT_DEVICE
        .get_or_init(|| Mutex::new(String::new()))
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

/// Extract bare OS device name from stored UI id (`"Wasapi/Speakers/out"` -> `"Speakers"`).
pub(crate) fn extract_device_name(raw_id: &str) -> &str {
    let trimmed = raw_id.trim();
    let without_kind = trimmed
        .strip_suffix("/in")
        .or_else(|| trimmed.strip_suffix("/out"))
        .unwrap_or(trimmed);
    if let Some((_, rest)) = without_kind.split_once('/') {
        rest.trim()
    } else {
        without_kind
    }
}

/// Strict device matching by extracted name (exact match, case-insensitive fallback),
/// preventing loose substring collisions (`"USB"` matching another USB interface).
pub(crate) fn match_device_name(device_name: &str, wanted_id: &str) -> bool {
    let dev = device_name.trim();
    let want = extract_device_name(wanted_id);
    if dev.is_empty() || want.is_empty() {
        return false;
    }
    dev == want || dev.eq_ignore_ascii_case(want)
}

/// Detect well-known virtual audio sinks (e.g. VB-Cable, VoiceMeeter, BlackHole)
/// so users or UI hints can identify silent virtual playback routes.
pub fn is_virtual_audio_device_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    const NEEDLES: [&str; 6] = [
        "cable input",
        "vb-audio",
        "voicemeeter",
        "virtual audio",
        "steam streaming",
        "blackhole",
    ];
    NEEDLES.iter().any(|n| lower.contains(n))
}

/// Map `f32` PCM samples to a 0..=100 perceptual audio meter level.
pub fn compute_rms_level(samples: &[f32]) -> u8 {
    if samples.is_empty() {
        return 0;
    }
    let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
    let rms = (sum_sq / samples.len() as f32).sqrt();
    if rms <= 1e-5 {
        return 0;
    }
    // Map -60 dBFS..0 dBFS linearly to 0..100 so normal speech/music shows clearly.
    let db = 20.0 * rms.log10();
    let norm = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
    (norm * 100.0).round() as u8
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MicMode {
    #[default]
    Always,
    #[serde(rename = "pushtotalk")]
    PushToTalk,
}

impl MicMode {
    pub fn parse(raw: &str) -> Option<MicMode> {
        match raw.trim().to_lowercase().as_str() {
            "always" => Some(MicMode::Always),
            "pushtotalk" | "push-to-talk" | "push_to_talk" | "ptt" => Some(MicMode::PushToTalk),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub share_system: bool,
    #[serde(default)]
    pub share_mic: bool,
    #[serde(default)]
    pub mic_mode: MicMode,
    #[serde(default = "default_sample_rate")]
    pub sample_rate: u32,
    #[serde(default = "default_channels")]
    pub channels: u8,
    #[serde(default = "default_bitrate")]
    pub bitrate: i32,
    /// Legacy capture device id (kept as fallback for `mic_device_id`).
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub system_device_id: Option<String>,
    #[serde(default)]
    pub mic_device_id: Option<String>,
    #[serde(default)]
    pub output_device_id: Option<String>,
    #[serde(default = "default_gain")]
    pub input_gain: u8,
    #[serde(default = "default_gain")]
    pub output_volume: u8,
    #[serde(default)]
    pub muted: bool,
    /// Allow bidirectional audio (Server -> Client as well as Client -> Server).
    #[serde(default)]
    pub bidirectional: bool,
    /// Automatically start audio streaming when a peer channel connects.
    #[serde(default)]
    pub auto_start: bool,
    /// Optional Push-to-Talk key label.
    #[serde(default)]
    pub ptt_hotkey: String,
    /// Mute Client's local speakers while streaming system audio (Server-only playback).
    #[serde(default = "default_true")]
    pub mute_local_output: bool,
}

fn default_gain() -> u8 {
    100
}
fn default_sample_rate() -> u32 {
    AUDIO_SAMPLE_RATE
}
fn default_channels() -> u8 {
    AUDIO_CHANNELS
}
fn default_bitrate() -> i32 {
    AUDIO_BITRATE
}
fn default_true() -> bool {
    true
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            share_system: false,
            share_mic: false,
            mic_mode: MicMode::Always,
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: AUDIO_CHANNELS,
            bitrate: AUDIO_BITRATE,
            device_id: None,
            system_device_id: None,
            mic_device_id: None,
            output_device_id: None,
            input_gain: 100,
            output_volume: 100,
            muted: false,
            bidirectional: false,
            auto_start: false,
            ptt_hotkey: String::new(),
            mute_local_output: true,
        }
    }
}

impl AudioConfig {
    /// Validate parameter ranges ONLY (does NOT require `share_system || share_mic`,
    /// so a Server can set `enabled: true` to receive Client audio!).
    pub fn validate(&self) -> Result<(), StableError> {
        const RATES: [u32; 5] = [8000, 12_000, 16_000, 24_000, 48_000];
        if !RATES.contains(&self.sample_rate) {
            return Err(StableError::new(
                codes::INTERNAL,
                format!("share audio: unsupported sample rate {}", self.sample_rate),
            ));
        }
        if self.channels != 1 && self.channels != 2 {
            return Err(StableError::new(
                codes::INTERNAL,
                format!("share audio: unsupported channel count {}", self.channels),
            ));
        }
        if self.bitrate < 8_000 || self.bitrate > 192_000 {
            return Err(StableError::new(
                codes::INTERNAL,
                format!("share audio: bitrate {} out of range (8000-192000)", self.bitrate),
            ));
        }
        if self.input_gain > 100 || self.output_volume > 100 {
            return Err(StableError::new(
                codes::INTERNAL,
                "share audio: gain/volume must be 0-100".to_string(),
            ));
        }
        Ok(())
    }

    /// Validate that capture has at least one source enabled.
    pub fn validate_capture(&self) -> Result<(), StableError> {
        self.validate()?;
        if !self.enabled {
            return Err(StableError::new(
                codes::INTERNAL,
                "share audio: enable audio first".to_string(),
            ));
        }
        if !self.share_system && !self.share_mic {
            return Err(StableError::new(
                codes::INTERNAL,
                "share audio: enable System audio or Microphone first".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioStreamState {
    pub streaming: bool,
    pub receiving: bool,
    pub queue_frames: usize,
    pub last_error: Option<String>,
    pub capture_source: String,
    #[serde(default = "default_gain")]
    pub output_volume: u8,
    #[serde(default)]
    pub muted: bool,
    #[serde(default = "default_gain")]
    pub input_gain: u8,
    #[serde(default)]
    pub tx_level: u8,
    #[serde(default)]
    pub rx_level: u8,
    #[serde(default)]
    pub active_capture_device: String,
    #[serde(default)]
    pub active_output_device: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub kind: String,
}

pub fn set_playback_level(volume: u8, muted: bool) {
    LIVE_OUTPUT_VOLUME.store(volume.min(100), Ordering::SeqCst);
    LIVE_OUTPUT_MUTED.store(muted, Ordering::SeqCst);
}

pub fn set_input_gain(gain: u8) {
    LIVE_INPUT_GAIN.store(gain.min(100), Ordering::SeqCst);
}

pub fn sync_ptt_hotkey(ptt_hotkey: &str) {
    let vk = crate::share::capture::parse_lock_vk(ptt_hotkey);
    let hid = if vk != 0 {
        crate::share::keys::hid_from_win(0, false, vk as u16)
    } else {
        0
    };
    crate::share::capture::PTT_HID.store(hid, Ordering::SeqCst);
}

pub fn capture_source_name() -> &'static str {
    #[cfg(windows)]
    {
        "wasapi-loopback + mic (48kHz stereo)"
    }
    #[cfg(target_os = "macos")]
    {
        "coreaudio-tap + mic (48kHz stereo)"
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        "cpal-input"
    }
}

/// Gate for inbound audio playback:
/// - `cfg.enabled` must be true and `peer_audio_enabled` must be true.
/// - On Server, receiving is always allowed when enabled.
/// - On Client, receiving is allowed only when `cfg.bidirectional` is enabled.
pub fn inbound_allowed(peer_audio_enabled: bool, cfg: &AudioConfig, local_mode: ShareMode) -> bool {
    if !cfg.enabled || !peer_audio_enabled {
        return false;
    }
    match local_mode {
        ShareMode::Server => true,
        ShareMode::Client => cfg.bidirectional,
        ShareMode::Off => false,
    }
}

pub fn list_device_infos() -> Vec<AudioDeviceInfo> {
    #[cfg(feature = "share-audio")]
    {
        capture::list_device_infos()
    }
    #[cfg(not(feature = "share-audio"))]
    {
        Vec::new()
    }
}

pub fn decode_batch_b64(items: &[String]) -> Result<Vec<Vec<u8>>, StableError> {
    use base64::Engine;
    if items.is_empty() || items.len() > MAX_BATCH_PACKETS {
        return Err(StableError::new(
            codes::INTERNAL,
            format!("share audio: batch holds 1-{MAX_BATCH_PACKETS} packets"),
        ));
    }
    items
        .iter()
        .map(|s| {
            let raw = base64::engine::general_purpose::STANDARD
                .decode(s.trim())
                .map_err(|e| StableError::new(codes::INTERNAL, format!("bad b64: {e}")))?;
            if raw.is_empty() || raw.len() > MAX_PACKET_BYTES {
                return Err(StableError::new(codes::INTERNAL, "bad audio packet length"));
            }
            Ok(raw)
        })
        .collect()
}

pub fn split_batch_strings(frame: &serde_json::Value) -> Vec<String> {
    if let Some(list) = frame.get("packets").and_then(|v| v.as_array()) {
        return list
            .iter()
            .filter_map(|v| v.as_str())
            .map(|s| s.to_string())
            .collect();
    }
    frame
        .get("packet")
        .and_then(|v| v.as_str())
        .map(|s| vec![s.to_string()])
        .unwrap_or_default()
}

pub fn encode_batch_b64(packets: &[Vec<u8>]) -> Vec<String> {
    use base64::Engine;
    packets
        .iter()
        .map(|p| base64::engine::general_purpose::STANDARD.encode(p))
        .collect()
}

/// Legacy/one-shot JSON audio send (over mTLS).
pub async fn send_audio_batch(
    ip: &str,
    port: u16,
    fingerprint: &str,
    own_fp: &str,
    packets: &[Vec<u8>],
    client_identity: Option<&crate::share::tls::ServerIdentity>,
) -> Result<(), StableError> {
    let mut tls = crate::share::net::connect_tls(
        ip,
        port,
        fingerprint,
        &crate::share::net::FramePresence {
            fingerprint: own_fp.to_string(),
            ..Default::default()
        },
        client_identity,
    )
    .await?;
    crate::share::net::write_frame(
        &mut tls,
        &serde_json::json!({
            "kind": "audio",
            "packets": encode_batch_b64(packets),
            "fingerprint": own_fp,
        }),
    )
    .await?;
    crate::share::net::shutdown_stream(&mut tls).await;
    Ok(())
}

/// Legacy JSON audio frame handler (strictly mTLS-authenticated).
pub(crate) fn apply_audio_frame(
    state: &ShareState,
    frame: &serde_json::Value,
    addr: SocketAddr,
    authed_fp: Option<&str>,
) -> bool {
    let Some(fp) = authed_fp.filter(|f| state.is_trusted(f)) else {
        eprintln!("[share] drop audio from unauthenticated/untrusted peer {}", addr.ip());
        return false;
    };
    let (peer_audio, cfg, mode) = match state.lock() {
        Ok(inner) => {
            let peer_audio = inner
                .trusted_peers
                .iter()
                .find(|p| p.fingerprint == fp || p.id == fp)
                .map(|p| p.audio_enabled)
                .unwrap_or(false);
            (peer_audio, inner.audio_config.clone(), inner.mode)
        }
        Err(_) => return false,
    };
    if !inbound_allowed(peer_audio, &cfg, mode) {
        return false;
    }
    let strs = split_batch_strings(frame);
    let Ok(raw) = decode_batch_b64(&strs) else {
        return true;
    };
    playout::enqueue_legacy_packets(state, &raw);
    true
}

/// Persistent binary mTLS audio-stream receiver (`kind == "audio-stream"`).
pub(crate) async fn serve_audio_stream(
    state: ShareState,
    tls: &mut tokio_rustls::server::TlsStream<TcpStream>,
    addr: SocketAddr,
    authed_fp: String,
) {
    let mut decoder = codec::OpusDecoderSession::new(AUDIO_CHANNELS).ok();
    let mut last_seq: Option<u32> = None;
    loop {
        let frame = match tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read_wire_frame(tls),
        )
        .await
        {
            Ok(Ok(f)) => f,
            _ => break,
        };
        let (peer_audio, cfg, mode) = match state.lock() {
            Ok(inner) => {
                let peer_audio = inner
                    .trusted_peers
                    .iter()
                    .find(|p| p.fingerprint == authed_fp || p.id == authed_fp)
                    .map(|p| p.audio_enabled)
                    .unwrap_or(false);
                (peer_audio, inner.audio_config.clone(), inner.mode)
            }
            Err(_) => break,
        };
        if !inbound_allowed(peer_audio, &cfg, mode) {
            continue;
        }
        match frame {
            WireFrame::AudioPacket {
                seq,
                channels,
                opus,
                ..
            } => {
                let ch = if channels == 1 { 1 } else { 2 };
                if let Some(ref mut dec) = decoder {
                    if dec.channels() != ch {
                        *dec = match codec::OpusDecoderSession::new(ch) {
                            Ok(d) => d,
                            Err(_) => continue,
                        };
                    }
                    // Opus PLC on lost packets (up to 3 frames).
                    if let Some(prev) = last_seq {
                        let gap = seq.wrapping_sub(prev);
                        if gap > 1 && gap <= 4 {
                            for _ in 1..gap {
                                if let Ok(plc_pcm) = dec.decode_plc() {
                                    playout::push_decoded_pcm(&state, &plc_pcm, ch);
                                }
                            }
                        }
                    }
                    last_seq = Some(seq);
                    match dec.decode(&opus) {
                        Ok(pcm) => playout::push_decoded_pcm(&state, &pcm, ch),
                        Err(e) => eprintln!("[share] audio decode err on {}: {e}", addr.ip()),
                    }
                }
            }
            WireFrame::Json(v) => {
                let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("");
                if kind == "audio-stop" {
                    break;
                }
            }
        }
    }
}

pub fn spawn_capture_loop(
    state: ShareState,
    ip: String,
    port: u16,
    fingerprint: String,
    own_fp: String,
) -> Result<(), StableError> {
    capture::spawn_capture_loop(state, ip, port, fingerprint, own_fp)
}

pub fn stop_capture_loop(state: &ShareState) -> Result<(), StableError> {
    capture::stop_capture_loop(state)
}

pub fn stop_all_audio(state: &ShareState) {
    let _ = stop_capture_loop(state);
    playout::stop_output_stream();
    #[cfg(windows)]
    win_loopback::restore_local_mute_if_active();
}

pub fn maybe_autostart_client_audio(
    state: &ShareState,
    ip: &str,
    port: u16,
    fp: &str,
    own_fp: &str,
) {
    let should_start = state
        .lock()
        .map(|i| {
            i.enabled
                && i.mode == ShareMode::Client
                && i.audio_config.enabled
                && i.audio_config.auto_start
                && (i.audio_config.share_system || i.audio_config.share_mic)
                && !i.audio_streaming
        })
        .unwrap_or(false);
    if should_start {
        if let Err(e) = spawn_capture_loop(
            state.clone(),
            ip.to_string(),
            port,
            fp.to_string(),
            own_fp.to_string(),
        ) {
            eprintln!("[share] audio auto-start skipped: {e}");
        }
    }
}

#[cfg(test)]
#[path = "audio_tests.rs"]
mod tests;
