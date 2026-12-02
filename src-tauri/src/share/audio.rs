//! Audio relay Phase 2 (client-to-server playback).
//!
//! Budget note: this module is over the file budget (single home for the
//! whole capture -> Opus -> batch -> playout pipeline, mirroring the
//! `commands` contract module). `net.rs` stays thin by delegating its whole
//! `kind == "audio"` branch to `apply_audio_frame` here; splitting by stage
//! (capture/playout) would scatter the Opus constants the tests pin down
//! and churn the shared `ShareSettingsTab` sibling builders avoid. Split
//! it when a second consumer needs only one stage.
//!
//! Phase 1 shipped config + Opus encode/decode + device list + one-shot
//! chunk send. Phase 2 adds the reverse direction: the client captures
//! system loopback (WASAPI loopback on Windows, cpal input fallback) plus
//! mic, mixes to 48 kHz mono, encodes Opus 32 kbps in 20 ms frames and
//! sends **batches of 5 frames (100 ms) per TLS connection** — a fresh
//! handshake per frame would cost ~50 handshakes/sec, batched it is ~10.
//! The server decodes and plays via cpal output behind a ~120 ms jitter
//! buffer. Everything stays off unless `AudioConfig.enabled` is set.

use serde::{Deserialize, Serialize};

use std::collections::VecDeque;
#[cfg(feature = "share-audio")]
use std::sync::{Mutex, OnceLock};

use crate::error::{codes, StableError};

/// Opus clock rate for v1 (mono). Fixed: the encoder/decoder below assume it.
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
/// Default Opus bitrate (bits/sec) when the config leaves it at 0.
pub const AUDIO_BITRATE: i32 = 32_000;
/// 20 ms frames at 48 kHz mono.
pub const FRAME_SAMPLES: usize = 960;
/// Largest Opus packet we emit/accept (RFC 6716 max is well below this).
pub const MAX_PACKET_BYTES: usize = 4000;
/// Frames per TLS send: 5 x 20 ms = 100 ms, i.e. ~10 handshakes/sec
/// instead of ~50 for one connection per frame.
pub const AUDIO_BATCH_FRAMES: usize = 5;
/// Largest batch we accept inbound (tolerance above the 5-frame nominal).
pub const MAX_BATCH_PACKETS: usize = 8;
/// Jitter buffer depth in frames: 6 x 20 ms ≈ 120 ms of audio.
pub const JITTER_FRAMES: usize = 6;
/// Jitter buffer depth in samples (mono @ 48 kHz).
pub const JITTER_SAMPLES: usize = JITTER_FRAMES * FRAME_SAMPLES;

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

/// Audio relay switches. All sources are muted by default.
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
    #[serde(default = "default_bitrate")]
    pub bitrate: i32,
    /// Frontend-selected capture device id (`host/name/dir`, see
    /// [`AudioDeviceInfo::id`); `None` = system default.
    #[serde(default)]
    pub device_id: Option<String>,
    /// Client capture pre-gain, 0-100 (100 = unity). Stored, validated and
    /// reported; the capture pump currently sends unity (client send path
    /// unchanged — reserved for a calibrated send stage).
    #[serde(default = "default_gain")]
    pub input_gain: u8,
    /// Server playback level for incoming client audio, 0-100 (100 = unity).
    /// The cpal playout callback multiplies PCM by `output_volume/100`;
    /// 0 behaves as mute. Persisted via `share_set_audio_config`.
    #[serde(default = "default_gain")]
    pub output_volume: u8,
    /// Server playback mute for incoming client audio. Independent of
    /// `output_volume` so un-muting restores the slider level.
    #[serde(default)]
    pub muted: bool,
}

fn default_gain() -> u8 {
    100
}

fn default_sample_rate() -> u32 {
    AUDIO_SAMPLE_RATE
}

fn default_bitrate() -> i32 {
    AUDIO_BITRATE
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            share_system: false,
            share_mic: false,
            mic_mode: MicMode::Always,
            sample_rate: AUDIO_SAMPLE_RATE,
            bitrate: AUDIO_BITRATE,
            device_id: None,
            input_gain: 100,
            output_volume: 100,
            muted: false,
        }
    }
}

impl AudioConfig {
    /// Reject out-of-range Opus parameters before they reach the encoder.
    pub fn validate(&self) -> Result<(), StableError> {
        const RATES: [u32; 5] = [8000, 12_000, 16_000, 24_000, 48_000];
        if !RATES.contains(&self.sample_rate) {
            return Err(StableError::new(
                codes::INTERNAL,
                format!(
                    "share audio: unsupported sample rate {} (expected one of 8000/12000/16000/24000/48000)",
                    self.sample_rate
                ),
            ));
        }
        if self.bitrate < 8000 || self.bitrate > 128_000 {
            return Err(StableError::new(
                codes::INTERNAL,
                format!(
                    "share audio: bitrate {} out of range (8000-128000)",
                    self.bitrate
                ),
            ));
        }
        if self.input_gain > 100 {
            return Err(StableError::new(
                codes::INTERNAL,
                format!(
                    "share audio: input_gain {} out of range (0-100)",
                    self.input_gain
                ),
            ));
        }
        if self.output_volume > 100 {
            return Err(StableError::new(
                codes::INTERNAL,
                format!(
                    "share audio: output_volume {} out of range (0-100)",
                    self.output_volume
                ),
            ));
        }
        if self.enabled && !self.share_system && !self.share_mic {
            return Err(StableError::new(
                codes::INTERNAL,
                "share audio: enabled with no source (set shareSystem or shareMic)".to_string(),
            ));
        }
        Ok(())
    }
}

/// Live streaming snapshot for the frontend indicator.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioStreamState {
    /// Local capture loop is running (this device sends).
    pub streaming: bool,
    /// Inbound audio arrived in the last 3 s (this device plays).
    pub receiving: bool,
    /// Queued playback frames behind the ~120 ms jitter buffer.
    pub queue_frames: usize,
    pub last_error: Option<String>,
    pub capture_source: String,
    /// Live server playback level for incoming client audio, 0-100.
    /// Echoed from [`AudioConfig::output_volume`] so the indicator and the
    /// volume slider read one source; defaults keep older payloads working.
    #[serde(default = "default_gain")]
    pub output_volume: u8,
    /// Live server playback mute for incoming client audio.
    #[serde(default)]
    pub muted: bool,
    /// Live client capture pre-gain, 0-100 (currently unity on the wire).
    #[serde(default = "default_gain")]
    pub input_gain: u8,
}

/// Scale one decoded PCM frame for server playback: `volume/100` of unity,
/// `muted` or volume 0 silences. Saturating + clamped so full-scale audio at
/// full volume never wraps (`i16` clamps, never clips into distortion).
/// Pure so the audible-level invariant is unit-tested.
pub fn apply_playback_gain(pcm: &[i16], volume: u8, muted: bool) -> Vec<i16> {
    if muted || volume == 0 {
        return vec![0i16; pcm.len()];
    }
    if volume >= 100 {
        return pcm.to_vec();
    }
    let vol = volume as i32;
    pcm.iter()
        .map(|s| {
            let scaled = (*s as i32 * vol + 50) / 100;
            scaled.clamp(i16::MIN as i32, i16::MAX as i32) as i16
        })
        .collect()
}

/// Live playback level for the cpal output callback (atomics: the callback
/// runs at 48 kHz and must never lock). Mirrored from [`AudioConfig`] by
/// `share_set_audio_config`; defaults are unity, unmuted.
#[cfg(feature = "share-audio")]
static LIVE_OUTPUT_VOLUME: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(100);
#[cfg(feature = "share-audio")]
static LIVE_OUTPUT_MUTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Mirror the persisted config into the lock-free playback level. Called by
/// `share_set_audio_config` (and only there): the next callback tick picks
/// it up, including already-queued audio.
#[cfg(feature = "share-audio")]
pub fn set_playback_level(volume: u8, muted: bool) {
    use std::sync::atomic::Ordering;
    LIVE_OUTPUT_VOLUME.store(volume.min(100), Ordering::SeqCst);
    LIVE_OUTPUT_MUTED.store(muted, Ordering::SeqCst);
}

/// Stub when `share-audio` is off: no native audio deps, but the config
/// fields still validate and round-trip (state reports them, playout is a
/// validated no-op).
#[cfg(not(feature = "share-audio"))]
pub fn set_playback_level(_volume: u8, _muted: bool) {}

/// Where capture comes from on this OS. cpal has no loopback flag, so on
/// Windows the loop prefers the WASAPI shared-mode loopback device and
/// falls back to the default cpal input (mic); elsewhere it is cpal input.
pub fn capture_source_name() -> &'static str {
    #[cfg(windows)]
    {
        "wasapi-loopback+mic (cpal-input fallback)"
    }
    #[cfg(not(windows))]
    {
        "cpal-input"
    }
}

/// Mix two mono sources sample-wise (loopback + mic). Unequal tails pass
/// through; the sum is halved with saturation so mixed full-scale sources
/// cannot clip.
pub fn mix_mono_frames(a: &[i16], b: &[i16]) -> Vec<i16> {
    let len = a.len().max(b.len());
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let x = a.get(i).copied().unwrap_or(0) as i32;
        let y = b.get(i).copied().unwrap_or(0) as i32;
        out.push(((x + y) / 2).clamp(i16::MIN as i32, i16::MAX as i32) as i16);
    }
    out
}

/// Average interleaved channels down to mono. Empty or `channels == 0`
/// yields an empty vec (never panics on short tails).
pub fn downmix_to_mono(interleaved: &[i16], channels: usize) -> Vec<i16> {
    if channels == 0 || interleaved.is_empty() {
        return Vec::new();
    }
    if channels == 1 {
        return interleaved.to_vec();
    }
    interleaved
        .chunks(channels)
        .map(|frame| {
            let sum: i32 = frame.iter().map(|s| *s as i32).sum();
            (sum / frame.len() as i32) as i16
        })
        .collect()
}

/// Nearest-neighbour resample for integer-ratio device rates (e.g. 44.1 kHz
/// -> 48 kHz capture). Same rate (or empty input) is a copy.
pub fn resample_linear(samples: &[i16], from_rate: u32, to_rate: u32) -> Vec<i16> {
    if samples.is_empty() || from_rate == 0 || to_rate == 0 || from_rate == to_rate {
        return samples.to_vec();
    }
    let out_len = (samples.len() as u64 * to_rate as u64 / from_rate as u64) as usize;
    if out_len == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src = (i as u64 * from_rate as u64 / to_rate as u64) as usize;
        out.push(samples[src.min(samples.len() - 1)]);
    }
    out
}

/// Base64-encode one batch of Opus packets for the `packets` frame field.
pub fn encode_batch_b64(packets: &[Vec<u8>]) -> Vec<String> {
    use base64::Engine;
    packets
        .iter()
        .map(|p| base64::engine::general_purpose::STANDARD.encode(p))
        .collect()
}

/// Decode + validate one inbound batch (also accepts the legacy single
/// `packet` string via [`split_batch_strings`]).
pub fn decode_batch_b64(items: &[String]) -> Result<Vec<Vec<u8>>, StableError> {
    use base64::Engine;
    if items.is_empty() || items.len() > MAX_BATCH_PACKETS {
        return Err(StableError::new(
            codes::INTERNAL,
            format!(
                "share audio: batch holds 1-{MAX_BATCH_PACKETS} packets, got {}",
                items.len()
            ),
        ));
    }
    items
        .iter()
        .map(|s| {
            let raw = base64::engine::general_purpose::STANDARD
                .decode(s.trim())
                .map_err(|e| {
                    StableError::new(codes::INTERNAL, format!("share audio: bad packet b64: {e}"))
                })?;
            if raw.is_empty() || raw.len() > MAX_PACKET_BYTES {
                return Err(StableError::new(
                    codes::INTERNAL,
                    format!("share audio: bad packet length {}", raw.len()),
                ));
            }
            Ok(raw)
        })
        .collect()
}

/// Pull the batched `packets: [...]` field out of an inbound frame, falling
/// back to the Phase 1 single `packet: "..."` string.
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

/// Server-side playout gate: global switch on, at least one source shared,
/// and this peer allowed to send audio.
pub fn inbound_allowed(peer_audio_enabled: bool, cfg: &AudioConfig) -> bool {
    cfg.enabled && (cfg.share_system || cfg.share_mic) && peer_audio_enabled
}

/// Fixed-depth frame FIFO: ~120 ms of decoded PCM before playout starts,
/// so 100 ms network batches plus jitter never starve the device.
#[derive(Debug)]
pub struct JitterBuffer {
    frames: VecDeque<Vec<i16>>,
    cap_frames: usize,
}

impl JitterBuffer {
    pub fn new(cap_frames: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            cap_frames: cap_frames.max(1),
        }
    }

    /// Push one decoded frame; drops the oldest when full and reports it.
    pub fn push(&mut self, frame: Vec<i16>) -> bool {
        let dropped = self.frames.len() >= self.cap_frames;
        if dropped {
            self.frames.pop_front();
        }
        self.frames.push_back(frame);
        dropped
    }

    pub fn pop(&mut self) -> Option<Vec<i16>> {
        self.frames.pop_front()
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// True once ~120 ms are queued and playout may start.
    pub fn is_ready(&self) -> bool {
        self.frames.len() >= self.cap_frames
    }
}

/// `host-id: device name (in|out)`, across every cpal host.
/// Never fails: hosts/devices that error are skipped.
/// Without the `share-audio` feature (default build, no cmake/cpal/opus):
/// always empty.
#[cfg(feature = "share-audio")]
pub fn list_devices() -> Vec<String> {
    let mut out = Vec::new();
    for (host_name, name, dir) in raw_devices() {
        out.push(format!("{host_name}: {name} ({dir})"));
    }
    out.sort();
    out.dedup();
    out
}

/// Stub when `share-audio` is off: no native audio deps, no devices.
#[cfg(not(feature = "share-audio"))]
pub fn list_devices() -> Vec<String> {
    Vec::new()
}

/// One audio device with a stable id for frontend pickers.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    /// `input` or `output`.
    pub kind: String,
}

/// Structured device list for `share_list_audio_devices`.
/// Never fails: hosts/devices that error are skipped.
#[cfg(feature = "share-audio")]
pub fn list_device_infos() -> Vec<AudioDeviceInfo> {
    let mut out = Vec::new();
    for (host_name, name, dir) in raw_devices() {
        let kind = if dir == "in" { "input" } else { "output" }.to_string();
        out.push(AudioDeviceInfo {
            id: format!("{host_name}/{name}/{dir}"),
            name,
            kind,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out.dedup_by(|a, b| a.id == b.id);
    out
}

/// Stub when `share-audio` is off: no native audio deps, no devices.
#[cfg(not(feature = "share-audio"))]
pub fn list_device_infos() -> Vec<AudioDeviceInfo> {
    Vec::new()
}

#[cfg(feature = "share-audio")]
fn device_label(device: &cpal::Device) -> String {
    use cpal::traits::DeviceTrait;
    device
        .description()
        .map(|desc| desc.name().to_string())
        .unwrap_or_default()
}

#[cfg(feature = "share-audio")]
fn raw_devices() -> Vec<(String, String, &'static str)> {
    use cpal::traits::HostTrait;
    let mut out = Vec::new();
    for host_id in cpal::available_hosts() {
        let host = match cpal::host_from_id(host_id) {
            Ok(host) => host,
            Err(_) => continue,
        };
        let host_name = format!("{:?}", host.id());
        if let Ok(devices) = host.input_devices() {
            for device in devices {
                let name = device_label(&device);
                if !name.trim().is_empty() {
                    out.push((host_name.clone(), name, "in"));
                }
            }
        }
        if let Ok(devices) = host.output_devices() {
            for device in devices {
                let name = device_label(&device);
                if !name.trim().is_empty() {
                    out.push((host_name.clone(), name, "out"));
                }
            }
        }
    }
    out
}

/// Encode exactly one 20 ms mono frame (960 samples @ 48 kHz) to Opus.
/// Requires the `share-audio` feature (cpal/opus via cmake).
#[cfg(feature = "share-audio")]
pub fn encode_frame(pcm: &[i16], bitrate: i32) -> Result<Vec<u8>, StableError> {
    if pcm.len() != FRAME_SAMPLES {
        return Err(StableError::new(
            codes::INTERNAL,
            format!(
                "share audio: frame must hold {FRAME_SAMPLES} samples, got {}",
                pcm.len()
            ),
        ));
    }
    let mut encoder = opus::Encoder::new(
        AUDIO_SAMPLE_RATE,
        opus::Channels::Mono,
        opus::Application::Voip,
    )
    .map_err(|e| StableError::new(codes::INTERNAL, format!("share audio encoder: {e}")))?;
    encoder
        .set_bitrate(opus::Bitrate::Bits(bitrate))
        .map_err(|e| StableError::new(codes::INTERNAL, format!("share audio bitrate: {e}")))?;
    let mut packet = vec![0u8; MAX_PACKET_BYTES];
    let len = encoder
        .encode(pcm, &mut packet)
        .map_err(|e| StableError::new(codes::INTERNAL, format!("share audio encode: {e}")))?;
    packet.truncate(len);
    Ok(packet)
}

/// Decode one Opus packet back to mono PCM @ 48 kHz.
/// Stub when `share-audio` is off: Opus needs cmake, so this build
/// cannot decode.
#[cfg(not(feature = "share-audio"))]
pub fn decode_frame(_bytes: &[u8]) -> Result<Vec<i16>, StableError> {
    Err(StableError::new(
        codes::INTERNAL,
        "share audio: disabled in this build (rebuild with --features share-audio)".to_string(),
    ))
}

/// Stub when `share-audio` is off: Opus needs cmake, so this build
/// cannot encode.
#[cfg(not(feature = "share-audio"))]
pub fn encode_frame(_pcm: &[i16], _bitrate: i32) -> Result<Vec<u8>, StableError> {
    Err(StableError::new(
        codes::INTERNAL,
        "share audio: disabled in this build (rebuild with --features share-audio)".to_string(),
    ))
}

/// Decode one Opus packet back to mono PCM @ 48 kHz.
/// Requires the `share-audio` feature (cpal/opus via cmake).
#[cfg(feature = "share-audio")]
pub fn decode_frame(bytes: &[u8]) -> Result<Vec<i16>, StableError> {
    if bytes.is_empty() || bytes.len() > MAX_PACKET_BYTES {
        return Err(StableError::new(
            codes::INTERNAL,
            format!("share audio: bad packet length {}", bytes.len()),
        ));
    }
    let mut decoder = opus::Decoder::new(AUDIO_SAMPLE_RATE, opus::Channels::Mono)
        .map_err(|e| StableError::new(codes::INTERNAL, format!("share audio decoder: {e}")))?;
    // 120 ms ceiling (5760 samples) so FEC / long frames still fit.
    let mut pcm = vec![0i16; FRAME_SAMPLES * 6];
    let len = decoder
        .decode(bytes, &mut pcm, false)
        .map_err(|e| StableError::new(codes::INTERNAL, format!("share audio decode: {e}")))?;
    pcm.truncate(len);
    Ok(pcm)
}

/// Send one **batch** of Opus packets over a single fresh TLS connection
/// (same one-shot model as input/clipboard, but ~10 handshakes/sec for
/// 100 ms batches instead of ~50 for one connection per 20 ms frame).
/// `own_fp` is stamped on the frame so the receiver can run the same
/// fingerprint trust gate as input/clipboard. The caller must hold a
/// paired fingerprint.
/// Requires the `share-audio` feature (cpal/opus via cmake).
#[cfg(feature = "share-audio")]
pub async fn send_audio_batch(
    ip: &str,
    port: u16,
    fingerprint: &str,
    own_fp: &str,
    packets: &[Vec<u8>],
) -> Result<(), StableError> {
    if packets.is_empty() || packets.len() > MAX_BATCH_PACKETS {
        return Err(StableError::new(
            codes::INTERNAL,
            format!(
                "share audio: batch holds 1-{MAX_BATCH_PACKETS} packets, got {}",
                packets.len()
            ),
        ));
    }
    for bytes in packets {
        if bytes.is_empty() || bytes.len() > MAX_PACKET_BYTES {
            return Err(StableError::new(
                codes::INTERNAL,
                format!("share audio: bad chunk length {}", bytes.len()),
            ));
        }
    }
    let mut tls = crate::share::net::connect_tls(
        ip,
        port,
        fingerprint,
        &crate::share::net::FramePresence {
            fingerprint: own_fp.to_string(),
            ..Default::default()
        },
    )
    .await?;
    let count = packets.len();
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
    // One line per 100 ms batch (~10/sec): proves batching in the logs
    // (one connection per frame would show ~50/sec instead).
    eprintln!("[share] audio batch: {count} frames -> {ip}:{port}");
    Ok(())
}

/// Stub when `share-audio` is off: no native audio deps, so sending is a
/// validated no-op (Phase 1 parity: never fail the caller, never emit).
#[cfg(not(feature = "share-audio"))]
#[allow(unused_variables)]
pub async fn send_audio_batch(
    ip: &str,
    port: u16,
    fingerprint: &str,
    own_fp: &str,
    packets: &[Vec<u8>],
) -> Result<(), StableError> {
    Ok(())
}

/// One-shot chunk send over a fresh TLS connection (Phase 1 path, kept for
/// back-compat). With `share-audio` on it rides the batched frame as a
/// single-packet batch so the server sees one shape only.
#[cfg(feature = "share-audio")]
pub async fn send_audio_chunk(
    ip: &str,
    port: u16,
    fingerprint: &str,
    bytes: &[u8],
) -> Result<(), StableError> {
    // Phase 1 callers hold no identity stamp; the receiver treats a
    // missing fingerprint as untrusted and drops the frame there.
    send_audio_batch(ip, port, fingerprint, "", &[bytes.to_vec()]).await
}

/// Stub when `share-audio` is off: no native audio deps, so sending
/// is a no-op that reports success (Phase 1 is muted by default).
#[cfg(not(feature = "share-audio"))]
#[allow(unused_variables)]
pub async fn send_audio_chunk(
    ip: &str,
    port: u16,
    fingerprint: &str,
    bytes: &[u8],
) -> Result<(), StableError> {
    Ok(())
}

/// Server-side inbound entry: trust + peer/config gates, batch decode,
/// then enqueue for cpal playout. Returns true when the caller should tick
/// presence. Never fails the connection: bad batches log and drop.
pub(crate) fn apply_audio_frame(
    state: &crate::share::state::ShareState,
    frame: &serde_json::Value,
    addr: std::net::SocketAddr,
) -> bool {
    let claimed = crate::share::net::claimed_fingerprint(frame);
    if !state.is_trusted(&claimed) {
        eprintln!("[share] drop audio from untrusted peer {}", addr.ip());
        return false;
    }
    let (peer_audio, cfg) = match state.lock() {
        Ok(inner) => {
            let peer_audio = inner
                .trusted_peers
                .iter()
                .find(|p| p.fingerprint == claimed || p.id == claimed)
                .map(|p| p.audio_enabled)
                .or_else(|| {
                    inner
                        .peers
                        .iter()
                        .find(|p| p.fingerprint == claimed || p.id == claimed)
                        .map(|p| p.audio_enabled)
                })
                .unwrap_or(false);
            (peer_audio, inner.audio_config.clone())
        }
        Err(_) => return false,
    };
    if !inbound_allowed(peer_audio, &cfg) {
        eprintln!("[share] drop audio: disabled (peer audio_enabled={peer_audio})");
        return false;
    }
    let strs = split_batch_strings(frame);
    let raw = match decode_batch_b64(&strs) {
        Ok(raw) => raw,
        Err(e) => {
            eprintln!("[share] drop audio batch: {e}");
            return true;
        }
    };
    enqueue_playback(state, &raw);
    true
}

/// Decode packets and queue PCM for the cpal output stream. Muted/disabled
/// states never reach here (gated in [`apply_audio_frame`]); without the
/// `share-audio` feature this records the skip as state so the indicator
/// can show it instead of failing silently.
pub fn enqueue_playback(state: &crate::share::state::ShareState, packets: &[Vec<u8>]) {
    #[cfg(feature = "share-audio")]
    {
        for bytes in packets {
            match decode_frame(bytes) {
                Ok(pcm) => push_playback_samples(&pcm),
                Err(e) => eprintln!("[share] audio decode: {e}"),
            }
        }
        if let Ok(mut inner) = state.lock() {
            inner.audio_last_rx_ms = crate::share::net::now_ms();
            inner.audio_queue_depth = playback_queued_frames();
        }
        ensure_output_stream(state.clone());
    }
    #[cfg(not(feature = "share-audio"))]
    {
        let _ = packets;
        if let Ok(mut inner) = state.lock() {
            inner.audio_last_rx_ms = crate::share::net::now_ms();
            inner.audio_last_error = Some(
                "share audio: disabled in this build (rebuild with --features share-audio)"
                    .to_string(),
            );
        }
    }
}

#[cfg(feature = "share-audio")]
static PLAYBACK_SAMPLES: OnceLock<Mutex<VecDeque<i16>>> = OnceLock::new();
#[cfg(feature = "share-audio")]
static OUTPUT_STARTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "share-audio")]
fn playback_queue() -> &'static Mutex<VecDeque<i16>> {
    PLAYBACK_SAMPLES.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// Push decoded PCM behind the jitter buffer. Overfull tails drop the
/// oldest samples (bounded memory even when the device stalls).
#[cfg(feature = "share-audio")]
fn push_playback_samples(pcm: &[i16]) {
    let cap = JITTER_SAMPLES * 4;
    if let Ok(mut q) = playback_queue().lock() {
        q.extend(pcm.iter().copied());
        while q.len() > cap {
            q.pop_front();
        }
    }
}

#[cfg(feature = "share-audio")]
fn playback_queued_frames() -> usize {
    playback_queue()
        .lock()
        .map(|q| q.len() / FRAME_SAMPLES)
        .unwrap_or(0)
}

/// Start the default cpal output stream once per process. The callback
/// drains the shared queue and emits silence until ~120 ms are buffered,
/// so 100 ms network batches plus jitter never starve the device.
/// Failures land in `audio_last_error`; playout is best-effort by design.
#[cfg(feature = "share-audio")]
fn ensure_output_stream(state: crate::share::state::ShareState) {
    use std::sync::atomic::Ordering;
    if OUTPUT_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        if let Err(e) = run_output_loop() {
            eprintln!("[share] audio output: {e}");
            if let Ok(mut inner) = state.lock() {
                inner.audio_last_error = Some(format!("share audio output: {e}"));
            }
        }
    });
}

#[cfg(feature = "share-audio")]
fn run_output_loop() -> Result<(), String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let device = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| "no default output device".to_string())?;
    let supported = device
        .default_output_config()
        .map_err(|e| format!("default output config: {e}"))?;
    let channels = supported.channels() as usize;
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => device
            .build_output_stream(
                supported.config(),
                move |data: &mut [f32], _| fill_output_f32(data, channels),
                |e| eprintln!("[share] audio output stream: {e}"),
                None,
            )
            .map_err(|e| format!("build output stream: {e}"))?,
        cpal::SampleFormat::I16 => device
            .build_output_stream(
                supported.config(),
                move |data: &mut [i16], _| fill_output_i16(data, channels),
                |e| eprintln!("[share] audio output stream: {e}"),
                None,
            )
            .map_err(|e| format!("build output stream: {e}"))?,
        fmt => return Err(format!("unsupported output sample format: {fmt:?}")),
    };
    stream.play().map_err(|e| format!("play output stream: {e}"))?;
    // Park forever: cpal owns the callback thread from here on.
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

#[cfg(feature = "share-audio")]
fn pop_mono_sample() -> i16 {
    // Silence until the ~120 ms jitter buffer is full.
    let ready = playback_queue()
        .lock()
        .map(|q| q.len() >= JITTER_SAMPLES)
        .unwrap_or(false);
    if !ready {
        return 0;
    }
    let raw = playback_queue()
        .lock()
        .ok()
        .and_then(|mut q| q.pop_front())
        .unwrap_or(0);
    // Server playback level: volume/100 of unity, mute silences. Lock-free
    // (atomics mirrored from the persisted config).
    if LIVE_OUTPUT_MUTED.load(std::sync::atomic::Ordering::SeqCst) {
        return 0;
    }
    let vol = LIVE_OUTPUT_VOLUME.load(std::sync::atomic::Ordering::SeqCst);
    if vol == 0 {
        return 0;
    }
    if vol >= 100 {
        return raw;
    }
    (((raw as i32 * vol as i32) + 50) / 100).clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

#[cfg(feature = "share-audio")]
fn fill_output_f32(data: &mut [f32], channels: usize) {
    let channels = channels.max(1);
    for frame in data.chunks_mut(channels) {
        let s = pop_mono_sample() as f32 / i16::MAX as f32;
        for slot in frame.iter_mut() {
            *slot = s;
        }
    }
}

#[cfg(feature = "share-audio")]
fn fill_output_i16(data: &mut [i16], channels: usize) {
    let channels = channels.max(1);
    for frame in data.chunks_mut(channels) {
        let s = pop_mono_sample();
        for slot in frame.iter_mut() {
            *slot = s;
        }
    }
}

/// Start the background capture loop (client side): default cpal input
/// (mic; on Windows the WASAPI loopback device when its name matches, else
/// the default input) resampled/downmixed to 48 kHz mono, Opus-encoded at
/// the configured bitrate, batched 5 frames (100 ms) per TLS send.
/// Idempotent: a second start while streaming just refreshes the target.
pub fn spawn_capture_loop(
    state: crate::share::state::ShareState,
    ip: String,
    port: u16,
    fingerprint: String,
    own_fp: String,
) -> Result<(), StableError> {
    #[cfg(not(feature = "share-audio"))]
    {
        let _ = (ip, port, fingerprint, own_fp);
        if let Ok(mut inner) = state.lock() {
            inner.audio_last_error = Some(
                "share audio: disabled in this build (rebuild with --features share-audio)"
                    .to_string(),
            );
        }
        return Err(StableError::new(
            codes::INTERNAL,
            "share audio: disabled in this build (rebuild with --features share-audio)",
        ));
    }
    #[cfg(feature = "share-audio")]
    {
        {
            let mut inner = state.lock()?;
            if inner.audio_streaming {
                // Already capturing: keep the single pump (no double sends).
                return Ok(());
            }
            inner.audio_streaming = true;
            inner.audio_last_error = None;
        }
        let cfg = state
            .lock()
            .map(|inner| inner.audio_config.clone())
            .unwrap_or_default();
        if let Err(e) = cfg.validate() {
            if let Ok(mut inner) = state.lock() {
                inner.audio_streaming = false;
                inner.audio_last_error = Some(e.message.clone());
            }
            return Err(e);
        }
        std::thread::spawn(move || {
            run_capture_blocking(state, ip, port, fingerprint, own_fp);
        });
        Ok(())
    }
}

/// Stop the background capture loop. Idempotent.
pub fn stop_capture_loop(state: &crate::share::state::ShareState) -> Result<(), StableError> {
    state.lock()?.audio_streaming = false;
    Ok(())
}

/// Blocking capture pump on its own thread: cpal input -> mono 48 kHz ->
/// 20 ms Opus frames -> 5-frame batches -> one TLS send per 100 ms.
/// Any fatal error clears `streaming` and records `last_error`.
#[cfg(feature = "share-audio")]
fn run_capture_blocking(
    state: crate::share::state::ShareState,
    ip: String,
    port: u16,
    fingerprint: String,
    own_fp: String,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            finish_capture_error(&state, format!("share audio capture runtime: {e}"));
            return;
        }
    };
    if let Err(e) = rt.block_on(capture_until_stopped(state.clone(), &ip, port, &fingerprint, &own_fp)) {
        finish_capture_error(&state, e.message);
    } else if let Ok(mut inner) = state.lock() {
        inner.audio_streaming = false;
    }
}

#[cfg(feature = "share-audio")]
fn finish_capture_error(state: &crate::share::state::ShareState, msg: String) {
    eprintln!("[share] audio capture: {msg}");
    if let Ok(mut inner) = state.lock() {
        inner.audio_streaming = false;
        inner.audio_last_error = Some(msg);
    }
}

#[cfg(feature = "share-audio")]
async fn capture_until_stopped(
    state: crate::share::state::ShareState,
    ip: &str,
    port: u16,
    fingerprint: &str,
    own_fp: &str,
) -> Result<(), StableError> {
    use cpal::traits::{DeviceTrait, StreamTrait};
    use std::sync::mpsc;
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    let host = cpal::default_host();
    // Prefer an explicit frontend-picked device, then a WASAPI loopback
    // device on Windows (shared-mode system capture), else default input.
    let wanted = state
        .lock()
        .map(|inner| inner.audio_config.device_id.clone())
        .unwrap_or_default();
    let device = pick_input_device(&host, wanted.as_deref()).ok_or_else(|| {
        fail("share audio capture: no input device (no microphone found)".to_string())
    })?;
    let supported = device
        .default_input_config()
        .map_err(|e| fail(format!("share audio capture config: {e}")))?;
    let from_rate = supported.sample_rate();
    let channels = supported.channels() as usize;
    let (tx, rx) = mpsc::channel::<Vec<i16>>();
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => device
            .build_input_stream(
                supported.config(),
                move |data: &[f32], _| {
                    let pcm: Vec<i16> = data
                        .iter()
                        .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
                        .collect();
                    let _ = tx.send(pcm);
                },
                move |e| eprintln!("[share] audio capture stream: {e}"),
                None,
            )
            .map_err(|e| fail(format!("share audio capture stream: {e}")))?,
        cpal::SampleFormat::I16 => device
            .build_input_stream(
                supported.config(),
                move |data: &[i16], _| {
                    let _ = tx.send(data.to_vec());
                },
                move |e| eprintln!("[share] audio capture stream: {e}"),
                None,
            )
            .map_err(|e| fail(format!("share audio capture stream: {e}")))?,
        fmt => {
            return Err(fail(format!(
                "share audio capture: unsupported sample format {fmt:?}"
            )));
        }
    };
    stream
        .play()
        .map_err(|e| fail(format!("share audio capture play: {e}")))?;
    let bitrate = state.lock().map(|i| i.audio_config.bitrate).unwrap_or(AUDIO_BITRATE);
    let mut mono = Vec::<i16>::new();
    let mut batch: Vec<Vec<u8>> = Vec::with_capacity(AUDIO_BATCH_FRAMES);
    loop {
        if !state.lock().map(|i| i.audio_streaming).unwrap_or(false) {
            break;
        }
        match rx.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(chunk) => {
                mono.extend(downmix_to_mono(&chunk, channels));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(fail("share audio capture: input stream ended".to_string()));
            }
        }
        // Resample lazily per chunk batch is overkill; the device rate is
        // stable, so convert what we have and frame it.
        let ready = resample_linear(&mono, from_rate, AUDIO_SAMPLE_RATE);
        mono.clear();
        let (chunks, remainder) = ready.as_chunks::<FRAME_SAMPLES>();
        for frame in chunks.iter() {
            match encode_frame(frame, bitrate) {
                Ok(packet) => batch.push(packet),
                Err(e) => eprintln!("[share] audio encode: {e}"),
            }
            if batch.len() >= AUDIO_BATCH_FRAMES {
                if let Err(e) = send_audio_batch(ip, port, fingerprint, own_fp, &batch).await {
                    eprintln!("[share] audio send ({} frames): {e}", batch.len());
                }
                batch.clear();
                if !state.lock().map(|i| i.audio_streaming).unwrap_or(false) {
                    break;
                }
            }
        }
        mono.extend(remainder.iter().copied());
    }
    Ok(())
}

/// Pick the capture device: explicit frontend pick first, then (Windows)
/// a device whose name smells like loopback/stereo-mix, else default input.
#[cfg(feature = "share-audio")]
fn pick_input_device(
    host: &cpal::Host,
    wanted: Option<&str>,
) -> Option<cpal::Device> {
    use cpal::traits::HostTrait;
    if let Some(id) = wanted.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(devices) = host.input_devices() {
            for device in devices {
                let name = device_label(&device);
                if !name.is_empty() && (id.contains(&name) || name.contains(id)) {
                    return Some(device);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        if let Ok(devices) = host.input_devices() {
            let loopback: Vec<cpal::Device> = devices.collect();
            // WASAPI exposes loopback endpoints through the input list on
            // loopback-capable hosts; prefer an explicit "loopback" name.
            for (idx, device) in loopback.iter().enumerate() {
                let name = device_label(device).to_lowercase();
                if name.contains("loopback") || name.contains("stereo mix") {
                    return loopback.into_iter().nth(idx);
                }
            }
            return loopback.into_iter().next();
        }
        None
    }
    #[cfg(not(windows))]
    {
        host.default_input_device()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_muted_by_default() {
        let cfg = AudioConfig::default();
        assert!(!cfg.enabled);
        assert!(!cfg.share_system);
        assert!(!cfg.share_mic);
        assert_eq!(cfg.sample_rate, AUDIO_SAMPLE_RATE);
        assert_eq!(cfg.bitrate, AUDIO_BITRATE);
        assert_eq!(cfg.input_gain, 100);
        assert_eq!(cfg.output_volume, 100);
        assert!(!cfg.muted);
    }

    #[test]
    fn volume_fields_roundtrip_and_default() {
        let cfg = AudioConfig { input_gain: 80, output_volume: 60, muted: true, ..Default::default() };
        let json = serde_json::to_value(&cfg).expect("serialize");
        assert_eq!(json.get("inputGain").and_then(|v| v.as_u64()), Some(80));
        assert_eq!(json.get("outputVolume").and_then(|v| v.as_u64()), Some(60));
        assert_eq!(json.get("muted").and_then(|v| v.as_bool()), Some(true));
        let back: AudioConfig = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back.input_gain, 80);
        assert_eq!(back.output_volume, 60);
        assert!(back.muted);
        // Missing keys (older frontends / Phase 1 payloads) default to
        // unity, unmuted — never to silence.
        let legacy: AudioConfig =
            serde_json::from_value(serde_json::json!({})).expect("deserialize legacy");
        assert_eq!(legacy.input_gain, 100);
        assert_eq!(legacy.output_volume, 100);
        assert!(!legacy.muted);
    }

    #[test]
    fn validate_rejects_gain_over_100() {
        let cfg = AudioConfig { output_volume: 101, ..Default::default() };
        assert!(cfg.validate().is_err());
        let cfg = AudioConfig { input_gain: 200, ..Default::default() };
        assert!(cfg.validate().is_err());
        let cfg = AudioConfig {
            enabled: true,
            share_system: true,
            output_volume: 0,
            input_gain: 0,
            muted: true,
            ..Default::default()
        };
        assert!(cfg.validate().is_ok(), "0 + muted is the silence setting, not an error");
    }

    #[test]
    fn playback_gain_scales_mutes_and_clamps() {
        // Unity passes through bit-exact.
        assert_eq!(apply_playback_gain(&[1000, -1000, i16::MAX], 100, false), vec![1000, -1000, i16::MAX]);
        // Half volume halves (rounded).
        assert_eq!(apply_playback_gain(&[1000, -1001], 50, false), vec![500, -500]);
        // Mute and zero both silence, regardless of level.
        assert_eq!(apply_playback_gain(&[1000, -1000], 100, true), vec![0, 0]);
        assert_eq!(apply_playback_gain(&[1000, -1000], 0, false), vec![0, 0]);
        assert_eq!(apply_playback_gain(&[], 50, false), Vec::<i16>::new());
    }

    #[test]
    #[cfg(feature = "share-audio")]
    fn encode_rejects_short_frame() {
        assert!(encode_frame(&[0i16; 100], AUDIO_BITRATE).is_err());
    }

    #[test]
    fn encode_rejects_without_feature() {
        #[cfg(not(feature = "share-audio"))]
        assert!(encode_frame(&[0i16; FRAME_SAMPLES], AUDIO_BITRATE).is_err());
    }

    #[test]
    #[cfg(feature = "share-audio")]
    fn roundtrip_silence() {
        let pcm = vec![0i16; FRAME_SAMPLES];
        let packet = encode_frame(&pcm, AUDIO_BITRATE).expect("encode silence");
        assert!(!packet.is_empty());
        let back = decode_frame(&packet).expect("decode silence");
        assert_eq!(back.len(), FRAME_SAMPLES);
    }

    #[test]
    fn validate_rejects_bad_rate() {
        let cfg = AudioConfig { sample_rate: 44100, ..Default::default() };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_enabled_without_source() {
        let cfg = AudioConfig { enabled: true, ..Default::default() };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn device_id_roundtrips_camel_case() {
        let cfg = AudioConfig { device_id: Some("WASAPI/Mic/in".to_string()), ..Default::default() };
        let json = serde_json::to_value(&cfg).expect("serialize");
        assert_eq!(json.get("deviceId").and_then(|v| v.as_str()), Some("WASAPI/Mic/in"));
        let back: AudioConfig = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back.device_id, Some("WASAPI/Mic/in".to_string()));
        // Missing key stays None (older frontends / Phase 1 payloads).
        let legacy: AudioConfig =
            serde_json::from_value(serde_json::json!({})).expect("deserialize legacy");
        assert_eq!(legacy.device_id, None);
    }

    #[test]
    fn mix_averages_and_passes_tails() {
        assert_eq!(mix_mono_frames(&[1000, -1000], &[1000, 1000]), vec![1000, 0]);
        // Saturating: two full-scale sources halve, never clip.
        assert_eq!(mix_mono_frames(&[i16::MAX], &[i16::MAX]), vec![i16::MAX]);
        // Unequal tails pass through halved.
        assert_eq!(mix_mono_frames(&[1000, 2000, 3000], &[1000]), vec![1000, 1000, 1500]);
        assert!(mix_mono_frames(&[], &[]).is_empty());
    }

    #[test]
    fn downmix_handles_channels() {
        assert_eq!(downmix_to_mono(&[1, 2, 3, 4], 0), Vec::<i16>::new());
        assert_eq!(downmix_to_mono(&[], 2), Vec::<i16>::new());
        assert_eq!(downmix_to_mono(&[7, 8], 1), vec![7, 8]);
        assert_eq!(downmix_to_mono(&[1000, 3000, -1000, -3000], 2), vec![2000, -2000]);
        // Short tail averages what is there, never panics.
        assert_eq!(downmix_to_mono(&[1000, 2000, 3000], 2), vec![1500, 3000]);
    }

    #[test]
    fn resample_same_rate_is_copy() {
        let src = vec![1i16, 2, 3];
        assert_eq!(resample_linear(&src, 48_000, 48_000), src);
        assert_eq!(resample_linear(&[], 44_100, 48_000), Vec::<i16>::new());
        // 44.1 kHz -> 48 kHz stretches one 20 ms frame (882 -> 960).
        let up = resample_linear(&vec![5i16; 882], 44_100, 48_000);
        assert_eq!(up.len(), 960);
        assert!(up.iter().all(|s| *s == 5));
    }

    #[test]
    fn batch_b64_roundtrips_five_frames() {
        let packets: Vec<Vec<u8>> = (0..AUDIO_BATCH_FRAMES).map(|i| vec![i as u8; 40]).collect();
        let strs = encode_batch_b64(&packets);
        assert_eq!(strs.len(), AUDIO_BATCH_FRAMES);
        assert_eq!(decode_batch_b64(&strs).expect("decode batch"), packets);
    }

    #[test]
    fn batch_decode_rejects_empty_and_oversize() {
        assert!(decode_batch_b64(&[]).is_err());
        let too_many = vec!["AA==".to_string(); MAX_BATCH_PACKETS + 1];
        assert!(decode_batch_b64(&too_many).is_err());
        assert!(decode_batch_b64(&["!!!not-b64!!!".to_string()]).is_err());
    }

    #[test]
    fn split_prefers_packets_then_legacy_packet() {
        let batched = serde_json::json!({"kind": "audio", "packets": ["AA==", "AQ=="]});
        assert_eq!(split_batch_strings(&batched), vec!["AA==".to_string(), "AQ==".to_string()]);
        let legacy = serde_json::json!({"kind": "audio", "packet": "AA=="});
        assert_eq!(split_batch_strings(&legacy), vec!["AA==".to_string()]);
        assert!(split_batch_strings(&serde_json::json!({"kind": "audio"})).is_empty());
    }

    #[test]
    fn gate_needs_enabled_source_and_peer() {
        let mut cfg = AudioConfig::default();
        assert!(!inbound_allowed(true, &cfg));
        cfg.enabled = true;
        assert!(!inbound_allowed(true, &cfg));
        assert!(!inbound_allowed(false, &cfg));
        cfg.share_system = true;
        assert!(inbound_allowed(true, &cfg));
        assert!(!inbound_allowed(false, &cfg));
    }

    #[test]
    fn jitter_buffer_holds_120ms_then_drops_oldest() {
        let mut jb = JitterBuffer::new(JITTER_FRAMES);
        for i in 0..JITTER_FRAMES {
            assert!(!jb.push(vec![i as i16; FRAME_SAMPLES]));
        }
        assert!(jb.is_ready());
        assert_eq!(jb.len(), JITTER_FRAMES);
        // Full: oldest drops, newest lands.
        assert!(jb.push(vec![99i16; FRAME_SAMPLES]));
        assert_eq!(jb.len(), JITTER_FRAMES);
        assert_eq!(jb.pop(), Some(vec![1i16; FRAME_SAMPLES]));
        assert_eq!(jb.pop().map(|f| f[0]), Some(2));
    }
}
